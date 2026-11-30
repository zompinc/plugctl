use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use crate::{
    Brand, Config, CredentialSource, Credentials, EnvCredentials, Error, Locks, OffLog, Plug,
    PlugConfig, PlugId, PlugInfo, PlugLock, Result, Route, brand_by_name, default_sources,
    split_outlet,
};

/// How long `cycle` keeps a plug off when neither the caller nor the config says.
pub const DEFAULT_OFF: Duration = Duration::from_secs(5);

/// How many times `cycle` tries to switch the plug back on, reconnecting in between.
const ON_ATTEMPTS: u32 = 4;

type BrandFactory = dyn Fn(&str) -> Result<Arc<dyn Brand>> + Send + Sync;

/// Finds plugs, connects to them and switches them, applying each plug's configured rules.
pub struct Controller {
    config: Config,
    sources: Vec<Box<dyn CredentialSource>>,
    brands: Box<BrandFactory>,
    off_log: Option<OffLog>,
    locks: Option<Locks>,
    lock_wait: Duration,
}

/// Options for [`Connected::set`].
#[derive(Clone, Copy, Debug, Default)]
pub struct SwitchOptions {
    /// Switch a protected plug off anyway.
    pub allow_protected: bool,
}

/// What [`Connected::wait_power`] waits for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PowerCondition {
    /// More than this many watts: the load is powered and drawing.
    Above(f64),
    /// Less than this many watts: the load is idle or off.
    Below(f64),
}

impl PowerCondition {
    /// Whether `watts` meets it.
    #[must_use]
    pub fn met(self, watts: f64) -> bool {
        match self {
            Self::Above(w) => watts > w,
            Self::Below(w) => watts < w,
        }
    }
}

impl std::fmt::Display for PowerCondition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Above(w) => write!(f, "above {w} W"),
            Self::Below(w) => write!(f, "below {w} W"),
        }
    }
}

/// Options for [`Connected::wait_power`].
#[derive(Clone, Copy, Debug)]
pub struct PowerWait {
    /// What to wait for.
    pub condition: PowerCondition,
    /// How long it must hold without a break; zero for one reading.
    pub hold: Duration,
    /// How long to wait in all before giving up.
    pub timeout: Duration,
    /// How often to read the meter.
    pub interval: Duration,
}

/// Options for [`Connected::cycle`].
#[derive(Clone, Copy, Debug, Default)]
pub struct CycleOptions {
    /// How long to stay off; the plug's `min_off`, or [`DEFAULT_OFF`], when `None`.
    pub off_for: Option<Duration>,
    /// Cycle a protected plug anyway.
    pub allow_protected: bool,
}

impl Controller {
    /// A controller over `config`, with the default credential sources and brands.
    #[must_use]
    pub fn new(config: Config) -> Self {
        Self {
            config,
            sources: default_sources(),
            brands: Box::new(brand_by_name),
            off_log: OffLog::default_path().map(OffLog::new),
            locks: Locks::default_dir().map(|d| Locks::new(d, Locks::default_holder())),
            lock_wait: Duration::ZERO,
        }
    }

    /// Replaces where plug locks are kept and who takes them; `None` turns locking off.
    #[must_use]
    pub fn with_locks(mut self, locks: Option<Locks>) -> Self {
        self.locks = locks;
        self
    }

    /// How long switching waits for another job's lock on the plug before failing; by default
    /// it fails at once.
    #[must_use]
    pub fn with_lock_wait(mut self, wait: Duration) -> Self {
        self.lock_wait = wait;
        self
    }

    /// Where plug locks are kept, unless locking is off.
    #[must_use]
    pub fn locks(&self) -> Option<&Locks> {
        self.locks.as_ref()
    }

    /// How long switching waits for another job's lock.
    #[must_use]
    pub fn lock_wait(&self) -> Duration {
        self.lock_wait
    }

    /// Replaces where off times are recorded; `None` turns waiting out `min_off` on `on` off.
    #[must_use]
    pub fn with_off_log(mut self, off_log: Option<OffLog>) -> Self {
        self.off_log = off_log;
        self
    }

    /// Replaces where logins come from.
    #[must_use]
    pub fn with_credential_sources(mut self, sources: Vec<Box<dyn CredentialSource>>) -> Self {
        self.sources = sources;
        self
    }

