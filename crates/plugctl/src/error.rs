use std::time::Duration;

use crate::Mac;

/// Everything that can go wrong in this library.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The configuration file could not be read or parsed.
    #[error("config {path}: {message}")]
    Config {
        /// The file at fault.
        path: String,
        /// What was wrong with it.
        message: String,
    },

    /// No configured plug matches the name or MAC given.
    #[error("no plug named or with MAC {0:?} in the config")]
    UnknownPlug(String),

    /// A plug or `--via` names a route the config does not define.
    #[error("no route named {0:?} in the config")]
    UnknownRoute(String),

    /// The config names a brand this build does not support.
    #[error("unsupported brand {0:?}")]
    UnknownBrand(String),

    /// No credentials were found for a brand that needs them.
    #[error("no {brand} login found: run `plugctl login`, or set {env_hint}")]
    NoCredentials {
        /// The brand that needs a login.
        brand: String,
        /// The environment variables that would supply it.
        env_hint: String,
    },

    /// A credential store failed (not merely empty).
    #[error("credential store: {0}")]
    CredentialStore(String),

    /// The plug could not be found at any address tried.
    #[error("could not reach plug {name} ({mac}): {reason}")]
    NotFound {
        /// The plug's configured name.
        name: String,
        /// The MAC it was looked up by.
        mac: Mac,
        /// What was tried and why each attempt failed.
        reason: String,
    },

    /// The route (SSH tunnel or lookup command) failed.
    #[error("route {route}: {message}")]
    Route {
        /// The route, as an SSH destination or "direct".
        route: String,
        /// What failed.
        message: String,
    },

    /// The plug refused or failed a command.
    #[error("plug {host}: {message}")]
    Device {
        /// The address the plug was reached at.
        host: String,
        /// The underlying error.
        message: String,
    },

    /// The plug is protected and the caller did not override that.
    #[error(
        "plug {0} is protected: switching it off needs an explicit override (--allow-protected)"
    )]
    Protected(String),

    /// The off time asked for is shorter than the plug's configured minimum.
    #[error(
        "plug {name} must stay off at least {}, asked for {}",
        humantime::format_duration(*minimum),
        humantime::format_duration(*requested)
    )]
    OffTooShort {
        /// The plug's configured name.
        name: String,
        /// The configured minimum.
        minimum: Duration,
        /// What the caller asked for.
        requested: Duration,
    },

    /// The plug reported a different state than the one just set.
    #[error("plug {name} did not switch {}", if *wanted_on { "on" } else { "off" })]
    StateMismatch {
        /// The plug's configured name.
        name: String,
        /// The state that was asked for.
        wanted_on: bool,
    },

    /// Another job holds the plug's lock.
    #[error("plug {name} is locked by {holder}; wait for it with --wait-lock")]
    Locked {
        /// The plug's configured name.
        name: String,
        /// Who holds it, and since when, as the holder recorded it.
        holder: String,
    },

    /// A whole power strip was asked to switch. Only its outlets switch, one at a time, so a
    /// typo cannot cut every outlet at once.
    #[error("plug {name} is a power strip with {outlets} outlets; switch one, such as {name}#1")]
    WholeStrip {
        /// The strip's configured name.
        name: String,
        /// How many outlets it has.
        outlets: usize,
    },

    /// The device has no power meter.
    #[error("plug {0} has no power meter")]
    NoPowerMeter(String),

    /// The power draw did not meet the condition in time.
    #[error(
        "plug {name}: power not {condition} within {} (last reading {})",
        humantime::format_duration(*timeout),
        last.map_or_else(|| "none".into(), |w| format!("{w:.1} W"))
    )]
    PowerTimeout {
        /// The plug's configured name.
        name: String,
        /// The condition, such as `above 2 W for 3s`.
        condition: String,
        /// How long it was waited for.
        timeout: Duration,
        /// The last reading, if any succeeded.
        last: Option<f64>,
    },

    /// A MAC address string did not parse.
    #[error("not a MAC address: {0:?}")]
    BadMac(String),
}

/// The library's result type.
pub type Result<T, E = Error> = std::result::Result<T, E>;
