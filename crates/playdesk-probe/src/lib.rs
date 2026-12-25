//! `playdesk-probe`: lightweight in-app telemetry and semantic driver for `playdesk`.
//!
//! Embed this crate in development builds of self-drawn GPU apps (such as GPUI, egui,
//! Skia, or game engines) where OS accessibility trees may be incomplete or lack
//! frame-timing metrics.
//!
//! The probe listens **only** on a per-user local IPC socket/pipe (`playdesk-probe-<app>`)
//! and exposes:
//! - Real-time frame timing (`fps`, `p50_ms`, `p95_ms`, `p99_ms`, `dropped` frames)
//! - Input-to-frame latency (`p50_ms`, `p95_ms`)
//! - Custom semantic UI nodes (`nodes`)
//! - Named application actions (`invoke_action`)
//! - Structured key-value app state (`state`)
//!
//! In a browser (`wasm32-unknown-unknown`) there is no local socket. The probe is a function on
//! the page instead, for Playwright or any other browser tool to call:
//! `JSON.parse(__playdesk["<app>"]("state", "{}"))`. Its reply has either `result` or `error`.

use anyhow::{Context, Result};
#[cfg(all(unix, not(target_os = "android")))]
use interprocess::local_socket::GenericFilePath;
#[cfg(any(windows, target_os = "android"))]
use interprocess::local_socket::GenericNamespaced;
#[cfg(not(target_arch = "wasm32"))]
use interprocess::local_socket::{ListenerOptions, Name, Stream, prelude::*};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::time::{Instant, SystemTime, UNIX_EPOCH};
#[cfg(target_arch = "wasm32")]
use web_time::{Instant, SystemTime, UNIX_EPOCH};

const MAX_FRAME_SAMPLES: usize = 600;
const MAX_INPUT_SAMPLES: usize = 120;
const DROP_THRESHOLD_MS: f64 = 16.67;

/// A custom semantic UI element published by an application.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeNode {
    pub id: String,
    pub role: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default)]
    pub rect: [i32; 4],
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<String>,
}

/// Summary of frame timing and input-to-frame latency.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricsSnapshot {
    pub app: String,
    pub sample_count: usize,
    pub window_secs: f64,
    pub fps: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub dropped: usize,
    pub input_samples: usize,
    pub input_p50_ms: Option<f64>,
    pub input_p95_ms: Option<f64>,
}

/// Metadata identifying the physical device and dev build shipping logs to `playdesk-hub`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceMeta {
    pub device_id: String,
    pub app: String,
    pub platform: String,
    pub os_version: String,
    pub build_commit: String,
}

/// One structured runtime log or panic entry shipped to `playdesk-hub`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub ts_ms: u64,
    pub level: String,
    pub tag: String,
    pub msg: String,
}

type ActionFn = Arc<dyn Fn(Value) -> Result<Value> + Send + Sync>;

struct Inner {
    app: String,
    frames: VecDeque<(Instant, f64)>,
    inputs: VecDeque<f64>,
    nodes: Vec<ProbeNode>,
    state: HashMap<String, Value>,
    actions: HashMap<String, ActionFn>,
    log_tx: Option<SyncSender<LogEntry>>,
}

impl Inner {
    fn metrics(&self) -> MetricsSnapshot {
        let mut ms: Vec<f64> = self.frames.iter().map(|(_, d)| *d).collect();
        let sample_count = ms.len();
        let dropped = ms.iter().filter(|&&d| d > DROP_THRESHOLD_MS).count();
        let window_secs = match (self.frames.front(), self.frames.back()) {
            (Some((first, _)), Some((last, _))) if sample_count >= 2 => {
                last.saturating_duration_since(*first).as_secs_f64().max(0.001)
            }
            _ => 0.0,
        };
        let fps = if window_secs > 0.0 {
            round1((sample_count.saturating_sub(1)) as f64 / window_secs)
        } else {
            0.0
        };
        ms.sort_by(|a, b| a.total_cmp(b));

        let mut inp: Vec<f64> = self.inputs.iter().copied().collect();
        inp.sort_by(|a, b| a.total_cmp(b));

        MetricsSnapshot {
            app: self.app.clone(),
            sample_count,
            window_secs: round2(window_secs),
            fps,
            p50_ms: round2(percentile(&ms, 0.50).unwrap_or(0.0)),
            p95_ms: round2(percentile(&ms, 0.95).unwrap_or(0.0)),
            p99_ms: round2(percentile(&ms, 0.99).unwrap_or(0.0)),
            dropped,
            input_samples: inp.len(),
            input_p50_ms: percentile(&inp, 0.50).map(round2),
            input_p95_ms: percentile(&inp, 0.95).map(round2),
        }
    }
}

