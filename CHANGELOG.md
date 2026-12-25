# Changelog

## 0.1.3 - 2026-12-25

This release is about GPUI apps, and about playdesk telling the truth: an action now reports what happened instead of what was asked.

**Upgrade both ends.** Stop `playdesk host`, replace the program and start it again on every machine you drive, including the ones reached with `--ssh`. A running host keeps the old behaviour.

### GPUI and other AccessKit apps

- The first `tree` is complete. These apps build their accessibility tree only when asked, so the first read used to show an empty window (macOS, Linux).
- Element roles are read on Linux instead of `unknown`.
- `playdesk-probe` runs in browsers (WebAssembly), on Android through `--adb`, and in the iOS Simulator.

### Actions that report the result

- `--then-tree` (MCP: `then_tree`) returns the window after any action, and whether it changed.
- `set` succeeds only when the new text reads back. If an app ignores the write, playdesk types the text instead.
- `toggle` and `expand` wait for the new state and print it.
- `click` refuses an element that has no position or is out of view, instead of clicking the corner of the screen.
- `expand` and `scroll-into-view` work on macOS and Linux.

### Choosing the target

- Ids from the last 32 trees stay valid, so several agents can work at once.
- `key` and `type` accept `--window` and `--pid`.
- A window whose title matches exactly wins over one that only contains the text.
- `shot --window` on Linux saves that window, not the whole screen.

### Reading

- Long text is shortened to 500 characters instead of being dropped. `wait` searches all of it, and `--full-text` prints it.
- An application that hangs no longer blocks the host.
- Errors name the cause: not responding, no permission, screen locked.

### Changed defaults

- `tree` on macOS leaves out elements scrolled out of view, as on the other platforms, and says how many. Pass `--all` for everything.
- `tree` on macOS reads 14 levels and 400 elements by default, up from 8 and 300.
- Commands that used to report success without any effect can now fail. Scripts that ignored this may stop earlier.

## Earlier versions

See [GitHub Releases](https://github.com/frakw/playdesk/releases).
