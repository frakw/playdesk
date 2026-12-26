# Example: a GPUI app that playdesk can test

A small task list. Every control has an `id`, a `role` and a label, and that is all playdesk needs.

```bash
playdesk host        # in another terminal, and leave it running
cargo run            # the first build of GPUI takes a few minutes
./check.sh           # the UI test
```

| | |
| --- | --- |
| [`src/main.rs`](src/main.rs) | The app |
| [`check.sh`](check.sh) | A UI test, the same for macOS, Windows and Linux |
| [`scripts/build-linux.sh`](scripts/build-linux.sh) | Builds and tests on a virtual screen, for CI |
| [`hub.toml`](hub.toml) | Builds on three platforms with [`playdesk-hub`](../../crates/playdesk-hub) |
