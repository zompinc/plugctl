//! Switch smart plugs from Rust.
//!
//! The pieces, from the bottom up:
//!
//! - [`Plug`] and [`Brand`]: the small traits a plug family implements. [`kasa::Kasa`] is the
//!   first implementation, speaking KLAP to TP-Link Kasa plugs.
//! - [`Route`]: how the plug's network is reached, either directly or through an SSH tunnel on a
//!   host that can see it.
//! - [`CredentialSource`]: where the brand's cloud login comes from (environment, secret files,
//!   the OS keyring).
//! - [`Config`]: the plugs this machine knows about, identified by MAC address, with a
//!   per-plug minimum off time and a protected flag.
//! - [`OffLog`]: when plugctl last switched each plug off, so `on` can wait out `min_off`.
//! - [`Locks`]: a per-plug lock, so two jobs on one machine cannot switch a plug at once.
//! - [`Controller`]: ties them together. It finds a plug, checks that the device answering is the
//!   one with the configured MAC, and refuses to switch a protected plug off unless told to.

mod config;
mod control;
mod credentials;
mod error;
pub mod kasa;
mod lock;
mod mac;
mod off_log;
mod plug;
mod route;

pub use config::{Config, PlugConfig, RouteConfig};
pub use control::{
    Connected, Controller, CycleOptions, DEFAULT_OFF, PowerCondition, PowerWait, SwitchOptions,
};
#[cfg(feature = "keyring")]
pub use credentials::KeyringCredentials;
pub use credentials::{CredentialSource, Credentials, EnvCredentials, default_sources};
pub use error::{Error, Result};
pub use lock::{HELD_ENV, Locks, PlugLock};
pub use mac::Mac;
pub use off_log::OffLog;
pub use plug::{Brand, Found, Outlet, Plug, PlugId, PlugInfo, brand_by_name, split_outlet};
pub use route::{DEFAULT_LOOKUP, Endpoint, Route};
