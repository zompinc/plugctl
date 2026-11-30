use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;

use crate::{Credentials, Error, Mac, Result};

/// What one switch is: a device by MAC and, on a power strip, one of its outlets.
///
/// Displays and parses as the MAC, followed by `#N` for outlet N (counting from 1, as the Kasa
/// app numbers them): `00:00:5E:00:53:01#2`. Locks and the off-time log are kept per `PlugId`,
/// so jobs on different outlets of one strip do not get in each other's way.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PlugId {
    /// The device's hardware address; a strip's outlets share it.
    pub mac: Mac,
    /// The outlet on a power strip, counting from 1; `None` for a whole device.
    pub outlet: Option<u8>,
}

impl fmt::Display for PlugId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.outlet {
            Some(n) => write!(f, "{}#{n}", self.mac),
            None => write!(f, "{}", self.mac),
        }
    }
}

impl FromStr for PlugId {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let (mac, outlet) = split_outlet(s);
        Ok(Self {
            mac: mac.parse()?,
            outlet,
        })
    }
}

/// Splits an outlet number off a plug key: `strip#2` is outlet 2 of `strip`. A key without a
/// `#N` suffix, or with one that is not a number from 1 to 255, comes back whole.
#[must_use]
pub fn split_outlet(key: &str) -> (&str, Option<u8>) {
    match key.rsplit_once('#') {
        Some((base, n)) if !base.is_empty() => match n.parse::<u8>() {
            Ok(n) if n > 0 => (base, Some(n)),
            _ => (key, None),
        },
        _ => (key, None),
    }
}

/// One outlet of a power strip, as the strip reports it.
#[derive(Clone, Debug, Serialize)]
pub struct Outlet {
    /// Its number, counting from 1.
    pub number: u8,
    /// The name set in the vendor's app.
    pub alias: String,
    /// Whether it is on.
    pub on: bool,
    /// How long it has been on, when the device says.
    pub on_for: Option<Duration>,
}

/// What a plug reports about itself.
///
/// For one outlet of a power strip, `alias`, `on` and `on_for` are the outlet's own, and the
/// rest are the strip's. For a whole strip, `outlets` lists them all and `on` says whether any
/// is on.
#[derive(Clone, Debug, Serialize)]
pub struct PlugInfo {
    /// The name set in the vendor's app.
    pub alias: String,
    /// Model, as the device reports it.
    pub model: String,
    /// Hardware address.
    pub mac: Mac,
    /// Whether the relay is closed (power flowing).
    pub on: bool,
    /// How long the relay has been on, when the device says.
    pub on_for: Option<Duration>,
    /// Firmware version string.
    pub firmware: String,
    /// Wi-Fi signal strength in dBm, when the device says.
    pub rssi: Option<i32>,
    /// The outlet this is, on a power strip.
    pub outlet: Option<u8>,
    /// A power strip's outlets, when this is the whole strip; empty for anything else.
    pub outlets: Vec<Outlet>,
}

impl PlugInfo {
    /// The device and outlet this is.
    #[must_use]
    pub fn id(&self) -> PlugId {
        PlugId {
            mac: self.mac,
            outlet: self.outlet,
        }
    }

    /// Whether this is a whole power strip rather than one switch.
    #[must_use]
    pub fn is_strip(&self) -> bool {
        !self.outlets.is_empty()
    }
}

/// A plug that answered a discovery broadcast.
#[derive(Clone, Debug, Serialize)]
pub struct Found {
    /// Hardware address.
    pub mac: Mac,
    /// Where it answered from.
    pub ip: IpAddr,
    /// Model, as the device reports it.
    pub model: String,
    /// The name set in the vendor's app, when the reply carries it.
    pub alias: Option<String>,
    /// How it wants to be spoken to, such as `KLAP` or `XOR`.
    pub protocol: String,
}

/// One connected plug. A trait object (`Box<dyn Plug>`) plays the role of an interface reference
/// in .NET, so the controller does not care which brand is behind it.
///
/// `#[async_trait]` boxes the futures, which is what lets an async trait be used as `dyn`.
#[async_trait]
pub trait Plug: Send + Sync {
    /// Reads the plug's state and identity.
    async fn info(&self) -> Result<PlugInfo>;

    /// Closes (`true`) or opens (`false`) the relay.
    async fn set_on(&self, on: bool) -> Result<()>;

    /// The power drawn through it now, in watts, for a device with a power meter; `None` for one
    /// without.
    async fn power(&self) -> Result<Option<f64>> {
        Ok(None)
    }
}

/// A family of plugs that share a protocol: how to reach one and how to find them.
#[async_trait]
pub trait Brand: Send + Sync {
    /// The name used in config files and credential lookups, such as `kasa`.
    fn name(&self) -> &'static str;

    /// The TCP port the plug listens on, which an SSH tunnel forwards to.
    fn port(&self) -> u16;

    /// Whether [`connect`](Self::connect) needs a login.
    fn needs_credentials(&self) -> bool;

    /// Connects to the plug at `addr`, which may be a local tunnel endpoint rather than the plug.
    /// With `outlet`, the plug is that outlet of a power strip; reading it fails on a device
    /// without one.
    async fn connect(
        &self,
        addr: SocketAddr,
        credentials: Option<&Credentials>,
        outlet: Option<u8>,
    ) -> Result<Box<dyn Plug>>;

    /// Finds plugs of this brand by broadcasting to each address in `broadcast` (such as
    /// `255.255.255.255`, or a subnet's own broadcast address on a host with several networks).
    async fn discover(&self, broadcast: &[Ipv4Addr], timeout: Duration) -> Result<Vec<Found>>;
}

/// The brand named in a config file.
///
/// # Errors
///
/// [`Error::UnknownBrand`](crate::Error::UnknownBrand) for a name this build does not support.
pub fn brand_by_name(name: &str) -> Result<Arc<dyn Brand>> {
    match name {
        "kasa" => Ok(Arc::new(crate::kasa::Kasa::default())),
        other => Err(crate::Error::UnknownBrand(other.to_owned())),
    }
}
