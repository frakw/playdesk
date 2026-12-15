# sshdesk

[繁體中文](README.zh-TW.md)

**Let an AI agent drive, inspect, build, and verify native apps across remote machines — over plain SSH, text-first instead of screenshots, with an optional cross-platform build & device-lab control plane.**

[![CI](https://github.com/frakw/sshdesk/actions/workflows/ci.yml/badge.svg)](https://github.com/frakw/sshdesk/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

> Status: early prototype (`0.1.x`). Interfaces and protocols may evolve.

---

## Why sshdesk?

AI coding agents can iterate rapidly on web apps because tools like Playwright expose structured DOM trees and deterministic clicks. Native desktop and mobile apps rarely have such a fast feedback loop: screenshot-driven "computer use" is slow, token-heavy, guesses pixel coordinates, and requires a visible desktop.

**sshdesk** brings a text-first, deterministic loop to native apps:

```text
$ sshdesk tree --window "Demo"
[1] window "Demo" 1280x800
[4]   list "Inbox" 20 items, showing 1-9
[7]     item "Weekly report"  selected
[9]   button "Compose"
[12]  edit "Search" value=""
$ sshdesk click 9
ok: invoked button "Compose" (UIA Invoke)
$ sshdesk type 12 "Quarterly report"
ok
$ sshdesk metrics
frames: 118 in 2.0s  p50 4.1ms  p95 7.9ms  dropped 0
gpu: NVIDIA RTX 3060 (driver 560.94)  dedicated 182 MB  engine 3D 6%
process: cpu 2.1%  working set 143 MB
```

---

## Architecture

This workspace contains three tightly-coupled building blocks:

```text
                        ┌──────────────────────────────────────────────┐
                        │               sshdesk (CLI / MCP)            │
                        └──────────────────────┬───────────────────────┘
                                               │ plain SSH
                                               ▼
                         sshdesk bridge ──local pipe──▶ sshdesk host
                                                          ├─ Windows UI Automation + DXGI/PDH metrics
                                                          ├─ Linux AT-SPI + /proc metrics
                                                          └─ Screenshot verification (`sshdesk shot`)

                        ┌──────────────────────────────────────────────┐
                        │        sshdesk-hub (Web Control Plane)       │
                        │   Live SSE Dashboard · Artifacts · Shots     │
                        └──────┬───────────────────────┬───────────────┘
                               │                       │ reverse HTTPS/HTTP + Bearer token
                ┌──────────────┴──────────────┐        ├──────────────▶ macOS Worker (macOS / iOS)
                ▼                             ▼        └──────────────▶ Windows Worker (MSVC / .exe)
       lab/linux (Docker)            lab/android (KVM)
    Xvfb + D-Bus + AT-SPI         Android Emulator + UIA
```

### Components

| Component | Path | Description |
| --- | --- | --- |
| **`sshdesk`** | [`crates/sshdesk`](crates/sshdesk) | CLI, desktop session `host` (Windows UIA / Linux AT-SPI), SSH `bridge`, and stdio `mcp` server |
| **`sshdesk-hub`** | [`crates/sshdesk-hub`](crates/sshdesk-hub) | Lightweight Rust (`axum`) web dashboard & build/test orchestrator with SSE log streaming, artifact SHA-256 registry, screenshot gallery, and reverse-connecting macOS/Windows workers |
| **`lab/linux`** | [`lab/linux`](lab/linux) | Headless Linux desktop container (`Xvfb` + `D-Bus` + `AT-SPI`) for deterministic CI / agent UI testing |
| **`lab/android`** | [`lab/android`](lab/android) | Headless KVM Android emulator setup and text-first `uiautomator` driver prototype (`ui.py`) |

---

## Design Principles

- **Text first**: compact accessibility trees with stable IDs; pass `--json` for machine-readable output.
- **Semantic actions first**: prefer OS accessibility patterns (`Invoke`, `SetValue`, `Toggle`, `Scroll`) over synthetic mouse clicks; fall back to input injection only when needed.
- **Screenshots for verification**: `sshdesk shot` captures windows or cropped elements when visual confirmation is needed, not for every click.
- **Zero open ports on desktop hosts**: `sshdesk host` listens only on a per-user local pipe/socket guarded by a random token; remote access rides over your existing SSH configuration.
- **Reverse-connecting build workers**: remote macOS and Windows workers connect *outward* to `sshdesk-hub` with a per-instance Bearer token and enforce a strict target allowlist.

---

## Platform Support

| Capability | Windows | Linux | Android (`lab/android`) | macOS / iOS (`sshdesk-hub`) |
| --- | --- | --- | --- | --- |
| Accessibility tree & actions | UI Automation | AT-SPI (`tree`, `invoke`, `type`, `focus`, `wait`) | `uiautomator` (`tree`, `tap`, `tapclass`, `wait`, `scrolltap`) | AX driver planned |
| Input / Capture | `SendInput`, `PrintWindow` | Planned (XTest / portals) | `adb input`, `screencap` | `simctl io screenshot` |
| Process / GPU Metrics | DXGI + PDH + ToolHelp | `/proc` | `adb shell dumpsys` (planned) | `sysctl`, `vm_stat`, `pmset` |
| Remote Build Worker | `win-worker.ps1` | Local runner / Docker | Local runner / KVM | `mac-worker.py` (`.dmg`, iOS Simulator, `.ipa`) |

---

## Quick Start

### 1. Build from source

Requires Rust 1.90+ (Edition 2024):

```bash
git clone https://github.com/frakw/sshdesk.git
cd sshdesk
cargo build --release --workspace
```

This produces:
- `target/release/sshdesk` (CLI, host, bridge, and MCP server)
- `target/release/sshdesk-hub` (web dashboard & worker hub)

### 2. Drive a remote Windows or Linux desktop over SSH

On the target machine (inside the interactive desktop session):

```bash
sshdesk host
```

From your workstation or AI agent machine:

```bash
sshdesk --ssh my-win-box windows
sshdesk --ssh my-win-box tree --window "Notepad"
sshdesk --ssh my-win-box click 4
sshdesk --ssh my-win-box shot --window "Notepad" --out shot.png
```

### 3. Use as an MCP Server (Claude Desktop, Cursor, Antigravity, etc.)

```json
{
  "mcpServers": {
    "sshdesk": {
      "command": "sshdesk",
      "args": ["mcp", "--ssh", "my-win-box"]
    }
  }
}
```

Omit `--ssh <host>` to connect to a local `sshdesk host`.

### 4. Run the Headless Linux Lab

```bash
docker build -t sshdesk-lab-linux lab/linux
docker run --rm \
  -v "$PWD/target/release/sshdesk:/opt/sshdesk:ro" \
  -v "$PWD/lab/linux/run.sh:/run.sh:ro" \
  sshdesk-lab-linux /run.sh "gtk3-widget-factory & sleep 3; /opt/sshdesk windows"
```

### 5. Run the Headless Android Lab (Linux with KVM)

```bash
sh lab/android/setup.sh
sh lab/android/emu.sh
python3 lab/android/ui.py tree
python3 lab/android/ui.py tap "Settings"
```

### 6. Start `sshdesk-hub` (Cross-Platform Web Dashboard + Remote Workers)

Copy the example config and customize your project and targets:

```bash
cp crates/sshdesk-hub/sshdesk-hub.example.toml sshdesk-hub.toml
SSHDESK_HUB_CONFIG=sshdesk-hub.toml ./target/release/sshdesk-hub
```

Open `http://<hub-ip>:8080` in your browser, then click **+ Pair Remote Worker** to copy the one-line pairing command for:
- **macOS** (Apple Silicon / Intel, foreground or `LaunchAgent` background daemon — supports `.dmg`, iOS Simulator + auto screenshot, and `.ipa`)
- **Windows** (PowerShell worker — builds native MSVC `.exe` binaries and uploads artifacts)

Environment overrides:
- `SSHDESK_HUB_CONFIG` — path to TOML config (default `./sshdesk-hub.toml`)
- `SSHDESK_HUB_BIND` — listen address (default `0.0.0.0:8080`)
- `SSHDESK_HUB_REPO` — repository directory to snapshot for workers (default `.`)
- `SSHDESK_HUB_DATA` — directory for `token.txt`, `jobs.json`, logs, artifacts, screenshots (default `./data`)
- `SSHDESK_HUB_SCRIPTS` — directory containing local `build-<target>.sh` scripts (default `./scripts`)

---

## Security

Please read [SECURITY.md](SECURITY.md) before exposing `sshdesk-hub` beyond a private LAN or VPN (e.g., Tailscale/WireGuard). By design:
- `sshdesk host` never binds a TCP port.
- `sshdesk-hub` generates a random 192-bit Bearer token in `<data_dir>/token.txt` (`0600`) for all worker APIs.
- Remote workers only execute explicitly allowlisted target names, never arbitrary shell commands sent over the network.

---

## Contributing

Contributions are welcome! See [CONTRIBUTING.md](CONTRIBUTING.md) for local testing, clippy checks, and PR guidelines.

## License

Dual-licensed under either of:
- [MIT License](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)

at your option.
