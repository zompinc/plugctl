//! TP-Link Kasa plugs and bulbs over KLAP, through the `kasa-core` crate.
//!
//! KLAP is the HTTP protocol (port 80) that current Kasa firmware requires: a two-step handshake
//! proves both sides know a hash of the TP-Link account login, then each request is AES-CBC
//! encrypted with a per-session key and sequence number. Firmware that only accepts KLAP rejects
//! the older XOR protocol on port 9999, so this brand does not try it.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::OnceLock;
use std::time::Duration;

use async_trait::async_trait;
use kasa_core::transport::{KlapTransport, Transport};

use tokio::net::UdpSocket;

use crate::{Brand, Credentials, Error, Found, Outlet, Plug, PlugInfo, Result};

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
        outlet: Option<u8>,
    ) -> Result<Box<dyn Plug>> {
        let creds = credentials.map_or_else(kasa_core::Credentials::blank, |c| {
            kasa_core::Credentials::new(c.username.clone(), c.password().to_owned())
        });
        let host = addr.ip().to_string();
        let transport = KlapTransport::connect(&host, addr.port(), creds, self.timeout, false)
            .await
            .map_err(|e| device_error(addr, &e))?;
        Ok(Box::new(KasaPlug {
            addr,
            transport,
            outlet,
            shape: OnceLock::new(),
        }))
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
    /// The strip outlet this connection is for, counting from 1.
    outlet: Option<u8>,
    /// What the device is, learned from the first sysinfo read.
    shape: OnceLock<Shape>,
}

/// What a sysinfo read says about how to talk to the device.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Shape {
    kind: Kind,
    /// The outlet's child ID, when this connection is for one outlet of a strip. Requests carry
    /// it in a `context`, which aims them at that outlet alone.
    child: Option<String>,
    /// How many outlets the device has: 0 for anything but a power strip.
    outlets: usize,
}

/// Kasa devices share the sysinfo command but switch through different modules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// Plugs, power strip outlets, wall switches: `relay_state`.
    Relay,
    /// Bulbs: `light_state.on_off`, switched through the lighting service.
    Bulb,
    /// Light strips: like a bulb, through their own service. Not tested on a real strip.
    LightStrip,
}

impl Kind {
    /// The module a switch command goes to, and the method within it.
    fn switch_target(self) -> (&'static str, &'static str) {
        match self {
            Self::Relay => ("system", "set_relay_state"),
            Self::Bulb => (
                "smartlife.iot.smartbulb.lightingservice",
                "transition_light_state",
            ),
            Self::LightStrip => ("smartlife.iot.lightStrip", "transition_light_state"),
        }
    }

    /// The module that reports power draw, on devices with a meter.
    fn emeter_module(self) -> &'static str {
        match self {
            Self::Relay => "emeter",
            Self::Bulb | Self::LightStrip => "smartlife.iot.common.emeter",
        }
    }

    /// The arguments of a switch command for a device of this kind.
    fn switch_args(self, on: bool) -> serde_json::Value {
        let on = u8::from(on);
        match self {
            Self::Relay => serde_json::json!({ "state": on }),
            // No fade, so an off is an off straight away, as on a plug.
            Self::Bulb | Self::LightStrip => {
                serde_json::json!({ "on_off": on, "transition_period": 0 })
            }
        }
    }
}

impl Shape {
    /// A request for `module.method`, aimed at this connection's outlet on a strip.
    fn request(&self, module: &str, method: &str, args: &serde_json::Value) -> String {
        let mut v = serde_json::json!({ module: { method: args } });
        if let Some(id) = &self.child {
            v["context"] = serde_json::json!({ "child_ids": [id] });
        }
        v.to_string()
    }

    /// The JSON command that switches the device, or this connection's outlet.
    fn switch_command(&self, on: bool) -> String {
        let (module, method) = self.kind.switch_target();
        self.request(module, method, &self.kind.switch_args(on))
    }
}

