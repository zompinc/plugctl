//! `plugctl`: switch smart plugs from the command line. A thin layer over the `plugctl` library.

use std::io::{BufRead, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use plugctl::{
    Config, Connected, Controller, Credentials, CycleOptions, HELD_ENV, Locks, PlugId, PlugInfo,
    PowerCondition, PowerWait, SwitchOptions,
};

#[derive(Parser)]
#[command(name = "plugctl", version = env!("PLUGCTL_VERSION"), about)]
/// Switch smart plugs (TP-Link Kasa over KLAP) by name, MAC or IP address.
struct Cli {
    /// Config file; defaults to plugctl/config.toml in the user's config directory.
    #[arg(long, global = true, env = "PLUGCTL_CONFIG")]
    config: Option<PathBuf>,

    /// Reach the plug through this route from the config, or this SSH destination.
    #[arg(long, global = true)]
    via: Option<String>,

    /// Log what is happening to stderr (-vv for more).
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,

    /// When another job holds the plug's lock, wait this long for it (such as 5m) instead of
    /// failing at once.
    #[arg(long, global = true, default_value = "0s", value_parser = humantime::parse_duration)]
    wait_lock: Duration,

    /// Who takes the plug's lock, as other jobs see it; defaults to this process and host.
    #[arg(long, global = true, env = "PLUGCTL_HOLDER")]
    holder: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show every configured plug and whether it is on.
    List {
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Show whether a plug is on.
    State {
        /// Config name, MAC or IP address; NAME#N for outlet N of a power strip.
        plug: String,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Switch a plug on.
    On {
        /// Config name, MAC or IP address; NAME#N for outlet N of a power strip.
        plug: String,
    },
    /// Switch a plug off.
    Off {
        /// Config name, MAC or IP address; NAME#N for outlet N of a power strip.
        plug: String,
        /// Switch it off even if the config marks it protected.
        #[arg(long)]
        allow_protected: bool,
    },
    /// Switch a plug off, wait, and switch it back on.
    Cycle {
        /// Config name, MAC or IP address; NAME#N for outlet N of a power strip.
        plug: String,
        /// How long to stay off, such as 10s or 1m; at least the plug's `min_off`.
        #[arg(long, value_parser = humantime::parse_duration)]
        off: Option<Duration>,
        /// Cycle it even if the config marks it protected.
        #[arg(long)]
        allow_protected: bool,
    },
    /// Wait until the power drawn through a plug crosses a level, on plugs with a power meter.
    ///
    /// For checking that a load came back up after `cycle`: `plugctl wait bench --above 2W
    /// --for 5s --timeout 60s`. Exits 1 if it does not happen in time.
    Wait(WaitArgs),
    /// Hold a plug's lock while COMMAND runs, so no other job switches it meanwhile.
    ///
    /// plugctl calls inside COMMAND switch the plug as usual. Exits with COMMAND's status.
    Lock {
        /// Config name or MAC; NAME#N for outlet N of a power strip.
        plug: String,
        /// The command to run, after `--`.
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Save a brand's cloud login (the account the plugs were set up with) in the OS keyring.
    Login {
        /// The brand the login is for.
        #[arg(long, default_value = "kasa")]
        brand: String,
        /// Account name; asked for when omitted.
        #[arg(long)]
        username: Option<String>,
        /// Read the password from the first line of stdin instead of asking.
        #[arg(long)]
        password_stdin: bool,
    },
    /// Remove a brand's saved login from the OS keyring.
    Logout {
        /// The brand the login is for.
        #[arg(long, default_value = "kasa")]
        brand: String,
    },
    /// Print where the config file is read from.
    ConfigPath,
    /// Find Kasa plugs on this host's own networks by broadcast.
    Discover {
        /// Broadcast address to probe, such as 192.0.2.255; repeatable. Defaults to the
        /// config's `broadcast`, else 255.255.255.255.
        #[arg(long)]
        broadcast: Vec<Ipv4Addr>,
        /// How long to listen for replies.
        #[arg(long, default_value = "3s", value_parser = humantime::parse_duration)]
        timeout: Duration,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Add a plug to the config: connects to it at ADDRESS and records its MAC.
    Add {
        /// The name to call it by.
        name: String,
        /// Its current IP address (see `plugctl discover`).
        address: IpAddr,
        /// Add one outlet of a power strip, counting from 1, rather than the whole strip.
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..))]
        outlet: Option<u8>,
        /// Minimum off time for `cycle` and `off`/`on`, such as 8s.
        #[arg(long, value_parser = humantime::parse_duration)]
        min_off: Option<Duration>,
        /// Refuse `off` and `cycle` without --allow-protected.
        #[arg(long)]
        protected: bool,
    },
}

#[derive(clap::Args)]
#[command(group(clap::ArgGroup::new("level").required(true).args(["above", "below"])))]
struct WaitArgs {
    /// Config name, MAC or IP address; NAME#N for outlet N of a power strip.
    plug: String,
    /// Wait for more than this, such as 2W or 500mW.
    #[arg(long, value_parser = parse_watts)]
    above: Option<f64>,
    /// Wait for less than this, such as 1W.
    #[arg(long, value_parser = parse_watts)]
    below: Option<f64>,
    /// How long the level must hold without a break.
    #[arg(long = "for", default_value = "0s", value_parser = humantime::parse_duration)]
    hold: Duration,
    /// How long to wait in all.
    #[arg(long, default_value = "60s", value_parser = humantime::parse_duration)]
    timeout: Duration,
    /// How often to read the meter.
    #[arg(long, default_value = "1s", value_parser = humantime::parse_duration)]
    interval: Duration,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    let filter = match cli.verbose {
        0 => "warn",
        1 => "info,plugctl=debug",
        _ => "debug",
    };
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| filter.into()),
        )
        .init();

    match run(cli).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("plugctl: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    let path = match cli.config {
        Some(p) => p,
        None => Config::default_path().context("no config directory on this system")?,
    };
    let via = cli.via.as_deref();
    let controller = || make_controller(&path, cli.holder.as_deref(), cli.wait_lock);

    match cli.command {
        Command::ConfigPath => {
            let note = if path.exists() {
                ""
            } else {
                " (does not exist yet)"
            };
            println!("{}{note}", path.display());
        }
        Command::Login {
            brand,
            username,
            password_stdin,
        } => login(&brand, username, password_stdin)?,
        Command::Logout { brand } => logout(&brand)?,
        Command::Discover {
            broadcast,
            timeout,
            json,
        } => {
            let config = Config::load(&path)?;
            let targets = if broadcast.is_empty() {
                config.broadcast.clone()
            } else {
                broadcast
            };
            discover(&config, &targets, timeout, json).await?;
        }
        Command::Add {
            name,
            address,
            outlet,
            min_off,
            protected,
        } => {
            let key = outlet.map_or_else(|| address.to_string(), |n| format!("{address}#{n}"));
            let p = controller()?.connect(&key, via).await?;
            add(&path, &name, &p, via, min_off, protected)?;
        }
        Command::List { json } => list(&controller()?, via, json).await?,
        Command::State { plug, json } => {
            state(&controller()?.connect(&plug, via).await?, json).await?;
        }
        Command::On { plug } => {
            let mut p = controller()?.connect(&plug, via).await?;
            p.lock().await?;
            if let Some(wait) = p.on_wait() {
                println!(
                    "{}: switched off recently; waiting {} to honour min_off",
                    p.name,
                    humantime::format_duration(Duration::from_secs(
                        wait.as_secs() + u64::from(wait.subsec_nanos() > 0)
                    ))
                );
                std::io::stdout().flush()?;
            }
            p.set(true, SwitchOptions::default()).await?;
            print_state(&p);
        }
        Command::Off {
            plug,
            allow_protected,
        } => {
            let mut p = controller()?.connect(&plug, via).await?;
            p.set(false, SwitchOptions { allow_protected }).await?;
            print_state(&p);
        }
        Command::Cycle {
            plug,
            off,
            allow_protected,
        } => {
            let opts = CycleOptions {
                off_for: off,
                allow_protected,
            };
            cycle(controller()?.connect(&plug, via).await?, opts).await?;
        }
        Command::Wait(args) => wait(controller()?, via, args).await?,
        Command::Lock { plug, command } => {
            let controller = controller()?;
            std::process::exit(hold_lock(&controller, &plug, &command).await?);
        }
    }
    Ok(())
}

