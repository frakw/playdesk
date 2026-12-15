# Security Policy

## Security Model

### `playdesk` (Host & Bridge)

- `playdesk host` binds **only** to a per-user local transport (Windows named pipe / Unix domain socket) and never opens a TCP port.
- Every client connection must authenticate with a random per-session token stored in a user-private directory.
- Remote access relies strictly on your existing SSH authentication and host permissions.

### `playdesk-hub` (Web Control Plane & Remote Workers)

- **Network exposure**: `playdesk-hub` is designed for private LANs or encrypted overlay networks (such as Tailscale or WireGuard). Do **not** expose `playdesk-hub` directly to the public internet without placing an authenticating HTTPS reverse proxy in front of it.
- **Worker authentication**: On startup, `playdesk-hub` generates a 192-bit random Bearer token in `<data_dir>/token.txt` (permissions `0600` on Unix). All worker endpoints (`/api/worker/*`, `/api/source/*`, `/setup/*`) require this token.
- **Strict allowlist**: Remote workers (`mac-worker.py`, `win-worker.ps1`) only accept allowlisted target IDs and run scripts checked into your configured repository — they never accept arbitrary shell commands over the network.
- **Path traversal protection**: All uploaded artifact/screenshot filenames and log IDs are sanitized before writing or serving files.

## Reporting a Vulnerability

If you discover a security vulnerability, please report it privately via GitHub Security Advisories on `https://github.com/frakw/playdesk/security/advisories/new` rather than opening a public issue.
