# playdesk

**Let AI agents see and drive your [GPUI](https://www.gpui.rs) app, or any app with an accessibility tree, on macOS, Windows and Linux.** Text instead of screenshots, from the command line or as an MCP server, on this machine or over SSH.

```bash
cargo install playdesk
playdesk host                             # leave it running in your desktop session

playdesk tree --window "Notes"            # [3] button "Save"
playdesk --then-tree invoke 3             # press it, and print the window afterwards
claude mcp add playdesk -- playdesk mcp   # or let your agent do it
```

![playdesk driving a GPUI demo app](https://raw.githubusercontent.com/frakw/playdesk/main/docs/assets/gpui.gif)

macOS needs the Accessibility permission for your terminal. Linux needs X11 and `xdotool`. The [full README](https://github.com/frakw/playdesk#readme) explains how to label a GPUI app and what has been tested.
