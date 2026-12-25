# playdesk-probe

Lets [playdesk](https://github.com/frakw/playdesk) read the state and frame times of a self-drawn app (GPUI, egui, Skia) and call actions you name.

On the desktop this is optional: playdesk already reads a GPUI app through its accessibility labels. On Android, in the iOS Simulator and in a browser, the system sees such an app as one blank view, so there the probe is what makes it testable.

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
playdesk metrics --app my-app
```

| Where the app runs | How to reach the probe |
| --- | --- |
| macOS, Windows, Linux | the commands above; add `--ssh <host>` for another machine |
| iOS Simulator | the commands above, on the Mac that runs it |
| Android | the commands above with `--adb` |
| Browser (`wasm32-unknown-unknown`) | `JSON.parse(__playdesk["my-app"]("state", "{}"))` in the page |

Start the probe only in development builds, for example behind a Cargo feature: any program running as the same user can query it.
