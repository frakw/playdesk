# Contributing

Bug reports help most. Say which app and system you used, and paste what `playdesk tree` printed.

To work on the code you need Rust 1.90 or newer:

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

Both must pass. Please do not run `cargo fmt`: the code is not formatted with it, and your change would drown in the diff.

| | |
| --- | --- |
| `crates/playdesk` | The command line, MCP server, and one driver per system in `src/host/` |
| `crates/playdesk-hub` | The build server, and its macOS and Windows workers in `assets/` |
| `crates/playdesk-probe` | The part that goes into an app |
| `examples/gpui-tasks` | A GPUI app to try things on |
| `lab/` | Linux and Android test environments |

Three rules keep playdesk safe:

- `playdesk host` never opens a network port.
- Workers only run scripts from the repository, never commands sent over the network.
- No private hostnames, addresses, tokens or certificates in the repository.

Contributions are licensed under MIT or Apache-2.0, like the project.