async fn wait(controller: Controller, via: Option<&str>, args: WaitArgs) -> Result<()> {
    let condition = match (args.above, args.below) {
        (Some(w), _) => PowerCondition::Above(w),
        (None, Some(w)) => PowerCondition::Below(w),
        (None, None) => bail!("give --above or --below"),
    };
    let opts = PowerWait {
        condition,
        hold: args.hold,
        timeout: args.timeout,
        interval: args.interval,
    };
    let mut p = controller.connect(&args.plug, via).await?;
    let watts = p.wait_power(opts).await?;
    println!("{}: {watts:.1} W, {}", p.name, opts.condition);
    Ok(())
}

async fn state(p: &Connected, json: bool) -> Result<()> {
    // A plug without a meter just has no reading; that is not a failure here.
    let power = p.power().await.ok();
    if json {
        let mut v = describe(p);
        v["power_w"] = serde_json::json!(power);
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        print_state_with(p, power);
    }
    Ok(())
}

async fn cycle(mut p: Connected, opts: CycleOptions) -> Result<()> {
    // Check up front, so a refusal comes before anything is switched.
    let off_for = p.plan_cycle(opts)?;
    p.lock().await?;
    println!(
        "{}: off for {}",
        p.name,
        humantime::format_duration(off_for)
    );
    std::io::stdout().flush()?;
    p.cycle(opts).await?;
    print_state(&p);
    Ok(())
}

