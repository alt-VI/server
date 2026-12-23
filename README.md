# alt-VI Server

Dedicated VI:MP server for alt:VI multiplayer. A standalone, Linux-native Rust server that binds UDP
ports and listens for players, built to run on a small VPS.

## What it is

`vimp-server` is the dedicated server side of VI:MP (protocol 2). It handles players, culling, snapshots,
and the Lua/JS/C# script hosts. It is **std only, single-threaded, no game** — it runs on the host's PC or
on a VPS, and listens on a UDP port that game clients connect to.

It is split out of the alt-VI Launcher into its own project so the launcher stays a client tool and the
server can be deployed independently (for example on a small Linux VPS).

## Build

See [AGENTS.md](AGENTS.md) for the full build and cross-compile guide.

Quick build for Linux x86_64:

```bash
source $HOME/.cargo/env
export PATH="$HOME/.cargo/bin:/usr/lib/llvm-21/bin:$PATH"
export CARGO_BUILD_JOBS=4
export CARGO_PROFILE_RELEASE_LTO=thin
export CARGO_INCREMENTAL=0

cargo build --release --jobs 4
# Output: altvi-server-src/target/release/vimp-server
```

## Run

```bash
# Listen on localhost only (default)
./vimp-server --bind 127.0.0.1:7788

# Listen on all interfaces so players from other PCs can join (open UDP 7788 in the firewall)
./vimp-server --bind 0.0.0.0:7788 --name "My alt-VI Server" --max 32

# With a FiveM-style server.cfg
./vimp-server --cfg server.cfg --bind 0.0.0.0:7788
```

Copy `server.cfg.example` to `server.cfg`, edit it, and start with `--cfg server.cfg`. The first
`endpoint_add_udp` in the cfg sets the listen address (the `--bind` flag wins over it).

## Ports

The server listens on one UDP port (default `7788`). TCP on the same port serves server info. Open that
UDP port in the firewall / VPS port allocations for players to connect.

## Repository

- Server: https://github.com/alt-VI/server (this repo, `main` branch)
- Launcher: https://github.com/alt-VI/launcher (`develop` branch)

## License

GPL-3.0-or-later. See `LICENSE`.
