# sshdesk

Let an AI agent drive and measure desktop apps on a remote machine — over plain SSH, with text instead of screenshots.

> Status: early prototype. Interfaces will change.

## Why

Agents can build web UIs because tools like Playwright let them look, click and verify. Native desktop apps have no such loop: screenshot-driven "computer use" is slow, token-hungry and guesses at pixel positions, and it needs someone's visible desktop.

sshdesk gives the agent a small, structured view of an app instead:

```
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
input→frame: p50 9ms  p95 14ms   (last 20 inputs)
gpu: NVIDIA RTX 3060 (driver 560.94)  dedicated 182 MB  engine 3D 6%
process: cpu 2.1%  working set 143 MB
```

## How it works

```
agent ──ssh──▶ sshdesk bridge ──local pipe──▶ sshdesk host   (in the user's desktop session)
                                                 ├─ OS accessibility (Windows UI Automation, Linux AT-SPI)
                                                 ├─ input injection, window capture, process / GPU counters
                                                 └─ app probe (optional, in-app) ──▶ frame times, input latency,
                                                                                    named actions, app state
```

- **host** runs inside the interactive desktop session (started at logon or on demand). It works while the session is disconnected: accessibility actions (Invoke, SetValue, Toggle, Scroll…) do not need a visible desktop or a real mouse.
- **bridge** is what SSH runs. It connects stdin/stdout to the host's local pipe (Windows named pipe / Unix socket), so nothing listens on the network.
- **probe** is an optional library you build into a dev build of your app for things only the app knows: per-frame timing, input-to-frame latency, GPU adapter, named actions and state. The first adapter targets [GPUI](https://github.com/zed-industries/gpui).
- **mcp**: `sshdesk mcp --ssh <host>` is a stdio MCP server, so agents can use the same commands as tools.

Screenshots exist (`sshdesk shot`, optionally cropped to an element) but are for verification, not the main loop.

## Related work

- **In-app drivers** such as GPUI Kit's `driver` feature let an agent click by label and take screenshots inside one GPUI app. sshdesk does not replace them: the plan is to talk to such a driver through the host (`app` methods), so one connection covers in-app commands, OS accessibility for every other window, and process/GPU numbers.
- **Screenshot-based computer use** works with anything visible but is slow and imprecise; sshdesk keeps screenshots for verification only.

## Design rules

- Text first: compact trees with stable ids; JSON with `--json`.
- Prefer semantic actions (accessibility patterns, app actions) over synthetic mouse input; fall back to input only when needed.
- Measure, don't guess: frame timing and input latency come from the app or the compositor, not from screenshots.
- Local only: the host listens on a per-user local pipe with a token; remote access is whatever SSH already allows.
- The probe is for development builds; leave it out of release builds.

## Platforms

| | Windows | Linux | macOS |
| --- | --- | --- | --- |
| Accessibility tree / actions | UI Automation | AT-SPI (tree, invoke, set text, focus) | AX (later) |
| Input / capture | SendInput, PrintWindow | planned (XTest / portals) | later |
| GPUI probe | yes | yes | yes |

## Lab (early)

`lab/linux` is a headless Linux desktop for tests (Xvfb, D-Bus, AT-SPI, GTK examples):

```
docker build -t sshdesk-lab-linux lab/linux
docker run --rm -v $PWD/target/release/sshdesk:/opt/sshdesk:ro -v $PWD/lab/linux/run.sh:/run.sh:ro \
  sshdesk-lab-linux /run.sh "gtk3-widget-factory & sleep 3; /opt/sshdesk windows"
```

The plan is one command that runs the same scenario on Linux, web, Android, Windows (local VMs or Proxmox), and macOS/iOS through a Mac node, and returns side-by-side screenshots, tree differences and performance numbers.

## License

MIT OR Apache-2.0
