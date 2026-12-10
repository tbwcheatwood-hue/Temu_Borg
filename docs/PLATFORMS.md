# Platform support

What the daemon needs, what was verified on this checkout, and what was not.
`PASS` means a command ran here. `NOT RUN` means no runner for that platform was
available in this session; it is not a claim that it works.

| Platform | Install | Launch | Startup smoke | Verified today |
| --- | --- | --- | --- | --- |
| Ubuntu Linux (systemd user) | `services/install.sh --user --build` | `systemctl --user status lm-swarm` | `scripts/smoke-daemon.sh` | PASS (install, launch, smoke) |
| Ubuntu Linux (systemd system) | `sudo services/install.sh --build` | `sudo systemctl status lm-swarm` | `scripts/smoke-daemon.sh` | NOT RUN (needs root) |
| Windows 11 (WinSW service) | `services/windows/install-lm-swarm.ps1` | Services panel / `sc query lm-swarm` | native `cargo build` in CI | NOT RUN (no Windows host) |
| macOS (launchd) | `services/install.sh --build` | `launchctl print system/io.lmswarm.node` | `scripts/smoke-daemon.sh` | NOT RUN (no macOS host) |

## Prerequisites

- **All platforms**: Rust stable (edition 2024 toolchain), a local LM Studio or
  Ollama backend for inference, and a free loopback port (default `8080`).
- **Linux**: systemd. The `--user` install keeps the config beside the checkout
  and can use the user's `lms` CLI; the system install uses `/etc/lm-swarm`.
- **Windows 11**: Rust MSVC toolchain plus the Windows SDK/Visual Studio Build
  Tools (`cargo build` links `sqlite3` through `rusqlite`'s bundled build).
  WinSW (`winsw.exe`) is required only by the service installer. The daemon
  itself has no WebView or GPU runtime dependency. `icacls` restricts the
  config file.
- **macOS**: Xcode command-line tools (linker). The installer writes a launchd
  daemon plist and runs as the unprivileged `lm-swarm` user.
- **Tailscale** (optional): only needed for cross-machine discovery by IP.
  Discovery never implies trust; a peer must still be approved.

## Windows build note

The Windows CI job failed before compiling this crate. The cause was a tracked
`.cargo/config.toml` that pinned `linker = "C:/Users/tbwch/AppData/Local/Temp/rust-lld-link/lld-link.exe"`
and two machine-specific Windows SDK paths. That file was removed, so the
runner now uses the MSVC linker that ships with Visual Studio Build Tools.

The Windows job runs `cargo check --workspace` and `cargo build --workspace`
and is required; there is no `continue-on-error`. No Windows host was available
here, so the fix is proven only by the resulting CI run (NOT RUN in this
session). A local cross-check with `--target x86_64-pc-windows-msvc` is still
blocked by the missing MSVC C toolchain (`lib.exe`), because `libsqlite3-sys`
compiles bundled SQLite. That is a toolchain gap, not a Rust source error.

## Live checks (labeled separately)

These need real services and are **NOT RUN** here:

- **LM Studio**: `/health` shows `inference_backend.status = online` and the
  loaded model list; run a chat completion through the gateway.
- **Ollama**: same check with `--inference-url http://127.0.0.1:11434/v1`.
- **Real GPU**: VRAM guard, loaded-model lock and thermal penalties need a
  physical NVIDIA card; the benchmark script labels these results LIVE.

Fixture results (`scripts/bench-modes.py --selftest`) are labeled FIXTURE and are
not hardware measurements.

## Smoke test

```sh
scripts/smoke-daemon.sh            # builds target/debug if needed
BINARY=/path/to/lm-swarm scripts/smoke-daemon.sh
```

It creates a temporary config and data directory, binds `127.0.0.1` on a free
port, turns discovery off, waits for `GET /health` = 200, follows `/` to a 200,
then stops the process and deletes the directory. It never touches the user's
service, config or data.

## Packaging

```sh
scripts/package-release.sh                  # dist/lm-swarm-<version>-<os>-<arch>.tar.gz
DIST_DIR=/tmp/out scripts/package-release.sh
```

The archive contains the release binary, a config template with fresh keys,
README, LICENSE, platform notes, systemd units and the built frontend when
present, plus a `.sha256` checksum. Nothing is uploaded.
