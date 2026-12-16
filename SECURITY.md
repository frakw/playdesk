# Security Policy

## Security Model

### `playdesk` (Host, Bridge & Android Driver)

- `playdesk host` binds **only** to a per-user local transport (Windows named pipe / Unix domain socket) and never opens a TCP port.
- Every client connection must authenticate with a random per-session token stored in a user-private directory (`0600` on Unix), verified in constant time.
- Concurrent IPC clients track UI tree snapshot generations (`tree_gen`) so a stale `invoke`/`set_value` call from one client cannot accidentally act on elements from another client's `tree` call.
- Remote desktop access relies strictly on your existing SSH authentication and host permissions.
- Android `adb shell input text` is POSIX single-quote escaped (rejecting control characters), `keyevent` and `launch` validate allowed character sets, and `kill` strictly requires a numeric `u64` PID so string payloads cannot execute commands on the device.

### `playdesk-hub` (Web Control Plane & Remote Workers)

- **Safe local default**: Both `playdesk-hub` and `playdesk-hub.example.toml` default to `127.0.0.1:8080`. To expose the hub on a private LAN or overlay network (such as Tailscale or WireGuard), explicitly set `PLAYDESK_HUB_BIND=0.0.0.0:8080` (or `bind` in `playdesk-hub.toml`). Do **not** expose `playdesk-hub` directly to the public internet without an authenticating HTTPS reverse proxy.
- **Full endpoint authentication & revocable sessions**: On startup, `playdesk-hub` generates a 192-bit random Bearer token in `<data_dir>/token.txt` (permissions `0600` on Unix). **All** API, SSE, artifact, screenshot, log, and setup endpoints require authentication via either `Authorization: Bearer <token>` or a server-tracked random 256-bit `HttpOnly; SameSite=Strict` session cookie issued by `POST /api/auth/login`. Calling `POST /api/auth/logout` revokes the session server-side immediately **and closes any active SSE `/api/events` streams** belonging to that session.
- **No token exposure**: `/api/state` and static HTML never return the Bearer token. `/setup/install-mac.sh` (which renders the Bearer token into the install script) requires the Bearer token directly and does not accept session cookies.
- **Isolated Web Preview origin & CSRF protection**:
  - Web/WASM previews are served on a **separate HTTP port** (`PLAYDESK_HUB_PREVIEW_BIND`, defaulting to `<bind_host>:<port+1>`, e.g. `127.0.0.1:8081`) so previewed JavaScript/WASM runs on a completely separate browser origin from the Hub (`:8080`).
  - Access to the preview server uses single-use 60-second preview tickets (`POST /api/preview/session` → `GET /_auth?pt=<ticket>` on the preview port) that issue a dedicated `playdesk_preview_session` cookie rejected by the Hub control plane; preview responses enforce `Content-Security-Policy: default-src 'self' ...; connect-src 'self' ...; frame-ancestors 'none'` so WASM `fetch()` works on the preview origin while remaining isolated from the Hub.
  - All `/api/*` and `/setup/*` endpoints validate `Origin` / `Sec-Fetch-Site` headers (rejecting `Origin: null` and cross-site/cross-origin requests with `403 Forbidden`).
- **Strict allowlist & path containment**:
  - Remote workers (`mac-worker.py`, `win-worker.ps1`) only accept allowlisted target IDs and run scripts checked into your configured repository — they never accept arbitrary shell commands over the network.
  - All `job_id` parameters are strictly validated against `^[A-Za-z0-9_-]{1,80}$` and must reference an existing job before upload; uploaded filenames and served artifact/screenshot/log paths enforce single-component path containment under `<data_dir>`.

## Reporting a Vulnerability

If you discover a security vulnerability, please report it privately via GitHub Security Advisories on `https://github.com/frakw/playdesk/security/advisories/new` rather than opening a public issue.
