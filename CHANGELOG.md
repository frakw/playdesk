# Changelog

## 0.1.8 - 2026-12-27

**On Android, `type` and `--then-tree` no longer report what they did not check.** Found by a retest on a GPUI app.

- `type` fails when the field ends up without the given text, as with a keyboard that turns the keys into other characters. It also fails when no field has the focus and nothing on the screen changed; it used to answer `"verified": false`.
- `--then-tree` looks a second time before it says `"changed": false`, so an app that reacts slowly is not taken for one that ignored the tap. An action that changes nothing now takes about 6 seconds, not 4.
- A field that formats what it gets, such as a phone number, no longer makes `set` fail.
- `tree` says so when the screen has nothing with a name on it yet, as right after an app starts. It used to print nothing.
- `wait` does not start a reading it has no time left for.

## 0.1.7 - 2026-12-26

**On Android, an action no longer reports success without proof.** Found by using it on a GPUI app.

- `set` and `type` read the text back. If the field did not take it, they fail and show what it holds. Text that `adb` cannot type, such as Chinese or accented letters, is refused before anything changes. `set` now replaces the old text; it used to add to it.
- `toggle` reads the new state back, and switches show `on` or `off` as on the desktops, not `checked`.
- `click` says that a tap alone proves nothing, and `--then-tree` no longer says `"changed": false` when the screen was only slow to change, or `true` when it could not be read.
- `tree` never returns an earlier screen when the current one cannot be read, and two clients can read at the same time.
- `wait` ends closer to its time limit.
- `windows` shows the process id on every platform, for `proc` and `kill`. On Android the window is named `package/activity`, which `launch` takes.

## 0.1.6 - 2026-12-26

**Your agent can now build on other machines.** `playdesk hub status`, `build`, `job` and `logs` use a [`playdesk-hub`](https://github.com/frakw/playdesk/tree/main/crates/playdesk-hub), and the MCP server has the same four as tools once `PLAYDESK_HUB_URL` or `PLAYDESK_HUB_TOKEN` is set. A failed build comes with the end of its output.

- New [example app](https://github.com/frakw/playdesk/tree/main/examples/gpui-tasks) in GPUI, with one UI test for macOS, Windows and Linux.
- A build on macOS or Windows always contains your last edit. It could return the previous program when a file was edited during a build, or when the clocks of two machines differed. **Update the workers on your Mac and PC.**
- **Windows:** a GPUI app that is read while it starts no longer stays empty. The first read of a new app now takes up to a second longer.
- The hub no longer shows a build as running for ever when its script leaves a process behind.
- Shorter documentation, with a separate [guide](https://github.com/frakw/playdesk/blob/main/docs/guide.md).

## 0.1.5 - 2026-12-26

Fixes for GPUI apps on Linux, found by [driving five open-source ones](https://github.com/frakw/playdesk/blob/main/docs/tested.md).

- `set` fills in GPUI text fields. It used to refuse them.
- `click <id>` and `shot --id` hit the element wherever the window is. They used to miss unless the window was in the corner of the screen.
- If a field refuses the keyboard focus, the error says what to do instead.

## 0.1.4 - 2026-12-26

playdesk now says when a window cannot be read, and why.

- **macOS:** a GPUI app stops updating while other windows cover it completely. `tree` marks such a window `covered` or `minimized` and says what to do, `--then-tree` no longer calls it unchanged, and `wait` names the reason when it times out.
- **Windows:** a GPUI window that was minimized when first read no longer stays empty after it is restored.

## 0.1.3 - 2026-12-25

An action now reports what happened, not what was asked. **Update playdesk on every machine you drive, and restart `playdesk host` there.**

- `--then-tree` prints the window after an action, and whether it changed.
- `set` succeeds only if the new text reads back. `toggle` and `expand` print the state they ended up in. `click` refuses an element that is out of view.
- The first `tree` of a GPUI app is complete on macOS and Linux, and Linux shows element roles.
- `playdesk-probe` works in browsers, on Android and in the iOS Simulator.
- Several agents can work at once: numbers from the last 32 trees stay valid.
- `key` and `type` accept `--window` and `--pid`. A title that matches exactly wins.
- `expand` and `scroll-into-view` work on macOS and Linux. `shot --window` works on Linux.
- An app that hangs no longer blocks the host, and errors name the cause.

**Changed:** `tree` on macOS leaves out what is scrolled out of view (`--all` shows it) and reads 14 levels and 400 elements. Long text is cut at 500 characters (`--full-text` prints it). Commands that used to report success without any effect can now fail.

## Earlier versions

See [GitHub Releases](https://github.com/frakw/playdesk/releases).
