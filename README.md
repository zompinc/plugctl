# plugctl

Switch smart plugs from the command line or from Rust: one binary, no Python or .NET at run time.

TP-Link Kasa plugs come first, including firmware that only accepts KLAP (the encrypted HTTP protocol that needs the TP-Link account login). Other brands can be added behind the same `Brand` and `Plug` traits.

- Plugs are identified by **MAC**, so a DHCP move cannot make it switch the wrong device: the MAC the plug reports is checked before anything is sent.
- **Protected** plugs refuse `off` and `cycle` without `--allow-protected`, however they are addressed.
- Each plug has a **minimum off time**: `cycle` uses it by default and refuses anything shorter, and an `on` soon after plugctl's own `off` waits out the rest.
- Plugs on an isolated network are reached through an **SSH tunnel** on a host that can see them.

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
plugctl list                 # every configured plug: on/off, model, MAC, address
plugctl state bench          # one plug; --json for scripts
plugctl on bench
plugctl off bench
plugctl cycle bench          # off for the plug's min_off (or 5 s), then on
plugctl cycle bench --off 20s
```

A plug can be named by its config name, its MAC, or an IP address. `--via <route>` sends a request through a configured route (or a raw SSH destination). A plug given by IP still gets the rules of whichever configured plug has its MAC.

Exit status is 0 on success and 1 on any failure, with the reason on stderr. `cycle` retries switching back on with a fresh connection, and says plainly if the plug was left off.

`min_off` holds for a separate `off` and `on` too: plugctl records when it switches a plug off (`plugctl/off-times.json` in the user's local data directory), and an `on` within `min_off` of that waits out the rest first. A plug switched off by the app or its button has no record, and is not waited on.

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

`host` is an optional address to try first. Without it, or when it answers with another MAC, plugctl looks the MAC up: through an SSH route it reads the DHCP leases and neighbour table on that host (override with `lookup`), and directly it sends a Kasa discovery broadcast.

## Login

Tried in this order:

1. `PLUGCTL_KASA_USERNAME` and `PLUGCTL_KASA_PASSWORD`, or `PLUGCTL_KASA_USERNAME_FILE` and `PLUGCTL_KASA_PASSWORD_FILE` naming files that hold them (Docker and Kubernetes secrets).
1. python-kasa's `KASA_USERNAME` and `KASA_PASSWORD`.
1. The OS keyring entry `plugctl` / `kasa` that `plugctl login` writes: Windows Credential Manager, macOS Keychain, or the Secret Service on Linux desktops. `plugctl logout` removes it.

## Isolated networks

When the plugs sit on a network this machine cannot route to (an IoT VLAN, say), give them a route with an SSH destination that can. Each command opens `ssh -N -L` to the plug's port for as long as it runs, so the SSH host needs nothing installed, but it must accept key authentication without a prompt (`BatchMode=yes`). The system `ssh` client is used, so `~/.ssh/config` aliases and keys work as usual.

The other option is to run plugctl on a host that is on that network, such as the router itself, and call it there over SSH. Build it for the host's target (for example `--target aarch64-unknown-linux-musl` with `--no-default-features`) and pass the login through the environment. This mode has not been tried on a router yet.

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