fn make_controller(path: &Path, holder: Option<&str>, wait_lock: Duration) -> Result<Controller> {
    let c = Controller::new(Config::load(path)?).with_lock_wait(wait_lock);
    Ok(match holder {
        Some(h) => c.with_locks(Locks::default_dir().map(|d| Locks::new(d, h))),
        None => c,
    })
}

/// Takes `key`'s lock, runs `command` with the plug added to [`HELD_ENV`], and returns its
/// exit code. No connection is made: the lock is by MAC and outlet, which the config already
/// knows.
async fn hold_lock(controller: &Controller, key: &str, command: &[String]) -> Result<i32> {
    let (name, id) = if let Some((pc, id)) = controller.config().find(key) {
        (Config::name_for(pc, id), id)
    } else {
        let id: PlugId = key.parse().with_context(|| {
            format!("{key:?} is not a configured plug or a MAC; lock takes one of those")
        })?;
        (id.to_string(), id)
    };
    let locks = controller
        .locks()
        .context("no local data directory for plug locks; set PLUGCTL_LOCK_DIR")?;
    let lock = locks.acquire(id, &name, controller.lock_wait()).await?;
    let held = match std::env::var(HELD_ENV) {
        Ok(v) if !v.is_empty() => format!("{v},{id}"),
        _ => id.to_string(),
    };
    let (program, args) = command.split_first().context("no command to run")?;
    let status = std::process::Command::new(program)
        .args(args)
        .env(HELD_ENV, held)
        .status()
        .with_context(|| format!("running {program}"));
    drop(lock);
    // A command killed by a signal has no code; report it as a failure.
    Ok(status?.code().unwrap_or(1))
}

async fn list(controller: &Controller, via: Option<&str>, json: bool) -> Result<()> {
    let names: Vec<String> = controller
        .config()
        .plugs
        .iter()
        .map(|p| p.name.clone())
        .collect();
    if names.is_empty() {
        bail!("no plugs configured; see `plugctl config-path` and the README");
    }
    let mut rows = Vec::new();
    for name in names {
        match controller.connect(&name, via).await {
            Ok(p) => {
                if !json {
                    print_state(&p);
                }
                rows.push(describe(&p));
            }
            Err(e) => {
                if !json {
                    println!("{name}: unreachable ({e})");
                }
                rows.push(serde_json::json!({ "name": name, "error": e.to_string() }));
            }
        }
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    }
    Ok(())
}

