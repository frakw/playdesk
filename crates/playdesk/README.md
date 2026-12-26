# playdesk

**Your AI agent can write a [GPUI](https://www.gpui.rs) app. Now it can test one too.**

playdesk reads a window through the system's accessibility tree and lets an agent, or a script, press its controls by number. The same commands work on macOS, Windows, Linux and Android, on this machine or over SSH.

![playdesk driving a GPUI app](https://raw.githubusercontent.com/frakw/playdesk/main/docs/assets/gpui.gif)

```bash
cargo install playdesk
playdesk host                              # leave it running on your desktop

playdesk tree --window "Notes"             # [3] button "Save"
playdesk --then-tree invoke 3              # press it, and print the window afterwards

claude mcp add playdesk -- playdesk mcp    # or let your agent do it
```

macOS asks for the Accessibility permission. Linux needs X11 and `xdotool`. The [guide](https://github.com/frakw/playdesk/blob/main/docs/guide.md) has the details.
