use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};

use crate::{Brand, Error, Mac, Result};

/// How long an SSH tunnel gets to come up before the attempt is abandoned.
const TUNNEL_TIMEOUT: Duration = Duration::from_secs(15);

/// What a lookup runs on the SSH host by default: the DHCP leases dnsmasq keeps on `OpenWrt`
/// and most Linux routers, then the neighbour table for plugs with static addresses.
pub const DEFAULT_LOOKUP: &str =
    "cat /tmp/dhcp.leases /var/lib/misc/dnsmasq.leases 2>/dev/null; ip neigh show 2>/dev/null";

/// How the plug's network is reached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    /// This host can reach the plug itself.
    Direct,
    /// Through a host that can, with the system `ssh` client. Each connection opens a
    /// short-lived local port forward (`ssh -N -L`), so the plug sees the SSH host as its peer.
    Ssh {
        /// `user@host`, or a `Host` alias from `~/.ssh/config`. Must log in without a prompt.
        destination: String,
        /// Shell command run on the SSH host to map MAC to IP; [`DEFAULT_LOOKUP`] when `None`.
        lookup: Option<String>,
    },
}

impl Route {
    /// A label for messages.
    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Route::Direct => "direct",
            Route::Ssh { destination, .. } => destination,
        }
    }

    /// Opens a path to `host:port`. For [`Route::Ssh`] this starts the tunnel, which lives as
    /// long as the returned [`Endpoint`].
    ///
    /// # Errors
    ///
    /// When `ssh` cannot be started or the forward does not come up.
    pub async fn open(&self, host: IpAddr, port: u16) -> Result<Endpoint> {
        match self {
            Route::Direct => Ok(Endpoint {
                addr: SocketAddr::new(host, port),
                target: SocketAddr::new(host, port),
                _tunnel: None,
            }),
            Route::Ssh { destination, .. } => open_tunnel(destination, host, port).await,
        }
    }

    /// Finds the current IP of the device with `mac`, as seen from wherever this route ends.
    ///
    /// # Errors
    ///
    /// When the lookup itself fails. Not finding the MAC is `Ok(None)`.
    /// A direct lookup broadcasts to `broadcast` (all of `255.255.255.255` when empty).
    pub async fn lookup(
        &self,
        mac: Mac,
        brand: &dyn Brand,
        broadcast: &[Ipv4Addr],
    ) -> Result<Option<IpAddr>> {
        match self {
            Route::Direct => {
                let found = brand
                    .discover(broadcast, Duration::from_secs(3))
                    .await?
                    .into_iter()
                    .find_map(|f| (f.mac == mac).then_some(f.ip));
                if found.is_some() {
                    return Ok(found);
                }
                // Some firmware (Kasa HS103 1.1.x) answers no discovery probe at all, so fall
                // back to this host's ARP cache, which knows the plug if anything here has
                // talked to it recently.
                let found = local_neighbours().await.and_then(|t| find_ip(&t, mac));
                tracing::debug!(%mac, ?found, "looked up MAC in the local ARP cache");
                Ok(found)
            }
            Route::Ssh {
                destination,
                lookup,
            } => {
                let command = lookup.as_deref().unwrap_or(DEFAULT_LOOKUP);
                let output = ssh_command(destination)
                    .arg(command)
                    .stdin(Stdio::null())
                    .kill_on_drop(true)
                    .output()
                    .await
                    .map_err(|e| self.error(format!("starting ssh: {e}")))?;
                if !output.status.success() && output.stdout.is_empty() {
                    return Err(self.error(format!(
                        "lookup command failed ({}): {}",
                        output.status,
                        String::from_utf8_lossy(&output.stderr).trim()
                    )));
                }
                let found = find_ip(&String::from_utf8_lossy(&output.stdout), mac);
                tracing::debug!(%destination, %mac, ?found, "looked up MAC");
                Ok(found)
            }
        }
    }

    fn error(&self, message: String) -> Error {
        Error::Route {
            route: self.label().to_owned(),
            message,
        }
    }
}

/// The first IPv4 address on a line that also carries `mac`.
fn find_ip(text: &str, mac: Mac) -> Option<IpAddr> {
    text.lines().filter(|l| mac.appears_in(l)).find_map(|l| {
        l.split_whitespace()
            .find_map(|t| t.trim_matches(['(', ')']).parse::<Ipv4Addr>().ok())
            .map(IpAddr::V4)
    })
}

