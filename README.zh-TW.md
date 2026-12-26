# <img src="docs/assets/logo.svg" alt="Playdesk" width="32" align="absmiddle" /> playdesk

[官方網站 (playdesk.frakw.work)](https://playdesk.frakw.work) · [English](README.md)

**讓 AI 看得到、也能操作你的 [GPUI](https://www.gpui.rs) App。**

GPUI 的畫面全部自己畫，Playwright 沒有 DOM 可以抓。Playdesk 透過作業系統的無障礙樹讀取視窗，把控制項整理成一份簡短的文字清單交給 AI，再依編號操作。不用截圖、不用猜座標，macOS、Windows、Linux 都用同一套指令。

[![CI](https://github.com/frakw/playdesk/actions/workflows/ci.yml/badge.svg)](https://github.com/frakw/playdesk/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

<p align="center">
  <img src="docs/assets/gpui.gif" alt="playdesk 把 GPUI App 的控制項列成文字，按下篩選、開啟工作項目再打勾，每一步都是一行指令" width="900">
</p>

<p align="center"><sub>用 GPUI 0.3.0 寫的小型示範 App。指令與輸出都是真的；標「…」的地方省略了幾行，停頓是為了方便閱讀而加的。</sub></p>

## 用在你的 GPUI App

### 1. 標註要讓 AI 看到的元素

crates.io 上的 GPUI 0.3.0 已內建無障礙支援。元素只要有 `id` 和 `role` 就會出現：

```rust
div()
    .id("save")
    .role(Role::Button)
    .aria_label("Save")
    .on_click(cx.listener(|this, _, _, cx| this.save(cx)))
    .child("Save")
```

沒有 `role` 的元素，playdesk 看不到，螢幕閱讀器也看不到；標註一次，兩邊都受用。

### 2. 安裝並啟動 host

```bash
cargo install playdesk
playdesk host    # 在 App 所在的桌面工作階段執行，並保持開著
```

macOS 需要把「輔助使用」權限授予你的終端機，Linux 需要 X11 與 `xdotool`，詳見[各平台需求](#platform-requirements)。那台電腦沒有 Rust 的話，可以改用[下載版](https://github.com/frakw/playdesk/releases/latest)。

### 3. 自己操作，或交給 AI

在 macOS 上，請讓視窗至少露出一部分：GPUI App 被完全蓋住時會停止更新。發生時 playdesk 會提醒你。

```bash
playdesk tree --window "Notes"            # [3] button "Save"
playdesk --then-tree invoke 3             # 按下去，並印出操作後的視窗
playdesk wait "Saved" --window "Notes"
```

每個指令加上 `--ssh my-win-box`，就能透過現有的 SSH 操作另一台電腦。要交給 AI 使用，加入 MCP 伺服器即可：

```bash
claude mcp add playdesk -- playdesk mcp   # Claude Code；其他用戶端的設定見英文版 README
```

接著直接說要檢查什麼：「在 Notes 視窗按 Save，確認有顯示 Saved。」

### GPUI 實測範圍

用腳本在一個 GPUI App 裡開啟項目、確認內容再返回，每個平台各跑十次（開發版）：

| App 執行的地方 | App 需要加什麼 | 結果 |
| :--- | :--- | :--- |
| macOS、Windows、Linux（X11） | 只要標註 | 各 10/10 |
| iOS 模擬器、Android 模擬器 | [`playdesk-probe`](README.md#embed-playdesk-probe) | 各 10/10 |
| 瀏覽器（WebAssembly） | `playdesk-probe`，由你的瀏覽器工具呼叫 | 10/10 |

在手機與瀏覽器上，系統只把 GPUI App 看成一塊空白畫面，所以 App 必須透過探針公布自己的狀態與動作。桌面版的探針是選用的，可以多取得每格畫面的耗時。尚未測試：iPhone 實機、Wayland、使用實體 GPU 的 Linux。

#### 開源 App 實測（直接使用官方發佈版）

從各專案的發佈頁下載五個 GPUI App，沒有做任何修改（Linux X11，2026 年 12 月）。數字是起始畫面上 `tree` 列出的可操作元件：

| App | 元件數 | 沒有名稱 | 實際操作 |
| :--- | :--- | :--- | :--- |
| [Zedis](https://github.com/vicanso/zedis) 0.20.1 | 7 | 0 | 開啟對話框、填寫欄位 |
| [Flea](https://github.com/thisisgm/flea) 0.6.1 | 20 | 0 | 切換檢視、開啟設定、切換資料夾 |
| [Athas](https://github.com/athasdev/athas) 0.21.3 | 24 | 0 | 切換深色主題、進行設定步驟、開啟檔案樹 |
| [DBDelve](https://github.com/ShayanAbbas1/dbdelve) 0.9.0 | 16 | 15 | 開啟連線表單、填入名稱。按鈕按得動，但 AI 分不出哪個是哪個 |
| [Zed](https://github.com/zed-industries/zed) 1.33.0 | 23 | 2 | 回應信任提示。需設定 `ZED_EXPERIMENTAL_A11Y=1`，否則 Zed 不提供任何內容 |

AI 只看得到 App 有標註的元素，所以結果會因 App 與畫面而異：例如 Athas 的佈景主題卡片、Zed 編輯區的文字就讀不到。使用 [gpui-kit](https://github.com/longbridge/gpui-kit) 的 App 通常不必自己標註，它的按鈕、輸入框、分頁與表格都已設定 `role`。

### 什麼時候該用別的工具

- **網頁**：用 Playwright。
- **控制項沒有標註，而且你改不了程式碼的 App**：用以截圖操作的工具。

## 不只 GPUI

任何提供無障礙樹的 App 都能用同樣的方式操作。測試涵蓋 AppKit、網頁元件（web view）、GTK 3 與 WPF，Android 則可透過 `adb` 操作，見[快速上手](#快速上手)。這個儲存庫另有 [`playdesk-hub`](#6-平台建置與對比中控台playdesk-hub)，可以在六個平台上建置並對照同一個 App。

<p align="center">
  <img src="docs/assets/demo.gif" alt="Playdesk 驅動 Windows、Android 與即時 FPS 探針示範" width="900">
</p>

---

## 各平台支援能力矩陣（誠實進度表）

Playdesk 將 **原生系統無障礙驅動**（`playdesk`）、**App 內嵌探針**（`playdesk-probe`）與 **跨平台建置中控台**（`playdesk-hub`）明確分層：

| 平台 | 介面樹與語意操作 | 合成輸入（`click`/`type`/`key`） | 截圖（`shot`） | 效能 / `playdesk-probe` | `playdesk-hub` 建置與驗證 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Windows** | 支援（UI Automation：`invoke`/`toggle`/`select`/`set_value`） | 支援（`SendInput`） | 支援（PrintWindow / GDI） | 支援（PDH/DXGI + 本機 Probe IPC 與 HubLogSink） | 支援（遠端 Windows Worker `.exe`） |
| **Linux** | 支援（AT-SPI，CI 具 Xvfb+GTK3 端對端測試） | X11 支援（`xdotool`；Wayland 規劃中） | X11 支援（`import`/`scrot`；Wayland 規劃中） | 支援（`/proc` + 本機 Probe IPC 與 HubLogSink） | 支援（本機 Runner + Docker Xvfb） |
| **macOS** | 支援（原生 Accessibility API：`AXPress`、`AXValue` `set_value`、toggle） | 支援（CGEvent 滑鼠、按鍵與 Unicode 文字） | 支援（`screencapture -l <CGWindowID>`） | 支援（`ps` + 本機 Probe IPC 與 HubLogSink） | 支援（遠端 macOS Worker `.app`/`.dmg`） |
| **Android** | 支援（`uiautomator` XML＋CLI 節點快取持久化） | 支援（`adb input`，完整 shell 引號跳脫） | 支援（`adb exec-out screencap -p`） | `dumpsys meminfo` + `HubLogSink` 實機日誌回傳 | 支援（本機 APK + KVM 模擬器） |
| **iOS** | 無系統自動化驅動（改走模擬器與 Hub） | 無系統自動化驅動 | 由 macOS Worker 擷取模擬器截圖 | `HubLogSink` 實機日誌與當機回傳 | 支援（macOS Worker：模擬器 + `.ipa`） |
| **Web (WASM)** | DOM 請用 Playwright | 請用 Playwright | 由 Hub 獨立預覽埠（`:8081`）託管 | 瀏覽器 Console / Hub 建置紀錄 | 支援（WASM 打包 + 獨立預覽埠） |

---

## 可重現基準量測（僅計擷取／傳輸，不含模型推論）

於 Linux（`x86_64`）與無螢幕 Windows（`x86_64`）以 Release 建置實測，可直接在 repo 根目錄執行 **`./bench/run.sh`** 重現本機探針數據：

```text
每步傳給 LLM 的估計資料量（小型示範視窗；真實複雜介面會隨節點數等比增加）
Playdesk Probe（需內嵌套件）    █░░░░░░░░░░░░░░░░░░░░░░░░░░░░░    ~52 tok (209 B)
Playdesk Win UIA（零侵入）      ██░░░░░░░░░░░░░░░░░░░░░░░░░░░░    ~92 tok (368 B)
1080p PNG 截圖（VLM 視覺圖塊）  ██████████████████████████████ ~1,600 tok (140 KB)

純本機擷取／傳輸延遲（ms — 不含 LLM / VLM 推論時間）
Playdesk Probe（內嵌 IPC）      ▏░░░░░░░░░░░░░░░░░░░░░░░░░░░░░    5.5 ms 中位數
Playdesk Win UIA（無頭環境）    ██████████████████████████████  558.0 ms 中位數
```

| 比較項目 | Playdesk（`playdesk-probe`，需內嵌） | Playdesk（系統 UIA / AT-SPI，免改 App） | 傳統截圖式 VLM Computer-Use |
| :--- | :--- | :--- | :--- |
| **純擷取／傳輸延遲** *(不含 LLM 時間)* | **5.5 ms** 中位數 / **7.0 ms** p95 | **~558 ms**（無頭 Windows UIA over SSH） | ~100–400 ms 截圖（另加 VLM 視覺編碼時間） |
| **單步傳給 LLM 大小** *(小型示範視窗)* | **209 B**（~52 tokens，隨節點數增加） | **368 B**（~92 tokens，隨節點數增加） | **140 KB–1.2 MB** PNG（~1,100–2,000+ 視覺 tokens） |
| **操作元件定位** | 具名動作與自訂語意 ID | 系統無障礙 ID（`invoke`、`set_value`） | 猜測像素座標（易受 DPI / 視窗縮放影響） |
| **無頭 / 鎖定桌面執行** | **完全支援** | **支援**（Win UIA、Linux Xvfb+AT-SPI、KVM Android） | 斷線或鎖定桌面常截出 0 B 失敗 |
| **幀率與效能遙測** | **5.0 ms** 中位數（123 B：FPS、p50/p95/p99、掉幀） | 系統 CPU / 記憶體（`proc`、`gpu`） | 無法從截圖取得真實幀時間與記憶體 |
| **執行檔大小與網路面** | **~3.7 MB** CLI / **~2.4 MB** Hub · 桌面主機 **0 開埠** | 同執行檔 · 複用現有 SSH | 龐大執行環境 ＋ 需開 VNC / RDP / HTTP 埠 |

> **量測說明**：上方延遲**僅計算擷取與傳輸耗時，不包含 LLM／VLM 推論時間**。Token 數為小型示範視窗下依約 4 bytes/token 推估，真實大型介面會隨控制項數量增加（可用 `--depth` 與 `--max` 控制輸出規模）。視覺 Token 依主流模型 1080p 高解析度圖塊計費推估（約 1,105–2,000 tokens）。

---

## 整體架構與核心模組

<p align="center">
  <img src="docs/assets/architecture.svg" alt="Playdesk 跨平台系統架構圖：AI 代理、SSH/ADB/Probe、6 大目標系統與實機日誌回傳閉環" width="960">
</p>

1. **`crates/playdesk`**：單一靜態 Rust 執行檔（`~3.7 MB`），整合 Windows UIA、Linux AT-SPI + X11（Wayland 規劃中）、macOS Accessibility、原生 Android（`--adb`）、SSH Bridge 與 stdio MCP Server。
2. **`crates/playdesk-probe`**：專為 GPUI / egui / Skia 等自繪 GPU 框架打造的內嵌效能與語意探針，即時輸出 `FPS`、`p50/p95/p99`、輸入延遲、自訂語意樹與具名動作。
3. **`crates/playdesk-hub`**：TOML 設定驅動的 Rust (`axum`) 網頁控制台（`2.4 MB`），提供 SSE 即時日誌、反向連線 macOS / Windows 建置機、一鍵全平台建置與 **Side-by-Side Comparison** 並排對比。
4. **`lab/`**：無頭 Linux（Xvfb + AT-SPI）容器與 KVM Android 模擬器腳本。

---

## 6 平台建置與對比中控台（`playdesk-hub`）

`playdesk-hub` 是一個僅 2.4 MB 的 Rust（`axum`）網頁中控伺服器，把一台 Linux 主機加上你自己的 MacBook 與 Windows 電腦串聯成私有全平台建置與驗證實驗室：

- **預設本機綁定與全端點驗證**：預設僅監聽 `127.0.0.1:8080`（區網／VPN 部署時顯式設定 `PLAYDESK_HUB_BIND=0.0.0.0:8080`），所有 API、SSE、日誌、產物下載與預覽端點均要求 Bearer Token 或 `HttpOnly; SameSite=Strict` Session Cookie，且 `/api/state` 絕不回傳 Token，並加上 CSRF Origin 驗證與 `job_id` 路徑穿越防護。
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

<a id="platform-requirements"></a>
**各平台需求**

| 平台 | 需求 |
| :--- | :--- |
| **Linux** | X11 桌面工作階段與無障礙匯流排（`at-spi2-core`）。`click`／`type`／`key` 需要 `xdotool`，`shot` 需要 `imagemagick` 或 `scrot`。glibc 2.35 以上（Ubuntu 22.04、Debian 12 及更新版本）。 |
| **Windows** | Windows 10 以上。`playdesk install` 會建立排程工作，登入時在桌面工作階段啟動 host。 |
| **macOS** | 在「系統設定 → 隱私權與安全性」授予執行 `playdesk host` 的 App（終端機，或啟動它的程式）「輔助使用」權限，`shot` 另需「螢幕錄製」。找不到「輔助使用」時，可用 `open "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"` 直接開啟。 |
| **Android** | `PATH` 上有 `adb`，且 `adb devices` 看得到裝置。不需要 host。 |

`playdesk host` 必須在要操作的桌面工作階段內、以同一個使用者啟動；從單純的 SSH 登入啟動會看不到任何視窗。預先編譯檔的下載指令與無頭 Linux 的設定方式見 [README.md](README.md#quick-start)。

元素編號來自 `tree`（或 `wait`），不會重複使用。host 會保留最近 32 份樹，所以多個代理可以同時操作不同視窗；太舊、或元素已經變成別的東西的編號會被拒絕。

動作回報的是實際結果：`set` 要讀回新文字才算成功，`toggle` 會印出最後的狀態，`click` 會拒絕不在畫面內的元素。任何動作加上 `--then-tree`（MCP 為 `then_tree`），就會一併回傳操作後的樹，以及畫面有沒有改變。

**已知限制**

- 優先使用 `invoke`／`set`／`toggle`：它們走無障礙介面，不需要可見、已解鎖的桌面。`click`、`type`、`key` 送出的是合成輸入，Windows 在鎖定或中斷連線的工作階段會拒絕。
- Linux 上的 GTK 4 程式會把所有元素的位置回報為 `0,0`，`click <id>` 會點錯位置，請改用 `invoke` 或 `click --x/--y`。
- `wait` 每次輪詢都會重讀整棵樹，所以在讀取較慢的平台（Linux、Android）上，文字出現後可能要再等一秒以上才會回傳。
- macOS 上自己繪製畫面的 App（例如 GPUI），視窗被完全蓋住時會停止更新。`tree` 會把該視窗標為 `covered`；請對它執行 `playdesk focus <id>`，或讓視窗露出一部分。
- macOS 上的 Electron 與 Chromium 程式（以 VS Code 測試）：程式剛啟動後的第一次 `tree` 約需 3 秒，等它建立無障礙樹。VS Code 編輯器裡的文字讀不到；選單、分頁、檔案清單與面板可以。
- `key` 會送到目前有焦點的控制項；加上 `--window` 可先把指定視窗帶到前面，或先執行 `playdesk focus <id>`。
- 從下拉選單選項目要分兩步：先 `invoke`（或 `expand`）選單，再 `invoke`（或 `select`）項目；`set` 對它無效。

---

## 安全性與授權

詳見 [SECURITY.md](SECURITY.md) 與 [CONTRIBUTING.md](CONTRIBUTING.md)。雙授權：[MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE)。
