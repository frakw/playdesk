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

use anyhow::{Context, Result};
#[cfg(unix)]
use interprocess::local_socket::GenericFilePath;
#[cfg(windows)]
use interprocess::local_socket::GenericNamespaced;
use interprocess::local_socket::{ListenerOptions, Name, Stream, prelude::*};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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

type ActionFn = Arc<dyn Fn(Value) -> Result<Value> + Send + Sync>;

struct Inner {
    app: String,
    frames: VecDeque<(Instant, f64)>,
    inputs: VecDeque<f64>,
    nodes: Vec<ProbeNode>,
    state: HashMap<String, Value>,
    actions: HashMap<String, ActionFn>,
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
        }));

        #[cfg(unix)]
        let sock_path = probe_socket_path(&app);
        #[cfg(unix)]
        {
            if let Some(parent) = sock_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::remove_file(&sock_path);
        }

        let name = probe_socket_name(&app)?;
        let listener = ListenerOptions::new().name(name).create_sync().context("create playdesk-probe listener")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));
        }

        let bg = inner.clone();
        std::thread::Builder::new()
            .name(format!("playdesk-probe-{app}"))
            .spawn(move || {
                for conn in listener.incoming().flatten() {
                    let _ = serve_client(conn, &bg);
                }
            })
            .context("spawn playdesk-probe thread")?;

        #[cfg(unix)]
        let socket_label = sock_path.display().to_string();
        #[cfg(windows)]
        let socket_label = format!("\\\\.\\pipe\\playdesk-probe-{app}");

        Ok(Self { inner, socket_label })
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
}

/// Client for querying a running `playdesk-probe` instance by app name.
pub fn query_probe(app_name: &str, method: &str, params: Value) -> Result<Value> {
    let app = sanitize_app_name(app_name);
    let name = probe_socket_name(&app)?;
    let mut stream = Stream::connect(name).with_context(|| format!("connect to playdesk-probe for `{app}`"))?;
    let req = json!({ "id": 1, "method": method, "params": params });
    writeln!(stream, "{req}")?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let resp: Value = serde_json::from_str(&line).context("invalid probe response")?;
    if let Some(err) = resp.get("error").and_then(Value::as_str) {
        anyhow::bail!("{err}");
    }
    Ok(resp.get("result").cloned().unwrap_or(Value::Null))
}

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

#[cfg(unix)]
fn probe_socket_path(app: &str) -> std::path::PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("playdesk").join(format!("probe-{app}.sock"))
}

fn probe_socket_name(app: &str) -> Result<Name<'static>> {
    #[cfg(windows)]
    {
        Ok(format!("playdesk-probe-{app}").to_ns_name::<GenericNamespaced>()?)
    }
    #[cfg(unix)]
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
}
