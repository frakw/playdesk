# sshdesk

[繁體中文](README.zh-TW.md)

**Let an AI agent drive, inspect, measure, and verify native apps across Windows, Linux, macOS, and Android — over plain SSH or ADB, text-first instead of screenshots, with an optional cross-platform build & side-by-side device-lab control plane.**

[![CI](https://github.com/frakw/sshdesk/actions/workflows/ci.yml/badge.svg)](https://github.com/frakw/sshdesk/actions/workflows/ci.yml)
[![Release](https://github.com/frakw/sshdesk/actions/workflows/release.yml/badge.svg)](https://github.com/frakw/sshdesk/releases)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

> Status: early prototype (`0.1.x`). Interfaces and protocols may evolve.

---

## Why sshdesk?

AI coding agents iterate fast on web apps because tools like Playwright expose structured DOM trees and deterministic clicks. Native desktop and mobile apps rarely have that loop: screenshot-driven "computer use" is slow, token-heavy, guesses pixel coordinates, and needs a visible screen.

**sshdesk** brings a unified, text-first loop across **Windows, Linux, macOS, and Android**:

```text
$ sshdesk --ssh my-win-box tree --window "Demo"
[1] window "Demo" 1280x800
[4]   list "Inbox" 20 items, showing 1-9
[7]     item "Weekly report"  selected
[9]   button "Compose"
[12]  edit "Search" value=""
$ sshdesk --ssh my-win-box invoke 9
{"ok":"invoked"}
$ sshdesk --adb tree
[1] button "Login" #btn_login
[2] edittext "Username" focused
$ sshdesk metrics --app demo
frames: 600 in 10.0s  fps 60.0  p50 5.0ms  p95 5.0ms  p99 19.0ms  dropped 15
input->frame: p50 8.0ms  p95 8.0ms  (30 samples)
```

---

## Workspace Crates & Architecture

```text
  AI Agent / CLI ──▶ sshdesk (CLI / MCP stdio server)
                       ├─ --ssh <host>  ──▶ sshdesk bridge ──local pipe──▶ sshdesk host
                       │                                                     ├─ Windows (UI Automation + DXGI/PDH)
                       │                                                     ├─ Linux   (AT-SPI + X11 shot/input + /proc)
                       │                                                     └─ macOS   (Accessibility + screencapture)
                       ├─ --adb         ──▶ Native Android driver (uiautomator + adb input/screencap)
                       └─ metrics / app ──▶ sshdesk-probe (in-app FPS, p95 frame time, custom UI tree, named actions)

  sshdesk-hub (Web Control Plane · SSE Dashboard · Side-by-Side Comparison Matrix)
                       ├─ Local Linux / Docker / Android KVM runners
                       ├─ Reverse-connecting macOS Worker (.dmg, iOS Simulator + shot, .ipa)
                       └─ Reverse-connecting Windows Worker (MSVC .exe)
```

| Component | Path | Description |
| --- | --- | --- |
| **`sshdesk`** | [`crates/sshdesk`](crates/sshdesk) | Unified CLI, desktop/Android `host`, SSH `bridge`, and stdio `mcp` server |
| **`sshdesk-probe`** | [`crates/sshdesk-probe`](crates/sshdesk-probe) | Embeddable Rust crate for self-drawn GPU apps (GPUI, egui, Skia): live FPS/p95/p99 frame timing, input-to-frame latency, custom semantic nodes, and named actions |
| **`sshdesk-hub`** | [`crates/sshdesk-hub`](crates/sshdesk-hub) | Lightweight `axum` web dashboard with SSE log streaming, 1-click Matrix Run, side-by-side platform screenshot & FPS comparison, and reverse-connecting macOS/Windows workers |
| **`lab/linux`** | [`lab/linux`](lab/linux) | Headless Linux desktop container (`Xvfb` + `D-Bus` + `AT-SPI`) |
| **`lab/android`** | [`lab/android`](lab/android) | Headless KVM Android emulator setup scripts |

---

## Platform Matrix

| Capability | Windows | Linux | macOS | Android (`--adb`) |
| --- | --- | --- | --- | --- |
| Accessibility tree & wait | UI Automation | AT-SPI | Accessibility (System Events) | `uiautomator` XML |
| Semantic actions & input | UIA Invoke/SetValue + SendInput | AT-SPI + `xdotool` | CGEvent + System Events | `adb shell input` |
| Verification screenshot | `PrintWindow` (PNG / inline MCP) | `import` / `scrot` | `screencapture` | `adb exec-out screencap` |
| Process / GPU metrics | DXGI + PDH + ToolHelp | `/proc` + `lspci` | `ps` + `system_profiler` | `dumpsys meminfo` |
| In-app frame probe | `sshdesk-probe` | `sshdesk-probe` | `sshdesk-probe` | — |

---

## Quick Start

### 1. Install or build from source

Download prebuilt binaries from [GitHub Releases](https://github.com/frakw/sshdesk/releases) (Linux, Windows, macOS Apple Silicon), or build from source (Rust 1.90+):

```bash
git clone https://github.com/frakw/sshdesk.git
cd sshdesk
cargo build --release --workspace
```

### 2. Drive Windows, Linux, macOS, or Android with the same CLI

```bash
# Start host inside the target desktop session (Windows / Linux / macOS)
sshdesk host

# Drive remotely over SSH
sshdesk --ssh my-box windows
sshdesk --ssh my-box tree --window "Notes"
sshdesk --ssh my-box invoke 4
sshdesk --ssh my-box shot --out shot.png

# Drive an Android emulator or device directly
sshdesk --adb tree
sshdesk --adb click 2
sshdesk --adb type "hello"
sshdesk --adb shot --out android.png
```

### 3. Connect as an MCP Server (Claude Desktop, Cursor, Antigravity, etc.)

```json
{
  "mcpServers": {
    "sshdesk-win": {
      "command": "sshdesk",
      "args": ["mcp", "--ssh", "my-win-box"]
    },
    "sshdesk-android": {
      "command": "sshdesk",
      "args": ["mcp", "--adb"]
    }
  }
}
```

### 4. Embed `sshdesk-probe` in self-drawn GPU apps (GPUI, egui, etc.)

```rust
use sshdesk_probe::{Probe, ProbeNode};
use serde_json::json;

let probe = Probe::start("my-app")?;
probe.record_frame(frame_duration);
probe.register_action("open_settings", |_| Ok(json!({ "ok": true })));
```

Then query from CLI or MCP (`probe_metrics`, `probe_tree`, `probe_action`):

```bash
cargo run -p sshdesk-probe --example demo_app
# In another terminal:
sshdesk metrics --app demo
sshdesk app --app demo tree
sshdesk app --app demo action --name navigate --args '{"route":"/settings"}'
```

### 5. Start `sshdesk-hub` (Build Matrix & Side-by-Side Comparison)

```bash
cp crates/sshdesk-hub/sshdesk-hub.example.toml sshdesk-hub.toml
SSHDESK_HUB_CONFIG=sshdesk-hub.toml ./target/release/sshdesk-hub
```

Open `http://<hub-ip>:8080`, click **+ Pair Remote Worker** to attach macOS and Windows machines, and click **▶ Run All Online Platforms** to build and compare screenshots, FPS/p95 metrics, and accessibility tree snapshots side-by-side.

Workers and scripts can attach structured performance & UI tree metrics to any job via:

```bash
curl -X POST -H "Authorization: Bearer $HUB_TOKEN" -H "Content-Type: application/json" \
  -d '{"fps":60.0,"p95_ms":6.2,"dropped":0,"mem_mb":128.5,"tree_snapshot":"[1] window \"Demo\""}' \
  "http://127.0.0.1:${HUB_PORT}/api/worker/jobs/${HUB_JOB_ID}/metrics"
```

---

## Security & Contributing

- Read [SECURITY.md](SECURITY.md) before exposing `sshdesk-hub` beyond a private LAN or VPN.
- Contributions are welcome! See [CONTRIBUTING.md](CONTRIBUTING.md).
- Dual-licensed under [MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE).