async fn discover(
    config: &Config,
    targets: &[Ipv4Addr],
    timeout: Duration,
    json: bool,
) -> Result<()> {
    let found = plugctl::brand_by_name("kasa")?
        .discover(targets, timeout)
        .await?;
    let named = |mac| {
        config
            .entry(PlugId { mac, outlet: None })
            .map(|p| p.name.as_str())
    };
    if json {
        let rows: Vec<_> = found
            .iter()
            .map(|f| {
                let mut v = serde_json::to_value(f).unwrap_or_default();
                v["name"] = serde_json::json!(named(f.mac));
                v
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if found.is_empty() {
        bail!(
            "no plugs answered; on a host with several networks, pass that network's \
             --broadcast address"
        );
    }
    for f in &found {
        let alias = f
            .alias
            .as_deref()
            .map_or_else(String::new, |a| format!(" \"{a}\""));
        let name = named(f.mac).map_or_else(String::new, |n| format!("  [{n}]"));
        println!(
            "{}  {:<15}  {} {}{alias}{name}",
            f.mac, f.ip, f.model, f.protocol
        );
    }
    Ok(())
}

/// Appends a `[[plugs]]` entry as text, so the comments and layout already in the file stay.
fn add(
    path: &std::path::Path,
    name: &str,
    p: &Connected,
    via: Option<&str>,
    min_off: Option<Duration>,
    protected: bool,
) -> Result<()> {
    let existing = Config::load(path)?;
    if let Some((other, _)) = existing.find(name) {
        bail!(
            "a plug named {:?} is already in {}",
            other.name,
            path.display()
        );
    }
    let id = p.info.id();
    if let Some(other) = existing.plugs.iter().find(|q| q.id() == id) {
        bail!("{id} is already in the config as {:?}", other.name);
    }
    if let Some(v) = via
        && !existing.routes.contains_key(v)
    {
        bail!("--via {v:?} is not a route in the config; add it under [routes] first");
    }

    let quote = |s: &str| toml::Value::String(s.to_owned()).to_string();
    let mut lines = vec![
        String::new(),
        "[[plugs]]".to_owned(),
        format!("name = {}", quote(name)),
        format!("mac = \"{}\"", p.info.mac),
        format!("host = \"{}\"", p.target.ip()),
    ];
    if let Some(n) = p.info.outlet {
        lines.push(format!("outlet = {n}"));
    }
    if let Some(v) = via {
        lines.push(format!("route = {}", quote(v)));
    }
    if let Some(d) = min_off {
        lines.push(format!("min_off = \"{}\"", humantime::format_duration(d)));
    }
    if protected {
        lines.push("protected = true".to_owned());
    }
    lines.push(String::new());

    let mut text = std::fs::read_to_string(path).unwrap_or_default();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text += &lines.join("\n");
    Config::parse(&text).map_err(|e| anyhow::anyhow!("the new entry would not parse: {e}"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))?;
    println!(
        "Added {name} ({id}, \"{}\") to {}",
        p.info.alias,
        path.display()
    );
    Ok(())
}

fn describe(p: &Connected) -> serde_json::Value {
    let PlugInfo {
        alias,
        model,
        mac,
        on,
        on_for,
        firmware,
        rssi,
        outlet,
        outlets,
    } = &p.info;
    let outlets: Vec<_> = outlets
        .iter()
        .map(|o| {
            serde_json::json!({
                "outlet": o.number,
                "alias": o.alias,
                "on": o.on,
                "on_for_secs": o.on_for.map(|d| d.as_secs()),
            })
        })
        .collect();
    serde_json::json!({
        "name": p.name,
        "on": on,
        "alias": alias,
        "model": model,
        "mac": mac,
        "outlet": outlet,
        "outlets": (!outlets.is_empty()).then_some(outlets),
        "address": p.target.ip(),
        "on_for_secs": on_for.map(|d| d.as_secs()),
        "on_since": on_for.and_then(|d| std::time::SystemTime::now().checked_sub(d))
            .map(|t| humantime::format_rfc3339_seconds(t).to_string()),
        "firmware": firmware,
        "rssi": rssi,
        "protected": p.config.as_ref().is_some_and(|c| c.protected),
    })
}

/// Parses a power level: `2`, `2W`, `2.5 W` or `500mW`.
fn parse_watts(s: &str) -> Result<f64, String> {
    let t = s.trim().to_ascii_lowercase();
    let (number, scale) = if let Some(n) = t.strip_suffix("mw") {
        (n, 0.001)
    } else {
        (t.strip_suffix('w').unwrap_or(&t), 1.0)
    };
    match number.trim().parse::<f64>() {
        Ok(w) if w.is_finite() && w >= 0.0 => Ok(w * scale),
        _ => Err(format!("{s:?} is not a power level such as 2W or 500mW")),
    }
}

fn print_state(p: &Connected) {
    print_state_with(p, None);
}

fn print_state_with(p: &Connected, power: Option<f64>) {
    let i = &p.info;
    let state = if i.is_strip() {
        let on = i.outlets.iter().filter(|o| o.on).count();
        format!("{on} of {} outlets on", i.outlets.len())
    } else if i.on {
        "on".to_owned()
    } else {
        "off".to_owned()
    };
    let since = i
        .on_for
        .filter(|d| !d.is_zero())
        .map_or_else(String::new, |d| {
            format!(", on for {}", humantime::format_duration(d))
        });
    let since = match power {
        Some(w) => format!("{since}, {w:.1} W"),
        None => since,
    };
    let alias = if i.alias == p.name {
        String::new()
    } else {
        format!(" \"{}\"", i.alias)
    };
    println!(
        "{}: {state}{since} ({}{alias}, {}, {})",
        p.name,
        i.model,
        i.mac,
        p.target.ip()
    );
    for o in &i.outlets {
        let since = o
            .on_for
            .filter(|d| !d.is_zero())
            .map_or_else(String::new, |d| {
                format!(", on for {}", humantime::format_duration(d))
            });
        println!(
            "  {}#{}: {}{since} \"{}\"",
            p.name,
            o.number,
            if o.on { "on" } else { "off" },
            o.alias
        );
    }
}

fn login(brand: &str, username: Option<String>, password_stdin: bool) -> Result<()> {
    let username = if let Some(u) = username {
        u
    } else {
        eprint!("{brand} account (email): ");
        std::io::stderr().flush()?;
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        line.trim().to_owned()
    };
    let password = if password_stdin {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        line.trim_end_matches(['\r', '\n']).to_owned()
    } else {
        rpassword::prompt_password(format!("{brand} password: "))?
    };
    if username.is_empty() || password.is_empty() {
        bail!("username and password must not be empty");
    }
    save_login(brand, &Credentials::new(username, password))
}

#[cfg(feature = "keyring")]
fn save_login(brand: &str, credentials: &Credentials) -> Result<()> {
    plugctl::KeyringCredentials::set(brand, credentials)?;
    eprintln!("Saved the {brand} login in the OS keyring.");
    Ok(())
}

#[cfg(feature = "keyring")]
fn logout(brand: &str) -> Result<()> {
    if plugctl::KeyringCredentials::delete(brand)? {
        eprintln!("Removed the {brand} login.");
    } else {
        eprintln!("No {brand} login was saved.");
    }
    Ok(())
}

#[cfg(not(feature = "keyring"))]
fn save_login(_: &str, _: &Credentials) -> Result<()> {
    bail!("this build has no keyring support; pass the login through the environment instead")
}

#[cfg(not(feature = "keyring"))]
fn logout(_: &str) -> Result<()> {
    bail!("this build has no keyring support")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_watts() {
        assert_eq!(parse_watts("2"), Ok(2.0));
        assert_eq!(parse_watts("2.5 W"), Ok(2.5));
        assert_eq!(parse_watts("500mW"), Ok(0.5));
        assert!(parse_watts("-1W").is_err());
        assert!(parse_watts("lots").is_err());
    }
}
