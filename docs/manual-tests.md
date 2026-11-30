# Manual tests

These need a real plug, so CI does not run them. Run them after changing the Kasa transport, the routes or the controller.

## Setup

1. Write a config with the plug in it (see [config.example.toml](config.example.toml)) and save a login with `plugctl login`, or set `PLUGCTL_KASA_USERNAME` and `PLUGCTL_KASA_PASSWORD`.
1. Pick a plug whose load can lose power safely. Ask whoever is using that load first.

## Read-only

1. `plugctl list` shows every configured plug with its state, model and MAC.
1. Remove `host` from a plug behind an SSH route; `plugctl state <name> -v` logs `looked up MAC ... found=Some(...)` and still reaches it.
1. `plugctl state <ip> --via <route> --json` shows the configured name and `protected` for that plug's MAC.
1. Compare with python-kasa: `uvx --from python-kasa kasa --host <ip> --device-family IOT.SMARTPLUGSWITCH --encrypt-type KLAP --login-version 2 state` agrees on the state.
1. For a bulb, `plugctl state <bulb>` agrees with python-kasa's `--device-family IOT.SMARTBULB` on/off, both while it is on and while it is off.

The opt-in test does the first check from Rust:

```sh
PLUGCTL_TEST_PLUG=<name> cargo test --test real_plug
```

## Discovery and adding

1. `plugctl discover` (with `--broadcast <subnet broadcast>` on a multi-homed host) lists Kasa devices with the right MAC, model and protocol. Expect HS103 on firmware 1.1.x to be missing: it answers no probe.
1. `plugctl discover --broadcast <device ip>` probes one device directly, which gets past host firewalls that drop broadcast replies.
1. With a scratch config (`PLUGCTL_CONFIG`), `plugctl add <name> <ip>` appends an entry with the plug's MAC; adding the same name or MAC again is refused, as is `--via` with a route the config lacks.
1. Remove `host` from a direct plug: `plugctl state <name> -v` logs the ARP-cache lookup and still reaches it.

## Container

After changing the Dockerfile or the image job, with an image built from the release binaries (the workflow's Unpack step shows the layout):

1. `docker run --rm <image> --version` prints the release version, and `config-path` prints `/config/config.toml`.
1. With a config and login files mounted at `/config`, `docker run --rm --network host ... state <name>` reaches a plug directly on a Linux host.
1. With keys and `known_hosts` in `/home/plugctl/.ssh`, `state <name>` reaches a plug behind an SSH route.

## Locks

With a scratch `PLUGCTL_LOCK_DIR`, on a plug that is already on (so `on` switches nothing):

1. `plugctl lock <name> --holder test -- plugctl on <name>` succeeds: the call inside the lock switches as usual.
1. `plugctl lock <name> -- sh -c 'exit 7'` exits with 7.
1. While `plugctl lock <name> --holder test -- sleep 10` runs, `plugctl on <name>` fails with "is locked by test since", and `plugctl on <name> --wait-lock 30s` waits for it, then succeeds.
1. `state --json` has `on_since` while the plug is on.

## Power

On a device with a power meter:

1. `plugctl state <name>` shows watts, and `--json` has `power_w`; on a plug without one, neither appears and `plugctl wait <name> --above 1W` fails with "has no power meter".
1. With the load off or idle, `plugctl wait <name> --below 1W --for 2s` succeeds after about 2 s, and `--above 1W --timeout 3s` fails with the last reading.
1. After `plugctl cycle <name>`, `plugctl wait <name> --above <idle draw> --for 5s` succeeds once the load is up.

## Power strips

On a Kasa power strip in the config as `<strip>`:

1. `plugctl state <strip>` lists every outlet with its name from the app, and `--json` has `outlets`.
1. `plugctl state <strip>#2` shows outlet 2 alone, and `<strip>#9` fails with "has N outlets".
1. `plugctl off <strip>` fails with "is a power strip" and switches nothing.
1. `plugctl cycle <strip>#2` switches outlet 2 alone; the others stay as they were.
1. While `plugctl lock <strip>#2 --holder test -- sleep 10` runs, `plugctl on <strip>#1` succeeds and `plugctl on <strip>#2` fails with "is locked by test".
1. On an HS300, `plugctl state <strip>#2` shows that outlet's watts.
1. `plugctl state <plug>#1` on a plug that is not a strip fails with "is not a power strip".

## Refusals (nothing is switched)

1. `plugctl off <protected>` and `plugctl cycle <protected>` fail with "is protected" and print nothing else first.
1. `plugctl cycle <name> --off 1s` on a plug with a longer `min_off` fails with "must stay off at least".

## Switching

1. `plugctl cycle <name>` prints the off time, and the plug comes back on after it; python-kasa reports the new on time.
1. `plugctl off <name>`, then `plugctl on <name>` straight away: `on` prints that it is waiting out `min_off`, and python-kasa's "on since" is at least `min_off` after the off.
1. On a bulb, `plugctl off <bulb>` and `plugctl on <bulb>` switch it at once, with no fade, and it comes back at the brightness and colour it had.

The opt-in test cycles the plug:

```sh
PLUGCTL_TEST_PLUG=<name> PLUGCTL_TEST_SWITCH=1 cargo test --test real_plug
```