/// Standalone, sandbox-safe real-device log & crash shipper for `playdesk-hub`.
///
/// Unlike [`Probe`], this does not open any local Unix socket or named pipe, making it safe
/// for strictly sandboxed mobile dev builds (Android & iOS) as well as desktop apps.
#[derive(Clone)]
pub struct HubLogSink {
    tx: SyncSender<LogEntry>,
}

impl HubLogSink {
    /// Start a background non-blocking log shipper to `hub_url` (`http://<lan-or-vpn-ip>:8080`).
    pub fn start(hub_url: impl Into<String>, token: impl Into<String>, meta: DeviceMeta) -> Result<Self> {
        let tx = spawn_hub_shipper(hub_url.into(), token.into(), meta)?;
        Ok(Self { tx })
    }

    /// Emit a structured log line (non-blocking; silently dropped if offline or buffer is full).
    pub fn log(&self, level: &str, tag: &str, msg: impl Into<String>) {
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let _ = self.tx.try_send(LogEntry {
            ts_ms,
            level: level.to_ascii_uppercase(),
            tag: tag.to_string(),
            msg: msg.into(),
        });
    }
}

fn spawn_hub_shipper(hub_url: String, token: String, meta: DeviceMeta) -> Result<SyncSender<LogEntry>> {
    let (host_port, base_path) = parse_http_url(&hub_url)?;
    let (tx, rx) = mpsc::sync_channel::<LogEntry>(512);

    std::thread::Builder::new()
        .name("playdesk-log-shipper".into())
        .spawn(move || {
            let mut batch: Vec<LogEntry> = Vec::with_capacity(40);
            let mut last_flush = Instant::now();
            loop {
                match rx.recv_timeout(Duration::from_millis(500)) {
                    Ok(entry) => {
                        let urgent = entry.level.eq_ignore_ascii_case("error")
                            || entry.level.eq_ignore_ascii_case("panic");
                        batch.push(entry);
                        if urgent || batch.len() >= 32 || last_flush.elapsed() >= Duration::from_millis(1500) {
                            let _ = post_client_logs(&host_port, &base_path, &token, &meta, &batch);
                            batch.clear();
                            last_flush = Instant::now();
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if !batch.is_empty() && last_flush.elapsed() >= Duration::from_millis(1500) {
                            let _ = post_client_logs(&host_port, &base_path, &token, &meta, &batch);
                            batch.clear();
                            last_flush = Instant::now();
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        if !batch.is_empty() {
                            let _ = post_client_logs(&host_port, &base_path, &token, &meta, &batch);
                        }
                        break;
                    }
                }
            }
        })
        .context("spawn playdesk-log-shipper thread")?;
    Ok(tx)
}

/// Handle to a running in-app probe server.
#[derive(Clone)]
pub struct Probe {
    inner: Arc<Mutex<Inner>>,
    socket_label: String,
}

impl Probe {
    /// Start a background probe listener for `app_name` on a per-user local pipe/socket.
    pub fn start(app_name: impl Into<String>) -> Result<Self> {
        let app = sanitize_app_name(&app_name.into());
        let inner = Arc::new(Mutex::new(Inner {
            app: app.clone(),
            frames: VecDeque::with_capacity(MAX_FRAME_SAMPLES),
            inputs: VecDeque::with_capacity(MAX_INPUT_SAMPLES),
            nodes: Vec::new(),
            state: HashMap::new(),
            actions: HashMap::new(),
            log_tx: None,
        }));

        let socket_label = Self::listen(&app, &inner)?;
        Ok(Self { inner, socket_label })
    }

    /// Put the probe on the page as `globalThis.__playdesk[app]`
    #[cfg(target_arch = "wasm32")]
    fn listen(app: &str, inner: &Arc<Mutex<Inner>>) -> Result<String> {
        use wasm_bindgen::{JsCast, JsValue, closure::Closure};
        let js = |e: JsValue| anyhow::anyhow!("publish playdesk-probe on the page: {e:?}");
        let inner = inner.clone();
        let query = Closure::<dyn Fn(String, Option<String>) -> String>::new(move |method: String, params: Option<String>| {
            let params = params.as_deref().filter(|p| !p.is_empty()).map_or(Ok(Value::Null), serde_json::from_str);
            let reply = params.context("bad json").and_then(|p| handle_request(&inner, &method, p));
            match reply {
                Ok(res) => json!({ "result": res }),
                Err(e) => json!({ "error": e.to_string() }),
            }
            .to_string()
        });
        let global = js_sys::global();
        let key = JsValue::from_str("__playdesk");
        let mut probes = js_sys::Reflect::get(&global, &key).map_err(js)?;
        if !probes.is_object() {
            probes = js_sys::Object::new().into();
            js_sys::Reflect::set(&global, &key, &probes).map_err(js)?;
        }
        js_sys::Reflect::set(&probes, &JsValue::from_str(app), query.as_ref().unchecked_ref()).map_err(js)?;
        // The page keeps the function for as long as it is open
        query.forget();
        Ok(format!("globalThis.__playdesk[\"{app}\"]"))
    }

    /// Serve the probe on its local socket or pipe from a background thread
    #[cfg(not(target_arch = "wasm32"))]
    fn listen(app: &str, inner: &Arc<Mutex<Inner>>) -> Result<String> {
        #[cfg(all(unix, not(target_os = "android")))]
        let sock_path = probe_socket_path(app);
        #[cfg(all(unix, not(target_os = "android")))]
        {
            if let Some(parent) = sock_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::remove_file(&sock_path);
        }

        let name = probe_socket_name(app)?;
        let listener = ListenerOptions::new().name(name).create_sync().context("create playdesk-probe listener")?;
        #[cfg(all(unix, not(target_os = "android")))]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));
        }

        let bg = inner.clone();
        std::thread::Builder::new()
            .name(format!("playdesk-probe-{app}"))
            .spawn(move || {
                for conn in listener.incoming().flatten() {
                    #[cfg(target_os = "android")]
                    if !android_peer_allowed(&conn) {
                        continue;
                    }
                    let _ = serve_client(conn, &bg);
                }
            })
            .context("spawn playdesk-probe thread")?;

        #[cfg(target_os = "android")]
        let socket_label = format!("localabstract:{}", android_socket_name(app));
        #[cfg(all(unix, not(target_os = "android")))]
        let socket_label = sock_path.display().to_string();
        #[cfg(windows)]
        let socket_label = format!("\\\\.\\pipe\\playdesk-probe-{app}");

        Ok(socket_label)
    }

    /// Location of the local socket / named pipe.
    pub fn endpoint(&self) -> &str {
        &self.socket_label
    }

    /// Record the duration of one rendered frame.
    pub fn record_frame(&self, duration: Duration) {
        let mut g = self.inner.lock().unwrap();
        if g.frames.len() >= MAX_FRAME_SAMPLES {
            g.frames.pop_front();
        }
        g.frames.push_back((Instant::now(), duration.as_secs_f64() * 1000.0));
    }

    /// Record input-to-frame latency (from input event timestamp to frame presentation).
    pub fn record_input_latency(&self, latency: Duration) {
        let mut g = self.inner.lock().unwrap();
        if g.inputs.len() >= MAX_INPUT_SAMPLES {
            g.inputs.pop_front();
        }
        g.inputs.push_back(latency.as_secs_f64() * 1000.0);
    }

    /// Publish the current list of semantic UI nodes.
    pub fn set_nodes(&self, nodes: Vec<ProbeNode>) {
        self.inner.lock().unwrap().nodes = nodes;
    }

    /// Set a key-value entry in the exposed application state.
    pub fn set_state(&self, key: impl Into<String>, value: Value) {
        self.inner.lock().unwrap().state.insert(key.into(), value);
    }

    /// Register a named action that an agent can invoke via `playdesk app action <name>`.
    pub fn register_action<F>(&self, name: impl Into<String>, handler: F)
    where
        F: Fn(Value) -> Result<Value> + Send + Sync + 'static,
    {
        self.inner.lock().unwrap().actions.insert(name.into(), Arc::new(handler));
    }

    /// Capture a local snapshot of frame/input metrics.
    pub fn metrics(&self) -> MetricsSnapshot {
        self.inner.lock().unwrap().metrics()
    }

    /// Enable non-blocking dev-build log & crash shipping to a `playdesk-hub` over LAN/VPN.
    ///
    /// Uses a bounded background ring buffer (`512` entries) so offline devices never block UI threads.
    /// Intended for development / internal test builds only.
    pub fn enable_hub_sink(&self, hub_url: impl Into<String>, token: impl Into<String>, meta: DeviceMeta) -> Result<()> {
        let tx = spawn_hub_shipper(hub_url.into(), token.into(), meta)?;
        self.inner.lock().unwrap().log_tx = Some(tx);
        Ok(())
    }

    /// Emit a structured log entry (non-blocking; silently dropped if hub sink is disabled or offline).
    pub fn log(&self, level: &str, tag: &str, msg: impl Into<String>) {
        if let Some(tx) = self.inner.lock().unwrap().log_tx.as_ref() {
            let ts_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let _ = tx.try_send(LogEntry {
                ts_ms,
                level: level.to_ascii_uppercase(),
                tag: tag.to_string(),
                msg: msg.into(),
            });
        }
    }

    /// Wrap the process panic hook so uncaught panics on real devices ship immediately to `playdesk-hub`.
    pub fn install_panic_hook(&self) {
        let probe = self.clone();
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let loc = info
                .location()
                .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
                .unwrap_or_else(|| "unknown".into());
            let payload = info
                .payload()
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
                .unwrap_or("panic");
            probe.log("PANIC", "panic", format!("{payload} at {loc}"));
            // Give the shipping thread time to send; a browser page has neither threads nor sleep
            #[cfg(not(target_arch = "wasm32"))]
            std::thread::sleep(Duration::from_millis(150));
            prev(info);
        }));
    }
}