    /// Replaces how brand names map to implementations, for tests or out-of-tree brands.
    #[must_use]
    pub fn with_brands(
        mut self,
        brands: impl Fn(&str) -> Result<Arc<dyn Brand>> + Send + Sync + 'static,
    ) -> Self {
        self.brands = Box::new(brands);
        self
    }

    /// The config this controller works from.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The login for `brand`, from the first source that has one.
    ///
    /// # Errors
    ///
    /// When a source fails, or none has a login.
    pub fn credentials(&self, brand: &str) -> Result<Credentials> {
        for source in &self.sources {
            match source.get(brand) {
                Ok(Some(c)) => {
                    tracing::debug!(brand, source = source.name(), "using login");
                    return Ok(c);
                }
                Ok(None) => {}
                // A keyring with no service behind it (a server without D-Bus) should not hide
                // the other sources, nor the hint about them in the error below.
                Err(e) => tracing::warn!(brand, source = source.name(), "{e}"),
            }
        }
        Err(Error::NoCredentials {
            brand: brand.to_owned(),
            env_hint: EnvCredentials::hint(brand),
        })
    }

    /// Connects to a plug given by config name, MAC, or IP address, with `#N` after it for
    /// outlet N of a power strip.
    ///
    /// `via` overrides the route: a route name from the config, or else an SSH destination. A
    /// plug given by IP uses the `kasa` brand, and picks up the rules of whichever configured
    /// plug turns out to have its MAC (and outlet).
    ///
    /// # Errors
    ///
    /// When the plug is unknown, cannot be reached, or is not the device the config expects.
    pub async fn connect(&self, key: &str, via: Option<&str>) -> Result<Connected> {
        let via = via.map(|v| self.config.route(v).or_else(|_| Ok::<_, Error>(ssh(v))));
        if let Some((pc, id)) = self.config.find(key) {
            let route = match via {
                Some(r) => r?,
                None => self.config.route_for(pc)?,
            };
            return self.connect_configured(pc, id, route).await;
        }
        let (base, outlet) = split_outlet(key);
        let ip: IpAddr = base
            .parse()
            .map_err(|_| Error::UnknownPlug(key.to_owned()))?;
        let route = via.transpose()?.unwrap_or(Route::Direct);
        let brand = (self.brands)("kasa")?;
        let mut c = self
            .connect_at(brand, route, ip, outlet, key.to_owned())
            .await?;
        let id = c.info.id();
        c.config = self.config.entry(id).cloned();
        if let Some(pc) = &c.config {
            c.name = Config::name_for(pc, id);
        }
        Ok(c)
    }

    async fn connect_configured(
        &self,
        pc: &PlugConfig,
        id: PlugId,
        route: Route,
    ) -> Result<Connected> {
        let brand = (self.brands)(&pc.brand)?;
        let name = Config::name_for(pc, id);
        let mut failures = Vec::new();
        let mut tried = None;

        if let Some(host) = pc.host {
            tried = Some(host);
            match self.try_plug(pc, id, &name, &brand, &route, host).await {
                Ok(c) => return Ok(c),
                Err(e) => failures.push(format!("{host}: {e}")),
            }
        }
        match route
            .lookup(pc.mac, brand.as_ref(), &self.config.broadcast)
            .await
        {
            Ok(Some(ip)) if Some(ip) == tried => {}
            Ok(Some(ip)) => match self.try_plug(pc, id, &name, &brand, &route, ip).await {
                Ok(c) => return Ok(c),
                Err(e) => failures.push(format!("{ip}: {e}")),
            },
            Ok(None) => failures.push(format!("MAC not found via {}", route.label())),
            Err(e) => failures.push(e.to_string()),
        }
        Err(Error::NotFound {
            name,
            mac: pc.mac,
            reason: failures.join("; "),
        })
    }

    async fn try_plug(
        &self,
        pc: &PlugConfig,
        id: PlugId,
        name: &str,
        brand: &Arc<dyn Brand>,
        route: &Route,
        ip: IpAddr,
    ) -> Result<Connected> {
        let mut c = self
            .connect_at(brand.clone(), route.clone(), ip, id.outlet, name.to_owned())
            .await?;
        // The safety check everything else rests on: never switch a device just because it
        // answered at the address we expected. DHCP may have given that address to another plug.
        if c.info.mac != pc.mac {
            return Err(Error::Device {
                host: ip.to_string(),
                message: format!("answered with MAC {}, expected {}", c.info.mac, pc.mac),
            });
        }
        c.config = Some(pc.clone());
        Ok(c)
    }

