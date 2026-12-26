# playdesk-probe

**Let your app tell [playdesk](https://github.com/frakw/playdesk) what it is doing: state, frame times, actions and logs.**

On a desktop you can start without it, because playdesk reads a GPUI app through its labels. On phones and in browsers the system sees such an app as one blank picture, and the probe is what makes it testable.

```rust
use playdesk_probe::Probe;
use serde_json::json;

let probe = Probe::start("my-app")?;
probe.set_state("screen", json!("inbox"));
probe.record_frame(std::time::Duration::from_millis(8));
probe.register_action("open", |args| {
    // Runs on the probe's thread: send a message to your UI thread from here
    Ok(json!({ "queued": args }))
});
```

```bash
playdesk app --app my-app state
playdesk app --app my-app action --name open --args '{"id": 3}'
playdesk metrics --app my-app          # frames per second, slow frames
```

| Where the app runs | How to reach it |
| --- | --- |
| macOS, Windows, Linux | the commands above; add `--ssh <host>` for another machine |
| iOS Simulator | the commands above, on the Mac that runs it |
| Android | the commands above with `--adb` |
| Browser | `JSON.parse(__playdesk["my-app"]("state", "{}"))` in the page |

## Logs and crashes

`HubLogSink` sends them to a [`playdesk-hub`](https://github.com/frakw/playdesk/tree/main/crates/playdesk-hub), also from a real phone. Read them with `playdesk hub logs`. The [example app](https://github.com/frakw/playdesk/blob/main/examples/gpui-tasks/src/main.rs) shows how in a few lines.

Use the probe in development builds only, for example behind a Cargo feature: any program of the same user can query it.
