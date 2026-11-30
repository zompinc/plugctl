use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Deserializer};

use crate::{Error, Mac, PlugId, Result, Route, split_outlet};

/// The plugs and routes this machine knows about, read from a TOML file.
///
/// ```toml
/// [routes.iot]
/// ssh = "user@router.example"
///
/// [[plugs]]
/// name = "bench"
/// mac = "00:00:5E:00:53:01"
/// route = "iot"
/// min_off = "8s"
///
/// [[plugs]]
/// name = "dongle"
/// mac = "00:00:5E:00:53:02"
/// outlet = 2
/// ```
///
/// A power strip can have an entry of its own, which gives its outlets as `NAME#N`, and an entry
/// per outlet, whose rules then apply to that outlet instead.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Broadcast addresses for finding plugs on this host's own networks; `255.255.255.255`
    /// when empty. Set a subnet's broadcast address on a host with several networks.
    #[serde(default)]
    pub broadcast: Vec<Ipv4Addr>,
    /// Named ways to reach isolated networks.
    #[serde(default)]
    pub routes: BTreeMap<String, RouteConfig>,
    /// The plugs.
    #[serde(default)]
    pub plugs: Vec<PlugConfig>,
}

/// A named route in the config.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteConfig {
    /// SSH destination of a host that can reach the plugs.
    pub ssh: String,
    /// Command run there to map MAC to IP, replacing the default.
    pub lookup: Option<String>,
}

/// One plug in the config.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlugConfig {
    /// What it is called on the command line and in output.
    pub name: String,
    /// Its MAC address, which is what identifies it.
    pub mac: Mac,
    /// The outlet, counting from 1, when this is one outlet of a power strip.
    pub outlet: Option<u8>,
    /// The protocol family; `kasa` when omitted.
    #[serde(default = "default_brand")]
    pub brand: String,
    /// An address to try first. Optional; the answer is checked against `mac` either way.
    pub host: Option<IpAddr>,
    /// The name of a route in `[routes]`; direct when omitted.
    pub route: Option<String>,
    /// How long the plug must stay off in a power cycle. `cycle` refuses anything shorter.
    #[serde(default, deserialize_with = "duration")]
    pub min_off: Duration,
    /// Refuse `off` and `cycle` unless the caller explicitly overrides it.
    #[serde(default)]
    pub protected: bool,
}

impl PlugConfig {
    /// The device and outlet this entry is for.
    #[must_use]
    pub fn id(&self) -> PlugId {
        PlugId {
            mac: self.mac,
            outlet: self.outlet,
        }
    }
}

fn default_brand() -> String {
    "kasa".into()
}

fn duration<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Duration, D::Error> {
    let s = String::deserialize(d)?;
    humantime::parse_duration(&s).map_err(serde::de::Error::custom)
}

impl Config {
    /// The default config file: `plugctl/config.toml` in the user's config directory
    /// (`%APPDATA%` on Windows, `~/.config` on Linux), unless `PLUGCTL_CONFIG` names another.
    #[must_use]
    pub fn default_path() -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("PLUGCTL_CONFIG") {
            return Some(PathBuf::from(p));
        }
        dirs::config_dir().map(|d| d.join("plugctl").join("config.toml"))
    }

    /// Reads and checks a config file. A missing file is an empty config, so plugs can still be
    /// addressed by IP.
    ///
    /// # Errors
    ///
    /// When the file exists but cannot be read, parsed or validated.
    pub fn load(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(config_error(path, e.to_string())),
        };
        Self::parse(&text).map_err(|m| config_error(path, m))
    }

    /// Parses and checks config text.
    ///
    /// # Errors
    ///
    /// A message saying what is wrong.
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let config: Self = toml::from_str(text).map_err(|e| e.to_string())?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> std::result::Result<(), String> {
        for (i, p) in self.plugs.iter().enumerate() {
            if p.name.contains('#') {
                return Err(format!(
                    "plug name {:?} has a '#', which marks an outlet",
                    p.name
                ));
            }
            if p.outlet == Some(0) {
                return Err(format!("plug {}: outlets count from 1", p.name));
            }
            for q in &self.plugs[i + 1..] {
                if p.name.eq_ignore_ascii_case(&q.name) {
                    return Err(format!("two plugs are named {:?}", p.name));
                }
                if p.id() == q.id() {
                    let what = if p.outlet.is_some() {
                        "MAC and outlet"
                    } else {
                        "MAC"
                    };
                    return Err(format!("{} and {} have the same {what}", p.name, q.name));
                }
            }
            if let Some(r) = &p.route
                && !self.routes.contains_key(r)
            {
                return Err(format!("plug {} uses undefined route {r:?}", p.name));
            }
        }
        Ok(())
    }

    /// The entry for `key`, and the plug it means. `key` is a name (case-insensitive) or a MAC,
    /// with `#N` after it for outlet N of a power strip. The entry is the outlet's own when it
    /// has one, else the strip's.
    #[must_use]
    pub fn find(&self, key: &str) -> Option<(&PlugConfig, PlugId)> {
        let (base, outlet) = split_outlet(key);
        if let Some(p) = self
            .plugs
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(base))
        {
            if p.outlet.is_some() && outlet.is_some() {
                // `dongle#2`, where dongle is already an outlet.
                return None;
            }
            let id = PlugId {
                mac: p.mac,
                outlet: p.outlet.or(outlet),
            };
            return Some((self.entry(id).unwrap_or(p), id));
        }
        let id = PlugId {
            mac: base.parse().ok()?,
            outlet,
        };
        self.entry(id).map(|p| (p, id))
    }

    /// The entry whose rules apply to `id`: its own, or for a strip outlet without one, the
    /// strip's.
    #[must_use]
    pub fn entry(&self, id: PlugId) -> Option<&PlugConfig> {
        let own = self.plugs.iter().find(|p| p.id() == id);
        own.or_else(|| {
            id.outlet?;
            self.plugs
                .iter()
                .find(|p| p.mac == id.mac && p.outlet.is_none())
        })
    }

    /// What to call `id`, found through `entry`: the entry's name, with `#N` when the entry is
    /// the whole strip's.
    #[must_use]
    pub fn name_for(entry: &PlugConfig, id: PlugId) -> String {
        match id.outlet {
            Some(n) if entry.outlet.is_none() => format!("{}#{n}", entry.name),
            _ => entry.name.clone(),
        }
    }

    /// The route a plug uses.
    ///
    /// # Errors
    ///
    /// When it names a route that does not exist.
    pub fn route_for(&self, plug: &PlugConfig) -> Result<Route> {
        plug.route
            .as_deref()
            .map_or(Ok(Route::Direct), |name| self.route(name))
    }

    /// A route by name.
    ///
    /// # Errors
    ///
    /// When there is no route with that name.
    pub fn route(&self, name: &str) -> Result<Route> {
        let r = self
            .routes
            .get(name)
            .ok_or_else(|| Error::UnknownRoute(name.to_owned()))?;
        Ok(Route::Ssh {
            destination: r.ssh.clone(),
            lookup: r.lookup.clone(),
        })
    }
}