/// Reads the device's identity, state and shape from a `get_sysinfo` reply. With `outlet`, the
/// identity and state are that outlet's, and a device that is not a strip is an error.
fn parse_sysinfo(
    reply: &str,
    outlet: Option<u8>,
) -> std::result::Result<(PlugInfo, Shape), String> {
    let v: serde_json::Value = serde_json::from_str(reply).map_err(|e| e.to_string())?;
    let s = v
        .pointer("/system/get_sysinfo")
        .ok_or("reply has no system.get_sysinfo")?;
    let text = |k: &str| {
        s.get(k)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let int = |v: Option<&serde_json::Value>| v.and_then(serde_json::Value::as_i64);
    // Bulbs report on/off in light_state and have no relay_state, which a plug's reading
    // would take as off.
    let (kind, on) = match s.get("light_state") {
        Some(light) => {
            let kind = if s.get("length").is_some() {
                Kind::LightStrip
            } else {
                Kind::Bulb
            };
            (kind, int(light.get("on_off")) == Some(1))
        }
        None => (Kind::Relay, int(s.get("relay_state")) == Some(1)),
    };
    let mac = Some(text("mac"))
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| text("mic_mac"));
    let rssi = int(s.get("rssi")).and_then(|r| i32::try_from(r).ok());
    let mut info = PlugInfo {
        alias: text("alias"),
        model: text("model"),
        mac: mac.parse().map_err(|e: Error| e.to_string())?,
        on,
        // Bulbs do not say how long they have been on.
        on_for: on_for(on, s.get("on_time")),
        firmware: text("sw_ver"),
        rssi: rssi.filter(|r| *r != 0),
        outlet: None,
        outlets: Vec::new(),
    };
    let mut shape = Shape {
        kind,
        child: None,
        outlets: 0,
    };
    read_outlets(s, outlet, &mut info, &mut shape)?;
    Ok((info, shape))
}

/// How long something has been on, from an `on_time` in seconds. A negative one turns up on
/// some strip firmware; it means nothing useful.
fn on_for(on: bool, on_time: Option<&serde_json::Value>) -> Option<Duration> {
    on_time
        .and_then(serde_json::Value::as_i64)
        .and_then(|t| u64::try_from(t).ok())
        .filter(|_| on)
        .map(Duration::from_secs)
}

