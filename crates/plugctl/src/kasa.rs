//! TP-Link Kasa plugs over KLAP, through the `kasa-core` crate.
//!
//! KLAP is the HTTP protocol (port 80) that current Kasa firmware requires: a two-step handshake
//! proves both sides know a hash of the TP-Link account login, then each request is AES-CBC
//! encrypted with a per-session key and sequence number. Firmware that only accepts KLAP rejects
//! the older XOR protocol on port 9999, so this brand does not try it.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use async_trait::async_trait;
use kasa_core::transport::{KlapTransport, TransportExt};

use tokio::net::UdpSocket;

use crate::{Brand, Credentials, Error, Found, Plug, PlugInfo, Result};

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

    async fn discover(&self, broadcast: &[Ipv4Addr], timeout: Duration) -> Result<Vec<Found>> {
        discover(broadcast, timeout)
            .await
            .map_err(|e| Error::Route {
                route: "direct".into(),
                message: format!("Kasa discovery broadcast: {e}"),
            })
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

/// Port older firmware answers discovery on, with an XOR-obfuscated sysinfo reply.
const LEGACY_DISCOVERY_PORT: u16 = 9999;
/// Port current firmware answers discovery on (TP-Link's "TDP"), including KLAP-only plugs.
const TDP_DISCOVERY_PORT: u16 = 20002;
/// A TDP probe with no payload: version 2, opcode 1, and its CRC. python-kasa sent this for
/// years; newer releases add an RSA key, which Kasa plugs do not need for the plain reply.
const TDP_PROBE: [u8; 16] = [
    0x02, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46, 0x3c, 0xb5, 0xd3,
];
const SYSINFO: &[u8] = br#"{"system":{"get_sysinfo":{}}}"#;
/// A public key for the TDP probe that current firmware (KLAP-only HS103 among it) needs before
/// it answers. The plug encrypts part of its reply to this key; plugctl only reads the plain
/// part, so the private half was thrown away when this was generated.
const TDP_KEY: &str = include_str!("tdp-discovery-key.pem");

/// A TDP probe carrying [`TDP_KEY`], built as python-kasa's `_AesDiscoveryQuery` does: a 16-byte
/// big-endian header (version 2, probe opcode, payload size, flags 17, a random serial) whose
/// CRC field is the CRC-32 of the whole packet computed with 0x5A6B7C8D in that field.
fn tdp_key_probe() -> Vec<u8> {
    let payload = serde_json::json!({ "params": { "rsa_key": TDP_KEY } }).to_string();
    let size = u16::try_from(payload.len()).unwrap_or(u16::MAX);
    let serial = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let mut q = vec![2, 0, 0, 1];
    q.extend_from_slice(&size.to_be_bytes());
    q.extend_from_slice(&[17, 0]);
    q.extend_from_slice(&serial.to_be_bytes());
    q.extend_from_slice(&0x5A6B_7C8D_u32.to_be_bytes());
    q.extend_from_slice(payload.as_bytes());
    let crc = crc32fast::hash(&q);
    q[12..16].copy_from_slice(&crc.to_be_bytes());
    q
}

/// Broadcasts both discovery probes a few times and collects every distinct plug that answers.
async fn discover(broadcast: &[Ipv4Addr], timeout: Duration) -> std::io::Result<Vec<Found>> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    socket.set_broadcast(true)?;
    let legacy = xor_encrypt(SYSINFO);
    let keyed = tdp_key_probe();
    let targets: Vec<Ipv4Addr> = if broadcast.is_empty() {
        vec![Ipv4Addr::BROADCAST]
    } else {
        broadcast.to_vec()
    };

    let mut found = BTreeMap::new();
    let deadline = tokio::time::Instant::now() + timeout;
    let mut next_send = tokio::time::Instant::now();
    let mut sends = 0;
    let mut buf = vec![0u8; 4096];
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        // UDP can drop packets, so probe three times over the window.
        if sends < 3 && now >= next_send {
            for t in &targets {
                socket.send_to(&legacy, (*t, LEGACY_DISCOVERY_PORT)).await?;
                socket.send_to(&TDP_PROBE, (*t, TDP_DISCOVERY_PORT)).await?;
                socket.send_to(&keyed, (*t, TDP_DISCOVERY_PORT)).await?;
            }
            sends += 1;
            next_send = now + timeout / 4;
        }
        let wait = deadline.min(next_send).max(now + Duration::from_millis(10)) - now;
        if let Ok(r) = tokio::time::timeout(wait, socket.recv_from(&mut buf)).await {
            // Windows reports an ICMP "port unreachable" from some other host as an error on
            // the next receive; that says nothing about the plugs, so keep listening.
            let (n, from) = match r {
                Ok(x) => x,
                Err(e) => {
                    tracing::debug!("discovery receive: {e}");
                    continue;
                }
            };
            let reply = match from.port() {
                LEGACY_DISCOVERY_PORT => parse_legacy(&buf[..n], from.ip()),
                TDP_DISCOVERY_PORT => parse_tdp(&buf[..n], from.ip()),
                _ => None,
            };
            let Some(f) = reply else {
                tracing::debug!(%from, bytes = n, "unrecognised discovery reply");
                continue;
            };
            // A plug may answer both probes: keep the alias from the legacy reply and the
            // protocol from the current one, which says KLAP when the plug needs it.
            let entry = found.entry(f.mac).or_insert_with(|| f.clone());
            if entry.alias.is_none() {
                entry.alias.clone_from(&f.alias);
            }
            if f.protocol != "XOR" {
                entry.protocol.clone_from(&f.protocol);
            }
        }
    }
    Ok(found.into_values().collect())
}