fn config_error(path: &Path, message: String) -> Error {
    Error::Config {
        path: path.display().to_string(),
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"
[routes.iot]
ssh = "user@router.example"

[[plugs]]
name = "bench"
mac = "00:00:5E:00:53:01"
route = "iot"
min_off = "8s"

[[plugs]]
name = "printer"
mac = "00-00-5e-00-53-02"
host = "192.0.2.20"
min_off = "30s"
protected = true
"#;

    #[test]
    fn parses_the_example() {
        let c = Config::parse(EXAMPLE).unwrap();
        let (bench, id) = c.find("BENCH").unwrap();
        assert_eq!(id.outlet, None);
        assert_eq!(bench.brand, "kasa");
        assert_eq!(bench.min_off, Duration::from_secs(8));
        assert!(!bench.protected);
        assert_eq!(
            c.route_for(bench).unwrap(),
            Route::Ssh {
                destination: "user@router.example".into(),
                lookup: None
            }
        );

        let (printer, _) = c.find("00:00:5E:00:53:02").unwrap();
        assert_eq!(printer.name, "printer");
        assert!(printer.protected);
        assert_eq!(c.route_for(printer).unwrap(), Route::Direct);
    }

    #[test]
    fn rejects_mistakes() {
        let dup = "[[plugs]]\nname='a'\nmac='00:00:5E:00:53:01'\n[[plugs]]\nname='A'\nmac='00:00:5E:00:53:02'\n";
        assert!(Config::parse(dup).unwrap_err().contains("named"));
        let route = "[[plugs]]\nname='a'\nmac='00:00:5E:00:53:01'\nroute='nope'\n";
        assert!(
            Config::parse(route)
                .unwrap_err()
                .contains("undefined route")
        );
        let typo = "[[plugs]]\nname='a'\nmac='00:00:5E:00:53:01'\nprotect=true\n";
        assert!(Config::parse(typo).is_err());
        let same = "[[plugs]]\nname='a'\nmac='00:00:5E:00:53:01'\noutlet=1\n[[plugs]]\nname='b'\nmac='00:00:5E:00:53:01'\noutlet=1\n";
        assert!(Config::parse(same).unwrap_err().contains("MAC and outlet"));
        let zero = "[[plugs]]\nname='a'\nmac='00:00:5E:00:53:01'\noutlet=0\n";
        assert!(Config::parse(zero).unwrap_err().contains("count from 1"));
        let hash = "[[plugs]]\nname='a#1'\nmac='00:00:5E:00:53:01'\n";
        assert!(Config::parse(hash).unwrap_err().contains("'#'"));
    }

    const STRIP: &str = r#"
[[plugs]]
name = "strip"
mac = "00:00:5E:00:53:03"
protected = true

[[plugs]]
name = "pi"
mac = "00:00:5E:00:53:03"
outlet = 1
min_off = "8s"
"#;

    #[test]
    fn finds_strip_outlets() {
        let c = Config::parse(STRIP).unwrap();
        let name = |key: &str| {
            c.find(key)
                .map(|(p, id)| (Config::name_for(p, id), id.to_string()))
        };
        let mac = "00:00:5E:00:53:03";
        // An outlet with an entry of its own, by its name, as strip#1, or by MAC.
        assert_eq!(name("pi"), Some(("pi".into(), format!("{mac}#1"))));
        assert_eq!(name("strip#1"), Some(("pi".into(), format!("{mac}#1"))));
        assert_eq!(
            name(&format!("{mac}#1")),
            Some(("pi".into(), format!("{mac}#1")))
        );
        // One without takes the strip's entry, and its rules.
        let (p, id) = c.find("strip#2").unwrap();
        assert!(p.protected);
        assert_eq!(Config::name_for(p, id), "strip#2");
        assert_eq!(name(mac), Some(("strip".into(), mac.into())));
        // An outlet has no outlets of its own.
        assert!(c.find("pi#2").is_none());
    }
}