fn parse_http_url(url: &str) -> Result<(String, String)> {
    let stripped = url
        .strip_prefix("http://")
        .with_context(|| format!("hub sink currently expects plain LAN/VPN http:// URL, got `{url}`"))?;
    let (host_port, path) = match stripped.find('/') {
        Some(idx) => (&stripped[..idx], &stripped[idx..]),
        None => (stripped, ""),
    };
    let host_port = if host_port.contains(':') {
        host_port.to_string()
    } else {
        format!("{host_port}:80")
    };
    Ok((host_port, path.trim_end_matches('/').to_string()))
}

fn post_client_logs(host_port: &str, base_path: &str, token: &str, meta: &DeviceMeta, entries: &[LogEntry]) -> Result<()> {
    let body = serde_json::to_vec(&json!({
        "device_id": meta.device_id,
        "app": meta.app,
        "platform": meta.platform,
        "os_version": meta.os_version,
        "build_commit": meta.build_commit,
        "entries": entries,
    }))?;
    let addr = host_port
        .to_socket_addrs()?
        .next()
        .with_context(|| format!("failed to resolve `{host_port}`"))?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let req = format!(
        "POST {base_path}/api/client/logs HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(req.as_bytes())?;
    stream.write_all(&body)?;
    stream.flush()?;
    // Wait for the HTTP status line before closing the socket; otherwise async
    // servers (hyper/axum) may observe early EOF/RST and cancel request handling.
    let mut reader = BufReader::new(stream);
    let mut status = String::new();
    reader.read_line(&mut status)?;
    let code = status
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    anyhow::ensure!(
        (200..300).contains(&code),
        "hub log ingest rejected: {}",
        status.trim()
    );
    Ok(())
}

/// Client for querying a running `playdesk-probe` instance by app name.
#[cfg(not(target_arch = "wasm32"))]
pub fn query_probe(app_name: &str, method: &str, params: Value) -> Result<Value> {
    let app = sanitize_app_name(app_name);
    let name = probe_socket_name(&app)?;
    let connected = Stream::connect(name);
    // No such app on the Mac itself: try the iOS Simulator
    #[cfg(target_os = "macos")]
    let connected = connected.or_else(|e| {
        let Some(home) = std::env::var_os("HOME") else { return Err(e) };
        let sim = simulator_socket_path(home.as_ref(), &app).to_fs_name::<GenericFilePath>()?;
        Stream::connect(sim).map_err(|_| e)
    });
    let stream = connected.with_context(|| format!("connect to playdesk-probe for `{app}`"))?;
    query_probe_on(stream, method, params)
}

/// Send one query over an open connection to a probe, such as a port forwarded by `adb`.
pub fn query_probe_on(mut stream: impl Read + Write, method: &str, params: Value) -> Result<Value> {
    let req = json!({ "id": 1, "method": method, "params": params });
    writeln!(stream, "{req}")?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        anyhow::bail!("the probe closed the connection (is the app running?)");
    }
    let resp: Value = serde_json::from_str(&line).context("invalid probe response")?;
    if let Some(err) = resp.get("error").and_then(Value::as_str) {
        anyhow::bail!("{err}");
    }
    Ok(resp.get("result").cloned().unwrap_or(Value::Null))
}

