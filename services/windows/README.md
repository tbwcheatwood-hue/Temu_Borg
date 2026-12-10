# Windows 11 service install

Status: **NOT RUN on this checkout.** No Windows host was available in this
session. The Windows CI job only proves `cargo check` and `cargo build` on
`windows-latest`; it does not install or start the service.

## Prerequisites

- Rust stable with the **MSVC** toolchain (`rustup default stable-x86_64-pc-windows-msvc`).
- **Windows SDK / Visual Studio Build Tools** with the C++ workload. The daemon
  links SQLite through `rusqlite`'s bundled build, so `link.exe` and the SDK are
  required.
- [WinSW](https://github.com/winsw/winsw/releases): put `winsw.exe` beside this
  script or pass `-WinswExe`.
- Optional: Tailscale for cross-machine peers. Discovery never implies trust;
  approve a peer in the console before it can run work.

## Install

```powershell
# Local-only bind (recommended first step)
.\install-lm-swarm.ps1 -Loopback -Seed 100.64.0.2:8080

# LAN bind, the installer's default today
.\install-lm-swarm.ps1 -Seed 100.64.0.2:8080
```

The installer writes `lm-swarm.toml` under `C:\ProgramData\lm-swarm`, restricts
it with `icacls`, registers the `lm-swarm` service through WinSW, and restarts
it. The service runs as `NT SERVICE\lm-swarm`, not LocalSystem.

`-Loopback` binds `127.0.0.1:8080` and skips firewall changes. Without it the
gateway binds `0.0.0.0:8080` and the installer adds firewall rules for
Tailscale (`100.64.0.0/10`) and the local subnet.

## Verify

```powershell
.\lm-swarm.exe --config C:\ProgramData\lm-swarm\lm-swarm.toml --data-dir C:\ProgramData\lm-swarm\data
Invoke-WebRequest http://127.0.0.1:8080/health
sc.exe query lm-swarm
```

A native smoke run on Windows is still **NOT RUN**; use the CI `cargo build`
job as the current build proof.
