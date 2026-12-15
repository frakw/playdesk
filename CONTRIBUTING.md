# Contributing to sshdesk

Thank you for your interest in contributing to **sshdesk**!

## Development Setup

1. Install Rust 1.90 or newer via [rustup](https://rustup.rs/).
2. Clone the repository:
   ```bash
   git clone https://github.com/frakw/sshdesk.git
   cd sshdesk
   ```
3. Run tests and lints:
   ```bash
   cargo test --workspace
   cargo clippy --workspace --all-targets -- -D warnings
   ```

## Project Layout

- `crates/sshdesk`: Core CLI, Windows UI Automation host, Linux AT-SPI host, local pipe transport, SSH bridge, and MCP stdio server.
- `crates/sshdesk-hub`: Web control plane (`axum` + SSE), TOML configuration loader, and embedded macOS/Windows remote workers.
- `lab/linux`: Headless Xvfb + D-Bus + AT-SPI container for Linux UI automation tests.
- `lab/android`: Headless KVM Android emulator scripts and `uiautomator` text driver.

## Guidelines

- Keep `sshdesk` text-first and local-only: never add network listeners to `sshdesk host`.
- Keep remote workers strictly allowlist-driven: workers must never execute arbitrary shell strings received over HTTP.
- Never commit private hostnames, IP addresses, API tokens, signing certificates, or project-specific credentials.
- Make sure `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings` pass before opening a pull request.

## License

By contributing, you agree that your contributions will be dual-licensed under **MIT OR Apache-2.0**.
