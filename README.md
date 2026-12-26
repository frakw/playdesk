# <img src="docs/assets/logo.svg" alt="Playdesk" width="32" align="absmiddle" /> playdesk

[Website (playdesk.frakw.work)](https://playdesk.frakw.work) · [繁體中文](README.zh-TW.md)

**Let AI agents see and drive your [GPUI](https://www.gpui.rs) app.**

GPUI draws every pixel itself, so Playwright has no DOM to hold on to. Playdesk reads your window through the operating system's accessibility tree, gives the agent a short text list of controls, and presses them by id. No screenshots, no guessing at coordinates, and the same commands on macOS, Windows and Linux.

[![CI](https://github.com/frakw/playdesk/actions/workflows/ci.yml/badge.svg)](https://github.com/frakw/playdesk/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

<p align="center">
  <img src="docs/assets/gpui.gif" alt="playdesk lists the controls of a GPUI app as text, presses a filter, opens a task and ticks it off, each with one command" width="900">
</p>

<p align="center"><sub>A small demo app built with GPUI 0.3.0. Real commands and output; lines marked … are left out, and pauses are added for reading.</sub></p>

## Use it with your GPUI app

### 1. Label what the agent should see

GPUI 0.3.0 on crates.io has accessibility built in. An element shows up once it has an `id` and a `role`:

```rust
div()
    .id("save")
    .role(Role::Button)
    .aria_label("Save")
    .on_click(cx.listener(|this, _, _, cx| this.save(cx)))
    .child("Save")
```

An element with no role is invisible to playdesk, and to screen readers: the labels serve both.

### 2. Install and start the host

```bash
cargo install playdesk
playdesk host    # leave it running in the desktop session where your app is
```

macOS needs the Accessibility permission for your terminal, and Linux needs X11 and `xdotool`: see [what each platform needs](#platform-requirements). No Rust toolchain on that machine? [Download a binary](#quick-start) instead.

### 3. Drive it, or let your agent do it

On macOS, keep at least part of the window visible: a GPUI app stops updating while it is completely covered. playdesk tells you when that happens.

```bash
playdesk tree --window "Notes"            # [3] button "Save"
playdesk --then-tree invoke 3             # press it, and print the window afterwards
playdesk wait "Saved" --window "Notes"
```

Every command also works on another machine with `--ssh my-win-box`, over the SSH you already have. To hand all this to an agent, add the MCP server:

```bash
claude mcp add playdesk -- playdesk mcp   # Claude Code; for other clients see below
```

Then ask for what you want checked: *"In the Notes window, press Save and make sure it says Saved."*

### What has been tested with GPUI

A scripted flow in a GPUI app that opens an item, checks it and goes back, ten runs on each platform, with development builds:

| Where the app runs | What you add to the app | Result |
| --- | --- | --- |
| macOS, Windows, Linux (X11) | Labels only | 10/10 each |
| iOS Simulator, Android emulator | [`playdesk-probe`](#embed-playdesk-probe) | 10/10 each |
| Browser (WebAssembly) | `playdesk-probe`, called by your browser tool | 10/10 |

On phones and in browsers the system sees a GPUI app as one blank view, so there the app has to publish its own state and actions through the probe. On the desktop the probe is optional and adds frame times. Not tested yet: real iPhones, Wayland, and Linux with a real GPU.

#### Open-source apps, as released

Five GPUI apps, downloaded from their release pages and not changed (Linux, X11, December 2026). The numbers count the controls that `tree` lists on the first screen:

| App | Controls | Without a name | What we did with it |
| --- | --- | --- | --- |
| [Zedis](https://github.com/vicanso/zedis) 0.20.1 | 7 | 0 | Opened a dialog, filled in its fields |
| [Flea](https://github.com/thisisgm/flea) 0.6.1 | 20 | 0 | Switched views, opened settings, changed folder |
| [Athas](https://github.com/athasdev/athas) 0.21.3 | 24 | 0 | Switched to the dark theme, stepped through setup, opened the file tree |
| [DBDelve](https://github.com/ShayanAbbas1/dbdelve) 0.9.0 | 16 | 15 | Opened a connection form, filled in a name. Its buttons work, but the agent cannot tell which is which |
| [Zed](https://github.com/zed-industries/zed) 1.33.0 | 23 | 2 | Answered the trust dialog. Needs `ZED_EXPERIMENTAL_A11Y=1`; without it Zed exposes nothing |

An agent sees what an app labels, so results differ by app and by screen: Athas's theme cards and the text in Zed's editor, for example, do not show up. Many apps get labels for free from [gpui-kit](https://github.com/longbridge/gpui-kit), whose buttons, inputs, tabs and tables set their roles.

### When to use something else

- **A web page**: use Playwright.
- **An app whose controls have no labels, and whose code you cannot change**: use a tool that works from screenshots.

## Not only GPUI

Anything that exposes an accessibility tree works the same way. The test suites cover AppKit, web views, GTK 3 and WPF, and [Quick Start](#quick-start) shows Android over `adb`. This repository also has [`playdesk-hub`](#6-platform-control-plane-playdesk-hub), a dashboard that builds and compares one app on six platforms.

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
| **macOS** | Yes (native Accessibility API: `AXPress`, `AXValue` `set_value`, toggle) | Yes (CGEvent mouse, keys and Unicode text) | Yes (`screencapture -l <CGWindowID>` / `-R`) | Yes (`ps` + local Probe IPC & HubLogSink) | Yes (remote macOS worker `.app`/`.dmg`) |
| **Android** | Yes (`uiautomator` XML + persisted CLI node cache) | Yes (`adb input tap` / shell-quoted `text` / `keyevent`) | Yes (`adb exec-out screencap -p`) | `dumpsys meminfo` + `HubLogSink` device log shipping | Yes (local APK + KVM emulator) |
| **iOS** | Not via OS driver (use Simulator / Hub) | Not via OS driver | Simulator screenshot via macOS Hub worker | `HubLogSink` real-device log & panic shipping | Yes (macOS worker: Simulator + `.ipa`) |
| **Web (WASM)** | Use Playwright for DOM | Use Playwright | Isolated preview server (`:8081`) | Console / Hub build telemetry | Yes (WASM bundle + isolated preview port) |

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

### OS accessibility tree vs. screenshot, measured

Same task (find a control, then activate it), 10 runs per method, release builds of v0.1.2. Linux, Android and Windows were measured twice and both medians are shown; none of the machines was idle. The screenshot column is capture only: it leaves out the vision model that a real screenshot loop needs to turn pixels into coordinates.

| Target | `tree` capture (median) | `tree` payload | Screenshot capture (median) | Screenshot payload | Task success: `tree` + `invoke` / `shot` + `click` |
| --- | --- | --- | --- | --- | --- |
| Linux, GNOME Calculator (Xvfb, AT-SPI) | 811–1,004 ms | 3.5 KB text | 227–251 ms | 22.9 KB PNG (whole 1280×720 screen) | 10/10 / 10/10 |
| Android 14 emulator, Settings (1080×2400) | 2,561–2,570 ms | 3.3 KB text | 1,160–1,185 ms | 150 KB PNG | 10/10 / 10/10 |
| Windows 10, Calculator (connected session) | 660–693 ms | 1.5 KB text | 331–335 ms | 13.8 KB PNG | 10/10 / 10/10 |
| macOS 27 on Apple M3, small AppKit form (12 elements) | 50 ms | 0.4 KB text | 200 ms | 180 KB PNG | 10/10 / 10/10 |

What this shows: on Linux, Android and Windows reading the tree is **slower** than grabbing a PNG (about 2–4×), and the result is **6.6–45× smaller**; on macOS the tree is both faster (4×) and far smaller. Either way it already names every control, so no vision step is needed.

On a **locked or disconnected Windows session** (measured on v0.1.1) `tree` + `invoke` still succeeded 10/10 while `shot` + `click` succeeded 0/10: accessibility actions keep working there, and the OS rejects synthetic input.

Tree read time grows with the number of elements. On Windows, a File Explorer window with 294 elements takes about 1.8 s (5.5 s in v0.1.1).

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

Prebuilt binaries for Linux x86_64, Windows x86_64 and macOS Apple Silicon are on [GitHub Releases](https://github.com/frakw/playdesk/releases). On Linux:

```bash
curl -sLO https://github.com/frakw/playdesk/releases/latest/download/playdesk-linux-x86_64.tar.gz
curl -sLO https://github.com/frakw/playdesk/releases/latest/download/SHA256SUMS.txt
sha256sum -c SHA256SUMS.txt --ignore-missing
tar xzf playdesk-linux-x86_64.tar.gz
sudo install -m 755 playdesk /usr/local/bin/playdesk
playdesk --version
```

Or build with Rust 1.90+, either with `cargo install playdesk` or from a checkout:

```bash
git clone https://github.com/frakw/playdesk.git
cd playdesk
cargo build --release --workspace
```

<a id="platform-requirements"></a>
**What each platform needs**

| Platform | Requirements |
| --- | --- |
| **Linux** | An X11 desktop session with the accessibility bus (`at-spi2-core`, present on GNOME/KDE desktops). `xdotool` for `click` / `type` / `key`; `imagemagick` (`import`) or `scrot` for `shot`. glibc 2.35+ (Ubuntu 22.04, Debian 12 and newer). |
| **Windows** | Windows 10 or later. `playdesk install` registers a scheduled task that starts the host in your desktop session at logon. |
| **macOS** | Grant Accessibility (and Screen Recording, for `shot`) to the app that runs `playdesk host` (your terminal, or whatever launched it), under System Settings → Privacy & Security. If the Accessibility entry is hard to find, `open "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"` opens it. |
| **Android** | `adb` on `PATH` and a device or emulator listed by `adb devices`. No host process is needed. |

`playdesk host` must run **inside** the desktop session it drives, as the same user that will connect (the local channel is named after `$USER`). Started from a bare SSH login it cannot see any window. For a headless Linux box, create a session first:

```bash
sudo apt-get install -y xvfb dbus-x11 at-spi2-core xdotool imagemagick
Xvfb :99 -screen 0 1280x720x24 &
export DISPLAY=:99
dbus-run-session -- sh -c '/usr/libexec/at-spi-bus-launcher --launch-immediately & playdesk host & your-app'
```

### 2. Drive Windows, Linux, macOS, or Android with one CLI

```bash
# Start host inside the target Windows / Linux / macOS desktop session
playdesk host

# Drive it from the same machine
playdesk windows
playdesk tree --window "Demo"      # prints [id] role "name" for every control
playdesk invoke 9                  # use an id from the tree you just printed
playdesk wait "Saved" --window "Demo"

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

Element ids come from `tree` (or `wait`) and are never reused. The host keeps the last 32 trees, so several agents can work in different windows at once; an id that is older than that, or whose element has become something else, is refused.

Actions report what happened, not what was asked: `set` succeeds only if the new text reads back, `toggle` prints the state it ended up in, and `click` refuses an element that is out of view. Add `--then-tree` (MCP: `then_tree`) to any action to get the resulting tree with it, and whether anything changed.

**Known limitations**

- **Prefer `invoke` / `set` / `toggle` over `click`.** They go through accessibility and work without a visible, unlocked desktop. `click`, `type` and `key` send synthetic input, which Windows rejects on a locked or disconnected session.
- **GTK 4 apps on Linux** report every element at position `0,0`, so `click <id>` lands in the wrong place there. Use `invoke`, or `click --x/--y`.
- **`wait` re-reads the whole tree** on every poll, so on a slow tree (Linux, Android) it can return a second or more after the text appeared.
- **Self-drawn apps on macOS, such as GPUI, stop updating while other windows cover them completely.** `tree` marks the window `covered`; run `playdesk focus <id>` on it, or keep part of it visible.
- **Electron and Chromium apps on macOS** (tested with VS Code): the first `tree` of a newly started app takes about 3 s while the app builds its accessibility tree. The text inside VS Code's editor is not exposed; menus, tabs, the file list and panels are.
- **`key` goes to the focused control.** Pass `--window` to bring a window forward first, or run `playdesk focus <id>`.
- **Choosing from a pop-up list** takes two steps: `invoke` (or `expand`) the list, then `invoke` (or `select`) the item. `set` does not work on it.

### 3. Connect as an MCP Server (Claude Desktop, Cursor, Antigravity)

```json
{
  "mcpServers": {
    "playdesk": {
      "command": "playdesk",
      "args": ["mcp"]
    },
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

`playdesk` drives the local desktop (start `playdesk host` there first), `--ssh` a remote one, `--adb` an Android device. In Claude Code the same servers can be added with `claude mcp add playdesk -- playdesk mcp`.

<a id="embed-playdesk-probe"></a>

### 4. Embed `playdesk-probe` in self-drawn GPU apps (GPUI, egui, Skia)

Add it with `cargo add playdesk-probe`; its [README](crates/playdesk-probe/README.md) covers phones and browsers.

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
