# Security Policy

## Security Model

### `playdesk` (Host, Bridge & Android Driver)

- `playdesk host` binds **only** to a per-user local transport (Windows named pipe / Unix domain socket) and never opens a TCP port.
- Every client connection must authenticate with a random per-session token stored in a user-private directory (`0600` on Unix), verified in constant time.
- Remote desktop access relies strictly on your existing SSH authentication and host permissions.
- Android `adb shell input text`, `keyevent`, and `launch` arguments are shell-quoted / character-validated so input text containing shell metacharacters (`;`, `&`, `|`, `$()`, quotes) cannot execute commands on the device.

### `playdesk-hub` (Web Control Plane & Remote Workers)

- **Safe local default**: `playdesk-hub` defaults to `127.0.0.1:8080`. To expose it on a private LAN or overlay network (such as Tailscale or WireGuard), explicitly set `PLAYDESK_HUB_BIND=0.0.0.0:8080` (or `bind` in `playdesk-hub.toml`). Do **not** expose `playdesk-hub` directly to the public internet without an authenticating HTTPS reverse proxy.
- **Full endpoint authentication**: On startup, `playdesk-hub` generates a 192-bit random Bearer token in `<data_dir>/token.txt` (permissions `0600` on Unix). **All** API endpoints (`/api/state`, `/api/events`, `/api/jobs*`, `/api/matrix/run`, `/api/artifacts/*`, `/api/screenshots/*`, `/api/client/logs`, `/api/worker/*`, `/api/source/*`, `/setup/*`, and `/web-preview/*`) require authentication via either `Authorization: Bearer <token>` or an `HttpOnly; SameSite=Strict` session cookie obtained via `POST /api/auth/login`.
- **No token exposure**: `/api/state` and static HTML never return the Bearer token.
- **CSRF protection**: State-changing `POST` endpoints validate `Origin` / `Sec-Fetch-Site` headers against the request `Host` header.
- **Strict allowlist & path containment**:
  - Remote workers (`mac-worker.py`, `win-worker.ps1`) only accept allowlisted target IDs and run scripts checked into your configured repository — they never accept arbitrary shell commands over the network.
  - All `job_id` parameters are strictly validated against `^[A-Za-z0-9_-]{1,80}$` and must reference an existing job before upload; uploaded filenames and served artifact/screenshot/log paths enforce single-component path containment under `<data_dir>`.

## Reporting a Vulnerability

If you discover a security vulnerability, please report it privately via GitHub Security Advisories on `https://github.com/frakw/playdesk/security/advisories/new` rather than opening a public issue.