    async fn connect_at(
        &self,
        brand: Arc<dyn Brand>,
        route: Route,
        ip: IpAddr,
        outlet: Option<u8>,
        name: String,
    ) -> Result<Connected> {
        let credentials = if brand.needs_credentials() {
            Some(self.credentials(brand.name())?)
        } else {
            None
        };
        let endpoint = route.open(ip, brand.port()).await?;
        let plug = brand
            .connect(endpoint.addr, credentials.as_ref(), outlet)
            .await?;
        let info = plug.info().await?;
        Ok(Connected {
            name,
            config: None,
            info,
            target: endpoint.target,
            plug,
            endpoint,
            brand,
            route,
            credentials,
            off_log: self.off_log.clone(),
            locks: self.locks.clone(),
            lock_wait: self.lock_wait,
            lock: None,
        })
    }
}

fn ssh(destination: &str) -> Route {
    Route::Ssh {
        destination: destination.to_owned(),
        lookup: None,
    }
}

/// A plug that answered and was checked to be the one asked for.
pub struct Connected {
    /// The configured name, or the address it was given by.
    pub name: String,
    /// The matching config entry, if any; its rules apply.
    pub config: Option<PlugConfig>,
    /// What the plug last reported.
    pub info: PlugInfo,
    /// The plug's own address.
    pub target: SocketAddr,
    plug: Box<dyn Plug>,
    // Held, never read: dropping it closes the SSH tunnel the plug is reached through, the way
    // disposing it would in .NET.
    endpoint: crate::Endpoint,
    brand: Arc<dyn Brand>,
    route: Route,
    credentials: Option<Credentials>,
    off_log: Option<OffLog>,
    locks: Option<Locks>,
    lock_wait: Duration,
    // Held from the first switch until this is dropped.
    lock: Option<PlugLock>,
}

impl Connected {
    /// Takes the plug's lock, if it is not held already: by this connection, or by an
    /// enclosing `plugctl lock` (see [`crate::HELD_ENV`]). Switching takes it anyway; call this
    /// first to hold it across several switches, or to know about any wait before it starts.
    /// After waiting for another holder, it reconnects and reads the plug's state again.
    ///
    /// # Errors
    ///
    /// [`Error::Locked`] when another job still holds it after the controller's lock wait.
    pub async fn lock(&mut self) -> Result<()> {
        if self.lock.is_some() || Locks::held_by_parent(self.info.id()) {
            return Ok(());
        }
        let Some(locks) = &self.locks else {
            return Ok(());
        };
        let lock = locks
            .acquire(self.info.id(), &self.name, self.lock_wait)
            .await?;
        let waited = lock.waited();
        self.lock = Some(lock);
        if waited {
            // The other job may have switched it, and this session may have gone stale.
            self.reconnect().await?;
            self.refresh().await?;
        }
        Ok(())
    }

    /// Refuses a whole power strip: only one outlet at a time switches.
    fn check_switchable(&self) -> Result<()> {
        if self.info.is_strip() {
            return Err(Error::WholeStrip {
                name: self.name.clone(),
                outlets: self.info.outlets.len(),
            });
        }
        Ok(())
    }

    fn protected(&self) -> bool {
        self.config.as_ref().is_some_and(|c| c.protected)
    }

    fn min_off(&self) -> Duration {
        self.config.as_ref().map_or(Duration::ZERO, |c| c.min_off)
    }

    /// Reads the plug's state again.
    ///
    /// # Errors
    ///
    /// When the plug does not answer.
    pub async fn refresh(&mut self) -> Result<&PlugInfo> {
        self.info = self.plug.info().await?;
        Ok(&self.info)
    }