#[cfg(not(target_arch = "wasm32"))]
fn serve_client(conn: Stream, inner: &Arc<Mutex<Inner>>) -> Result<()> {
    let mut r = BufReader::new(conn);
    let mut line = String::new();
    while r.read_line(&mut line)? > 0 {
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let _ = writeln!(r.get_mut(), "{}", json!({ "id": 0, "error": format!("bad json: {e}") }));
                line.clear();
                continue;
            }
        };
        let id = req.get("id").and_then(Value::as_u64).unwrap_or(0);
        let method = req.get("method").and_then(Value::as_str).unwrap_or_default();
        let params = req.get("params").cloned().unwrap_or(Value::Null);

        let reply = match handle_request(inner, method, params) {
            Ok(res) => json!({ "id": id, "result": res }),
            Err(e) => json!({ "id": id, "error": e.to_string() }),
        };
        writeln!(r.get_mut(), "{reply}")?;
        r.get_mut().flush()?;
        line.clear();
    }
    Ok(())
}

fn handle_request(inner: &Arc<Mutex<Inner>>, method: &str, params: Value) -> Result<Value> {
    match method {
        "metrics" => {
            let snap = inner.lock().unwrap().metrics();
            Ok(serde_json::to_value(snap)?)
        }
        "tree" | "nodes" => {
            let g = inner.lock().unwrap();
            Ok(json!({ "app": g.app, "nodes": g.nodes }))
        }
        "state" => {
            let g = inner.lock().unwrap();
            Ok(json!({ "app": g.app, "state": g.state }))
        }
        "actions" => {
            let g = inner.lock().unwrap();
            let mut names: Vec<String> = g.actions.keys().cloned().collect();
            names.sort();
            Ok(json!({ "app": g.app, "actions": names }))
        }
        "invoke" | "action" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .context("missing action `name`")?;
            let args = params.get("args").cloned().unwrap_or(Value::Null);
            let handler = inner
                .lock()
                .unwrap()
                .actions
                .get(name)
                .cloned()
                .with_context(|| format!("unknown app action `{name}`"))?;
            handler(args)
        }
        other => anyhow::bail!("unknown probe method `{other}`"),
    }
}

