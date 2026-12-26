# Changelog

## 0.1.5 - 2026-12-26

Fixes for GPUI apps on Linux, found by driving five open-source ones that were not changed in any way: Zed, Athas, DBDelve, Zedis and Flea. The [README](https://github.com/frakw/playdesk#open-source-apps-as-released) has the results.

- `set` fills in GPUI text fields. It used to refuse them as "not a text field".
- `click <id>` and `shot --id` find the element wherever the window is. GPUI reports positions as if its window were in the corner of the screen, so clicks landed beside the element. `invoke` was never affected.
- If a field refuses the keyboard focus, the error says to `click` it and then `type`.

## 0.1.4 - 2026-12-26

Fixes a gap that 0.1.3 described wrongly: on macOS, a GPUI window that other windows cover completely still looked empty.

macOS stops drawing a window nobody can see, and an app that draws itself then stops updating what it tells accessibility clients. playdesk cannot make it draw, so now it says so:

- `tree` marks such a window `covered` or `minimized`. If hardly anything can be read, a note says why and what to do: `focus` the window and read it again.
- `--then-tree` no longer claims `"changed": false` for a window that could not show the change.
- `wait` gives the same reason when it times out.
- The first `tree` after `focus` is complete.

playdesk does not bring the window forward by itself, because that would interrupt whoever is using the computer. Part of a window showing is enough.

Windows and Linux keep reading covered windows, but Windows had a similar gap, now fixed: a GPUI window that was minimized when playdesk first saw it stayed empty after it was restored, until the host was restarted. `tree` marks minimized windows there too.

## 0.1.3 - 2026-12-25

This release is about GPUI apps, and about playdesk telling the truth: an action now reports what happened instead of what was asked.

**Upgrade both ends.** Stop `playdesk host`, replace the program and start it again on every machine you drive, including the ones reached with `--ssh`. A running host keeps the old behaviour.

### GPUI and other AccessKit apps

- The first `tree` is complete, as long as part of the window is visible. These apps build their accessibility tree only when asked, so the first read used to show an empty window (macOS, Linux).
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