    /// Switches the plug on or off and confirms the new state.
    ///
    /// # Errors
    ///
    /// [`Error::Protected`] for `off` on a protected plug without the override, or when the plug
    /// fails or reports a different state afterwards.
    ///
    /// Switching on a plug that plugctl switched off less than `min_off` ago first waits out the
    /// rest; [`on_wait`](Self::on_wait) says how long that will be.
    pub async fn set(&mut self, on: bool, opts: SwitchOptions) -> Result<()> {
        self.check_switchable()?;
        if !on && self.protected() && !opts.allow_protected {
            return Err(Error::Protected(self.name.clone()));
        }
        self.lock().await?;
        if on && let Some(wait) = self.on_wait() {
            tracing::info!(plug = %self.name, secs = wait.as_secs_f32(), "waiting out min_off");
            tokio::time::sleep(wait).await;
        }
        self.plug.set_on(on).await?;
        self.confirm(on).await?;
        if let Some(log) = &self.off_log {
            let id = self.info.id();
            // Not worth failing a switch that worked; it only weakens the next `on`'s wait.
            if let Err(e) = if on {
                log.clear(id)
            } else {
                log.record_off(id)
            } {
                tracing::warn!(plug = %self.name, "off log: {e}");
            }
        }
        Ok(())
    }

    /// How long switching on would wait first: the rest of `min_off`, when the plug is off and
    /// plugctl switched it off less than that long ago.
    #[must_use]
    pub fn on_wait(&self) -> Option<Duration> {
        if self.info.on {
            return None;
        }
        let off_for = self.off_log.as_ref()?.off_for(self.info.id())?;
        let wait = self.min_off().saturating_sub(off_for);
        (!wait.is_zero()).then_some(wait)
    }

    async fn confirm(&mut self, on: bool) -> Result<()> {
        if self.refresh().await?.on == on {
            Ok(())
        } else {
            Err(Error::StateMismatch {
                name: self.name.clone(),
                wanted_on: on,
            })
        }
    }

    /// Checks a cycle with `opts` is allowed, and returns the off time it would use.
    ///
    /// # Errors
    ///
    /// [`Error::Protected`] for a protected plug without the override, or
    /// [`Error::OffTooShort`] when `opts.off_for` is below the plug's `min_off`.
    pub fn plan_cycle(&self, opts: CycleOptions) -> Result<Duration> {
        self.check_switchable()?;
        if self.protected() && !opts.allow_protected {
            return Err(Error::Protected(self.name.clone()));
        }
        let minimum = self.min_off();
        match opts.off_for {
            Some(requested) if requested < minimum => Err(Error::OffTooShort {
                name: self.name.clone(),
                minimum,
                requested,
            }),
            Some(requested) => Ok(requested),
            None => Ok(minimum.max(DEFAULT_OFF)),
        }
    }

    /// Switches the plug off, waits, and switches it back on.
    ///
    /// Getting power back matters more than anything else here, so switching on is retried with
    /// a fresh connection (and tunnel) if the first attempt fails.
    ///
    /// # Errors
    ///
    /// When the plug is protected and not overridden, the off time is too short, or the plug
    /// cannot be switched. If it went off but could not be switched back on, the error says so.
    pub async fn cycle(&mut self, opts: CycleOptions) -> Result<Duration> {
        let off_for = self.plan_cycle(opts)?;
        self.lock().await?;
        self.set(
            false,
            SwitchOptions {
                allow_protected: true,
            },
        )
        .await?;
        tracing::info!(plug = %self.name, secs = off_for.as_secs_f32(), "off; waiting");
        tokio::time::sleep(off_for).await;

        let mut last = None;
        for attempt in 1..=ON_ATTEMPTS {
            if attempt > 1 {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if let Err(e) = self.reconnect().await {
                    tracing::warn!(plug = %self.name, attempt, "reconnect failed: {e}");
                    last = Some(e);
                    continue;
                }
            }
            match self.set(true, SwitchOptions::default()).await {
                Ok(()) => return Ok(off_for),
                Err(e) => {
                    tracing::warn!(plug = %self.name, attempt, "switching on failed: {e}");
                    last = Some(e);
                }
            }
        }
        Err(Error::Device {
            host: self.target.to_string(),
            message: format!(
                "plug {} is OFF: switched off but {ON_ATTEMPTS} attempts to switch it back on \
                 failed; last error: {}",
                self.name,
                last.map_or_else(String::new, |e| e.to_string())
            ),
        })
    }

    /// The power drawn through the plug now, in watts.
    ///
    /// # Errors
    ///
    /// [`Error::NoPowerMeter`] for a device without one, or when the plug does not answer.
    pub async fn power(&self) -> Result<f64> {
        self.plug
            .power()
            .await?
            .ok_or_else(|| Error::NoPowerMeter(self.name.clone()))
    }