/// The legacy protocol's "autokey" XOR: each byte is combined by XOR with the previous ciphertext byte,
/// starting from 171. Obfuscation, not encryption. UDP discovery omits the TCP length prefix.
fn xor_encrypt(plain: &[u8]) -> Vec<u8> {
    let mut key = 171u8;
    plain
        .iter()
        .map(|b| {
            key ^= b;
            key
        })
        .collect()
}

fn xor_decrypt(cipher: &[u8]) -> Vec<u8> {
    let mut key = 171u8;
    cipher
        .iter()
        .map(|c| {
            let plain = key ^ c;
            key = *c;
            plain
        })
        .collect()
}

fn parse_legacy(data: &[u8], ip: IpAddr) -> Option<Found> {
    let v: serde_json::Value = serde_json::from_slice(&xor_decrypt(data)).ok()?;
    let s = v.pointer("/system/get_sysinfo")?;
    let text = |k: &str| s.get(k).and_then(serde_json::Value::as_str);
    let mac = text("mac").or_else(|| text("mic_mac"))?.parse().ok()?;
    Some(Found {
        mac,
        ip,
        model: text("model").unwrap_or_default().to_owned(),
        alias: text("alias").map(str::to_owned),
        protocol: "XOR".into(),
    })
}

fn parse_tdp(data: &[u8], ip: IpAddr) -> Option<Found> {
    let v: serde_json::Value = serde_json::from_slice(data.get(16..)?).ok()?;
    let r = v.get("result")?;
    let text = |k: &str| r.get(k).and_then(serde_json::Value::as_str);
    let mac = text("mac")?.parse().ok()?;
    let protocol = r
        .pointer("/mgt_encrypt_schm/encrypt_type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    Some(Found {
        mac,
        ip: text("ip").and_then(|s| s.parse().ok()).unwrap_or(ip),
        model: text("device_model").unwrap_or_default().to_owned(),
        alias: None,
        protocol,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xor_round_trips() {
        let c = xor_encrypt(SYSINFO);
        assert_eq!(c[0], 0xAB ^ b'{');
        assert_eq!(xor_decrypt(&c), SYSINFO);
    }

    #[test]
    fn tdp_probe_crc_is_consistent() {
        // The CRC field is the CRC-32 of the header with 0x5A6B7C8D in that field.
        let mut h = TDP_PROBE;
        h[12..16].copy_from_slice(&0x5A6B_7C8D_u32.to_be_bytes());
        assert_eq!(crc32fast::hash(&h).to_be_bytes(), TDP_PROBE[12..16]);
    }

    #[test]
    fn keyed_probe_has_a_valid_header() {
        let q = tdp_key_probe();
        let size = usize::from(u16::from_be_bytes([q[4], q[5]]));
        assert_eq!((q[0], q[3], q[6], q.len()), (2, 1, 17, 16 + size));
        let mut check = q.clone();
        check[12..16].copy_from_slice(&0x5A6B_7C8D_u32.to_be_bytes());
        assert_eq!(crc32fast::hash(&check).to_be_bytes(), q[12..16]);
        assert!(String::from_utf8_lossy(&q[16..]).contains("BEGIN PUBLIC KEY"));
    }

    #[test]
    fn parses_replies() {
        let ip: IpAddr = "192.0.2.10".parse().unwrap();
        let sysinfo = br#"{"system":{"get_sysinfo":{"alias":"Bench","model":"HS103(US)","mac":"00:00:5E:00:53:01"}}}"#;
        let f = parse_legacy(&xor_encrypt(sysinfo), ip).unwrap();
        assert_eq!(
            (f.alias.as_deref(), f.protocol.as_str()),
            (Some("Bench"), "XOR")
        );

        let mut tdp = vec![0u8; 16];
        tdp.extend_from_slice(br#"{"error_code":0,"result":{"device_model":"HS103(US)","ip":"192.0.2.10","mac":"00-00-5E-00-53-01","mgt_encrypt_schm":{"encrypt_type":"KLAP","http_port":80,"lv":2}}}"#);
        let f = parse_tdp(&tdp, ip).unwrap();
        assert_eq!(f.mac.to_string(), "00:00:5E:00:53:01");
        assert_eq!(
            (f.model.as_str(), f.protocol.as_str()),
            ("HS103(US)", "KLAP")
        );
    }
}