/// A power strip lists its outlets as `children`, and has no `relay_state` of its own. Fills in
/// the outlets of a whole strip, or with `outlet`, makes `info` that outlet's.
fn read_outlets(
    sysinfo: &serde_json::Value,
    outlet: Option<u8>,
    info: &mut PlugInfo,
    shape: &mut Shape,
) -> std::result::Result<(), String> {
    let field = |c: &serde_json::Value, k: &str| {
        c.get(k)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let children = sysinfo
        .get("children")
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let outlets: Vec<Outlet> = children
        .iter()
        .zip(1..=u8::MAX)
        .map(|(c, number)| {
            let on = c.get("state").and_then(serde_json::Value::as_i64) == Some(1);
            Outlet {
                number,
                alias: field(c, "alias"),
                on,
                on_for: on_for(on, c.get("on_time")),
            }
        })
        .collect();
    shape.outlets = outlets.len();
    let Some(n) = outlet else {
        if !outlets.is_empty() {
            info.on = outlets.iter().any(|o| o.on);
            info.on_for = None;
            info.outlets = outlets;
        }
        return Ok(());
    };
    let index = usize::from(n - 1);
    let (Some(o), Some(child)) = (outlets.get(index), children.get(index)) else {
        let model = &info.model;
        return Err(if outlets.is_empty() {
            format!("{model} is not a power strip, so it has no outlet {n}")
        } else {
            format!("{model} has {} outlets, so no outlet {n}", outlets.len())
        });
    };
    let id = field(child, "id");
    if id.is_empty() {
        return Err(format!("outlet {n} has no id"));
    }
    // Current firmware gives the full ID, the strip's deviceId plus two digits; some older
    // firmware gives only the digits.
    shape.child = Some(if id.len() <= 2 {
        format!("{}{id:0>2}", field(sysinfo, "deviceId"))
    } else {
        id
    });
    info.alias.clone_from(&o.alias);
    info.on = o.on;
    info.on_for = o.on_for;
    info.outlet = Some(n);
    Ok(())
}

/// Reads the watts from a `get_realtime` reply, or `None` when the device has no meter (it
/// answers with a non-zero `err_code`, or without the module at all).
fn parse_power(kind: Kind, reply: &str) -> std::result::Result<Option<f64>, String> {
    let v: serde_json::Value = serde_json::from_str(reply).map_err(|e| e.to_string())?;
    let Some(r) = v
        .get(kind.emeter_module())
        .and_then(|m| m.get("get_realtime"))
    else {
        return Ok(None);
    };
    if r.get("err_code").and_then(serde_json::Value::as_i64) != Some(0) {
        return Ok(None);
    }
    // Newer firmware reports milliwatts; the first HS110 hardware reported watts.
    let mw = r.get("power_mw").and_then(serde_json::Value::as_f64);
    let w = r.get("power").and_then(serde_json::Value::as_f64);
    match (mw, w) {
        (Some(mw), _) => Ok(Some(mw / 1000.0)),
        (None, Some(w)) => Ok(Some(w)),
        (None, None) => Err(format!("meter reply has no power: {reply}")),
    }
}

/// Checks the `err_code` in a switch reply. A device without the module answers with a
/// non-zero code rather than failing the request, so without this a plug command sent to a
/// bulb would look like it worked.
fn check_switch_reply(kind: Kind, reply: &str) -> std::result::Result<(), String> {
    let (module, method) = kind.switch_target();
    let v: serde_json::Value = serde_json::from_str(reply).map_err(|e| e.to_string())?;
    let r = v
        .get(module)
        .and_then(|m| m.get(method))
        .ok_or_else(|| format!("reply has no {module}.{method}: {reply}"))?;
    match r.get("err_code").and_then(serde_json::Value::as_i64) {
        Some(0) => Ok(()),
        Some(code) => Err(format!(
            "{module}.{method} failed with err_code {code}: {}",
            r.get("err_msg")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("no message")
        )),
        None => Err(format!("{module}.{method} reply has no err_code: {reply}")),
    }
}

#[async_trait]
impl Plug for KasaPlug {
    async fn info(&self) -> Result<PlugInfo> {
        let reply = self
            .transport
            .send(SYSINFO_COMMAND)
            .await
            .map_err(|e| device_error(self.addr, &e))?;
        let (info, shape) = parse_sysinfo(&reply, self.outlet).map_err(|m| self.error(m))?;
        let _ = self.shape.set(shape);
        Ok(info)
    }

    async fn set_on(&self, on: bool) -> Result<()> {
        let shape = self.shape().await?;
        if shape.outlets > 0 && shape.child.is_none() {
            // A switch without a context would switch every outlet at once.
            return Err(self.error(format!(
                "a power strip with {} outlets: switch one outlet at a time",
                shape.outlets
            )));
        }
        let reply = self
            .transport
            .send(&shape.switch_command(on))
            .await
            .map_err(|e| device_error(self.addr, &e))?;
        check_switch_reply(shape.kind, &reply).map_err(|m| self.error(m))
    }

    async fn power(&self) -> Result<Option<f64>> {
        let shape = self.shape().await?;
        // A strip meters each outlet, not the whole strip.
        if shape.outlets > 0 && shape.child.is_none() {
            return Ok(None);
        }
        let command = shape.request(
            shape.kind.emeter_module(),
            "get_realtime",
            &serde_json::json!({}),
        );
        let reply = self
            .transport
            .send(&command)
            .await
            .map_err(|e| device_error(self.addr, &e))?;
        parse_power(shape.kind, &reply).map_err(|m| self.error(m))
    }
}

impl KasaPlug {
    /// What the device is, reading sysinfo first if nothing has yet.
    async fn shape(&self) -> Result<Shape> {
        if let Some(s) = self.shape.get() {
            return Ok(s.clone());
        }
        self.info().await?;
        self.shape
            .get()
            .cloned()
            .ok_or_else(|| self.error("sysinfo read did not record the device's shape".into()))
    }

    fn error(&self, message: String) -> Error {
        Error::Device {
            host: self.addr.to_string(),
            message,
        }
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
const SYSINFO_COMMAND: &str = r#"{"system":{"get_sysinfo":{}}}"#;
const SYSINFO: &[u8] = SYSINFO_COMMAND.as_bytes();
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

    const BULB: &str = r#"{"system":{"get_sysinfo":{"sw_ver":"1.1.1 Build 1","model":"KL125(US)","alias":"Lamp","mic_type":"IOT.SMARTBULB","mic_mac":"00005E005301","rssi":-50,"light_state":{"on_off":1,"mode":"normal","hue":0,"saturation":0,"color_temp":2700,"brightness":100},"err_code":0}}}"#;
    const PLUG: &str = r#"{"system":{"get_sysinfo":{"sw_ver":"1.1.4","model":"HS103(US)","alias":"Bench","mac":"00:00:5E:00:53:02","relay_state":1,"on_time":42,"rssi":-60,"err_code":0}}}"#;

    #[test]
    fn reads_a_bulb() {
        let (info, shape) = parse_sysinfo(BULB, None).unwrap();
        assert_eq!(shape.kind, Kind::Bulb);
        assert!(info.on);
        assert_eq!(info.on_for, None);
        assert_eq!(info.mac.to_string(), "00:00:5E:00:53:01");
        assert_eq!((info.model.as_str(), info.rssi), ("KL125(US)", Some(-50)));

        let off = BULB.replace(r#""on_off":1"#, r#""on_off":0"#);
        assert!(!parse_sysinfo(&off, None).unwrap().0.on);
        let strip = BULB.replace(r#""rssi""#, r#""length":16,"rssi""#);
        assert_eq!(
            parse_sysinfo(&strip, None).unwrap().1.kind,
            Kind::LightStrip
        );
    }

    #[test]
    fn reads_a_plug() {
        let (info, shape) = parse_sysinfo(PLUG, None).unwrap();
        assert_eq!(shape.kind, Kind::Relay);
        assert_eq!(shape.outlets, 0);
        assert!(info.on);
        assert_eq!(info.on_for, Some(Duration::from_secs(42)));
        let off = PLUG.replace(r#""relay_state":1"#, r#""relay_state":0"#);
        assert!(!parse_sysinfo(&off, None).unwrap().0.on);
        let e = parse_sysinfo(PLUG, Some(1)).unwrap_err();
        assert!(e.contains("not a power strip"), "{e}");
    }

    /// Shaped like an HS300's reply: no `relay_state` of its own, an outlet per child. The last
    /// child's ID is the short form some older firmware gives.
    const STRIP: &str = r#"{"system":{"get_sysinfo":{"sw_ver":"1.0.12","model":"HS300(US)","alias":"Bench strip","mac":"00:00:5E:00:53:03","deviceId":"8006AB","child_num":3,"children":[{"id":"8006AB00","state":1,"alias":"Pi","on_time":120},{"id":"8006AB01","state":0,"alias":"Dongle","on_time":0},{"id":"2","state":1,"alias":"Hub","on_time":-32407}],"rssi":-55,"err_code":0}}}"#;

    #[test]
    fn reads_a_power_strip() {
        let (info, shape) = parse_sysinfo(STRIP, None).unwrap();
        assert_eq!((shape.outlets, shape.child), (3, None));
        assert!(info.is_strip() && info.on && info.outlet.is_none());
        let names: Vec<_> = info.outlets.iter().map(|o| (o.number, o.on)).collect();
        assert_eq!(names, [(1, true), (2, false), (3, true)]);
        // A negative on_time is not a duration.
        assert_eq!(info.outlets[2].on_for, None);

        let (info, shape) = parse_sysinfo(STRIP, Some(1)).unwrap();
        assert_eq!(shape.child.as_deref(), Some("8006AB00"));
        assert_eq!((info.alias.as_str(), info.on), ("Pi", true));
        assert_eq!(info.on_for, Some(Duration::from_secs(120)));
        assert_eq!(info.id().to_string(), "00:00:5E:00:53:03#1");
        assert!(!info.is_strip());

        let (info, _) = parse_sysinfo(STRIP, Some(2)).unwrap();
        assert!(!info.on);
        assert_eq!(info.on_for, None);
        let (_, shape) = parse_sysinfo(STRIP, Some(3)).unwrap();
        assert_eq!(shape.child.as_deref(), Some("8006AB02"));

        let e = parse_sysinfo(STRIP, Some(4)).unwrap_err();
        assert!(e.contains("has 3 outlets"), "{e}");
    }

    #[test]
    fn switch_commands() {
        let v = |s: String| serde_json::from_str::<serde_json::Value>(&s).unwrap();
        let shape = |kind, child: Option<&str>| Shape {
            kind,
            child: child.map(str::to_owned),
            outlets: 0,
        };
        assert_eq!(
            v(shape(Kind::Relay, None).switch_command(false)),
            serde_json::json!({"system":{"set_relay_state":{"state":0}}})
        );
        assert_eq!(
            v(shape(Kind::Bulb, None).switch_command(true)),
            serde_json::json!({"smartlife.iot.smartbulb.lightingservice":{"transition_light_state":{"on_off":1,"transition_period":0}}})
        );
        // One outlet of a strip: the same command, aimed by a context.
        assert_eq!(
            v(shape(Kind::Relay, Some("8006AB01")).switch_command(true)),
            serde_json::json!({"context":{"child_ids":["8006AB01"]},"system":{"set_relay_state":{"state":1}}})
        );
        assert_eq!(
            v(shape(Kind::Relay, Some("8006AB01")).request(
                "emeter",
                "get_realtime",
                &serde_json::json!({})
            )),
            serde_json::json!({"context":{"child_ids":["8006AB01"]},"emeter":{"get_realtime":{}}})
        );
    }

    #[test]
    fn reads_power() {
        let bulb = r#"{"smartlife.iot.common.emeter":{"get_realtime":{"power_mw":8500,"total_wh":12,"err_code":0}}}"#;
        assert_eq!(parse_power(Kind::Bulb, bulb), Ok(Some(8.5)));
        let old = r#"{"emeter":{"get_realtime":{"power":3.25,"current":0.03,"voltage":120.1,"err_code":0}}}"#;
        assert_eq!(parse_power(Kind::Relay, old), Ok(Some(3.25)));
        let none = r#"{"emeter":{"err_code":-1,"err_msg":"module not support"}}"#;
        assert_eq!(parse_power(Kind::Relay, none), Ok(None));
        let none = r#"{"emeter":{"get_realtime":{"err_code":-2,"err_msg":"member not support"}}}"#;
        assert_eq!(parse_power(Kind::Relay, none), Ok(None));
    }

    #[test]
    fn checks_switch_replies() {
        let ok = r#"{"smartlife.iot.smartbulb.lightingservice":{"transition_light_state":{"on_off":0,"err_code":0}}}"#;
        assert!(check_switch_reply(Kind::Bulb, ok).is_ok());
        // A non-zero code, as a device gives for a method it does not have.
        let wrong =
            r#"{"system":{"set_relay_state":{"err_code":-2,"err_msg":"member not support"}}}"#;
        let e = check_switch_reply(Kind::Relay, wrong).unwrap_err();
        assert!(e.contains("err_code -2"), "{e}");
        assert!(check_switch_reply(Kind::Bulb, wrong).is_err());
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