    /// Reads the meter every `opts.interval` until the draw has met `opts.condition` for
    /// `opts.hold`, and returns the last reading. For telling a load that came back up after a
    /// cycle from one that did not, or waiting for one to go idle.
    ///
    /// A failed reading breaks the hold and reconnects; it only fails the wait at the timeout.
    ///
    /// # Errors
    ///
    /// [`Error::NoPowerMeter`] at once for a device without one, or [`Error::PowerTimeout`].
    pub async fn wait_power(&mut self, opts: PowerWait) -> Result<f64> {
        let start = tokio::time::Instant::now();
        let deadline = start + opts.timeout;
        let mut met_since = None;
        let mut last = None;
        loop {
            match self.plug.power().await {
                Ok(Some(w)) => {
                    last = Some(w);
                    let now = tokio::time::Instant::now();
                    if opts.condition.met(w) {
                        let since = *met_since.get_or_insert(now);
                        if now - since >= opts.hold {
                            return Ok(w);
                        }
                    } else {
                        met_since = None;
                    }
                    tracing::debug!(plug = %self.name, watts = w, "power");
                }
                Ok(None) => return Err(Error::NoPowerMeter(self.name.clone())),
                Err(e) => {
                    tracing::warn!(plug = %self.name, "reading power: {e}");
                    met_since = None;
                    if let Err(e) = self.reconnect().await {
                        tracing::warn!(plug = %self.name, "reconnect failed: {e}");
                    }
                }
            }
            if tokio::time::Instant::now() + opts.interval > deadline {
                let condition = if opts.hold.is_zero() {
                    opts.condition.to_string()
                } else {
                    format!(
                        "{} for {}",
                        opts.condition,
                        humantime::format_duration(opts.hold)
                    )
                };
                return Err(Error::PowerTimeout {
                    name: self.name.clone(),
                    condition,
                    timeout: opts.timeout,
                    last,
                });
            }
            tokio::time::sleep(opts.interval).await;
        }
    }

    async fn reconnect(&mut self) -> Result<()> {
        let endpoint = self.route.open(self.target.ip(), self.brand.port()).await?;
        self.plug = self
            .brand
            .connect(endpoint.addr, self.credentials.as_ref(), self.info.outlet)
            .await?;
        self.endpoint = endpoint;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;

    use std::net::Ipv4Addr;

    use super::*;
    use crate::{Found, Outlet};

    const MAC_A: &str = "00:00:5E:00:53:01";
    const MAC_B: &str = "00:00:5E:00:53:02";
    const MAC_C: &str = "00:00:5E:00:53:03";

    /// Slot of outlet N of the strip, in `Lan::on` and `Lan::switches`.
    const STRIP: usize = 10;

    /// Simulated devices on a simulated LAN: a plug at .10 with `MAC_A` (slot 0), a plug at .11
    /// with `MAC_B` (slot 1), and a strip at .12 with `MAC_C` whose two outlets are slots 11
    /// and 12.
    #[derive(Default)]
    struct Lan {
        on: Mutex<std::collections::BTreeMap<usize, bool>>,
        switches: Mutex<Vec<(usize, bool)>>,
        fail_next_on: Mutex<u32>,
        /// Watts drawn by plug 0 for each meter reading, in turn; the last one repeats.
        readings: Mutex<Vec<f64>>,
    }

    struct FakeBrand(Arc<Lan>);
    /// The LAN, the device's index (2 for the strip), and the outlet asked for.
    struct FakePlug(Arc<Lan>, usize, Option<u8>);

    fn index(ip: IpAddr) -> Option<usize> {
        match ip.to_string().as_str() {
            "192.0.2.10" => Some(0),
            "192.0.2.11" => Some(1),
            "192.0.2.12" => Some(2),
            _ => None,
        }
    }

    impl FakePlug {
        fn slot(&self) -> usize {
            match self.2 {
                Some(n) => STRIP + usize::from(n),
                None => self.1,
            }
        }
    }

    #[async_trait]
    impl Brand for FakeBrand {
        fn name(&self) -> &'static str {
            "kasa"
        }
        fn port(&self) -> u16 {
            80
        }
        fn needs_credentials(&self) -> bool {
            false
        }
        async fn connect(
            &self,
            addr: SocketAddr,
            _: Option<&Credentials>,
            outlet: Option<u8>,
        ) -> Result<Box<dyn Plug>> {
            let i = index(addr.ip()).ok_or_else(|| Error::Device {
                host: addr.to_string(),
                message: "no route to host".into(),
            })?;
            Ok(Box::new(FakePlug(self.0.clone(), i, outlet)))
        }
        async fn discover(&self, _: &[Ipv4Addr], _: Duration) -> Result<Vec<Found>> {
            let found = |mac: &str, ip: &str| -> Result<Found> {
                Ok(Found {
                    mac: mac.parse()?,
                    ip: ip.parse().unwrap(),
                    model: "fake".into(),
                    alias: None,
                    protocol: "fake".into(),
                })
            };
            Ok(vec![
                found(MAC_A, "192.0.2.10")?,
                found(MAC_B, "192.0.2.11")?,
                found(MAC_C, "192.0.2.12")?,
            ])
        }
    }

