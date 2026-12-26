# playdesk-hub

**Build your app on Linux, macOS and Windows at once, and let your AI agent read what broke.**

The hub runs next to your source code, usually on a Linux machine. Your Mac and PC connect to it, so they open no ports. It is part of [playdesk](https://github.com/frakw/playdesk).

![The hub after building the example app on Linux, macOS and Windows](https://raw.githubusercontent.com/frakw/playdesk/main/docs/assets/hub-dashboard.png)

## Set it up

**1. Start the hub** in your project. The [example](https://github.com/frakw/playdesk/tree/main/examples/gpui-tasks) has a `hub.toml` to copy.

```bash
cargo install playdesk-hub
PLAYDESK_HUB_CONFIG=hub.toml PLAYDESK_HUB_BIND=0.0.0.0:8080 playdesk-hub
```

**2. Connect your Mac and PC.** Open `http://<hub>:8080`, sign in with the token in `data/token.txt`, press **Pair Worker** and run the command it shows. They build with `cargo build --release`; a Linux target runs your `scripts/build-linux.sh`.

**3. Tell your agent.**

```bash
claude mcp add playdesk --env PLAYDESK_HUB_URL=http://<hub>:8080 --env PLAYDESK_HUB_TOKEN=<token> -- playdesk mcp
```

Then: *"Build on all platforms and fix what fails."*

## From the command line

With the same two variables set:

```bash
playdesk hub status            # targets, last builds, connected machines
playdesk hub build             # build everything, print the output of what failed
playdesk hub build windows     # just one
playdesk hub logs              # what apps sent with playdesk-probe
```

`build` exits with an error if a build failed, so it also works in scripts.

## Good to know

- It builds the files in the hub's checkout, committed or not. If you edit on another machine, sync them first.
- Android, iOS and web builds work too, with scripts you write: `build-android.sh`, `build-web.sh`, `ios-sim.sh`, `ios-ipa.sh`, all in `scripts/`. All settings are in [`playdesk-hub.example.toml`](https://github.com/frakw/playdesk/blob/main/crates/playdesk-hub/playdesk-hub.example.toml).
- A script can send files back: [`build-linux.sh`](https://github.com/frakw/playdesk/blob/main/examples/gpui-tasks/scripts/build-linux.sh) uploads the program and a screenshot.
- Anyone with the token can start builds. Keep the hub on a private network or VPN, and read the [security notes](https://github.com/frakw/playdesk/blob/main/SECURITY.md).
