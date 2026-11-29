use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;

use crate::{Credentials, Mac, Result};

/// What a plug reports about itself.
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
    async fn connect(
        &self,
        addr: SocketAddr,
        credentials: Option<&Credentials>,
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