    #[async_trait]
    impl Plug for FakePlug {
        async fn info(&self) -> Result<PlugInfo> {
            let on = self.0.on.lock().unwrap().clone();
            let outlets = if self.1 == 2 && self.2.is_none() {
                (1..=2)
                    .map(|n| Outlet {
                        number: n,
                        alias: format!("outlet {n}"),
                        on: on[&(STRIP + usize::from(n))],
                        on_for: None,
                    })
                    .collect()
            } else {
                Vec::new()
            };
            if self.2.is_some() && self.1 != 2 {
                return Err(Error::Device {
                    host: "fake".into(),
                    message: "not a power strip".into(),
                });
            }
            Ok(PlugInfo {
                alias: format!("plug {}", self.slot()),
                model: "fake".into(),
                mac: [MAC_A, MAC_B, MAC_C][self.1].parse()?,
                // A whole strip is on when any outlet is, as Kasa's reading has it.
                on: outlets.iter().any(|o: &Outlet| o.on)
                    || on.get(&self.slot()).copied().unwrap_or(false),
                on_for: None,
                firmware: String::new(),
                rssi: None,
                outlet: self.2,
                outlets,
            })
        }
        async fn set_on(&self, on: bool) -> Result<()> {
            if on {
                let mut fail = self.0.fail_next_on.lock().unwrap();
                if *fail > 0 {
                    *fail -= 1;
                    return Err(Error::Device {
                        host: "fake".into(),
                        message: "timeout".into(),
                    });
                }
            }
            self.0.on.lock().unwrap().insert(self.slot(), on);
            self.0.switches.lock().unwrap().push((self.slot(), on));
            Ok(())
        }
        async fn power(&self) -> Result<Option<f64>> {
            // Plug 1 has no meter.
            if self.1 == 1 {
                return Ok(None);
            }
            let mut r = self.0.readings.lock().unwrap();
            let w = if r.len() > 1 {
                r.remove(0)
            } else {
                r.first().copied().unwrap_or(0.0)
            };
            Ok(Some(w))
        }
    }

    fn controller(config: &str) -> (Controller, Arc<Lan>) {
        let lan = Arc::new(Lan::default());
        *lan.on.lock().unwrap() = [(0, true), (1, true), (STRIP + 1, true), (STRIP + 2, true)]
            .into_iter()
            .collect();
        let brand: Arc<dyn Brand> = Arc::new(FakeBrand(lan.clone()));
        let c = Controller::new(Config::parse(config).unwrap())
            .with_credential_sources(Vec::new())
            .with_off_log(None)
            .with_locks(Some(Locks::new(lock_dir(), "test")))
            .with_brands(move |_| Ok(brand.clone()));
        (c, lan)
    }

