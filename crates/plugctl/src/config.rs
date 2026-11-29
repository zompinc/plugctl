use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Deserializer};

use crate::{Error, Mac, Result, Route};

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
/// ```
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
            for q in &self.plugs[i + 1..] {
                if p.name.eq_ignore_ascii_case(&q.name) {
                    return Err(format!("two plugs are named {:?}", p.name));
                }
                if p.mac == q.mac {
                    return Err(format!("{} and {} have the same MAC", p.name, q.name));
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

    /// The plug with this name (case-insensitive) or MAC.
    #[must_use]
    pub fn find(&self, key: &str) -> Option<&PlugConfig> {
        let mac = key.parse::<Mac>().ok();
        self.plugs
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(key) || Some(p.mac) == mac)
    }

    /// The plug with this MAC.
    #[must_use]
    pub fn by_mac(&self, mac: Mac) -> Option<&PlugConfig> {
        self.plugs.iter().find(|p| p.mac == mac)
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
        let bench = c.find("BENCH").unwrap();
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

        let printer = c.find("00:00:5E:00:53:02").unwrap();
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
    }
}
