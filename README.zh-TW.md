# <img src="docs/assets/logo.svg" alt="Playdesk" width="32" align="absmiddle" /> playdesk

[官方網站 (playdesk.frakw.work)](https://playdesk.frakw.work) · [English](README.md)

**給原生 App 用的 Playwright — 讓 AI 代理透過純 SSH 或 ADB，以「結構化文字優先」而非盲猜截圖的方式，統一驅動、量測並驗證 Windows、Linux、macOS、Android、iOS 與 Web 應用。**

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
  <img src="docs/assets/demo.gif" alt="Playdesk 驅動 Windows、Android 與即時 FPS 探針示範" width="900">
</p>

---

## 實機量測數據對比（Playdesk v0.1.0 Release）

於 Linux (`x86_64`) 與無螢幕斷線狀態的 Windows (`x86_64`) 主機以 stripped LTO Release 實測：

```text
每步消耗 LLM Context (Tokens) — 省約 30 倍
Playdesk Probe (tree)      █░░░░░░░░░░░░░░░░░░░░░░░░░░░░░    ~52 tok
Playdesk Win UIA (tree)    ██░░░░░░░░░░░░░░░░░░░░░░░░░░░░    ~92 tok
Screenshot VLM (1080p)     ██████████████████████████████ ~1,600 tok

讀取介面延遲 (ms) — 快達 450 倍
Playdesk Probe (median)    ▏░░░░░░░░░░░░░░░░░░░░░░░░░░░░░     5.5 ms
Playdesk Win UIA           ███████░░░░░░░░░░░░░░░░░░░░░░░     558 ms
Screenshot + VLM           ██████████████████████████████  ~2,500 ms

每步傳輸資料量 (KB) — 輕 380 倍
Playdesk Probe (metrics)   ▏░░░░░░░░░░░░░░░░░░░░░░░░░░░░░    0.12 KB
Playdesk Win UIA (tree)    ▏░░░░░░░░░░░░░░░░░░░░░░░░░░░░░    0.37 KB
Retina PNG Screenshot      ██████████████████████████████   140.0 KB
```

| 比較項目 | Playdesk（文字優先 + 內嵌探針） | 傳統截圖式 Computer-Use |
| :--- | :--- | :--- |
| **讀取介面狀態延遲** | **5.5 ms** 中位數 / **7.0 ms** p95（Probe）· **558 ms**（Win UIA） | 1,500–4,000 ms（PNG 截圖 + VLM 推論） |
| **每步消耗 LLM Token** | **~52 tokens**（209 B Probe）· **~92 tokens**（368 B Win UIA） | ~1,100–2,000+ 視覺 tokens（140 KB–1.2 MB PNG） |
| **操作元件定位** | **5.4 ms** 中位數（32 B / ~8 tokens）· 語意 ID 精準觸發 | 盲猜像素座標（易受 DPI / 視窗縮放影響） |
| **無頭 / 鎖定桌面執行** | **完全支援**（實測斷線 Windows、Xvfb、KVM Android 皆正常） | 鎖定或斷線桌面截圖為 0 B 直接失效 |
| **幀率與效能遙測** | **5.0 ms** 中位數（123 B / ~30 tokens：FPS、p50/p95/p99、掉幀） | 無法從截圖取得真實幀時間與記憶體 |
| **執行檔大小與開埠數** | **3.7 MB** CLI / **2.4 MB** Hub · 桌面主機 **0 個對外網路埠** | 龐大執行環境 ＋ 需開 VNC / RDP / HTTP 埠 |

---

## 整體架構與核心模組

<p align="center">
  <img src="docs/assets/architecture.svg" alt="Playdesk 跨平台系統架構圖：AI 代理、SSH/ADB/Probe、6 大目標系統與實機日誌回傳閉環" width="960">
</p>

1. **`crates/playdesk`**：單一靜態 Rust 執行檔（`3.7 MB`），整合 Windows UIA、Linux AT-SPI + X11、macOS Accessibility、原生 Android（`--adb`）、SSH Bridge 與 stdio MCP Server。
2. **`crates/playdesk-probe`**：專為 GPUI / egui / Skia 等自繪 GPU 框架打造的內嵌效能與語意探針，即時輸出 `FPS`、`p50/p95/p99`、輸入延遲、自訂語意樹與具名動作。
3. **`crates/playdesk-hub`**：TOML 設定驅動的 Rust (`axum`) 網頁控制台（`2.4 MB`），提供 SSE 即時日誌、反向連線 macOS / Windows 建置機、一鍵全平台建置與 **Side-by-Side Comparison** 並排對比。
4. **`lab/`**：無頭 Linux（Xvfb + AT-SPI）容器與 KVM Android 模擬器腳本。

---

## 6 平台建置與對比中控台（`playdesk-hub`）

`playdesk-hub` 是一個僅 2.4 MB 的 Rust（`axum`）網頁中控伺服器，把一台 Linux 主機加上你自己的 MacBook 與 Windows 電腦串聯成私有全平台建置與驗證實驗室：

- **反向連線遠端建置機**：macOS 與 Windows 節點主動對外連線，採用 Bearer Token 與嚴格任務白名單，筆電免開任何防火牆埠。
- **一鍵全平台建置矩陣**：同步排程 Linux、Windows、macOS（`.dmg`）、Android（`.apk`）、iOS Simulator／`.ipa` 與 Web（WASM），即時 SSE 串流日誌並提供 SHA-256 產物下載。
- **並排視覺與效能對比**：在同一頁面並排檢視各平台最新截圖、`playdesk-probe` FPS／p95 幀耗時、記憶體佔用與無障礙樹快照。
- **實機開發版日誌與當機即時回傳（Device Logs）**：針對「模擬器沒事、裝到真機就出錯」的痛點，開發版可透過 `probe.enable_hub_sink(...)` 與 `install_panic_hook()` 在背景非阻塞把實機 log 與 panic 經區網／VPN 送回 `POST /api/client/logs`，AI 代理直接讀 `GET /api/client/logs?format=text` 或在控制台 **Device Logs** 分頁即時除錯。

<p align="center">
  <img src="docs/assets/hub-dashboard.png" alt="playdesk-hub 網頁控制台截圖：多節點狀態、6 平台建置矩陣、即時日誌與並排效能數據" width="900">
</p>

---

## 快速上手

```bash
# 1. 從 GitHub Releases 下載預編譯執行檔，或自行編譯（Rust 1.90+）：
git clone https://github.com/frakw/playdesk.git && cd playdesk
cargo build --release --workspace

# 2. 遠端操控桌面或 Android：
playdesk --ssh my-win-box tree --window "Demo"
playdesk --ssh my-win-box invoke 9
playdesk --adb tree

# 3. 體驗 App 內嵌 FPS 探針：
cargo run -p playdesk-probe --example demo_app
playdesk metrics --app demo

# 4. 啟動 6 平台建置與並排對比網頁控制台：
cp crates/playdesk-hub/playdesk-hub.example.toml playdesk-hub.toml
PLAYDESK_HUB_CONFIG=playdesk-hub.toml ./target/release/playdesk-hub
```

---

## 安全性與授權

詳見 [SECURITY.md](SECURITY.md) 與 [CONTRIBUTING.md](CONTRIBUTING.md)。雙授權：[MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE)。