    /// A lock directory of its own for each test, since tests run in parallel.
    fn lock_dir() -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!("plugctl-test-locks-{}-{n}", std::process::id()))
    }

    fn wait(condition: PowerCondition, hold: u64, timeout: u64) -> PowerWait {
        PowerWait {
            condition,
            hold: Duration::from_secs(hold),
            timeout: Duration::from_secs(timeout),
            interval: Duration::from_secs(1),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn waits_for_power_to_hold() {
        let (c, lan) = controller(CONFIG);
        // Booting: a spike, a dip, then a steady draw.
        *lan.readings.lock().unwrap() = vec![0.0, 4.0, 0.5, 3.0, 3.1, 3.2, 3.0];
        let mut p = c.connect("bench", None).await.unwrap();
        let start = tokio::time::Instant::now();
        let w = p
            .wait_power(wait(PowerCondition::Above(2.0), 2, 30))
            .await
            .unwrap();
        // The 4 W spike did not count: the hold restarted after the dip.
        assert!((w - 3.2).abs() < 1e-9, "{w}");
        assert_eq!(start.elapsed(), Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn power_wait_times_out_with_the_last_reading() {
        let (c, lan) = controller(CONFIG);
        *lan.readings.lock().unwrap() = vec![0.4];
        let mut p = c.connect("bench", None).await.unwrap();
        let err = p
            .wait_power(wait(PowerCondition::Above(2.0), 0, 5))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("not above 2 W within 5s") && msg.contains("0.4 W"),
            "{msg}"
        );

        let p = c.connect("printer", None).await.unwrap();
        assert!(matches!(p.power().await, Err(Error::NoPowerMeter(_))));
    }

    #[tokio::test]
    async fn a_locked_plug_is_not_switched() {
        let (c, lan) = controller(CONFIG);
        let mut first = c.connect("bench", None).await.unwrap();
        first.lock().await.unwrap();
        let mut second = c.connect("bench", None).await.unwrap();
        let err = second
            .set(false, SwitchOptions::default())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Locked { .. }), "{err}");
        assert!(lan.switches.lock().unwrap().is_empty());

        // The holder itself switches freely, and the next job gets the lock once it is done.
        first.set(false, SwitchOptions::default()).await.unwrap();
        drop(first);
        second.set(true, SwitchOptions::default()).await.unwrap();
        assert_eq!(*lan.switches.lock().unwrap(), [(0, false), (0, true)]);
    }

    const CONFIG: &str = r#"
[[plugs]]
name = "bench"
mac = "00:00:5E:00:53:01"
min_off = "8s"

[[plugs]]
name = "printer"
mac = "00:00:5E:00:53:02"
host = "192.0.2.11"
min_off = "30s"
protected = true
"#;

    const STRIP_CONFIG: &str = r#"
[[plugs]]
name = "strip"
mac = "00:00:5E:00:53:03"

[[plugs]]
name = "pi"
mac = "00:00:5E:00:53:03"
outlet = 1
protected = true
"#;

    #[tokio::test]
    async fn switches_one_outlet_of_a_strip() {
        let (c, lan) = controller(STRIP_CONFIG);
        let mut p = c.connect("strip#2", None).await.unwrap();
        assert_eq!(p.name, "strip#2");
        assert_eq!(p.info.id().to_string(), format!("{MAC_C}#2"));
        p.set(false, SwitchOptions::default()).await.unwrap();
        assert_eq!(*lan.switches.lock().unwrap(), [(STRIP + 2, false)]);

        // Outlet 1 has its own entry, found by its own name, as strip#1 or by IP, and it is
        // protected where the strip is not.
        for key in ["pi", "strip#1", "192.0.2.12#1"] {
            let mut p = c.connect(key, None).await.unwrap();
            assert_eq!(p.name, "pi", "{key}");
            assert!(matches!(
                p.set(false, SwitchOptions::default()).await,
                Err(Error::Protected(_))
            ));
        }
        // Holding outlet 2's lock does not hold outlet 1's.
        let mut pi = c.connect("pi", None).await.unwrap();
        pi.set(true, SwitchOptions::default()).await.unwrap();
    }

    #[tokio::test]
    async fn a_whole_strip_is_read_but_not_switched() {
        let (c, lan) = controller(STRIP_CONFIG);
        let mut p = c.connect("strip", None).await.unwrap();
        assert!(p.info.is_strip() && p.info.on);
        assert_eq!(p.info.outlets.len(), 2);
        let err = p.set(false, SwitchOptions::default()).await.unwrap_err();
        assert!(err.to_string().contains("strip#1"), "{err}");
        assert!(matches!(
            p.cycle(CycleOptions::default()).await,
            Err(Error::WholeStrip { outlets: 2, .. })
        ));
        assert!(lan.switches.lock().unwrap().is_empty());

        // An outlet number on a plug that is not a strip fails rather than switching the plug.
        let (c, _) = controller(CONFIG);
        assert!(c.connect("192.0.2.10#1", None).await.is_err());
    }

    #[tokio::test]
    async fn finds_a_plug_by_mac_without_a_host() {
        let (c, _) = controller(CONFIG);
        let p = c.connect("bench", None).await.unwrap();
        assert_eq!(p.target.ip().to_string(), "192.0.2.10");
        assert_eq!(p.info.mac.to_string(), MAC_A);
    }

    #[tokio::test]
    async fn a_stale_host_is_not_trusted() {
        // The config says bench is at .11, but .11 is now the printer. It must not be used.
        let stale = CONFIG.replace(
            "min_off = \"8s\"",
            "min_off = \"8s\"\nhost = \"192.0.2.11\"",
        );
        let (c, _) = controller(&stale);
        let p = c.connect("bench", None).await.unwrap();
        assert_eq!(p.target.ip().to_string(), "192.0.2.10");
    }

    #[tokio::test]
    async fn protected_plugs_refuse_off_and_cycle() {
        let (c, lan) = controller(CONFIG);
        let mut p = c.connect("printer", None).await.unwrap();
        assert!(matches!(
            p.set(false, SwitchOptions::default()).await,
            Err(Error::Protected(_))
        ));
        assert!(matches!(
            p.cycle(CycleOptions::default()).await,
            Err(Error::Protected(_))
        ));
        p.set(true, SwitchOptions::default()).await.unwrap();
        assert_eq!(*lan.switches.lock().unwrap(), vec![(1, true)]);
    }

    #[tokio::test]
    async fn protection_follows_the_mac_when_addressed_by_ip() {
        let (c, _) = controller(CONFIG);
        let mut p = c.connect("192.0.2.11", None).await.unwrap();
        assert_eq!(p.name, "printer");
        assert!(matches!(
            p.set(false, SwitchOptions::default()).await,
            Err(Error::Protected(_))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn cycle_honours_min_off_and_retries_on() {
        let (c, lan) = controller(CONFIG);
        let mut p = c.connect("bench", None).await.unwrap();
        let short = CycleOptions {
            off_for: Some(Duration::from_secs(3)),
            ..CycleOptions::default()
        };
        assert!(matches!(
            p.cycle(short).await,
            Err(Error::OffTooShort { .. })
        ));
        assert!(lan.switches.lock().unwrap().is_empty());

        *lan.fail_next_on.lock().unwrap() = 2;
        let start = tokio::time::Instant::now();
        let off = p.cycle(CycleOptions::default()).await.unwrap();
        assert_eq!(off, Duration::from_secs(8));
        assert!(start.elapsed() >= Duration::from_secs(8));
        assert_eq!(*lan.switches.lock().unwrap(), vec![(0, false), (0, true)]);
        assert!(p.info.on);
    }

    #[tokio::test(start_paused = true)]
    async fn a_quick_on_waits_out_min_off() {
        let path = std::env::temp_dir().join(format!("plugctl-wait-{}.json", std::process::id()));
        let (c, lan) = controller(CONFIG);
        let c = c.with_off_log(Some(OffLog::new(&path)));
        let mut p = c.connect("bench", None).await.unwrap();
        p.set(false, SwitchOptions::default()).await.unwrap();
        // Lets go of the lock, as the `plugctl off` process ending would.
        drop(p);

        // A new connection, as a second `plugctl on` would make.
        let mut p = c.connect("bench", None).await.unwrap();
        let wait = p.on_wait().expect("should wait");
        assert!(wait > Duration::from_secs(7) && wait <= Duration::from_secs(8));
        let start = tokio::time::Instant::now();
        p.set(true, SwitchOptions::default()).await.unwrap();
        // `set` works the wait out again from the wall clock a moment later, so it can be a few
        // milliseconds shorter than `wait`; most of it must still have been slept.
        assert!(start.elapsed() > wait.saturating_sub(Duration::from_secs(1)));
        assert_eq!(*lan.switches.lock().unwrap(), vec![(0, false), (0, true)]);

        // Back on, so the record is gone and nothing waits.
        assert_eq!(OffLog::new(&path).off_for(p.info.id()), None);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test(start_paused = true)]
    async fn allowed_protected_cycle_uses_its_minimum() {
        let (c, _) = controller(CONFIG);
        let mut p = c.connect("printer", None).await.unwrap();
        let opts = CycleOptions {
            allow_protected: true,
            ..CycleOptions::default()
        };
        assert_eq!(p.cycle(opts).await.unwrap(), Duration::from_secs(30));
    }
}
