# Guide

[What each platform needs](#what-each-platform-needs) · [Label your app](#label-your-app) · [Commands](#commands) · [UI tests](#ui-tests) · [Connect an agent](#connect-an-agent) · [Other machines](#other-machines-and-android) · [Limits](#limits)

## What each platform needs

`playdesk host` runs inside the desktop session it drives, as the same user. Install with `cargo install playdesk` (Rust 1.90 or newer) or [download a binary](https://github.com/frakw/playdesk/releases).

| | |
| --- | --- |
| **macOS** | Allow Accessibility for the app that runs the host, usually your terminal, in System Settings → Privacy & Security. `shot` also needs Screen Recording. |
| **Windows** | Windows 10 or later. `playdesk install` starts the host now and at every logon. |
| **Linux** | An X11 session with `at-spi2-core`, which GNOME and KDE already have. `xdotool` for mouse and keyboard, `imagemagick` for screenshots. |
| **Android** | `adb` and a device or emulator. No host needed. |

## Label your app

GPUI 0.3 has accessibility built in. An element shows up once it has an `id` and a `role`:

```rust
div().id("save").role(Role::Button).aria_label("Save")
div().id("done").role(Role::CheckBox).aria_label("Done").aria_toggled(Toggled::True)
div().id("status").role(Role::Label).aria_value("Saved")   // plain text goes in aria_value
```

[gpui-kit](https://github.com/longbridge/gpui-kit) does this for you in its buttons, inputs, tabs and tables. The [example app](../examples/gpui-tasks) is small enough to read in one go.

## Commands

```console
$ playdesk tree --window Tasks
[1] window "Tasks" 960x318 focused
[3]   button "All 6"
[4]   button "Work 3"
...
$ playdesk --then-tree invoke 4
{"changed":true,"ok":"invoked #4"}
[48] window "Tasks" 960x318 focused
...
```

| | |
| --- | --- |
| `windows`, `tree` | List windows; read one as text |
| `invoke`, `toggle`, `select`, `expand` | Use a control by its number |
| `set <id> <text>` | Fill in a field, and check that the text is there |
| `wait <text>` | Wait until the text shows up |
| `click`, `type`, `key` | Real mouse and keyboard input |
| `shot` | Save a picture |
| `launch`, `kill`, `proc`, `gpu` | Start, stop and measure programs |
| `app`, `metrics` | Talk to an app that includes [`playdesk-probe`](../crates/playdesk-probe) |
| `hub` | Build on other machines and read logs: see [`playdesk-hub`](../crates/playdesk-hub) |

- `--then-tree` prints the window after an action, and whether it changed.
- `--json` prints JSON.
- `playdesk help <command>` lists all options.

An action reports what happened, not what you asked for: `toggle` prints the state it ended up in, and `click` refuses an element that is out of view. Numbers are never reused, so an old one gives an error instead of pressing the wrong thing.

## UI tests

The commands work in any script, with no model involved. [`check.sh`](../examples/gpui-tasks/check.sh) tests the example app on macOS, Windows and Linux, and [`build-linux.sh`](../examples/gpui-tasks/scripts/build-linux.sh) runs it on a virtual screen, for machines without a monitor.

## Connect an agent

Claude Code:

```bash
claude mcp add playdesk -- playdesk mcp
```

Other clients:

```json
{
  "mcpServers": {
    "playdesk": { "command": "playdesk", "args": ["mcp"] },
    "my-pc": { "command": "playdesk", "args": ["mcp", "--ssh", "my-pc"] },
    "phone": { "command": "playdesk", "args": ["mcp", "--adb"] }
  }
}
```

## Other machines and Android

Add `--ssh <host>` to any command. It uses the SSH you already have and opens no port; playdesk must be installed and its host running over there.

```bash
playdesk --ssh my-pc tree --window Tasks
playdesk --adb tree
```

On phones and in browsers the system usually sees a GPUI app as one blank picture. If `tree` shows nothing in it, add [`playdesk-probe`](../crates/playdesk-probe) there, so the app can publish its state and actions.

## Limits

- **Controls without a label cannot be told apart**, and elements without a role do not show up at all.
- **macOS:** a GPUI app that other windows cover completely stops updating. playdesk marks the window `covered`; keep part of it visible.
- **Linux:** X11 only for now. GTK 4 apps report every position as 0,0, so use `invoke` there, not `click`.
- **Windows:** `click`, `type` and `key` do not work on a locked or disconnected session. The other actions do.
- **Android:** one reading of the screen takes about 2 seconds and needs the screen to come to rest. `set` and `type` cannot write Chinese, accented letters or anything else outside plain ASCII.
- **Pop-up lists:** open the list with `invoke`, then `invoke` the item. `set` does not choose from lists.
- **VS Code and other Electron apps on macOS:** the first `tree` takes about 3 seconds, and the text in VS Code's editor cannot be read.
