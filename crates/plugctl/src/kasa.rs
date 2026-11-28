//! TP-Link Kasa plugs over KLAP, through the `kasa-core` crate.
//!
//! KLAP is the HTTP protocol (port 80) that current Kasa firmware requires: a two-step handshake
//! proves both sides know a hash of the TP-Link account login, then each request is AES-CBC
//! encrypted with a per-session key and sequence number. Firmware that only accepts KLAP rejects
//! the older XOR protocol on port 9999, so this brand does not try it.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use async_trait::async_trait;
use kasa_core::transport::{KlapTransport, TransportExt};

use crate::{Brand, Credentials, Error, Mac, Plug, PlugInfo, Result};

/// KLAP's port on the plug.
pub const KLAP_PORT: u16 = 80;

/// The Kasa brand. `timeout` bounds each connection and request.
#[derive(Clone, Debug)]
pub struct Kasa {
    /// Connection and per-request timeout.
    pub timeout: Duration,
}

impl Default for Kasa {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(10),
        }
    }
}

#[async_trait]
impl Brand for Kasa {
    fn name(&self) -> &'static str {
        "kasa"
    }

    fn port(&self) -> u16 {
        KLAP_PORT
    }

    fn needs_credentials(&self) -> bool {
        true
    }

    async fn connect(
        &self,
        addr: SocketAddr,
        credentials: Option<&Credentials>,
    ) -> Result<Box<dyn Plug>> {
        let creds = credentials.map_or_else(kasa_core::Credentials::blank, |c| {
            kasa_core::Credentials::new(c.username.clone(), c.password().to_owned())
        });
        let host = addr.ip().to_string();
        let transport = KlapTransport::connect(&host, addr.port(), creds, self.timeout, false)
            .await
            .map_err(|e| device_error(addr, &e))?;
        Ok(Box::new(KasaPlug { addr, transport }))
    }

    async fn discover(&self, timeout: Duration) -> Result<Vec<(Mac, IpAddr)>> {
        let devices = kasa_core::discover(timeout)
            .await
            .map_err(|e| Error::Route {
                route: "direct".into(),
                message: format!("Kasa discovery broadcast: {e}"),
            })?;
        Ok(devices
            .into_iter()
            .filter_map(|d| Some((d.mac.parse().ok()?, d.ip)))
            .collect())
    }
}

struct KasaPlug {
    addr: SocketAddr,
    transport: KlapTransport,
}

#[async_trait]
impl Plug for KasaPlug {
    async fn info(&self) -> Result<PlugInfo> {
        let s = self
            .transport
            .get_sysinfo()
            .await
            .map_err(|e| device_error(self.addr, &e))?;
        let mac = s.mac_address().parse()?;
        let on = s.relay_state == 1;
        Ok(PlugInfo {
            alias: s.alias,
            model: s.model,
            mac,
            on,
            on_for: on.then(|| Duration::from_secs(s.on_time)),
            firmware: s.sw_ver,
            rssi: (s.rssi != 0).then_some(s.rssi),
        })
    }

    async fn set_on(&self, on: bool) -> Result<()> {
        self.transport
            .set_relay_state(on)
            .await
            .map_err(|e| device_error(self.addr, &e))
    }
}

fn device_error(addr: SocketAddr, e: &kasa_core::Error) -> Error {
    Error::Device {
        host: addr.to_string(),
        message: e.to_string(),
    }
}
