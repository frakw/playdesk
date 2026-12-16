# <img src="docs/assets/logo.svg" alt="Playdesk" width="32" align="absmiddle" /> playdesk

[Website (playdesk.frakw.work)](https://playdesk.frakw.work) · [繁體中文](README.zh-TW.md)

**Playwright for native apps — let an AI agent drive, inspect, measure, and verify Windows, Linux, macOS, Android, iOS, and Web apps over plain SSH, ADB, and a 6-platform build lab, text-first instead of screenshots.**

[![CI](https://github.com/frakw/playdesk/actions/workflows/ci.yml/badge.svg)](https://github.com/frakw/playdesk/actions/workflows/ci.yml)
[![Release](https://github.com/frakw/playdesk/actions/workflows/release.yml/badge.svg)](https://github.com/frakw/playdesk/releases)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

![Linux](https://img.shields.io/badge/Linux-18181b?style=flat-square&logo=linux&logoColor=white)
![Windows](https://img.shields.io/badge/Windows-18181b?style=flat-square&logo=windows&logoColor=38bdf8)
![macOS](https://img.shields.io/badge/macOS-18181b?style=flat-square&logo=apple&logoColor=white)
![Android](https://img.shields.io/badge/Android-18181b?style=flat-square&logo=android&logoColor=3ddc84)
![iOS](https://img.shields.io/badge/iOS-18181b?style=flat-square&logo=ios&logoColor=white)
![WebAssembly](https://img.shields.io/badge/Web_(WASM)-18181b?style=flat-square&logo=webassembly&logoColor=a78bfa)

<p align="center">
  <img src="docs/assets/demo.gif" alt="Playdesk driving Windows, Android, and live FPS telemetry from CLI and MCP" width="900">
</p>

---

## Platform Capability Matrix

Playdesk separates **native OS UI automation** (`playdesk`), **in-app instrumentation** (`playdesk-probe`), and **cross-platform build & verification orchestration** (`playdesk-hub`):

| Platform | UI Tree & Semantic Actions | Synthetic Input (`click`/`type`/`key`) | Screenshot (`shot`) | Metrics / `playdesk-probe` | `playdesk-hub` Build & Verify |
| --- | --- | --- | --- | --- | --- |
| **Windows** | Yes (UI Automation: `invoke`, `toggle`, `select`, `set_value`) | Yes (`SendInput`) | Yes (PrintWindow / GDI) | Yes (PDH/DXGI + local Probe IPC & HubLogSink) | Yes (remote Windows worker `.exe`) |
| **Linux** | Yes (AT-SPI: `invoke`, `toggle`, `select`, `set_value`, CI E2E verified) | Yes on X11 (`xdotool`; Wayland planned) | Yes on X11 (`import`/`scrot`; Wayland planned) | Yes (`/proc` + local Probe IPC & HubLogSink) | Yes (local runner + Docker Xvfb lab) |
| **macOS** | Yes (Accessibility JXA: `AXPress`, `AXValue` `set_value`) | Yes (CGEvent / System Events) | Yes (`screencapture -l <CGWindowID>` / `-R`) | Yes (`ps` + local Probe IPC & HubLogSink) | Yes (remote macOS worker `.app`/`.dmg`) |
| **Android** | Yes (`uiautomator` XML + persisted CLI node cache) | Yes (`adb input tap` / shell-quoted `text` / `keyevent`) | Yes (`adb exec-out screencap -p`) | `dumpsys meminfo` + `HubLogSink` device log shipping | Yes (local APK + KVM emulator) |
| **iOS** | Not via OS driver (use Simulator / Hub) | Not via OS driver | Simulator screenshot via macOS Hub worker | `HubLogSink` real-device log & panic shipping | Yes (macOS worker: Simulator + `.ipa`) |
| **Web (WASM)** | Use Playwright for DOM | Use Playwright | Sandboxed preview hosted by Hub | Console / Hub build telemetry | Yes (WASM bundle + sandboxed `/web-preview/`) |

---

## Reproducible Benchmarks (Capture & Payload Only)

Measured on Linux (`x86_64`) and headless Windows (`x86_64`) using release builds. Reproduce the local probe measurements yourself with **`./bench/run.sh`**:

```text
Estimated Input Size per Step (small demo window; real UIs scale with node count)
Playdesk Probe (tree, in-app)   █░░░░░░░░░░░░░░░░░░░░░░░░░░░░░    ~52 tok (209 B)
Playdesk Win UIA (zero-config)  ██░░░░░░░░░░░░░░░░░░░░░░░░░░░░    ~92 tok (368 B)
1080p PNG Screenshot (VLM tile) ██████████████████████████████ ~1,600 tok (140 KB)

Local Capture / Transport Latency Only (ms — excludes LLM / VLM inference time)
Playdesk Probe (in-app IPC)     ▏░░░░░░░░░░░░░░░░░░░░░░░░░░░░░    5.5 ms median
Playdesk Win UIA (headless)     ██████████████████████████████  558.0 ms median
```

| Metric / Capability | Playdesk (`playdesk-probe`, requires embedding) | Playdesk (OS UIA / AT-SPI, zero-config) | Screenshot-Based VLM Loop |
| --- | --- | --- | --- |
| **Capture / transport latency** *(no LLM time)* | **5.5 ms** median / **7.0 ms** p95 | **~558 ms** (Win UIA over SSH on headless host) | ~100–400 ms PNG capture (+ VLM vision encoding) |
| **Payload sent to LLM** *(small demo window)* | **209 B** (~52 tokens; scales with nodes) | **368 B** (~92 tokens; scales with nodes) | **140 KB–1.2 MB** PNG (~1,100–2,000+ vision tokens) |
| **Element targeting** | Named actions & custom semantic IDs | OS accessibility IDs (`invoke`, `set_value`) | Pixel coordinate guessing (breaks on DPI/resize) |
| **Headless / locked desktop** | **Works** | **Works** (Win UIA, Linux Xvfb + AT-SPI, KVM Android) | Often fails on disconnected/locked desktop (0 B) |
| **Live FPS & frame timing** | **5.0 ms** median (123 B: FPS, p50/p95/p99, dropped) | CPU/RAM via OS (`proc`, `gpu`) | Cannot measure frame times or memory |
| **Binary size & attack surface** | **~3.7 MB** CLI / **~2.4 MB** Hub · **0 host TCP ports** | Same binary · local per-user pipe over SSH | Heavy runtime stacks + VNC/RDP/HTTP ports |

> **Methodology note**: Capture timings above measure **only** local IPC / UIA inspection time, **not** LLM or VLM model inference time. Token numbers are rough `bytes / 4` estimates on a compact demo window; complex production screens with hundreds of controls produce proportionally larger trees (controllable via `--depth` and `--max`). Vision token estimates follow standard high-detail 1080p image tiling (~1,105–2,000 tokens).

---

## Architecture

<p align="center">
  <img src="docs/assets/architecture.svg" alt="Playdesk cross-platform architecture diagram: AI Agent, SSH/ADB/Probe transport, 6 target OSes, and playdesk-hub build & real-device log feedback loop" width="960">
</p>

```text
  AI Agent / CLI ──▶ playdesk (CLI / MCP stdio server)
                       ├─ --ssh <host>  ──▶ playdesk bridge ──local pipe──▶ playdesk host
                       │                                                     ├─ Windows (UI Automation + SendInput + DXGI/PDH)
                       │                                                     ├─ Linux   (AT-SPI + X11 xdotool/import + /proc; Wayland planned)
                       │                                                     └─ macOS   (Accessibility AXPress/AXValue + screencapture)
                       ├─ --adb         ──▶ Native Android driver (uiautomator + shell-quoted adb input + screencap)
                       └─ metrics / app ──▶ playdesk-probe (desktop local IPC: FPS, p95, UI tree, actions; mobile/desktop HubLogSink)

  playdesk-hub (Web Control Plane · SSE Dashboard · Side-by-Side Comparison Matrix)
                       ├─ Local Linux / Docker / Android KVM runners
                       ├─ Reverse-connecting macOS Worker (.dmg, iOS Simulator + shot, .ipa)
                       └─ Reverse-connecting Windows Worker (MSVC .exe)
```

| Crate / Path | Description |
| --- | --- |
| [`crates/playdesk`](crates/playdesk) | Single static Rust binary: CLI, desktop/Android `host`, SSH `bridge`, and stdio `mcp` server |
| [`crates/playdesk-probe`](crates/playdesk-probe) | Embeddable Rust crate for self-drawn GPU apps (GPUI, egui, Skia): live FPS/p50/p95/p99 frame timing, input latency, custom semantic nodes, and named actions |
| [`crates/playdesk-hub`](crates/playdesk-hub) | Lightweight `axum` web dashboard with SSE log streaming, 1-click Matrix Run, side-by-side platform screenshot & FPS comparison, and reverse-connecting macOS/Windows workers |
| [`lab/linux`](lab/linux) & [`lab/android`](lab/android) | Headless Xvfb + AT-SPI Docker lab and KVM Android emulator setup scripts |

---

## 6-Platform Control Plane (`playdesk-hub`)

`playdesk-hub` is a single 2.4 MB Rust (`axum`) web control plane that turns a Linux box plus your MacBook and Windows PC into a private cross-platform build and verification lab:

- **Authenticated by default**: `playdesk-hub` binds to `127.0.0.1:8080` by default (set `PLAYDESK_HUB_BIND=0.0.0.0:8080` for private LAN/VPN) and protects **all** API, SSE, log, artifact, and preview endpoints with Bearer token or `HttpOnly; SameSite=Strict` session cookies plus CSRF Origin validation.
- **Reverse-connecting workers**: macOS and Windows nodes connect outward with a per-instance Bearer token and strict target allowlist — zero inbound ports needed on your laptops.
- **One-click Matrix Run**: build Linux, Windows, macOS (`.dmg`), Android (`.apk`), iOS Simulator / `.ipa`, and Web (WASM) concurrently with live SSE log streaming and SHA-256 artifact registry.
- **Side-by-Side Comparison**: compare platform screenshots, `playdesk-probe` FPS/p95 metrics, memory usage, and accessibility tree snapshots for each commit.
- **Real-Device Log & Crash Inbox**: installed dev builds on physical phones or laptops can stream runtime logs and uncaught panics back to `POST /api/client/logs` over LAN/VPN (`probe.enable_hub_sink(...)`), so AI agents can immediately debug real-device issues via `GET /api/client/logs?format=text` or the Hub's **Device Logs** tab.

<p align="center">
  <img src="docs/assets/hub-dashboard.png" alt="playdesk-hub monochrome web dashboard showing Linux, macOS, Windows nodes, 6-platform build matrix, live logs, and side-by-side telemetry" width="900">
</p>

---

## Quick Start

### 1. Download prebuilt binary or build from source

Grab `v0.1.0` binaries for Linux, Windows, and macOS Apple Silicon from [GitHub Releases](https://github.com/frakw/playdesk/releases), or build with Rust 1.90+:

```bash
git clone https://github.com/frakw/playdesk.git
cd playdesk
cargo build --release --workspace
```

### 2. Drive Windows, Linux, macOS, or Android with one CLI

```bash
# Start host inside the target Windows / Linux / macOS desktop session
playdesk host

# Drive remotely over plain SSH
playdesk --ssh my-win-box windows
playdesk --ssh my-win-box tree --window "Demo"
playdesk --ssh my-win-box invoke 9
playdesk --ssh my-win-box shot --window "Demo" --out verify.png

# Drive an Android emulator or device directly
playdesk --adb tree
playdesk --adb invoke 1
playdesk --adb shot --out android.png
```

### 3. Connect as an MCP Server (Claude Desktop, Cursor, Antigravity)

```json
{
  "mcpServers": {
    "playdesk-win": {
      "command": "playdesk",
      "args": ["mcp", "--ssh", "my-win-box"]
    },
    "playdesk-android": {
      "command": "playdesk",
      "args": ["mcp", "--adb"]
    }
  }
}
```

### 4. Embed `playdesk-probe` in self-drawn GPU apps (GPUI, egui, Skia)

```rust
use playdesk_probe::{Probe, ProbeNode};
use serde_json::json;

let probe = Probe::start("my-app")?;
probe.record_frame(frame_duration);
probe.register_action("navigate", |args| Ok(json!({ "ok": true, "args": args })));
```

Try the included example:

```bash
cargo run -p playdesk-probe --example demo_app
# In another terminal:
playdesk metrics --app demo
playdesk app --app demo tree
playdesk app --app demo action --name navigate --args '{"route":"/settings"}'
```

### 5. Launch `playdesk-hub` (6-Platform Build & Side-by-Side Comparison)

```bash
cp crates/playdesk-hub/playdesk-hub.example.toml playdesk-hub.toml
PLAYDESK_HUB_CONFIG=playdesk-hub.toml ./target/release/playdesk-hub
```

Open `http://<hub-ip>:8080`, click **+ Pair Remote Worker** to attach macOS and Windows nodes, and click **Run All Online Platforms** to view side-by-side screenshots, FPS/p95 metrics, and accessibility tree snapshots.

---

## Security & License

- Read [SECURITY.md](SECURITY.md) before exposing `playdesk-hub` outside a private LAN or VPN.
- Contributions welcome — see [CONTRIBUTING.md](CONTRIBUTING.md).
- Dual-licensed under [MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE).
