# plugctl

Switch or power-cycle smart plugs from scripts, CI jobs and Rust: one binary, no Python or .NET at run time. Built for power-cycling hardware under test, where switching the wrong plug, or switching it back on too soon, is the thing to avoid.

TP-Link Kasa plugs come first, including firmware that only accepts KLAP (the encrypted HTTP protocol that needs the TP-Link account login). Kasa bulbs work too, for on, off, state and cycle only: no brightness or colour. So do the outlets of Kasa power strips (HS300, KP303, KP400, HS107), one at a time. Other brands can be added behind the same `Brand` and `Plug` traits.

- Plugs are identified by **MAC**, so a DHCP move cannot make it switch the wrong device: the MAC the plug reports is checked before anything is sent.
- **Protected** plugs refuse `off` and `cycle` without `--allow-protected`, however they are addressed.
- Each plug has a **minimum off time**: `cycle` uses it by default and refuses anything shorter, and an `on` soon after plugctl's own `off` waits out the rest.
- Each plug has a **lock**, so two jobs on one machine never switch it at once, and a test run can hold it throughout.
- Plugs on an isolated network are reached through an **SSH tunnel** on a host that can see them.

## Install

Download the archive for your platform from [Releases](https://github.com/zompinc/plugctl/releases) and put `plugctl` (or `plugctl.exe`) on your `PATH`. There are static Linux builds for x86_64 and aarch64 (which also run on aarch64 OpenWrt routers), Windows x86_64, and macOS on Apple silicon and Intel. `SHA256SUMS` lists each archive's checksum.

On Windows, Chocolatey installs it and puts it on `PATH` (`--pre` while releases are pre-releases; a new version appears once Chocolatey's moderators approve it):

```powershell
choco install plugctl --pre
```

Each archive and image carries a build provenance attestation, which shows that this repository's release workflow built it and from which commit:

```sh
gh attestation verify plugctl-<version>-<target>.tar.gz -R zompinc/plugctl
gh attestation verify oci://ghcr.io/zompinc/plugctl:<version> -R zompinc/plugctl
```

The Windows binary is Authenticode-signed by Zomp Inc.; the macOS binaries are not signed yet. On macOS, a binary downloaded with a browser needs `xattr -d com.apple.quarantine plugctl` before it runs.

### Container

Each release is also an image for linux/amd64 and linux/arm64, `ghcr.io/zompinc/plugctl:<version>` (`latest` follows stable releases only). It keeps the config and the off-time log in `/config`, and takes the login from the environment, since there is no keyring in a container:

```sh
docker run --rm --network host -v ~/.config/plugctl:/config \
  -e KASA_USERNAME -e KASA_PASSWORD \
  ghcr.io/zompinc/plugctl:<version> state bench
```

Plug locks are kept in `/config/locks`, so containers sharing the `/config` volume also share the locks.

- `--network host` is what lets discovery broadcasts and direct connections reach the plugs. It works on a Linux host; Docker Desktop on Windows and macOS runs containers in a VM that may not see the plugs' network, so use an SSH route or the native binary there.
- For [Docker secrets](https://docs.docker.com/engine/swarm/secrets/) or other mounted files, set `PLUGCTL_KASA_USERNAME_FILE` and `PLUGCTL_KASA_PASSWORD_FILE` to their paths instead.
- For an SSH route, mount the keys and `known_hosts` with `-v ~/.ssh:/home/plugctl/.ssh:ro`. The container runs as uid 1000, which must own them, as it usually does for the first user on a Linux host.

## Build

Needs Rust; the exact toolchain is pinned in `rust-toolchain.toml`, and `rustup` installs it on first build.

```sh
cargo build --release
# the binary: target/release/plugctl (plugctl.exe on Windows)
```

For a container or a host without an OS keyring, build without it and pass the login through the environment:

```sh
cargo build --release --no-default-features
```

## Use

```sh
plugctl config-path          # where the config is read from
plugctl login                # save the TP-Link account login in the OS keyring
plugctl discover             # find Kasa devices on this network: MAC, IP, model, protocol
plugctl add bench 192.0.2.40 --min-off 8s    # connect, read its MAC, add it to the config
plugctl list                 # every configured plug: on/off, model, MAC, address
plugctl state bench          # one plug; --json for scripts
plugctl on bench
plugctl off bench
plugctl cycle bench          # off for the plug's min_off (or 5 s), then on
plugctl cycle bench --off 20s
plugctl lock bench -- ./run-tests.sh         # no other job switches bench until this ends
plugctl wait bench --above 2W --for 5s       # on plugs with a power meter: wait for the load to draw
plugctl cycle strip#2        # one outlet of a power strip
```

A plug can be named by its config name, its MAC, or an IP address. `--via <route>` sends a request through a configured route (or a raw SSH destination). A plug given by IP still gets the rules of whichever configured plug has its MAC.

Exit status is 0 on success and 1 on any failure, with the reason on stderr. `cycle` retries switching back on with a fresh connection, and says plainly if the plug was left off.

`min_off` holds for a separate `off` and `on` too: plugctl records when it switches a plug off (`plugctl/off-times.json` in the user's local data directory, or wherever `PLUGCTL_OFF_LOG` points), and an `on` within `min_off` of that waits out the rest first. A plug switched off by the app or its button has no record, and is not waited on.

### Power strips

`plugctl state <strip>` lists the outlets. Each outlet is switched on its own, as `<strip>#N` with N counting from 1 as the Kasa app numbers them (`<mac>#N` and `<ip>#N` work too); `on`, `off` and `cycle` refuse the whole strip, so a slip cannot cut every outlet at once. Each outlet has its own lock, `min_off` record and, on an HS300, power reading, so jobs on different outlets do not wait on each other.

An outlet takes the strip entry's rules (route, `min_off`, `protected`) unless it has an entry of its own, with the strip's MAC and `outlet = N`, which `plugctl add <name> <ip> --outlet N` writes. Its own entry also names it: `plugctl cycle pi` rather than `plugctl cycle strip#1`.

### Power

On devices with a power meter (Kasa KP115, KP125 and HS110 plugs, HS300 strip outlets, and Kasa bulbs such as the KL125), `state` shows the draw in watts (`power_w` in `--json`). `plugctl wait <plug> --above 2W` waits until it is over that, which after a `cycle` tells a load that came back up from one that did not; `--below` waits for it to go idle. `--for 5s` makes the level hold that long without a break, so a spike at power-on does not count, and `--timeout` (60 s by default) bounds the wait, after which it exits 1 with the last reading. A plug without a meter fails at once.

### Locks

`on`, `off` and `cycle` take the plug's lock first. When another job holds it, they fail at once with who holds it and since when, or wait for it with `--wait-lock 5m`. `plugctl lock <plug> -- <command>` holds it while the command runs, for a test run that cycles the plug and then needs it left alone; plugctl calls inside the command switch the plug as usual, and `lock` exits with the command's status. Name the holder with `--holder` or `PLUGCTL_HOLDER`; it defaults to the process ID and host.

The lock is the operating system's file lock on a file in `plugctl/locks` in the user's local data directory (or `PLUGCTL_LOCK_DIR`), so it is released when the process ends, even if it crashes. It covers jobs on one machine, run as users who share that directory: two machines switching the same plug do not see each other's locks.

## Config

A TOML file in the user's config directory (`%APPDATA%\plugctl\config.toml` on Windows, `~/.config/plugctl/config.toml` on Linux), or wherever `--config` or `PLUGCTL_CONFIG` points. See [docs/config.example.toml](docs/config.example.toml):

```toml
[routes.iot]
ssh = "user@router.example"

[[plugs]]
name = "bench"
mac = "00:00:5E:00:53:01"
route = "iot"
min_off = "8s"

[[plugs]]
name = "printer"
mac = "00:00:5E:00:53:02"
route = "iot"
min_off = "30s"
protected = true
```

`plugctl add <name> <ip>` writes an entry for you (add `--via <route>`, `--min-off` and `--protected` as needed), appending to the file so its comments stay.

`host` is an optional address to try first. Without it, or when it answers with another MAC, plugctl looks the MAC up: through an SSH route it reads the DHCP leases and neighbour table on that host (override with `lookup`); directly, it sends a Kasa discovery broadcast and then checks this host's ARP cache.

### Discovery

`plugctl discover` sends both Kasa probes: the legacy one on UDP 9999 and the current one on 20002, which KLAP devices answer. Two things can hide devices from it:

- **Firmware that does not answer.** Kasa HS103 on firmware 1.1.x answers neither probe. Find its IP in your router or the Kasa app and use `plugctl add`. A configured plug like this is still found by MAC through the ARP cache or the router's leases.
- **A firewall on the host.** Replies to a broadcast come from each device's own address, so connection tracking does not match them and a host firewall that drops unsolicited input drops them too. On a host with several networks (a router), also pass that network's broadcast address, such as `--broadcast 192.0.2.255`, or set `broadcast = ["192.0.2.255"]` at the top of the config. On OpenWrt, a rule accepting UDP from source ports 9999 and 20002 on that zone lets the replies in.

## Login

Tried in this order:

1. `PLUGCTL_KASA_USERNAME` and `PLUGCTL_KASA_PASSWORD`, or `PLUGCTL_KASA_USERNAME_FILE` and `PLUGCTL_KASA_PASSWORD_FILE` naming files that hold them (Docker and Kubernetes secrets).
1. python-kasa's `KASA_USERNAME` and `KASA_PASSWORD`.
1. The OS keyring entry `plugctl` / `kasa` that `plugctl login` writes: Windows Credential Manager, macOS Keychain, or the Secret Service on Linux desktops. `plugctl logout` removes it.

## Isolated networks

When the plugs sit on a network this machine cannot route to (an IoT VLAN, say), give them a route with an SSH destination that can. Each command opens `ssh -N -L` to the plug's port for as long as it runs, so the SSH host needs nothing installed, but it must accept key authentication without a prompt (`BatchMode=yes`). The system `ssh` client is used, so `~/.ssh/config` aliases and keys work as usual.

The other option is to run plugctl on a host that is on that network, such as the router itself, and call it there over SSH. The static aarch64 Linux build runs on aarch64 OpenWrt routers (tested on one). Pass the login through the environment or the `_FILE` variables, since a router has no keyring.

## Library

The CLI is a thin layer over the `plugctl` crate in `crates/plugctl`:

```rust
use plugctl::{Config, Controller, CycleOptions};

let config = Config::load(&Config::default_path().unwrap())?;
let mut plug = Controller::new(config).connect("bench", None).await?;
println!("{} is {}", plug.name, if plug.info.on { "on" } else { "off" });
plug.cycle(CycleOptions::default()).await?;
```

A new brand implements `Brand` (connect, discover, port) and `Plug` (info, set on/off), and is added to `brand_by_name`, or passed in through `Controller::with_brands`.

## Development

```sh
pnpm install                 # the pre-commit hook: Prettier, final newlines, cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test
```

Tests that need a real plug are opt-in; see [docs/manual-tests.md](docs/manual-tests.md).

## License

[MIT](LICENSE), copyright Zomp Inc.
