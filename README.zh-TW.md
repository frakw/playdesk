<div align="center">

<img src="docs/assets/logo.svg" alt="" width="72">

# playdesk

**AI 會寫 [GPUI](https://www.gpui.rs) App，現在也會自己測了。**

在 macOS、Windows、Linux 上建置、按按鈕，出錯時自己看 log。

[![CI](https://github.com/frakw/playdesk/actions/workflows/ci.yml/badge.svg)](https://github.com/frakw/playdesk/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/playdesk.svg)](https://crates.io/crates/playdesk)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

[網站](https://playdesk.frakw.work) · [使用指南（英文）](docs/guide.md) · [English](README.md)

<img src="docs/assets/gpui.gif" alt="playdesk 把 GPUI App 的控制項列成文字，按下篩選、開啟工作再打勾，每一步都是一行指令" width="820">

</div>

GPUI 的畫面是自己畫的，Playwright 這類工具抓不到任何東西。playdesk 透過系統的無障礙功能讀取視窗，整理成一份簡短的清單，AI 照編號操作就好。不用截圖，也不用猜座標。

## 快速開始

**1. 替控制項加上標註。** 螢幕閱讀器用的也是同一份標註。

```rust
div().id("save").role(Role::Button).aria_label("Save")
```

**2. 安裝 playdesk**，並在桌面上讓它持續執行。

```bash
cargo install playdesk
playdesk host
```

**3. 接上你的 AI。** 以 Claude Code 為例，[其他支援 MCP 的工具](docs/guide.md#connect-an-agent)也可以。

```bash
claude mcp add playdesk -- playdesk mcp
```

接著直接說：「打開 App，按下 Save，確認畫面顯示 Saved。」

## 運作方式

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/architecture-zh-dark.svg">
  <img src="docs/assets/architecture-zh-light.svg" alt="AI 透過 playdesk 在 macOS、Windows、Linux 與 Android 上查看並操作你的 App；playdesk-hub 負責在這些機器上建置並收集 log。" width="820">
</picture>

- **一套介面。** 每個平台都用同樣的指令，本機或透過 SSH 都可以。
- **不靠 AI 也能跑的 UI 測試。** 把指令寫成腳本，每次提交都自動檢查。[這份範例](examples/gpui-tasks/check.sh)不必修改，就能在三個桌面平台上執行。
- **各平台一起建置。** [`playdesk-hub`](crates/playdesk-hub) 在你的 Mac、PC 和 Linux 上編譯，並把編譯錯誤交還給 AI。
- **收回實機的 log。** App 加入 [`playdesk-probe`](crates/playdesk-probe) 後，log 和當機訊息會送到 hub，手機也可以。

先用 `playdesk` 就夠了，另外兩個等需要時再加。

## 真實的 App 能用嗎？

我們下載了五個 GPUI App，不做任何修改直接操作：Zed、Athas、DBDelve、Zedis、Flea。[哪些成功、哪些不行，都寫在這裡（英文）。](docs/tested.md)

**這些情況請用別的工具：** 網頁用 Playwright；App 沒有標註、你又改不了它的程式碼，就用看截圖操作的工具。

## 更多資訊

- [使用指南（英文）](docs/guide.md)：各平台需求、所有指令、已知限制
- [範例 App](examples/gpui-tasks)：GPUI 程式，附 UI 測試與三平台建置
- [更新紀錄](CHANGELOG.md) · [參與開發](CONTRIBUTING.md) · [安全性](SECURITY.md)

採用 [MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE) 授權，可任選其一。