pub fn sanitize_app_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c.to_ascii_lowercase() } else { '-' })
        .collect();
    if clean.is_empty() { "app".into() } else { clean }
}

/// Name of the abstract socket a probe listens on under Android, where an app has no
/// directory that `adb` can also reach. Connect with `adb forward tcp:0 localabstract:<name>`.
pub fn android_socket_name(app_name: &str) -> String {
    format!("playdesk-probe-{}", sanitize_app_name(app_name))
}

/// Any app on the device can open an abstract socket, so accept only `adb` (shell or root) and
/// the app itself.
#[cfg(target_os = "android")]
fn android_peer_allowed(conn: &Stream) -> bool {
    use std::os::unix::fs::MetadataExt;
    const ROOT: u32 = 0;
    const SHELL: u32 = 2000;
    let Some(peer) = conn.peer_creds().ok().and_then(|c| c.euid()) else { return false };
    let own = std::fs::metadata("/proc/self").map(|m| m.uid()).ok();
    peer == ROOT || peer == SHELL || Some(peer) == own
}

#[cfg(all(unix, not(target_os = "android")))]
fn probe_socket_path(app: &str) -> std::path::PathBuf {
    // An app in the iOS Simulator is a process on the Mac, but its own temporary directory has
    // a path too long for a socket. Use the Mac user's cache directory instead.
    #[cfg(all(target_os = "ios", target_abi = "sim"))]
    if std::env::var_os("XDG_RUNTIME_DIR").is_none()
        && let Some(home) = std::env::var_os("SIMULATOR_HOST_HOME")
    {
        return simulator_socket_path(home.as_ref(), app);
    }
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("playdesk").join(format!("probe-{app}.sock"))
}