/// This host's ARP cache as text: `arp -a` on Windows and macOS, `ip neigh` on Linux.
async fn local_neighbours() -> Option<String> {
    let (program, args): (&str, &[&str]) = if cfg!(target_os = "linux") {
        ("ip", &["neigh", "show"])
    } else {
        ("arp", &["-a"])
    };
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn ssh_command(destination: &str) -> Command {
    let mut c = Command::new("ssh");
    // BatchMode: never stop to ask for a password or host-key confirmation; fail instead.
    c.args([
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=10",
        destination,
    ]);
    c
}

/// Where to connect to reach the plug, and the tunnel keeping that address alive.
#[derive(Debug)]
pub struct Endpoint {
    /// The address to connect to: the plug itself, or the local end of a tunnel.
    pub addr: SocketAddr,
    /// The plug's own address, for messages.
    pub target: SocketAddr,
    // `kill_on_drop` stops ssh when this is dropped, the way `Dispose` would in .NET.
    _tunnel: Option<Child>,
}

async fn open_tunnel(destination: &str, host: IpAddr, port: u16) -> Result<Endpoint> {
    let err = |message: String| Error::Route {
        route: destination.to_owned(),
        message,
    };
    // Let the OS pick a free port: fixed ones can collide, and on Windows fall in Hyper-V's
    // excluded ranges. There is a small window between closing this and ssh binding it.
    let local_port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .and_then(|l| l.local_addr())
        .map_err(|e| err(format!("picking a local port: {e}")))?
        .port();
    let target = SocketAddr::new(host, port);
    let forward = format!("127.0.0.1:{local_port}:{}", bracket(target));

    let mut child = Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ExitOnForwardFailure=yes",
            "-o",
            "ConnectTimeout=10",
            "-N",
            "-L",
            &forward,
            destination,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| err(format!("starting ssh: {e}")))?;

    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), local_port);
    let deadline = tokio::time::Instant::now() + TUNNEL_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().map_err(|e| err(e.to_string()))? {
            let mut stderr = String::new();
            if let Some(mut s) = child.stderr.take() {
                let _ = s.read_to_string(&mut stderr).await;
            }
            return Err(err(format!(
                "ssh exited ({status}) before the tunnel was up: {}",
                stderr.trim()
            )));
        }
        // ssh only listens once it has logged in and set up the forward.
        if TcpStream::connect(addr).await.is_ok() {
            tracing::debug!(%destination, %target, %addr, "tunnel up");
            return Ok(Endpoint {
                addr,
                target,
                _tunnel: Some(child),
            });
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(err(format!(
                "tunnel to {target} not up after {}s",
                TUNNEL_TIMEOUT.as_secs()
            )));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn bracket(addr: SocketAddr) -> String {
    match addr {
        SocketAddr::V4(a) => format!("{}:{}", a.ip(), a.port()),
        SocketAddr::V6(a) => format!("[{}]:{}", a.ip(), a.port()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_ip_in_leases_and_neighbours() {
        let mac: Mac = "00:00:5E:00:53:01".parse().unwrap();
        let leases = "\
1764370000 00:00:5e:00:53:02 192.0.2.11 other *
1764370000 00:00:5e:00:53:01 192.0.2.10 plug 01:00:00:5e:00:53:01
";
        assert_eq!(find_ip(leases, mac), Some("192.0.2.10".parse().unwrap()));

        let neigh = "192.0.2.12 dev br-iot lladdr 00:00:5e:00:53:01 REACHABLE\n";
        assert_eq!(find_ip(neigh, mac), Some("192.0.2.12".parse().unwrap()));

        // Windows `arp -a`, with dashes, and macOS, with parentheses and short groups.
        let windows = "  192.0.2.12           00-00-5e-00-53-01     dynamic\n";
        assert_eq!(find_ip(windows, mac), Some("192.0.2.12".parse().unwrap()));
        let macos = "? (192.0.2.13) at 0:0:5e:0:53:1 on en0 ifscope [ethernet]\n";
        assert_eq!(find_ip(macos, mac), Some("192.0.2.13".parse().unwrap()));
        let neigh = "192.0.2.12 dev br-iot lladdr 00:00:5e:00:53:01 REACHABLE\n";
        assert_eq!(find_ip(neigh, mac), Some("192.0.2.12".parse().unwrap()));

        assert_eq!(find_ip("nothing here\n", mac), None);
    }

    #[test]
    fn ipv6_targets_are_bracketed() {
        assert_eq!(
            bracket("[2001:db8::1]:80".parse().unwrap()),
            "[2001:db8::1]:80"
        );
        assert_eq!(bracket("192.0.2.1:80".parse().unwrap()), "192.0.2.1:80");
    }
}
