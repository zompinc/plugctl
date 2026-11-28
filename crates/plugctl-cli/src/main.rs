//! `plugctl`: switch smart plugs from the command line. A thin layer over the `plugctl` library.

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use plugctl::{Config, Connected, Controller, Credentials, CycleOptions, PlugInfo, SwitchOptions};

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
        /// Config name, MAC or IP address.
        plug: String,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Switch a plug on.
    On {
        /// Config name, MAC or IP address.
        plug: String,
    },
    /// Switch a plug off.
    Off {
        /// Config name, MAC or IP address.
        plug: String,
        /// Switch it off even if the config marks it protected.
        #[arg(long)]
        allow_protected: bool,
    },
    /// Switch a plug off, wait, and switch it back on.
    Cycle {
        /// Config name, MAC or IP address.
        plug: String,
        /// How long to stay off, such as 10s or 1m; at least the plug's `min_off`.
        #[arg(long, value_parser = humantime::parse_duration)]
        off: Option<Duration>,
        /// Cycle it even if the config marks it protected.
        #[arg(long)]
        allow_protected: bool,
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
    let controller = || -> Result<Controller> { Ok(Controller::new(Config::load(&path)?)) };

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
        Command::List { json } => list(&controller()?, via, json).await?,
        Command::State { plug, json } => {
            let p = controller()?.connect(&plug, via).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&describe(&p))?);
            } else {
                print_state(&p);
            }
        }
        Command::On { plug } => {
            let mut p = controller()?.connect(&plug, via).await?;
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
            let mut p = controller()?.connect(&plug, via).await?;
            let opts = CycleOptions {
                off_for: off,
                allow_protected,
            };
            // Check up front, so a refusal comes before anything is switched.
            let off_for = p.plan_cycle(opts)?;
            println!(
                "{}: off for {}",
                p.name,
                humantime::format_duration(off_for)
            );
            std::io::stdout().flush()?;
            p.cycle(opts).await?;
            print_state(&p);
        }
    }
    Ok(())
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

fn describe(p: &Connected) -> serde_json::Value {
    let PlugInfo {
        alias,
        model,
        mac,
        on,
        on_for,
        firmware,
        rssi,
    } = &p.info;
    serde_json::json!({
        "name": p.name,
        "on": on,
        "alias": alias,
        "model": model,
        "mac": mac,
        "address": p.target.ip(),
        "on_for_secs": on_for.map(|d| d.as_secs()),
        "firmware": firmware,
        "rssi": rssi,
        "protected": p.config.as_ref().is_some_and(|c| c.protected),
    })
}

fn print_state(p: &Connected) {
    let i = &p.info;
    let state = if i.on { "on" } else { "off" };
    let since = i
        .on_for
        .filter(|d| !d.is_zero())
        .map_or_else(String::new, |d| {
            format!(", on for {}", humantime::format_duration(d))
        });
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