/// Where a probe inside the iOS Simulator listens, given the Mac user's home directory
#[cfg(any(target_os = "macos", all(target_os = "ios", target_abi = "sim")))]
fn simulator_socket_path(home: &std::path::Path, app: &str) -> std::path::PathBuf {
    home.join("Library/Caches/playdesk").join(format!("sim-{app}.sock"))
}

#[cfg(not(target_arch = "wasm32"))]
fn probe_socket_name(app: &str) -> Result<Name<'static>> {
    #[cfg(any(windows, target_os = "android"))]
    {
        Ok(format!("playdesk-probe-{app}").to_ns_name::<GenericNamespaced>()?)
    }
    #[cfg(all(unix, not(target_os = "android")))]
    {
        Ok(probe_socket_path(app).to_fs_name::<GenericFilePath>()?)
    }
}

fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted.get(idx).copied()
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_and_ipc_roundtrip() {
        let app = format!("test-probe-{}", std::process::id());
        let probe = Probe::start(&app).expect("start probe");
        probe.record_frame(Duration::from_millis(4));
        probe.record_frame(Duration::from_millis(8));
        probe.record_frame(Duration::from_millis(22));
        probe.record_input_latency(Duration::from_millis(9));
        probe.set_state("route", json!("/home"));
        probe.set_nodes(vec![ProbeNode {
            id: "btn-compose".into(),
            role: "button".into(),
            name: "Compose".into(),
            value: None,
            rect: [10, 20, 100, 36],
            actions: vec!["invoke".into()],
        }]);
        probe.register_action("ping", |args| Ok(json!({ "pong": args })));

        let metrics = query_probe(&app, "metrics", Value::Null).expect("query metrics");
        assert_eq!(metrics["sample_count"], 3);
        assert_eq!(metrics["dropped"], 1);
        assert_eq!(metrics["input_samples"], 1);

        let tree = query_probe(&app, "tree", Value::Null).expect("query tree");
        assert_eq!(tree["nodes"][0]["id"], "btn-compose");

        let res = query_probe(&app, "action", json!({ "name": "ping", "args": 42 })).expect("invoke action");
        assert_eq!(res["pong"], 42);
    }

    #[test]
    fn hub_sink_ships_logs_to_local_http_listener() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let addr = listener.local_addr().unwrap();
        let recv_handle = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(sock.try_clone().expect("clone sock"));
            let mut raw = String::new();
            let mut content_len: usize = 0;
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).expect("read header");
                if n == 0 || line == "\r\n" || line == "\n" {
                    raw.push_str(&line);
                    break;
                }
                if let Some((k, v)) = line.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
                raw.push_str(&line);
            }
            let mut body = vec![0u8; content_len];
            reader.read_exact(&mut body).expect("read body");
            raw.push_str(&String::from_utf8_lossy(&body));
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
            let _ = sock.flush();
            raw
        });

        let app = format!("test-sink-{}", std::process::id());
        let probe = Probe::start(&app).expect("start probe");
        probe
            .enable_hub_sink(
                format!("http://{addr}"),
                "tok-123",
                DeviceMeta {
                    device_id: "pixel-9".into(),
                    app: "demo".into(),
                    platform: "android".into(),
                    os_version: "Android 15".into(),
                    build_commit: "abc1234".into(),
                },
            )
            .expect("enable hub sink");
        probe.log("error", "renderer", "vkQueuePresent failed");

        let raw = recv_handle.join().expect("join listener");
        assert!(raw.starts_with("POST /api/client/logs HTTP/1.1"));
        assert!(raw.contains("Authorization: Bearer tok-123"));
        assert!(raw.contains("vkQueuePresent failed"));
    }
}
