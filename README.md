<div align="center">

<img src="docs/assets/logo.svg" alt="" width="72">

# playdesk

**Your AI agent can write a [GPUI](https://www.gpui.rs) app. Now it can test one too.**

On macOS, Windows and Linux: build it, press its buttons, read what went wrong.

[![CI](https://github.com/frakw/playdesk/actions/workflows/ci.yml/badge.svg)](https://github.com/frakw/playdesk/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/playdesk.svg)](https://crates.io/crates/playdesk)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

[Website](https://playdesk.frakw.work) · [Guide](docs/guide.md) · [繁體中文](README.zh-TW.md)

<img src="docs/assets/gpui.gif" alt="playdesk lists the controls of a GPUI app as text, presses a filter, opens a task and ticks it off, one command each" width="820">

</div>

GPUI draws its own pixels, so tools like Playwright find nothing to hold on to. playdesk reads the window through the system's accessibility tree and gives your agent a short list of controls to press by number. No screenshots, no guessing at coordinates.

## Quick start

**1. Label your controls.** Screen readers use the same labels.

```rust
div().id("save").role(Role::Button).aria_label("Save")
```

**2. Install playdesk** and leave the host running on your desktop.

```bash
cargo install playdesk
playdesk host
```

**3. Connect your agent.** This is Claude Code; [any MCP client](docs/guide.md#connect-an-agent) works.

```bash
claude mcp add playdesk -- playdesk mcp
```

Now ask: *"Start the app, press Save, and make sure it says Saved."*

## How it works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/architecture-dark.svg">
  <img src="docs/assets/architecture-light.svg" alt="Your AI agent talks to playdesk. playdesk sees and operates your app on macOS, Windows, Linux and Android. playdesk-hub builds it on those machines and collects its logs." width="820">
</picture>

- **One interface.** The same commands on every platform, on this machine or over SSH.
- **UI tests without a model.** Put the commands in a script and run it on every commit. [This one](examples/gpui-tasks/check.sh) runs unchanged on all three desktops.
- **Builds on every platform.** [`playdesk-hub`](crates/playdesk-hub) compiles on your Mac, PC and Linux box, and hands compiler errors back to the agent.
- **Logs from real devices.** Apps send logs and crashes to the hub, also from phones, with [`playdesk-probe`](crates/playdesk-probe).

You can start with `playdesk` alone and add the other two when you need them.

## Does it work with real apps?

We downloaded five GPUI apps and drove them as they are: Zed, Athas, DBDelve, Zedis and Flea. [See what worked and what did not.](docs/tested.md)

**When to use something else:** Playwright for web pages, and a screenshot-based tool for apps that have no labels and that you cannot change.

## Learn more

- [Guide](docs/guide.md): what each platform needs, all commands, limits
- [Example app](examples/gpui-tasks): GPUI, with a UI test and a three-platform build
- [Changelog](CHANGELOG.md) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md)

Licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
