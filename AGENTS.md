# alt-VI Server - Build Guide

Cross-compile and native build instructions for the alt-VI dedicated server (`vimp-server`).

## Prerequisites

- Rust toolchain with `cargo` and `rustc` (`$HOME/.cargo/bin` on PATH)
- `clang`, `clang-cl`, `lld-link` (e.g. `/usr/lib/llvm-21/bin/`), on PATH
- A C compiler (gcc or clang) — required because the vendored Lua (mlua-sys) and bundled SQLite
  (rusqlite) compile C source
- Node.js + pnpm (only needed if you build the launcher too; not needed for the server alone)

## 1. Build the server for Linux x86_64 (native)

This produces a Linux binary that binds UDP ports and listens — suitable for a small VPS.

```bash
cd altvi-server-src

source "$HOME/.cargo/env" 2>/dev/null || true
export PATH="$HOME/.cargo/bin:/usr/lib/llvm-21/bin:$PATH"
export CARGO_BUILD_JOBS=4
export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=4
export CARGO_PROFILE_RELEASE_LTO=thin
export CARGO_PROFILE_RELEASE_OPT_LEVEL=3
export CARGO_PROFILE_RELEASE_PANIC=abort
export CARGO_INCREMENTAL=0

cargo build --release --target x86_64-unknown-linux-gnu --jobs 4
```

Output: `altvi-server-src/target/x86_64-unknown-linux-gnu/release/vimp-server`

A copy is also kept at the project root: `altvi-server-src/vimp-server`.

Verify it is a Linux x86_64 binary:

```bash
file altvi-server-src/vimp-server
# ELF 64-bit LSB pie executable, x86-64, ... for GNU/Linux 3.2.0, stripped
```

## 2. Run the server

```bash
# localhost only (players on this PC)
./vimp-server --bind 127.0.0.1:7788

# all interfaces — players from other PCs can join (open UDP 7788 in the firewall)
./vimp-server --bind 0.0.0.0:7788 --name "My alt-VI Server" --max 32

# with a FiveM-style server.cfg
cp server.cfg.example server.cfg   # edit as needed
./vimp-server --cfg server.cfg --bind 0.0.0.0:7788
```

The server prints the bind address, tick rate, range and max players on startup, then loops reading UDP
datagrams and sending snapshots. One UDP port (default `7788`) carries the game and voice.

## 3. Cross-compile notes

The server is standard Rust with C dependencies (vendored Lua, SQLite). It builds natively on Linux
without a Windows toolchain. Windows builds of `vimp-server.exe` require `cargo-xwin` plus the Windows
SDK (`rc.exe` for the manifest/VERSIONINFO); see the launcher's AGENTS.md for the cargo-xwin setup.

The `build.rs` embeds Windows resources only on Windows (`CARGO_CFG_TARGET_OS == windows`); on Linux it
is a no-op, so no Windows SDK is needed for a Linux build.

## 4. Repository layout

```
altvi-server-src/
├── Cargo.toml          # workspace: server + proto, patches mlua-sys
├── Cargo.lock          # resolved dependencies (committed)
├── README.md           # this project
├── AGENTS.md           # build guide (this file)
├── .gitignore          # ignores target/, binaries, logs, runtime data
├── LICENSE             # GPL-3.0-or-later
├── server.cfg.example  # example FiveM-style server configuration
├── vimp-server         # built Linux x86_64 binary (copy of target/release/vimp-server)
├── proto/              # VI:MP wire protocol (Rust)
│   ├── Cargo.toml
│   └── src/
├── server/             # vimp-server dedicated server (Rust)
│   ├── Cargo.toml
│   ├── build.rs        # Windows resources (no-op on Linux)
│   └── src/
└── third_party/
    └── mlua-sys/       # vendored CfxLua build (patched dependency)
```

## 5. Testing

```bash
cargo test --release -p vimp-proto -p vimp-server
```

The server's script tests read `server-data/` (a submodule). Initialize it first if you run the full suite:

```bash
git submodule update --init
```

## 6. Release

Push a version change to `main` to cut a release. The server does not ship game files.
