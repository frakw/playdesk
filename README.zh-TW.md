# sshdesk

[English](README.md)

**讓 AI 代理透過純 SSH、以「結構化文字優先」而非盲猜截圖的方式，驅動、量測、建置並驗證遠端機器上的原生應用程式，並內建全平台建置與裝置實驗室網頁控制台（`sshdesk-hub`）。**

[![CI](https://github.com/frakw/sshdesk/actions/workflows/ci.yml/badge.svg)](https://github.com/frakw/sshdesk/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

> 目前狀態：早期原型（`0.1.x`），介面與協定仍可能調整。

---

## 為什麼需要 sshdesk？

AI 代理開發網頁時，能靠 Playwright 直接讀取 DOM 並精準點擊；但開發原生桌面與行動 App 時，傳統以截圖為主的 computer-use 既慢又耗 token、座標容易點歪，還必須佔用一個可見的桌面畫面。

**sshdesk** 提供精簡、可重複的結構化文字迴圈：

```text
$ sshdesk tree --window "Demo"
[1] window "Demo" 1280x800
[4]   list "Inbox" 20 items, showing 1-9
[7]     item "Weekly report"  selected
[9]   button "Compose"
[12]  edit "Search" value=""
$ sshdesk click 9
ok: invoked button "Compose" (UIA Invoke)
$ sshdesk type 12 "季報"
ok
$ sshdesk metrics
frames: 118 in 2.0s  p50 4.1ms  p95 7.9ms  dropped 0
gpu: NVIDIA RTX 3060 (driver 560.94)  dedicated 182 MB  engine 3D 6%
process: cpu 2.1%  working set 143 MB
```

---

## 整體架構

本專案（Monorepo）包含三個可獨立或協同使用的模組：

1. **`crates/sshdesk`（核心 CLI / Host / Bridge / MCP）**
   - **`host`**：常駐在目標機器的桌面工作階段中（Windows UI Automation / Linux AT-SPI），僅監聽本機 per-user pipe/socket 並以隨機 token 驗證，不開網路埠。
   - **`bridge`**：由 SSH 呼叫，將 stdin/stdout 橋接至 `host` 的本機 pipe。
   - **`mcp`**：`sshdesk mcp --ssh <host>` 提供標準 stdio MCP Server，讓各類 AI 代理直接將桌面操作當成工具使用。
   - **`shot`**：截圖保留給最終視覺驗證，不當作日常操作的主迴圈。

2. **`crates/sshdesk-hub`（全平台建置與測試網頁控制台）**
   - 輕量級 Rust（`axum`）中控伺服器，提供即時 SSE 串流日誌、節點心跳與遙測、建置矩陣、產物下載（含 SHA-256 校驗）與截圖畫廊。
   - 內建 **macOS Worker（`mac-worker.py`）** 與 **Windows Worker（`win-worker.ps1`）**：由遠端機器主動反向連線至中控機（免在 Mac/Windows 開任何防火牆埠），透過 Bearer Token 認證與嚴格任務白名單，一鍵遠端建置 `.dmg`、`.exe`、iOS Simulator（含自動截圖）與 `.ipa`。
   - 支援 `sshdesk-hub.toml` 設定檔，可自由套用到任何 Rust / GPUI / Tauri / 原生專案。

3. **`lab/`（無頭測試實驗室）**
   - **`lab/linux/`**：無頭 Linux 桌面容器（`Xvfb` + `D-Bus` + `AT-SPI`）。
   - **`lab/android/`**：無頭 KVM Android 模擬器自動安裝腳本與文字優先 `uiautomator` 驅動原型（`ui.py`）。

---

## 快速上手

### 1. 從原始碼編譯

需要 Rust 1.90+（Edition 2024）：

```bash
git clone https://github.com/frakw/sshdesk.git
cd sshdesk
cargo build --release --workspace
```

### 2. 透過 SSH 操控遠端 Windows / Linux 桌面

在目標桌面機器啟動 `host`：

```bash
sshdesk host
```

在本機或 AI 代理主機遠端操作：

```bash
sshdesk --ssh my-win-box windows
sshdesk --ssh my-win-box tree --window "記事本"
sshdesk --ssh my-win-box click 4
sshdesk --ssh my-win-box shot --window "記事本" --out shot.png
```

### 3. 接上 MCP Client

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

### 4. 啟動無頭 Linux / Android 實驗室

```bash
# Linux (Docker)
docker build -t sshdesk-lab-linux lab/linux
docker run --rm \
  -v "$PWD/target/release/sshdesk:/opt/sshdesk:ro" \
  -v "$PWD/lab/linux/run.sh:/run.sh:ro" \
  sshdesk-lab-linux /run.sh "gtk3-widget-factory & sleep 3; /opt/sshdesk windows"

# Android (Linux + KVM)
sh lab/android/setup.sh
sh lab/android/emu.sh
python3 lab/android/ui.py tree
```

### 5. 啟動 `sshdesk-hub` 網頁控制台並配對 Mac / Windows 建置機

```bash
cp crates/sshdesk-hub/sshdesk-hub.example.toml sshdesk-hub.toml
SSHDESK_HUB_CONFIG=sshdesk-hub.toml ./target/release/sshdesk-hub
```

在瀏覽器開啟 `http://<中控機IP>:8080`，點右上角 **+ Pair Remote Worker** 即可複製一行指令連線你的 Mac（支援前景測試或 `LaunchAgent` 背景常駐）或 Windows 建置機。

---

## 安全性說明

詳見 [SECURITY.md](SECURITY.md)。`sshdesk-hub` 預設設計用於私人區網或 VPN（如 Tailscale / WireGuard）環境；請勿在未加反向代理驗證的情況下直接對公網暴露 8080 埠。

## 參與貢獻與授權

歡迎提交 Issue 與 Pull Request，開發與測試規範請見 [CONTRIBUTING.md](CONTRIBUTING.md)。

本專案採雙授權（可任選其一）：[MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE)。
