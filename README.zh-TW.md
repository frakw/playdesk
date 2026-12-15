# sshdesk

[English](README.md)

**讓 AI 代理透過純 SSH 或 ADB、以「結構化文字優先」而非盲猜截圖的方式，統一驅動與量測 Windows、Linux、macOS 與 Android 原生 App，並內建跨平台建置與並排效能對比控制台（`sshdesk-hub`）。**

[![CI](https://github.com/frakw/sshdesk/actions/workflows/ci.yml/badge.svg)](https://github.com/frakw/sshdesk/actions/workflows/ci.yml)
[![Release](https://github.com/frakw/sshdesk/actions/workflows/release.yml/badge.svg)](https://github.com/frakw/sshdesk/releases)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

> 目前狀態：早期原型（`0.1.x`），介面與協定仍可能演進。

---

## 核心模組

1. **`crates/sshdesk`（統一全平台 CLI / Host / Bridge / MCP Server）**
   - **四大平台一套指令**：Windows（UI Automation + DXGI/PDH）、Linux（AT-SPI + X11 截圖/輸入 + `/proc`）、macOS（Accessibility + `screencapture`）、Android（原生 `--adb` + `uiautomator`）。
   - 支援全域 `--ssh <host>` 與 `--adb`，以及標準 stdio MCP Server（`sshdesk mcp --ssh <host>` / `sshdesk mcp --adb`）。
   - 零開埠安全設計：`host` 只聽本機 per-user pipe/socket，遠端存取完全走既有的 SSH 權限。

2. **`crates/sshdesk-probe`（App 內嵌效能遙測與語意驅動庫）**
   - 專為自繪 GPU 框架（GPUI、egui、Skia 等無障礙樹較不完整的原生 App）設計。
   - 在開發版掛載 `Probe::start("app")` 即可即時量測真實 `FPS`、`p50/p95/p99` 幀耗時、掉幀數、輸入到畫面延遲，並暴露自訂語意節點與具名動作（CLI 透過 `sshdesk metrics` / `sshdesk app`，MCP 透過 `probe_metrics` / `probe_tree` / `probe_action`）。

3. **`crates/sshdesk-hub`（全平台建置矩陣與並排視覺／效能對比控制台）**
   - 支援 `sshdesk-hub.toml` 設定檔、SSE 即時日誌、反向連線 macOS / Windows 遠端 Worker、**一鍵全平台建置（Run All Online Platforms）**，以及 **Side-by-Side Comparison** 並排對比各平台截圖、FPS/p95/記憶體與無障礙樹快照。

4. **`lab/`（無頭測試實驗室）**
   - `lab/linux`（Xvfb + D-Bus + AT-SPI 容器）與 `lab/android`（無頭 KVM Android 模擬器腳本）。

---

## 快速上手

### 1. 下載預編譯執行檔或從原始碼編譯

可從 [GitHub Releases](https://github.com/frakw/sshdesk/releases) 直接下載 Linux / Windows / macOS（Apple Silicon）預編譯版，或自行編譯（Rust 1.90+）：

```bash
git clone https://github.com/frakw/sshdesk.git
cd sshdesk
cargo build --release --workspace
```

### 2. 用同一套指令操控遠端桌面或 Android

```bash
# 在目標桌面主機啟動 host
sshdesk host

# 透過 SSH 操控遠端 Windows / Linux / macOS
sshdesk --ssh my-box windows
sshdesk --ssh my-box tree --window "Notes"
sshdesk --ssh my-box invoke 4
sshdesk --ssh my-box shot --out shot.png

# 直接透過 ADB 操控 Android 模擬器或實機
sshdesk --adb tree
sshdesk --adb click 2
sshdesk --adb shot --out android.png
```

### 3. 體驗 `sshdesk-probe`（自繪 App 幀率與語意探針）

```bash
cargo run -p sshdesk-probe --example demo_app
# 在另一個終端機查詢：
sshdesk metrics --app demo
sshdesk app --app demo tree
sshdesk app --app demo action --name navigate --args '{"route":"/settings"}'
```

### 4. 啟動 `sshdesk-hub` 網頁控制台

```bash
cp crates/sshdesk-hub/sshdesk-hub.example.toml sshdesk-hub.toml
SSHDESK_HUB_CONFIG=sshdesk-hub.toml ./target/release/sshdesk-hub
```

開啟 `http://<中控機IP>:8080`，點右上角 **+ Pair Remote Worker** 連接 macOS / Windows 建置機，並使用 **▶ Run All Online Platforms** 與 **Side-by-Side Comparison** 分頁並排比對各平台結果。

---

## 安全性與授權

- 請先閱讀 [SECURITY.md](SECURITY.md) 與 [CONTRIBUTING.md](CONTRIBUTING.md)。
- 採雙授權：[MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE)。
