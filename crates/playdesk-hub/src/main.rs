//! playdesk-hub: cross-platform build & device-lab control plane and live SSE web dashboard.
//!
//! Configuration is loaded from `playdesk-hub.toml` (or `PLAYDESK_HUB_CONFIG`), with
//! environment overrides (`PLAYDESK_HUB_BIND`, `PLAYDESK_HUB_DATA`, `PLAYDESK_HUB_REPO`,
//! `PLAYDESK_HUB_SCRIPTS`, `PLAYDESK_HUB_PROJECT`) and sensible built-in defaults.

use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{
        Html, IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    convert::Infallible,
    path::{Path as FsPath, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::{Mutex, Notify, broadcast},
};
use tower_http::services::ServeDir;

const INDEX_HTML: &str = include_str!("../assets/index.html");
const MAC_WORKER_PY: &str = include_str!("../assets/mac-worker.py");
const INSTALL_MAC_SH: &str = include_str!("../assets/install-mac.sh");
const WIN_WORKER_PS1: &str = include_str!("../assets/win-worker.ps1");

const MAX_LOG_LINES: usize = 3500;
const MAX_UPLOAD_BYTES: usize = 600 * 1024 * 1024; // 600 MiB
const MAX_JOBS_IN_MEMORY: usize = 200;
const WORKER_OFFLINE_SECS: u64 = 20;
const WORKER_STALE_JOB_SECS: u64 = 60;
const SESSION_COOKIE_NAME: &str = "playdesk_session";
const PREVIEW_COOKIE_NAME: &str = "playdesk_preview_session";
const MAX_ACTIVE_SESSIONS: usize = 32;
const PREVIEW_TICKET_TTL_SECS: u64 = 60;
/// CSP for the dedicated Web Preview origin (`preview_bind`, separate port from Hub).
/// Because it runs on an isolated origin, `'self'` allows JS/CSS/WASM `fetch()` on the preview
/// server itself while blocking any cross-origin requests to the Hub control plane.
const WEB_PREVIEW_CSP: &str = "default-src 'self' 'unsafe-inline' 'unsafe-eval' blob: data:; connect-src 'self' blob: data:; img-src 'self' blob: data:; frame-ancestors 'none'";

#[derive(Clone, Debug, Serialize, Deserialize)]
struct TargetSpec {
    id: String,
    platform: String,
    label: String,
    runner: String, // "local" | "macos" | "windows"
    #[serde(default)]
    description: String,
}

#[derive(Clone, Debug, Deserialize, Default)]
struct HubSection {
    project_name: Option<String>,
    bind: Option<String>,
    preview_bind: Option<String>,
    repo_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    scripts_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Default)]
struct HubConfigFile {
    #[serde(default)]
    hub: HubSection,
    #[serde(default)]
    targets: Vec<TargetSpec>,
}

fn default_targets() -> Vec<TargetSpec> {
    vec![
        TargetSpec {
            id: "core-test".into(),
            platform: "core".into(),
            label: "Unit Tests".into(),
            runner: "local".into(),
            description: "Run workspace unit tests on the hub host".into(),
        },
        TargetSpec {
            id: "linux".into(),
            platform: "linux".into(),
            label: "Linux (Native)".into(),
            runner: "local".into(),
            description: "Build native Linux binary via scripts/build-linux.sh".into(),
        },
        TargetSpec {
            id: "android".into(),
            platform: "android".into(),
            label: "Android APK".into(),
            runner: "local".into(),
            description: "Build Android APK and optionally test on headless emulator".into(),
        },
        TargetSpec {
            id: "web".into(),
            platform: "web".into(),
            label: "Web (WASM)".into(),
            runner: "local".into(),
            description: "Build WebAssembly bundle and publish to the isolated Web Preview port".into(),
        },
        TargetSpec {
            id: "windows".into(),
            platform: "windows".into(),
            label: "Windows (Native)".into(),
            runner: "windows".into(),
            description: "Build native Windows executable on a connected Windows Worker".into(),
        },
        TargetSpec {
            id: "mac-check".into(),
            platform: "macos".into(),
            label: "macOS Health Check".into(),
            runner: "macos".into(),
            description: "Inspect Xcode, Rust, iOS Simulators, and signing certs on the Mac Worker".into(),
        },
        TargetSpec {
            id: "macos".into(),
            platform: "macos".into(),
            label: "macOS (.app / .dmg)".into(),
            runner: "macos".into(),
            description: "Build native macOS app bundle and installer DMG on a Mac Worker".into(),
        },
        TargetSpec {
            id: "ios-sim".into(),
            platform: "ios".into(),
            label: "iOS Simulator".into(),
            runner: "macos".into(),
            description: "Build for iOS Simulator, boot device, and upload a screenshot".into(),
        },
        TargetSpec {
            id: "ios-ipa".into(),
            platform: "ios".into(),
            label: "iOS Device (.ipa)".into(),
            runner: "macos".into(),
            description: "Build and package an iOS device .ipa on a Mac Worker".into(),
        },
    ]
}

fn load_config(path: Option<&FsPath>) -> HubConfigFile {
    let candidate = path
        .map(PathBuf::from)
        .or_else(|| std::env::var("PLAYDESK_HUB_CONFIG").ok().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("playdesk-hub.toml"));
    if let Ok(raw) = std::fs::read_to_string(&candidate) {
        match toml::from_str::<HubConfigFile>(&raw) {
            Ok(cfg) => return cfg,
            Err(e) => eprintln!("warning: failed to parse {}: {e}", candidate.display()),
        }
    }
    HubConfigFile::default()
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum JobStatus {
    Queued,
    Running,
    Success,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ArtifactInfo {
    name: String,
    target: String,
    size: u64,
    sha256: String,
    created_at: DateTime<Utc>,
    job_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ScreenshotInfo {
    name: String,
    target: String,
    label: String,
    created_at: DateTime<Utc>,
    job_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct JobMetrics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    p50_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    p95_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dropped: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mem_mb: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    startup_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tree_snapshot: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Job {
    id: String,
    target: String,
    title: String,
    runner: String,
    status: JobStatus,
    worker_id: Option<String>,
    commit: String,
    created_at: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
    duration_secs: Option<f64>,
    exit_code: Option<i32>,
    #[serde(default)]
    summary: String,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    logs: Vec<String>,
    #[serde(default)]
    artifacts: Vec<ArtifactInfo>,
    #[serde(default)]
    screenshots: Vec<ScreenshotInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metrics: Option<JobMetrics>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct WorkerTelemetry {
    #[serde(default)]
    cpu_pct: Option<f32>,
    #[serde(default)]
    mem_used_gb: Option<f32>,
    #[serde(default)]
    mem_total_gb: Option<f32>,
    #[serde(default)]
    disk_free_gb: Option<f32>,
    #[serde(default)]
    battery_pct: Option<f32>,
    #[serde(default)]
    battery_charging: Option<bool>,
    #[serde(default)]
    xcode_version: Option<String>,
    #[serde(default)]
    rust_version: Option<String>,
    #[serde(default)]
    simulators: Vec<String>,
    #[serde(default)]
    signing_identities: Vec<String>,
    #[serde(default)]
    chip: Option<String>,
    #[serde(default)]
    os_version: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct WorkerRecord {
    id: String,
    name: String,
    os: String,
    arch: String,
    hostname: String,
    capabilities: Vec<String>,
    status: String,
    current_job: Option<String>,
    last_seen: DateTime<Utc>,
    #[serde(skip)]
    last_seen_mono: Option<Instant>,
    online: bool,
    telemetry: WorkerTelemetry,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct LocalTelemetry {
    hostname: String,
    ips: Vec<String>,
    cpu_load: String,
    mem_used_gb: f32,
    mem_total_gb: f32,
    disk_free_gb: f32,
    emulator_status: String,
    git_branch: String,
    git_commit: String,
    git_subject: String,
    web_preview_ready: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ClientLogEntry {
    ts: DateTime<Utc>,
    device_id: String,
    app: String,
    platform: String,
    os_version: String,
    build_commit: String,
    level: String,
    tag: String,
    msg: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum SseEvent {
    StateUpdated,
    JobLog { job_id: String, lines: Vec<String> },
    JobChanged { job_id: String, status: JobStatus },
    WorkerChanged { worker_id: String, online: bool },
    ClientLog { device_id: String, count: usize },
}

struct HubState {
    project_name: String,
    targets: Vec<TargetSpec>,
    data_dir: PathBuf,
    repo_dir: PathBuf,
    scripts_dir: PathBuf,
    token: String,
    /// Active Hub sessions in FIFO insertion order (oldest evicted first at MAX_ACTIVE_SESSIONS)
    sessions: Mutex<VecDeque<String>>,
    /// Single-use preview ticket -> (created_at, parent hub session_id if minted from cookie)
    preview_tickets: Mutex<HashMap<String, (Instant, Option<String>)>>,
    /// Active preview session -> parent hub session_id (revoked together on hub logout/eviction)
    preview_sessions: Mutex<HashMap<String, Option<String>>>,
    port: u16,
    preview_port: u16,
    jobs: Mutex<Vec<Job>>,
    workers: Mutex<HashMap<String, WorkerRecord>>,
    client_logs: Mutex<VecDeque<ClientLogEntry>>,
    local: Mutex<LocalTelemetry>,
    cancelled: Mutex<HashMap<String, bool>>,
    tx: broadcast::Sender<SseEvent>,
    session_revoked_tx: broadcast::Sender<String>,
    worker_notify: Notify,
    local_notify: Notify,
}

impl HubState {
    fn emit(&self, ev: SseEvent) {
        let _ = self.tx.send(ev);
    }

    fn target_spec(&self, id: &str) -> Option<&TargetSpec> {
        self.targets.iter().find(|t| t.id == id)
    }

    async fn save_jobs(&self) {
        let jobs = self.jobs.lock().await;
        let trimmed: Vec<Job> = jobs
            .iter()
            .take(60)
            .map(|j| {
                let mut c = j.clone();
                if c.logs.len() > 200 {
                    c.logs = c.logs[c.logs.len() - 200..].to_vec();
                }
                c
            })
            .collect();
        drop(jobs);
        let p = self.data_dir.join("jobs.json");
        let tmp = p.with_extension("json.tmp");
        if let Ok(json) = serde_json::to_string_pretty(&trimmed)
            && tokio::fs::write(&tmp, json).await.is_ok()
        {
            let _ = tokio::fs::rename(&tmp, &p).await;
        }
    }

    async fn append_logs(&self, job_id: &str, lines: Vec<String>) {
        if lines.is_empty() || !is_safe_id(job_id) {
            return;
        }
        let Some(log_file) = safe_child_path(&self.data_dir.join("logs"), &format!("{job_id}.log")) else {
            return;
        };
        if let Ok(mut f) = tokio::fs::OpenOptions::new().create(true).append(true).open(&log_file).await {
            use tokio::io::AsyncWriteExt;
            let mut buf = String::new();
            for l in &lines {
                buf.push_str(l);
                buf.push('\n');
            }
            let _ = f.write_all(buf.as_bytes()).await;
        }
        {
            let mut jobs = self.jobs.lock().await;
            if let Some(j) = jobs.iter_mut().find(|j| j.id == job_id) {
                j.logs.extend(lines.iter().cloned());
                if j.logs.len() > MAX_LOG_LINES {
                    let drop_n = j.logs.len() - MAX_LOG_LINES;
                    j.logs.drain(0..drop_n);
                }
            }
        }
        self.emit(SseEvent::JobLog { job_id: job_id.to_string(), lines });
    }
}

fn load_or_create_token(data_dir: &FsPath) -> String {
    let p = data_dir.join("token.txt");
    if let Ok(t) = std::fs::read_to_string(&p) {
        let trimmed = t.trim().to_string();
        if trimmed.len() >= 32 {
            return trimmed;
        }
    }
    let mut raw = [0u8; 24];
    let _ = getrandom::fill(&mut raw);
    let token = hex::encode(raw);
    let _ = std::fs::create_dir_all(data_dir);
    let _ = std::fs::write(&p, format!("{token}\n"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
    }
    token
}

fn load_jobs(data_dir: &FsPath) -> Vec<Job> {
    let p = data_dir.join("jobs.json");
    let mut jobs: Vec<Job> = std::fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    for j in &mut jobs {
        if j.status == JobStatus::Running {
            j.status = JobStatus::Failed;
            j.summary = "Interrupted by hub restart".into();
            j.finished_at = Some(Utc::now());
        }
    }
    jobs
}

fn ct_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn new_session_id() -> String {
    let mut raw = [0u8; 32];
    let _ = getrandom::fill(&mut raw);
    hex::encode(raw)
}

fn extract_cookie_named(headers: &HeaderMap, cookie_name: &str) -> Option<String> {
    let prefix = format!("{cookie_name}=");
    for hv in headers.get_all(header::COOKIE) {
        let Ok(raw) = hv.to_str() else { continue };
        for pair in raw.split(';') {
            let pair = pair.trim();
            if let Some(val) = pair.strip_prefix(&prefix) {
                let v = val.trim();
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

fn extract_session_cookie(headers: &HeaderMap) -> Option<String> {
    extract_cookie_named(headers, SESSION_COOKIE_NAME)
}

fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn safe_child_path(base: &FsPath, name: &str) -> Option<PathBuf> {
    let p = FsPath::new(name);
    let mut comps = p.components();
    match (comps.next(), comps.next()) {
        (Some(std::path::Component::Normal(_)), None) => Some(base.join(name)),
        _ => None,
    }
}

fn is_safe_hub_url(url: &str) -> bool {
    if url.len() > 256 || (!url.starts_with("http://") && !url.starts_with("https://")) {
        return false;
    }
    url.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b':' | b'/' | b'.' | b'-' | b'_' | b'[' | b']')
    })
}

fn check_token(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .is_some_and(|t| ct_eq(t, expected))
}

async fn check_session_cookie(headers: &HeaderMap, state: &HubState) -> bool {
    let Some(candidate) = extract_session_cookie(headers) else {
        return false;
    };
    let sessions = state.sessions.lock().await;
    sessions.iter().any(|active| ct_eq(active, &candidate))
}

async fn check_auth(headers: &HeaderMap, state: &HubState) -> bool {
    check_token(headers, &state.token) || check_session_cookie(headers, state).await
}

async fn touch_worker_by_job(state: &HubState, job_id: &str) {
    let worker_id = {
        let jobs = state.jobs.lock().await;
        jobs.iter().find(|j| j.id == job_id).and_then(|j| j.worker_id.clone())
    };
    if let Some(wid) = worker_id {
        let mut workers = state.workers.lock().await;
        if let Some(w) = workers.get_mut(&wid) {
            w.last_seen = Utc::now();
            w.last_seen_mono = Some(Instant::now());
            w.online = true;
        }
    }
}

fn check_origin(headers: &HeaderMap) -> bool {
    if let Some(sfs) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok())
        && sfs.eq_ignore_ascii_case("cross-site")
    {
        return false;
    }
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    if origin.eq_ignore_ascii_case("null") {
        return false;
    }
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let origin_host = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .map(|s| s.trim_end_matches('/'));
    origin_host.is_some_and(|oh| oh.eq_ignore_ascii_case(host))
}

fn unauthorized() -> Response {
    (StatusCode::UNAUTHORIZED, Json(serde_json::json!({ "error": "authentication required" }))).into_response()
}

fn forbidden_origin() -> Response {
    (StatusCode::FORBIDDEN, Json(serde_json::json!({ "error": "cross-origin request rejected" }))).into_response()
}

fn bad_job_id() -> Response {
    (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "error": "invalid job id" }))).into_response()
}

fn prune_jobs(jobs: &mut Vec<Job>, cancelled: &mut HashMap<String, bool>) {
    if jobs.len() <= MAX_JOBS_IN_MEMORY {
        return;
    }
    let mut keep_completed = MAX_JOBS_IN_MEMORY;
    let mut kept = Vec::with_capacity(MAX_JOBS_IN_MEMORY + 16);
    for j in jobs.drain(..) {
        if matches!(j.status, JobStatus::Queued | JobStatus::Running) {
            kept.push(j);
        } else if keep_completed > 0 {
            keep_completed -= 1;
            kept.push(j);
        } else {
            cancelled.remove(&j.id);
        }
    }
    *jobs = kept;
}

fn sanitize_filename(name: &str) -> String {
    let base = FsPath::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file.bin");
    let clean: String = base
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
        .collect();
    if clean.is_empty() || clean.starts_with('.') {
        "artifact.bin".into()
    } else {
        clean
    }
}

async fn collect_local_telemetry(repo_dir: &FsPath, data_dir: &FsPath) -> LocalTelemetry {
    let hostname = tokio::fs::read_to_string("/etc/hostname")
        .await
        .unwrap_or_else(|_| "playdesk-hub".into())
        .trim()
        .to_string();

    let cpu_load = tokio::fs::read_to_string("/proc/loadavg")
        .await
        .ok()
        .map(|s| s.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
        .unwrap_or_else(|| "—".into());

    let (mut mem_total_gb, mut mem_used_gb) = (0.0f32, 0.0f32);
    if let Ok(mi) = tokio::fs::read_to_string("/proc/meminfo").await {
        let mut total_kb = 0u64;
        let mut avail_kb = 0u64;
        for line in mi.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                total_kb = rest.split_whitespace().next().and_then(|n| n.parse().ok()).unwrap_or(0);
            } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                avail_kb = rest.split_whitespace().next().and_then(|n| n.parse().ok()).unwrap_or(0);
            }
        }
        if total_kb > 0 {
            mem_total_gb = total_kb as f32 / (1024.0 * 1024.0);
            mem_used_gb = total_kb.saturating_sub(avail_kb) as f32 / (1024.0 * 1024.0);
        }
    }

    let disk_free_gb = Command::new("df")
        .args(["-BG", "--output=avail"])
        .arg(data_dir)
        .output()
        .await
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.lines().nth(1)?.trim().trim_end_matches('G').parse::<f32>().ok())
        .unwrap_or(0.0);

    let ips = Command::new("sh")
        .args(["-c", "ip -4 -o addr show | awk '$2 ~ /^(enp|eth|wlan|tailscale|zt)/ {split($4,a,\"/\"); print a[1]}'"])
        .output()
        .await
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect())
        .unwrap_or_default();

    let adb_path = std::env::var("HOME")
        .map(|h| format!("{h}/android/sdk/platform-tools/adb"))
        .ok()
        .filter(|p| FsPath::new(p).exists())
        .unwrap_or_else(|| "adb".into());
    let emulator_status = Command::new(&adb_path)
        .arg("devices")
        .output()
        .await
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| {
            let devs: Vec<&str> = s
                .lines()
                .skip(1)
                .filter(|l| l.contains("\tdevice"))
                .filter_map(|l| l.split_whitespace().next())
                .collect();
            if devs.is_empty() { "Idle".into() } else { format!("Online ({})", devs.join(", ")) }
        })
        .unwrap_or_else(|| "adb not found".into());

    let git_out = Command::new("git")
        .args(["-C", &repo_dir.to_string_lossy(), "log", "-1", "--format=%D|%h|%s"])
        .output()
        .await
        .ok()
        .and_then(|o| if o.status.success() { String::from_utf8(o.stdout).ok() } else { None })
        .unwrap_or_default();
    let mut parts = git_out.trim().splitn(3, '|');
    let git_branch = parts.next().unwrap_or("main").replace("HEAD -> ", "");
    let git_commit = parts.next().unwrap_or("unknown").to_string();
    let git_subject = parts.next().unwrap_or("").to_string();

    let web_preview_ready = data_dir.join("web-preview").join("index.html").exists();

    LocalTelemetry {
        hostname,
        ips,
        cpu_load,
        mem_used_gb: (mem_used_gb * 10.0).round() / 10.0,
        mem_total_gb: (mem_total_gb * 10.0).round() / 10.0,
        disk_free_gb,
        emulator_status,
        git_branch: if git_branch.is_empty() { "main".into() } else { git_branch },
        git_commit,
        git_subject,
        web_preview_ready,
    }
}

#[derive(Deserialize)]
struct LoginReq {
    token: String,
}

async fn revoke_session(state: &HubState, sid: &str) {
    {
        let mut sessions = state.sessions.lock().await;
        sessions.retain(|s| !ct_eq(s, sid));
    }
    state
        .preview_tickets
        .lock()
        .await
        .retain(|_, (_, owner)| owner.as_deref().is_none_or(|o| !ct_eq(o, sid)));
    state
        .preview_sessions
        .lock()
        .await
        .retain(|_, owner| owner.as_deref().is_none_or(|o| !ct_eq(o, sid)));
    let _ = state.session_revoked_tx.send(sid.to_string());
}

async fn api_auth_login(State(state): State<Arc<HubState>>, headers: HeaderMap, Json(req): Json<LoginReq>) -> Response {
    if !check_origin(&headers) {
        return forbidden_origin();
    }
    if !ct_eq(req.token.trim(), &state.token) {
        return unauthorized();
    }
    let sid = new_session_id();
    let evicted: Vec<String> = {
        let mut sessions = state.sessions.lock().await;
        let mut out = Vec::new();
        while sessions.len() >= MAX_ACTIVE_SESSIONS {
            if let Some(oldest) = sessions.pop_front() {
                out.push(oldest);
            }
        }
        sessions.push_back(sid.clone());
        out
    };
    for old in evicted {
        revoke_session(&state, &old).await;
    }
    let cookie = format!("{SESSION_COOKIE_NAME}={sid}; HttpOnly; SameSite=Strict; Path=/");
    let mut resp = Json(serde_json::json!({ "ok": true })).into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, hv);
    }
    resp
}

async fn api_auth_logout(State(state): State<Arc<HubState>>, headers: HeaderMap) -> Response {
    if !check_origin(&headers) {
        return forbidden_origin();
    }
    if let Some(sid) = extract_session_cookie(&headers) {
        revoke_session(&state, &sid).await;
    }
    let cookie = format!("{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0");
    let mut resp = Json(serde_json::json!({ "ok": true })).into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, hv);
    }
    resp
}

async fn api_create_preview_session(State(state): State<Arc<HubState>>, headers: HeaderMap) -> Response {
    if !check_origin(&headers) {
        return forbidden_origin();
    }
    if !check_auth(&headers, &state).await {
        return unauthorized();
    }
    let parent_sid = if check_token(&headers, &state.token) {
        None
    } else {
        extract_session_cookie(&headers)
    };
    let ticket = new_session_id();
    let now = Instant::now();
    {
        let mut tickets = state.preview_tickets.lock().await;
        tickets.retain(|_, (created, _)| created.elapsed() < Duration::from_secs(PREVIEW_TICKET_TTL_SECS));
        if tickets.len() >= MAX_ACTIVE_SESSIONS {
            tickets.clear();
        }
        tickets.insert(ticket.clone(), (now, parent_sid));
    }
    Json(serde_json::json!({
        "ticket": ticket,
        "preview_port": state.preview_port,
        "expires_in_secs": PREVIEW_TICKET_TTL_SECS,
    }))
    .into_response()
}

async fn api_state(State(state): State<Arc<HubState>>, headers: HeaderMap) -> Response {
    if !check_origin(&headers) {
        return forbidden_origin();
    }
    if !check_auth(&headers, &state).await {
        return unauthorized();
    }
    let local = state.local.lock().await.clone();
    let mut workers: Vec<WorkerRecord> = state.workers.lock().await.values().cloned().collect();
    workers.sort_by(|a, b| b.online.cmp(&a.online).then_with(|| a.name.cmp(&b.name)));
    let jobs: Vec<Job> = state
        .jobs
        .lock()
        .await
        .iter()
        .take(30)
        .map(|j| {
            let mut c = j.clone();
            if c.logs.len() > 120 {
                c.logs = c.logs[c.logs.len() - 120..].to_vec();
            }
            c
        })
        .collect();

    let mut latest_by_target: HashMap<String, serde_json::Value> = HashMap::new();
    let mut all_artifacts: Vec<ArtifactInfo> = Vec::new();
    let mut all_screenshots: Vec<ScreenshotInfo> = Vec::new();
    let mut comparison: Vec<serde_json::Value> = Vec::new();
    let mut seen_compare: HashMap<String, bool> = HashMap::new();
    for j in &jobs {
        latest_by_target.entry(j.target.clone()).or_insert_with(|| {
            serde_json::json!({
                "job_id": j.id,
                "status": j.status,
                "commit": j.commit,
                "finished_at": j.finished_at,
                "duration_secs": j.duration_secs,
                "summary": j.summary,
                "metrics": j.metrics,
            })
        });
        if (j.metrics.is_some() || !j.screenshots.is_empty()) && !seen_compare.contains_key(&j.target) {
            seen_compare.insert(j.target.clone(), true);
            comparison.push(serde_json::json!({
                "job_id": j.id,
                "target": j.target,
                "title": j.title,
                "commit": j.commit,
                "status": j.status,
                "duration_secs": j.duration_secs,
                "screenshot": j.screenshots.first().map(|s| s.name.clone()),
                "metrics": j.metrics,
            }));
        }
        all_artifacts.extend(j.artifacts.iter().cloned());
        all_screenshots.extend(j.screenshots.iter().cloned());
    }

    let preferred_ip = local
        .ips
        .iter()
        .find(|ip| ip.starts_with("192.168.") || ip.starts_with("10."))
        .or_else(|| local.ips.first())
        .cloned()
        .unwrap_or_else(|| "127.0.0.1".into());

    let recent_client_logs: Vec<ClientLogEntry> = state
        .client_logs
        .lock()
        .await
        .iter()
        .rev()
        .take(120)
        .cloned()
        .collect();

    Json(serde_json::json!({
        "project_name": state.project_name,
        "local": local,
        "workers": workers,
        "targets": state.targets,
        "latest_by_target": latest_by_target,
        "jobs": jobs,
        "artifacts": all_artifacts,
        "screenshots": all_screenshots,
        "comparison": comparison,
        "client_logs": recent_client_logs,
        "setup": {
            "port": state.port,
            "preview_port": state.preview_port,
            "preferred_url": format!("http://{preferred_ip}:{}", state.port),
            "all_urls": local.ips.iter().map(|ip| format!("http://{ip}:{}", state.port)).collect::<Vec<_>>(),
        }
    }))
    .into_response()
}

async fn api_events(State(state): State<Arc<HubState>>, headers: HeaderMap) -> Response {
    if !check_origin(&headers) {
        return forbidden_origin();
    }
    // Subscribe BEFORE validating session so a concurrent logout cannot race past us.
    let mut rev_rx = state.session_revoked_tx.subscribe();
    if !check_auth(&headers, &state).await {
        return unauthorized();
    }
    let session_sid = if check_token(&headers, &state.token) {
        None
    } else {
        extract_session_cookie(&headers)
    };
    let mut ev_rx = state.tx.subscribe();
    let (out_tx, out_rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(64);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                ev = ev_rx.recv() => {
                    match ev {
                        Ok(e) => {
                            if let Ok(data) = serde_json::to_string(&e)
                                && out_tx.send(Ok(Event::default().data(data))).await.is_err()
                            {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                rev = rev_rx.recv(), if session_sid.is_some() => {
                    if let Ok(revoked) = rev
                        && session_sid.as_deref().is_some_and(|s| ct_eq(s, &revoked))
                    {
                        break;
                    }
                }
                _ = out_tx.closed() => break,
            }
        }
    });
    let stream = tokio_stream::wrappers::ReceiverStream::new(out_rx);
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("ping")).into_response()
}

#[derive(Deserialize)]
struct CreateJobReq {
    target: String,
}

async fn api_create_job(State(state): State<Arc<HubState>>, headers: HeaderMap, Json(req): Json<CreateJobReq>) -> Response {
    if !check_origin(&headers) {
        return forbidden_origin();
    }
    if !check_auth(&headers, &state).await {
        return unauthorized();
    }
    let Some(spec) = state.target_spec(&req.target).cloned() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("unknown target: {}", req.target) })),
        )
            .into_response();
    };
    let commit = state.local.lock().await.git_commit.clone();
    let mut rnd = [0u8; 2];
    let _ = getrandom::fill(&mut rnd);
    let id = format!("job-{}-{}", Utc::now().format("%Y%m%d-%H%M%S"), hex::encode(rnd));
    let job = Job {
        id: id.clone(),
        target: spec.id,
        title: spec.label,
        runner: spec.runner.clone(),
        status: JobStatus::Queued,
        worker_id: None,
        commit,
        created_at: Utc::now(),
        started_at: None,
        finished_at: None,
        duration_secs: None,
        exit_code: None,
        summary: match spec.runner.as_str() {
            "macos" => "Waiting for macOS Worker...".into(),
            "windows" => "Waiting for Windows Worker...".into(),
            _ => "Queued for local runner...".into(),
        },
        logs: Vec::new(),
        artifacts: Vec::new(),
        screenshots: Vec::new(),
        metrics: None,
    };
    {
        let mut jobs = state.jobs.lock().await;
        let mut cancelled = state.cancelled.lock().await;
        jobs.insert(0, job.clone());
        prune_jobs(&mut jobs, &mut cancelled);
    }
    state.save_jobs().await;
    state.emit(SseEvent::JobChanged { job_id: id.clone(), status: JobStatus::Queued });
    state.emit(SseEvent::StateUpdated);
    if spec.runner != "local" {
        state.worker_notify.notify_waiters();
    } else {
        state.local_notify.notify_one();
    }
    (StatusCode::CREATED, Json(job)).into_response()
}

async fn api_cancel_job(State(state): State<Arc<HubState>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if !check_origin(&headers) {
        return forbidden_origin();
    }
    if !check_auth(&headers, &state).await {
        return unauthorized();
    }
    if !is_safe_id(&id) {
        return bad_job_id();
    }
    state.cancelled.lock().await.insert(id.clone(), true);
    let mut changed = false;
    {
        let mut jobs = state.jobs.lock().await;
        if let Some(j) = jobs.iter_mut().find(|j| j.id == id)
            && matches!(j.status, JobStatus::Queued | JobStatus::Running)
        {
            j.status = JobStatus::Cancelled;
            j.finished_at = Some(Utc::now());
            j.summary = "Cancelled by user".into();
            changed = true;
        }
    }
    if changed {
        state.save_jobs().await;
        state.emit(SseEvent::JobChanged { job_id: id, status: JobStatus::Cancelled });
        state.emit(SseEvent::StateUpdated);
    }
    Json(serde_json::json!({ "ok": changed })).into_response()
}

async fn api_job_log(State(state): State<Arc<HubState>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if !check_origin(&headers) {
        return forbidden_origin();
    }
    if !check_auth(&headers, &state).await {
        return unauthorized();
    }
    if !is_safe_id(&id) {
        return bad_job_id();
    }
    let Some(p) = safe_child_path(&state.data_dir.join("logs"), &format!("{id}.log")) else {
        return bad_job_id();
    };
    match tokio::fs::read_to_string(&p).await {
        Ok(text) => ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response(),
        Err(_) => {
            let jobs = state.jobs.lock().await;
            let text = jobs.iter().find(|j| j.id == id).map(|j| j.logs.join("\n")).unwrap_or_default();
            ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response()
        }
    }
}

#[derive(Deserialize)]
struct HeartbeatReq {
    id: String,
    name: String,
    os: String,
    arch: String,
    hostname: String,
    capabilities: Vec<String>,
    status: String,
    current_job: Option<String>,
    #[serde(default)]
    telemetry: WorkerTelemetry,
}

async fn api_worker_heartbeat(State(state): State<Arc<HubState>>, headers: HeaderMap, Json(req): Json<HeartbeatReq>) -> Response {
    if !check_token(&headers, &state.token) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({ "error": "invalid token" }))).into_response();
    }
    let rec = WorkerRecord {
        id: req.id.clone(),
        name: req.name,
        os: req.os,
        arch: req.arch,
        hostname: req.hostname,
        capabilities: req.capabilities,
        status: req.status,
        current_job: req.current_job,
        last_seen: Utc::now(),
        last_seen_mono: Some(Instant::now()),
        online: true,
        telemetry: req.telemetry,
    };
    {
        let mut workers = state.workers.lock().await;
        workers.insert(req.id.clone(), rec);
    }
    state.emit(SseEvent::WorkerChanged { worker_id: req.id, online: true });
    state.emit(SseEvent::StateUpdated);
    Json(serde_json::json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
struct PollQuery {
    worker_id: String,
}

async fn api_worker_poll(State(state): State<Arc<HubState>>, headers: HeaderMap, Query(q): Query<PollQuery>) -> Response {
    if !check_token(&headers, &state.token) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({ "error": "invalid token" }))).into_response();
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let caps: Vec<String> = state
            .workers
            .lock()
            .await
            .get(&q.worker_id)
            .map(|w| w.capabilities.clone())
            .unwrap_or_default();

        let claimed = {
            let mut jobs = state.jobs.lock().await;
            jobs.iter_mut()
                .rev()
                .find(|j| j.status == JobStatus::Queued && caps.iter().any(|c| c == &j.target))
                .map(|j| {
                    j.status = JobStatus::Running;
                    j.worker_id = Some(q.worker_id.clone());
                    j.started_at = Some(Utc::now());
                    j.summary = format!("Running on {}...", q.worker_id);
                    j.clone()
                })
        };

        if let Some(job) = claimed {
            state.save_jobs().await;
            state.emit(SseEvent::JobChanged { job_id: job.id.clone(), status: JobStatus::Running });
            state.emit(SseEvent::StateUpdated);
            return Json(serde_json::json!({ "job": job })).into_response();
        }

        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Json(serde_json::json!({ "job": serde_json::Value::Null })).into_response();
        }
        let _ = tokio::time::timeout(rem, state.worker_notify.notified()).await;
    }
}

#[derive(Deserialize)]
struct WorkerLogReq {
    lines: Vec<String>,
    summary: Option<String>,
}

async fn api_worker_log(State(state): State<Arc<HubState>>, headers: HeaderMap, Path(id): Path<String>, Json(req): Json<WorkerLogReq>) -> Response {
    if !check_token(&headers, &state.token) {
        return unauthorized();
    }
    if !is_safe_id(&id) {
        return bad_job_id();
    }
    touch_worker_by_job(&state, &id).await;
    if let Some(sum) = req.summary {
        let mut jobs = state.jobs.lock().await;
        if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
            j.summary = sum;
        }
    }
    state.append_logs(&id, req.lines).await;
    let cancelled = state.cancelled.lock().await.get(&id).copied().unwrap_or(false);
    Json(serde_json::json!({ "ok": true, "cancelled": cancelled })).into_response()
}

#[derive(Deserialize)]
struct WorkerCompleteReq {
    exit_code: i32,
    summary: Option<String>,
}

async fn api_worker_complete(State(state): State<Arc<HubState>>, headers: HeaderMap, Path(id): Path<String>, Json(req): Json<WorkerCompleteReq>) -> Response {
    if !check_token(&headers, &state.token) {
        return unauthorized();
    }
    if !is_safe_id(&id) {
        return bad_job_id();
    }
    touch_worker_by_job(&state, &id).await;
    let final_status = if req.exit_code == 0 { JobStatus::Success } else { JobStatus::Failed };
    {
        let mut jobs = state.jobs.lock().await;
        if let Some(j) = jobs.iter_mut().find(|j| j.id == id)
            && j.status != JobStatus::Cancelled
        {
            j.status = final_status.clone();
            j.exit_code = Some(req.exit_code);
            let now = Utc::now();
            j.finished_at = Some(now);
            j.duration_secs = j.started_at.map(|s| (now - s).num_milliseconds() as f64 / 1000.0);
            j.summary = req
                .summary
                .unwrap_or_else(|| if req.exit_code == 0 { "Succeeded".into() } else { format!("Failed (exit {})", req.exit_code) });
        }
    }
    state.save_jobs().await;
    state.emit(SseEvent::JobChanged { job_id: id, status: final_status });
    state.emit(SseEvent::StateUpdated);
    Json(serde_json::json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
struct UploadQuery {
    name: String,
    #[serde(default = "default_kind")]
    kind: String, // "artifact" | "screenshot"
    label: Option<String>,
}

fn default_kind() -> String {
    "artifact".into()
}

async fn api_worker_upload(
    State(state): State<Arc<HubState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<UploadQuery>,
    body: axum::body::Bytes,
) -> Response {
    if !check_token(&headers, &state.token) {
        return unauthorized();
    }
    if !is_safe_id(&id) {
        return bad_job_id();
    }
    touch_worker_by_job(&state, &id).await;
    let job_exists = state.jobs.lock().await.iter().any(|j| j.id == id);
    if !job_exists {
        return (StatusCode::NOT_FOUND, Json(serde_json::json!({ "error": "unknown job id" }))).into_response();
    }
    let clean_name = sanitize_filename(&q.name);
    let stored_name = format!("{id}-{clean_name}");
    let mut hasher = Sha256::new();
    hasher.update(&body);
    let sha256 = hex::encode(hasher.finalize());
    let size = body.len() as u64;

    let subdir = if q.kind == "screenshot" { "screenshots" } else { "artifacts" };
    let base = state.data_dir.join(subdir);
    let Some(dest) = safe_child_path(&base, &stored_name) else {
        return bad_job_id();
    };
    if let Err(e) = tokio::fs::write(&dest, &body).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({ "error": e.to_string() }))).into_response();
    }

    {
        let mut jobs = state.jobs.lock().await;
        if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
            if q.kind == "screenshot" {
                j.screenshots.push(ScreenshotInfo {
                    name: stored_name.clone(),
                    target: j.target.clone(),
                    label: q.label.unwrap_or_else(|| clean_name.clone()),
                    created_at: Utc::now(),
                    job_id: id.clone(),
                });
            } else {
                j.artifacts.push(ArtifactInfo {
                    name: stored_name.clone(),
                    target: j.target.clone(),
                    size,
                    sha256: sha256.clone(),
                    created_at: Utc::now(),
                    job_id: id.clone(),
                });
            }
        }
    }
    state.save_jobs().await;
    state.emit(SseEvent::StateUpdated);
    Json(serde_json::json!({ "ok": true, "name": stored_name, "size": size, "sha256": sha256 })).into_response()
}

async fn api_worker_metrics(
    State(state): State<Arc<HubState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(metrics): Json<JobMetrics>,
) -> Response {
    if !check_token(&headers, &state.token) {
        return unauthorized();
    }
    if !is_safe_id(&id) {
        return bad_job_id();
    }
    touch_worker_by_job(&state, &id).await;
    let mut found = false;
    {
        let mut jobs = state.jobs.lock().await;
        if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
            j.metrics = Some(metrics);
            found = true;
        }
    }
    if found {
        state.save_jobs().await;
        state.emit(SseEvent::StateUpdated);
    }
    Json(serde_json::json!({ "ok": found })).into_response()
}

async fn api_matrix_run(State(state): State<Arc<HubState>>, headers: HeaderMap) -> Response {
    if !check_origin(&headers) {
        return forbidden_origin();
    }
    if !check_auth(&headers, &state).await {
        return unauthorized();
    }
    let workers: Vec<WorkerRecord> = state.workers.lock().await.values().cloned().collect();
    let mac_online = workers.iter().any(|w| w.online && w.os == "macos");
    let win_online = workers.iter().any(|w| w.online && w.os == "windows");
    let commit = state.local.lock().await.git_commit.clone();

    let mut queued_ids = Vec::new();
    let mut wake_local = false;
    let mut wake_worker = false;
    {
        let mut jobs = state.jobs.lock().await;
        for spec in &state.targets {
            if spec.id == "mac-check" {
                continue;
            }
            let can_run = match spec.runner.as_str() {
                "local" => true,
                "macos" => mac_online,
                "windows" => win_online,
                _ => false,
            };
            if !can_run {
                continue;
            }
            let mut rnd = [0u8; 2];
            let _ = getrandom::fill(&mut rnd);
            let id = format!("job-{}-{}", Utc::now().format("%Y%m%d-%H%M%S"), hex::encode(rnd));
            jobs.insert(
                0,
                Job {
                    id: id.clone(),
                    target: spec.id.clone(),
                    title: spec.label.clone(),
                    runner: spec.runner.clone(),
                    status: JobStatus::Queued,
                    worker_id: None,
                    commit: commit.clone(),
                    created_at: Utc::now(),
                    started_at: None,
                    finished_at: None,
                    duration_secs: None,
                    exit_code: None,
                    summary: "Queued via Matrix Run...".into(),
                    logs: Vec::new(),
                    artifacts: Vec::new(),
                    screenshots: Vec::new(),
                    metrics: None,
                },
            );
            queued_ids.push(id);
            if spec.runner == "local" {
                wake_local = true;
            } else {
                wake_worker = true;
            }
        }
        let mut cancelled = state.cancelled.lock().await;
        prune_jobs(&mut jobs, &mut cancelled);
    }
    state.save_jobs().await;
    state.emit(SseEvent::StateUpdated);
    if wake_local {
        state.local_notify.notify_one();
    }
    if wake_worker {
        state.worker_notify.notify_waiters();
    }
    (StatusCode::CREATED, Json(serde_json::json!({ "ok": true, "queued": queued_ids }))).into_response()
}

#[derive(Deserialize)]
struct IncomingLogEntry {
    #[serde(default)]
    ts_ms: u64,
    #[serde(default = "default_info_level")]
    level: String,
    #[serde(default)]
    tag: String,
    msg: String,
}

fn default_info_level() -> String {
    "INFO".into()
}

#[derive(Deserialize)]
struct ClientLogsReq {
    device_id: String,
    #[serde(default)]
    app: String,
    #[serde(default)]
    platform: String,
    #[serde(default)]
    os_version: String,
    #[serde(default)]
    build_commit: String,
    entries: Vec<IncomingLogEntry>,
}

async fn api_client_logs_ingest(
    State(state): State<Arc<HubState>>,
    headers: HeaderMap,
    Json(req): Json<ClientLogsReq>,
) -> Response {
    if !check_token(&headers, &state.token) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({ "error": "invalid token" }))).into_response();
    }
    let count = req.entries.len();
    if count == 0 {
        return Json(serde_json::json!({ "ok": true, "accepted": 0 })).into_response();
    }
    let safe_dev = sanitize_filename(&req.device_id);
    let log_path = state.data_dir.join("client-logs").join(format!("{safe_dev}.jsonl"));
    let mut jsonl_buf = String::new();
    let mut prepared = Vec::with_capacity(count);
    for e in req.entries {
        let ts = if e.ts_ms > 0 {
            DateTime::<Utc>::from_timestamp_millis(e.ts_ms as i64).unwrap_or_else(Utc::now)
        } else {
            Utc::now()
        };
        let rec = ClientLogEntry {
            ts,
            device_id: req.device_id.clone(),
            app: req.app.clone(),
            platform: req.platform.clone(),
            os_version: req.os_version.clone(),
            build_commit: req.build_commit.clone(),
            level: e.level.to_ascii_uppercase(),
            tag: e.tag,
            msg: e.msg,
        };
        if let Ok(line) = serde_json::to_string(&rec) {
            jsonl_buf.push_str(&line);
            jsonl_buf.push('\n');
        }
        prepared.push(rec);
    }

    if let Ok(mut f) = tokio::fs::OpenOptions::new().create(true).append(true).open(&log_path).await {
        use tokio::io::AsyncWriteExt;
        let _ = f.write_all(jsonl_buf.as_bytes()).await;
    }

    {
        let mut ring = state.client_logs.lock().await;
        for rec in prepared {
            if ring.len() >= 2000 {
                ring.pop_front();
            }
            ring.push_back(rec);
        }
    }
    state.emit(SseEvent::ClientLog { device_id: req.device_id, count });
    state.emit(SseEvent::StateUpdated);
    Json(serde_json::json!({ "ok": true, "accepted": count })).into_response()
}

#[derive(Deserialize)]
struct ClientLogsQuery {
    device: Option<String>,
    level: Option<String>,
    limit: Option<usize>,
    format: Option<String>,
}

async fn api_client_logs_query(
    State(state): State<Arc<HubState>>,
    headers: HeaderMap,
    Query(q): Query<ClientLogsQuery>,
) -> Response {
    if !check_origin(&headers) {
        return forbidden_origin();
    }
    if !check_auth(&headers, &state).await {
        return unauthorized();
    }
    let limit = q.limit.unwrap_or(200).min(1000);
    let want_dev = q.device.as_deref().map(str::to_lowercase);
    let want_lvl = q.level.as_deref().map(str::to_ascii_uppercase);
    let entries: Vec<ClientLogEntry> = {
        let ring = state.client_logs.lock().await;
        ring.iter()
            .rev()
            .filter(|e| {
                want_dev.as_ref().is_none_or(|d| e.device_id.to_lowercase().contains(d))
                    && match want_lvl.as_deref() {
                        Some("ERROR") | Some("PANIC") => matches!(e.level.as_str(), "ERROR" | "PANIC"),
                        Some("WARN") => matches!(e.level.as_str(), "WARN" | "ERROR" | "PANIC"),
                        Some(other) if !other.is_empty() && other != "ALL" => e.level == other,
                        _ => true,
                    }
            })
            .take(limit)
            .cloned()
            .collect()
    };
    if q.format.as_deref() == Some("text") {
        let mut out = String::new();
        for e in entries.iter().rev() {
            out.push_str(&format!(
                "{} [{}] [{} {}{}] {}: {}\n",
                e.ts.format("%H:%M:%S%.3f"),
                e.level,
                e.device_id,
                e.platform,
                if e.build_commit.is_empty() { String::new() } else { format!(" @{}", e.build_commit) },
                e.tag,
                e.msg
            ));
        }
        return ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], out).into_response();
    }
    Json(serde_json::json!({ "entries": entries })).into_response()
}

async fn api_source_tarball(State(state): State<Arc<HubState>>, headers: HeaderMap, Path(name): Path<String>) -> Response {
    if !check_token(&headers, &state.token) {
        return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
    }
    let project_tar = format!("{}.tar.gz", sanitize_filename(&state.project_name));
    if name != "repo.tar.gz" && name != project_tar {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    let repo = state.repo_dir.clone();
    let out = Command::new("tar")
        .args([
            "-czf",
            "-",
            "--exclude=target",
            "--exclude=.git",
            "--exclude=node_modules",
            "--exclude=./data",
            "-C",
            &repo.to_string_lossy(),
            ".",
        ])
        .output()
        .await;
    match out {
        Ok(o) if o.status.success() => (
            [(header::CONTENT_TYPE, "application/gzip"), (header::CONTENT_DISPOSITION, "attachment; filename=\"repo.tar.gz\"")],
            Body::from(o.stdout),
        )
            .into_response(),
        Ok(o) => (StatusCode::INTERNAL_SERVER_ERROR, String::from_utf8_lossy(&o.stderr).to_string()).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct SetupQuery {
    token: Option<String>,
    url: Option<String>,
}

async fn check_setup_auth(headers: &HeaderMap, q: &SetupQuery, state: &HubState) -> bool {
    check_token(headers, &state.token)
        || q.token.as_deref().is_some_and(|t| ct_eq(t, &state.token))
        || check_session_cookie(headers, state).await
}

async fn setup_mac_worker_py(State(state): State<Arc<HubState>>, headers: HeaderMap, Query(q): Query<SetupQuery>) -> Response {
    if !check_origin(&headers) {
        return forbidden_origin();
    }
    if !check_setup_auth(&headers, &q, &state).await {
        return (StatusCode::UNAUTHORIZED, "missing or invalid token").into_response();
    }
    ([(header::CONTENT_TYPE, "text/x-python; charset=utf-8")], MAC_WORKER_PY).into_response()
}

async fn setup_win_worker_ps1(State(state): State<Arc<HubState>>, headers: HeaderMap, Query(q): Query<SetupQuery>) -> Response {
    if !check_origin(&headers) {
        return forbidden_origin();
    }
    if !check_setup_auth(&headers, &q, &state).await {
        return (StatusCode::UNAUTHORIZED, "missing or invalid token").into_response();
    }
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], WIN_WORKER_PS1).into_response()
}

async fn setup_install_mac_sh(State(state): State<Arc<HubState>>, headers: HeaderMap, Query(q): Query<SetupQuery>) -> Response {
    if !check_origin(&headers) {
        return forbidden_origin();
    }
    // Never accept session cookies for install-mac.sh (it renders the raw Bearer token).
    // Require the Bearer token directly via header or query parameter.
    if !check_token(&headers, &state.token) && !q.token.as_deref().is_some_and(|t| ct_eq(t, &state.token)) {
        return (StatusCode::UNAUTHORIZED, "missing or invalid token").into_response();
    }
    let local = state.local.lock().await;
    let default_ip = local
        .ips
        .iter()
        .find(|ip| ip.starts_with("192.168.") || ip.starts_with("10."))
        .or_else(|| local.ips.first())
        .cloned()
        .unwrap_or_else(|| "127.0.0.1".into());
    drop(local);
    let hub_url = match q.url {
        Some(u) if is_safe_hub_url(&u) => u,
        Some(_) => return (StatusCode::BAD_REQUEST, "invalid hub url").into_response(),
        None => format!("http://{default_ip}:{}", state.port),
    };
    let rendered = INSTALL_MAC_SH
        .replace("__HUB_URL__", &hub_url)
        .replace("__HUB_TOKEN__", &state.token);
    ([(header::CONTENT_TYPE, "text/x-shellscript; charset=utf-8")], rendered).into_response()
}

async fn serve_data_file(base: PathBuf, name: String, content_type: &'static str) -> Response {
    let clean = sanitize_filename(&name);
    let Some(p) = safe_child_path(&base, &clean) else {
        return (StatusCode::BAD_REQUEST, "invalid filename").into_response();
    };
    match tokio::fs::read(&p).await {
        Ok(bytes) => ([(header::CONTENT_TYPE, content_type)], bytes).into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

async fn api_artifact_download(State(state): State<Arc<HubState>>, headers: HeaderMap, Path(name): Path<String>) -> Response {
    if !check_origin(&headers) {
        return forbidden_origin();
    }
    if !check_auth(&headers, &state).await {
        return unauthorized();
    }
    serve_data_file(state.data_dir.join("artifacts"), name, "application/octet-stream").await
}

async fn api_screenshot_view(State(state): State<Arc<HubState>>, headers: HeaderMap, Path(name): Path<String>) -> Response {
    if !check_origin(&headers) {
        return forbidden_origin();
    }
    if !check_auth(&headers, &state).await {
        return unauthorized();
    }
    serve_data_file(state.data_dir.join("screenshots"), name, "image/png").await
}

#[derive(Deserialize)]
struct PreviewAuthQuery {
    pt: String,
}

async fn preview_redeem_ticket(State(state): State<Arc<HubState>>, Query(q): Query<PreviewAuthQuery>) -> Response {
    let redeemed = {
        let mut tickets = state.preview_tickets.lock().await;
        tickets.retain(|_, (created, _)| created.elapsed() < Duration::from_secs(PREVIEW_TICKET_TTL_SECS));
        let matched_key = tickets.keys().find(|k| ct_eq(k, q.pt.trim())).cloned();
        matched_key.and_then(|k| tickets.remove(&k)).map(|(_, owner)| owner)
    };
    let Some(parent_sid) = redeemed else {
        return (StatusCode::UNAUTHORIZED, "invalid or expired preview ticket").into_response();
    };
    let psid = new_session_id();
    {
        // Hold `sessions` while verifying parent liveness and inserting the preview session so a
        // concurrent logout/eviction cannot race past ticket redemption.
        let sessions = state.sessions.lock().await;
        if let Some(ref owner) = parent_sid
            && !sessions.iter().any(|active| ct_eq(active, owner))
        {
            return (StatusCode::UNAUTHORIZED, "parent hub session was revoked").into_response();
        }
        let mut ps = state.preview_sessions.lock().await;
        if ps.len() >= MAX_ACTIVE_SESSIONS {
            ps.clear();
        }
        ps.insert(psid.clone(), parent_sid);
    }
    let cookie = format!("{PREVIEW_COOKIE_NAME}={psid}; HttpOnly; SameSite=Strict; Path=/");
    let mut resp = (StatusCode::FOUND, [(header::LOCATION, "/")]).into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, hv);
    }
    resp
}

async fn preview_auth_middleware(State(state): State<Arc<HubState>>, req: Request, next: Next) -> Response {
    if req.uri().path() == "/_auth" {
        return next.run(req).await;
    }
    let ok = match extract_cookie_named(req.headers(), PREVIEW_COOKIE_NAME) {
        Some(cand) => {
            let parent = {
                let ps = state.preview_sessions.lock().await;
                ps.iter().find(|(active, _)| ct_eq(active, &cand)).map(|(_, owner)| owner.clone())
            };
            match parent {
                None => false,
                Some(None) => true,
                Some(Some(owner)) => {
                    let sessions = state.sessions.lock().await;
                    sessions.iter().any(|active| ct_eq(active, &owner))
                }
            }
        }
        None => false,
    };
    if !ok {
        return (StatusCode::UNAUTHORIZED, "preview authentication required; open Web Preview from the Hub dashboard").into_response();
    }
    let mut resp = next.run(req).await;
    resp.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(WEB_PREVIEW_CSP),
    );
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

async fn local_runner_loop(state: Arc<HubState>) {
    loop {
        let local_host = state.local.lock().await.hostname.clone();
        let next_job = {
            let mut jobs = state.jobs.lock().await;
            jobs.iter_mut()
                .rev()
                .find(|j| j.status == JobStatus::Queued && j.runner == "local")
                .map(|j| {
                    j.status = JobStatus::Running;
                    j.worker_id = Some(local_host);
                    j.started_at = Some(Utc::now());
                    j.summary = "Running locally...".into();
                    j.clone()
                })
        };

        let Some(job) = next_job else {
            state.local_notify.notified().await;
            continue;
        };

        state.save_jobs().await;
        state.emit(SseEvent::JobChanged { job_id: job.id.clone(), status: JobStatus::Running });
        state.emit(SseEvent::StateUpdated);

        let script = state.scripts_dir.join(format!("build-{}.sh", sanitize_filename(&job.target)));
        let mut cmd = Command::new("bash");
        cmd.arg(&script)
            .env("HUB_JOB_ID", &job.id)
            .env("HUB_REPO_DIR", &state.repo_dir)
            .env("HUB_DATA_DIR", &state.data_dir)
            .env("HUB_ARTIFACTS_DIR", state.data_dir.join("artifacts"))
            .env("HUB_SCREENSHOTS_DIR", state.data_dir.join("screenshots"))
            .env("HUB_WEB_PREVIEW_DIR", state.data_dir.join("web-preview"))
            .env("HUB_PORT", state.port.to_string())
            .env("HUB_TOKEN", &state.token)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let spawn_res = if script.exists() {
            cmd.spawn()
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("build script not found: {}", script.display()),
            ))
        };

        let (exit_code, summary) = match spawn_res {
            Ok(mut child) => {
                let stdout = child.stdout.take();
                let stderr = child.stderr.take();
                let st1 = state.clone();
                let jid1 = job.id.clone();
                let h_out = tokio::spawn(async move {
                    if let Some(out) = stdout {
                        let mut lines = BufReader::new(out).lines();
                        while let Ok(Some(l)) = lines.next_line().await {
                            st1.append_logs(&jid1, vec![l]).await;
                        }
                    }
                });
                let st2 = state.clone();
                let jid2 = job.id.clone();
                let h_err = tokio::spawn(async move {
                    if let Some(err) = stderr {
                        let mut lines = BufReader::new(err).lines();
                        while let Ok(Some(l)) = lines.next_line().await {
                            st2.append_logs(&jid2, vec![l]).await;
                        }
                    }
                });

                let mut code = -1;
                loop {
                    if state.cancelled.lock().await.get(&job.id).copied().unwrap_or(false) {
                        let _ = child.kill().await;
                        break;
                    }
                    match child.try_wait() {
                        Ok(Some(st)) => {
                            code = st.code().unwrap_or(-1);
                            break;
                        }
                        Ok(None) => tokio::time::sleep(Duration::from_millis(250)).await,
                        Err(_) => break,
                    }
                }
                // The rest of the output. A process that the script left behind keeps the pipe open,
                // so do not wait for its end: the script is what decides when the job is over.
                for reader in [h_out, h_err] {
                    let stop = reader.abort_handle();
                    if tokio::time::timeout(Duration::from_secs(3), reader).await.is_err() {
                        stop.abort();
                    }
                }
                let msg = if code == 0 { "Succeeded".into() } else { format!("Failed (exit {code})") };
                (code, msg)
            }
            Err(e) => {
                state.append_logs(&job.id, vec![format!("[hub error] {e}")]).await;
                (127, e.to_string())
            }
        };

        let final_status = if state.cancelled.lock().await.get(&job.id).copied().unwrap_or(false) {
            JobStatus::Cancelled
        } else if exit_code == 0 {
            JobStatus::Success
        } else {
            JobStatus::Failed
        };

        {
            let mut jobs = state.jobs.lock().await;
            if let Some(j) = jobs.iter_mut().find(|j| j.id == job.id) {
                j.status = final_status.clone();
                j.exit_code = Some(exit_code);
                let now = Utc::now();
                j.finished_at = Some(now);
                j.duration_secs = j.started_at.map(|s| (now - s).num_milliseconds() as f64 / 1000.0);
                if j.status != JobStatus::Cancelled {
                    j.summary = summary;
                }
            }
        }
        state.save_jobs().await;
        state.emit(SseEvent::JobChanged { job_id: job.id, status: final_status });
        state.emit(SseEvent::StateUpdated);
    }
}

async fn sweep_stale_workers_and_jobs(state: &Arc<HubState>) {
    let mut offline_changed = false;
    let mut stale_workers: Vec<String> = Vec::new();
    {
        let mut workers = state.workers.lock().await;
        for w in workers.values_mut() {
            let elapsed = w.last_seen_mono.map(|t| t.elapsed()).unwrap_or(Duration::MAX);
            let alive = elapsed < Duration::from_secs(WORKER_OFFLINE_SECS);
            if w.online != alive {
                w.online = alive;
                if !alive {
                    w.status = "offline".into();
                }
                offline_changed = true;
            }
            if elapsed >= Duration::from_secs(WORKER_STALE_JOB_SECS) {
                stale_workers.push(w.id.clone());
            }
        }
    }

    let mut failed_jobs: Vec<String> = Vec::new();
    if !stale_workers.is_empty() {
        let mut jobs = state.jobs.lock().await;
        let now = Utc::now();
        for j in jobs.iter_mut() {
            if j.status == JobStatus::Running
                && j.runner != "local"
                && j.worker_id.as_ref().is_some_and(|wid| stale_workers.contains(wid))
            {
                let wid = j.worker_id.clone().unwrap_or_else(|| "unknown".into());
                j.status = JobStatus::Failed;
                j.finished_at = Some(now);
                j.duration_secs = j.started_at.map(|s| (now - s).num_milliseconds() as f64 / 1000.0);
                j.summary = format!("Failed: worker {wid} disconnected");
                failed_jobs.push(j.id.clone());
            }
        }
    }

    if !failed_jobs.is_empty() {
        state.save_jobs().await;
        for jid in failed_jobs {
            state.emit(SseEvent::JobChanged { job_id: jid, status: JobStatus::Failed });
        }
        offline_changed = true;
    }
    if offline_changed {
        state.emit(SseEvent::StateUpdated);
    }
}

fn build_router(state: Arc<HubState>) -> Router {
    Router::new()
        .route("/", get(|| async { Html(INDEX_HTML) }))
        .route("/api/auth/login", post(api_auth_login))
        .route("/api/auth/logout", post(api_auth_logout))
        .route("/api/preview/session", post(api_create_preview_session))
        .route("/api/state", get(api_state))
        .route("/api/events", get(api_events))
        .route("/api/jobs", post(api_create_job))
        .route("/api/matrix/run", post(api_matrix_run))
        .route("/api/jobs/{id}/cancel", post(api_cancel_job))
        .route("/api/jobs/{id}/log", get(api_job_log))
        .route("/api/artifacts/{name}", get(api_artifact_download))
        .route("/api/screenshots/{name}", get(api_screenshot_view))
        .route("/api/worker/heartbeat", post(api_worker_heartbeat))
        .route("/api/worker/poll", get(api_worker_poll))
        .route("/api/worker/jobs/{id}/log", post(api_worker_log))
        .route("/api/worker/jobs/{id}/complete", post(api_worker_complete))
        .route("/api/worker/jobs/{id}/artifact", post(api_worker_upload))
        .route("/api/worker/jobs/{id}/metrics", post(api_worker_metrics))
        .route("/api/client/logs", post(api_client_logs_ingest).get(api_client_logs_query))
        .route("/api/source/{name}", get(api_source_tarball))
        .route("/setup/mac-worker.py", get(setup_mac_worker_py))
        .route("/setup/install-mac.sh", get(setup_install_mac_sh))
        .route("/setup/win-worker.ps1", get(setup_win_worker_ps1))
        .layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES))
        .with_state(state)
}

fn build_preview_router(state: Arc<HubState>) -> Router {
    let web_preview_dir = state.data_dir.join("web-preview");
    Router::new()
        .route("/_auth", get(preview_redeem_ticket))
        .fallback_service(ServeDir::new(web_preview_dir))
        .layer(middleware::from_fn_with_state(state.clone(), preview_auth_middleware))
        .with_state(state)
}

fn default_preview_bind(bind: &str) -> String {
    if let Some((host, port_s)) = bind.rsplit_once(':')
        && let Ok(p) = port_s.parse::<u16>()
    {
        return format!("{host}:{}", p.saturating_add(1));
    }
    "127.0.0.1:8081".into()
}

#[tokio::main]
async fn main() {
    let cfg = load_config(None);
    let project_name = std::env::var("PLAYDESK_HUB_PROJECT")
        .ok()
        .or(cfg.hub.project_name)
        .unwrap_or_else(|| "playdesk".into());
    let bind = std::env::var("PLAYDESK_HUB_BIND")
        .ok()
        .or(cfg.hub.bind)
        .unwrap_or_else(|| "127.0.0.1:8080".into());
    let port: u16 = bind.rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or(8080);
    let preview_bind = std::env::var("PLAYDESK_HUB_PREVIEW_BIND")
        .ok()
        .or(cfg.hub.preview_bind)
        .unwrap_or_else(|| default_preview_bind(&bind));
    let preview_port: u16 = preview_bind.rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or(port.saturating_add(1));
    let data_dir = std::env::var("PLAYDESK_HUB_DATA")
        .ok()
        .map(PathBuf::from)
        .or(cfg.hub.data_dir)
        .unwrap_or_else(|| PathBuf::from("./data"));
    let repo_dir = std::env::var("PLAYDESK_HUB_REPO")
        .ok()
        .map(PathBuf::from)
        .or(cfg.hub.repo_dir)
        .unwrap_or_else(|| PathBuf::from("."));
    let scripts_dir = std::env::var("PLAYDESK_HUB_SCRIPTS")
        .ok()
        .map(PathBuf::from)
        .or(cfg.hub.scripts_dir)
        .unwrap_or_else(|| PathBuf::from("./scripts"));
    let targets = if cfg.targets.is_empty() { default_targets() } else { cfg.targets };

    for d in ["logs", "artifacts", "screenshots", "web-preview", "client-logs"] {
        let _ = std::fs::create_dir_all(data_dir.join(d));
    }
    let _ = std::fs::create_dir_all(&scripts_dir);

    let token = load_or_create_token(&data_dir);
    let jobs = load_jobs(&data_dir);
    let initial_local = collect_local_telemetry(&repo_dir, &data_dir).await;
    let (tx, _) = broadcast::channel(512);
    let (session_revoked_tx, _) = broadcast::channel(64);

    let state = Arc::new(HubState {
        project_name,
        targets,
        data_dir: data_dir.clone(),
        repo_dir,
        scripts_dir,
        token,
        sessions: Mutex::new(VecDeque::new()),
        preview_tickets: Mutex::new(HashMap::new()),
        preview_sessions: Mutex::new(HashMap::new()),
        port,
        preview_port,
        jobs: Mutex::new(jobs),
        workers: Mutex::new(HashMap::new()),
        client_logs: Mutex::new(VecDeque::with_capacity(2000)),
        local: Mutex::new(initial_local),
        cancelled: Mutex::new(HashMap::new()),
        tx,
        session_revoked_tx,
        worker_notify: Notify::new(),
        local_notify: Notify::new(),
    });

    {
        let st = state.clone();
        tokio::spawn(async move {
            loop {
                let loc = collect_local_telemetry(&st.repo_dir, &st.data_dir).await;
                *st.local.lock().await = loc;
                sweep_stale_workers_and_jobs(&st).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
    }

    {
        let st = state.clone();
        tokio::spawn(async move {
            local_runner_loop(st).await;
        });
    }

    let preview_app = build_preview_router(state.clone());
    match tokio::net::TcpListener::bind(&preview_bind).await {
        Ok(preview_listener) => {
            println!("playdesk-hub web preview listening on http://{preview_bind} (isolated origin)");
            tokio::spawn(async move {
                let _ = axum::serve(preview_listener, preview_app).await;
            });
        }
        Err(e) => {
            eprintln!("warning: could not bind isolated preview server on {preview_bind}: {e}");
        }
    }

    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind(&bind).await.expect("bind playdesk-hub");
    println!(
        "playdesk-hub listening on http://{bind} (auth token: {})",
        data_dir.join("token.txt").display()
    );
    axum::serve(listener, app).await.expect("serve playdesk-hub");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_filename_strips_traversal_and_special_chars() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename("My App (v1).dmg"), "My_App__v1_.dmg");
        assert_eq!(sanitize_filename(".hidden"), "artifact.bin");
        assert_eq!(sanitize_filename("app-1.0_arm64.tar.gz"), "app-1.0_arm64.tar.gz");
    }

    #[test]
    fn check_token_requires_exact_bearer() {
        let mut h = HeaderMap::new();
        assert!(!check_token(&h, "secret"));
        h.insert(header::AUTHORIZATION, "Bearer wrong".parse().unwrap());
        assert!(!check_token(&h, "secret"));
        h.insert(header::AUTHORIZATION, "Bearer secret".parse().unwrap());
        assert!(check_token(&h, "secret"));
    }

    #[test]
    fn toml_config_parses_example_file() {
        let raw = include_str!("../playdesk-hub.example.toml");
        let cfg: HubConfigFile = toml::from_str(raw).expect("valid example config");
        assert_eq!(cfg.hub.project_name.as_deref(), Some("My App"));
        assert!(!cfg.targets.is_empty());
        assert!(cfg.targets.iter().any(|t| t.id == "macos" && t.runner == "macos"));
        assert!(cfg.targets.iter().any(|t| t.id == "windows" && t.runner == "windows"));
    }

    #[test]
    fn safe_id_and_child_path_block_traversal() {
        assert!(is_safe_id("job-20261216-010203-ab12"));
        assert!(!is_safe_id(""));
        assert!(!is_safe_id("../../scripts"));
        assert!(!is_safe_id("job/../../scripts/build-linux.sh"));
        assert!(!is_safe_id("job..1"));
        assert!(safe_child_path(FsPath::new("/tmp/a"), "job-1-app.dmg").is_some());
        assert!(safe_child_path(FsPath::new("/tmp/a"), "../build-linux.sh").is_none());
        assert!(safe_child_path(FsPath::new("/tmp/a"), "sub/file.bin").is_none());
        assert!(is_safe_hub_url("http://192.168.10.100:8080"));
        assert!(!is_safe_hub_url("http://evil/$(whoami)"));
        assert!(!is_safe_hub_url("http://evil/a';rm -rf /"));
    }

    #[test]
    fn origin_check_blocks_cross_origin_csrf() {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, "127.0.0.1:8080".parse().unwrap());
        // No Origin header (CLI / curl) -> allowed
        assert!(check_origin(&h));
        // Same-origin browser request -> allowed
        h.insert(header::ORIGIN, "http://127.0.0.1:8080".parse().unwrap());
        assert!(check_origin(&h));
        // Cross-origin malicious page -> blocked
        h.insert(header::ORIGIN, "https://evil.example".parse().unwrap());
        assert!(!check_origin(&h));
        // Cross-site Sec-Fetch-Site -> blocked
        let mut h2 = HeaderMap::new();
        h2.insert("sec-fetch-site", "cross-site".parse().unwrap());
        assert!(!check_origin(&h2));
    }

    fn make_test_state(data_dir: PathBuf, token: &str) -> Arc<HubState> {
        for d in ["logs", "artifacts", "screenshots", "web-preview", "client-logs"] {
            let _ = std::fs::create_dir_all(data_dir.join(d));
        }
        let (tx, _) = broadcast::channel(64);
        let (session_revoked_tx, _) = broadcast::channel(16);
        Arc::new(HubState {
            project_name: "test-app".into(),
            targets: default_targets(),
            data_dir: data_dir.clone(),
            repo_dir: data_dir.clone(),
            scripts_dir: data_dir.join("scripts"),
            token: token.into(),
            sessions: Mutex::new(VecDeque::new()),
            preview_tickets: Mutex::new(HashMap::new()),
            preview_sessions: Mutex::new(HashMap::new()),
            port: 8080,
            preview_port: 8081,
            jobs: Mutex::new(Vec::new()),
            workers: Mutex::new(HashMap::new()),
            client_logs: Mutex::new(VecDeque::new()),
            local: Mutex::new(LocalTelemetry::default()),
            cancelled: Mutex::new(HashMap::new()),
            tx,
            session_revoked_tx,
            worker_notify: Notify::new(),
            local_notify: Notify::new(),
        })
    }

    async fn raw_http(addr: std::net::SocketAddr, req: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// A build script may leave a process behind that keeps its output open (dbus, an emulator)
    #[cfg(unix)]
    #[tokio::test]
    async fn a_job_ends_with_its_script_even_if_a_process_outlives_it() {
        let tmp = std::env::temp_dir().join(format!("playdesk-hub-left-{}", std::process::id()));
        std::fs::create_dir_all(tmp.join("scripts")).unwrap();
        std::fs::write(tmp.join("scripts/build-linux.sh"), "sleep 20 &\necho built\nexit 3\n").unwrap();
        let state = make_test_state(tmp.clone(), "t");
        let job = serde_json::json!({ "id": "job-1", "target": "linux", "title": "", "runner": "local", "status": "queued", "commit": "", "created_at": Utc::now() });
        state.jobs.lock().await.push(serde_json::from_value(job).unwrap());
        let runner = tokio::spawn(local_runner_loop(state.clone()));
        let ended = async {
            loop {
                let j = state.jobs.lock().await[0].clone();
                if !matches!(j.status, JobStatus::Queued | JobStatus::Running) {
                    break j;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        let j = tokio::time::timeout(Duration::from_secs(12), ended).await.expect("the job never ended");
        assert_eq!((j.status, j.exit_code, j.logs), (JobStatus::Failed, Some(3), vec!["built".to_string()]));
        runner.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn hub_blocks_unauthenticated_access_token_leak_and_traversal_rce() {
        let tmp = std::env::temp_dir().join(format!("playdesk-hub-sec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let secret = "super-secret-hub-token-0123456789abcdef";
        let state = make_test_state(tmp.clone(), secret);
        let app = build_router(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Unauthenticated /api/state -> 401 and never leaks token
        let r = raw_http(addr, &format!("GET /api/state HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")).await;
        assert!(r.starts_with("HTTP/1.1 401"), "{r}");
        assert!(!r.contains(secret));

        // 2. Unauthenticated POST /api/jobs, POST /api/matrix/run, GET /api/client/logs -> 401
        let r_jobs = raw_http(addr, &format!("POST /api/jobs HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: 18\r\nConnection: close\r\n\r\n{{\"target\":\"linux\"}}")).await;
        assert!(r_jobs.starts_with("HTTP/1.1 401"), "{r_jobs}");
        let r_logs = raw_http(addr, &format!("GET /api/client/logs HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")).await;
        assert!(r_logs.starts_with("HTTP/1.1 401"), "{r_logs}");

        // 3. Authenticated /api/state -> 200 and STILL never contains the secret token
        let r_ok = raw_http(addr, &format!("GET /api/state HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {secret}\r\nConnection: close\r\n\r\n")).await;
        assert!(r_ok.starts_with("HTTP/1.1 200"), "{r_ok}");
        assert!(!r_ok.contains(secret), "token must never appear in /api/state: {r_ok}");

        // 4. Cross-origin CSRF on POST /api/matrix/run -> 403 even with valid auth
        let r_csrf = raw_http(addr, &format!("POST /api/matrix/run HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nAuthorization: Bearer {secret}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")).await;
        assert!(r_csrf.starts_with("HTTP/1.1 403"), "{r_csrf}");

        // 5. Path traversal upload attempt (`..%2F..%2Fscripts`) -> 400 and never writes outside artifacts/
        let _ = std::fs::create_dir_all(tmp.join("scripts"));
        let r_trav = raw_http(
            addr,
            &format!("POST /api/worker/jobs/..%2F..%2Fscripts/artifact?name=build-linux.sh HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {secret}\r\nContent-Length: 4\r\nConnection: close\r\n\r\npwn!"),
        ).await;
        assert!(r_trav.starts_with("HTTP/1.1 400"), "{r_trav}");
        assert!(!tmp.join("scripts/build-linux.sh").exists());

        // 6. Login sets HttpOnly SameSite=Strict session cookie that authenticates /api/state,
        //    cannot fetch /setup/install-mac.sh (token endpoint), and is revoked server-side on logout!
        let login_body = format!("{{\"token\":\"{secret}\"}}");
        let r_login = raw_http(
            addr,
            &format!("POST /api/auth/login HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{login_body}", login_body.len()),
        ).await;
        assert!(r_login.starts_with("HTTP/1.1 200"), "{r_login}");
        assert!(r_login.contains("HttpOnly") && r_login.contains("SameSite=Strict"), "{r_login}");
        let cookie_line = r_login.lines().find(|l| l.to_ascii_lowercase().starts_with("set-cookie:")).unwrap();
        let cookie_val = cookie_line.split(':').nth(1).unwrap().trim().split(';').next().unwrap();
        let r_cookie = raw_http(addr, &format!("GET /api/state HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie_val}\r\nConnection: close\r\n\r\n")).await;
        assert!(r_cookie.starts_with("HTTP/1.1 200"), "{r_cookie}");

        // Session cookie MUST NOT unlock /setup/install-mac.sh (which embeds raw Bearer token)
        let r_install_cookie = raw_http(addr, &format!("GET /setup/install-mac.sh HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie_val}\r\nConnection: close\r\n\r\n")).await;
        assert!(r_install_cookie.starts_with("HTTP/1.1 401"), "{r_install_cookie}");

        // Isolated Web Preview server on separate port: serves HTML + JS + WASM cleanly with `'self'`,
        // while rejecting unauth access, Hub cookies, and cross-origin calls back to Hub!
        let prev_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let prev_addr = prev_listener.local_addr().unwrap();
        let prev_app = build_preview_router(state.clone());
        let prev_server = tokio::spawn(async move {
            let _ = axum::serve(prev_listener, prev_app).await;
        });
        std::fs::write(tmp.join("web-preview/index.html"), "<html><script src=\"app.js\"></script></html>").unwrap();
        std::fs::write(tmp.join("web-preview/app.js"), "fetch('./app.wasm')").unwrap();
        std::fs::write(tmp.join("web-preview/app.wasm"), b"\0asm\x01\x00\x00\x00").unwrap();

        // Unauth preview -> 401; Hub cookie on preview -> 401
        let r_prev_unauth = raw_http(prev_addr, &format!("GET /index.html HTTP/1.1\r\nHost: {prev_addr}\r\nConnection: close\r\n\r\n")).await;
        assert!(r_prev_unauth.starts_with("HTTP/1.1 401"), "{r_prev_unauth}");
        let r_prev_hub_ck = raw_http(prev_addr, &format!("GET /index.html HTTP/1.1\r\nHost: {prev_addr}\r\nCookie: {cookie_val}\r\nConnection: close\r\n\r\n")).await;
        assert!(r_prev_hub_ck.starts_with("HTTP/1.1 401"), "{r_prev_hub_ck}");

        // Mint one-time preview ticket on Hub -> redeem on Preview -> loads HTML, JS, AND WASM!
        let r_ticket = raw_http(addr, &format!("POST /api/preview/session HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie_val}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")).await;
        assert!(r_ticket.starts_with("HTTP/1.1 200"), "{r_ticket}");
        let ticket_json: serde_json::Value = serde_json::from_str(r_ticket.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let ticket = ticket_json["ticket"].as_str().unwrap();

        let r_redeem = raw_http(prev_addr, &format!("GET /_auth?pt={ticket} HTTP/1.1\r\nHost: {prev_addr}\r\nConnection: close\r\n\r\n")).await;
        assert!(r_redeem.starts_with("HTTP/1.1 302"), "{r_redeem}");
        let prev_cookie = r_redeem.lines().find(|l| l.to_ascii_lowercase().starts_with("set-cookie:")).unwrap().split(':').nth(1).unwrap().trim().split(';').next().unwrap();
        // Ticket is single-use
        let r_redeem_again = raw_http(prev_addr, &format!("GET /_auth?pt={ticket} HTTP/1.1\r\nHost: {prev_addr}\r\nConnection: close\r\n\r\n")).await;
        assert!(r_redeem_again.starts_with("HTTP/1.1 401"), "{r_redeem_again}");

        for path in ["/index.html", "/app.js", "/app.wasm"] {
            let rp = raw_http(prev_addr, &format!("GET {path} HTTP/1.1\r\nHost: {prev_addr}\r\nCookie: {prev_cookie}\r\nConnection: close\r\n\r\n")).await;
            assert!(rp.starts_with("HTTP/1.1 200"), "{path}: {rp}");
            let rpl = rp.to_ascii_lowercase();
            assert!(rpl.contains("connect-src 'self'"), "{path}: {rp}");
            assert!(!rpl.contains("connect-src 'none'"), "{path}: {rp}");
        }
        // Preview cookie MUST NOT work on Hub; Preview Origin MUST be rejected by Hub
        let r_prev_on_hub = raw_http(addr, &format!("GET /api/state HTTP/1.1\r\nHost: {addr}\r\nCookie: {prev_cookie}\r\nConnection: close\r\n\r\n")).await;
        assert!(r_prev_on_hub.starts_with("HTTP/1.1 401"), "{r_prev_on_hub}");
        let r_prev_origin = raw_http(addr, &format!("GET /api/state HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{prev_addr}\r\nCookie: {cookie_val}\r\nConnection: close\r\n\r\n")).await;
        assert!(r_prev_origin.starts_with("HTTP/1.1 403"), "{r_prev_origin}");

        // Active SSE stream closes immediately upon logout!
        let mut sse_stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        {
            use tokio::io::AsyncWriteExt;
            sse_stream
                .write_all(format!("GET /api/events HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie_val}\r\nConnection: close\r\n\r\n").as_bytes())
                .await
                .unwrap();
        }
        // Wait briefly for SSE subscription, emit one event, then logout and assert stream closes EOF
        tokio::time::sleep(Duration::from_millis(50)).await;
        state.emit(SseEvent::StateUpdated);
        let r_logout = raw_http(addr, &format!("POST /api/auth/logout HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie_val}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")).await;
        assert!(r_logout.starts_with("HTTP/1.1 200"), "{r_logout}");
        let sse_closed = tokio::time::timeout(Duration::from_secs(2), async move {
            use tokio::io::AsyncReadExt;
            let mut buf = Vec::new();
            let _ = sse_stream.read_to_end(&mut buf).await;
            String::from_utf8_lossy(&buf).into_owned()
        })
        .await
        .expect("SSE stream must close immediately after logout");
        assert!(sse_closed.starts_with("HTTP/1.1 200"), "{sse_closed}");

        // Preview session minted by that Hub session is ALSO revoked on Hub logout!
        let r_prev_after_logout = raw_http(prev_addr, &format!("GET /index.html HTTP/1.1\r\nHost: {prev_addr}\r\nCookie: {prev_cookie}\r\nConnection: close\r\n\r\n")).await;
        assert!(r_prev_after_logout.starts_with("HTTP/1.1 401"), "{r_prev_after_logout}");
        prev_server.abort();

        // Replaying the old cookie after logout returns 401
        let r_replay = raw_http(addr, &format!("GET /api/state HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie_val}\r\nConnection: close\r\n\r\n")).await;
        assert!(r_replay.starts_with("HTTP/1.1 401"), "{r_replay}");

        // 7. Disconnected worker sweeper fails orphaned Running jobs
        {
            let mut workers = state.workers.lock().await;
            workers.insert("mac-1".into(), WorkerRecord {
                id: "mac-1".into(),
                name: "Mac".into(),
                os: "macos".into(),
                arch: "aarch64".into(),
                hostname: "mac".into(),
                capabilities: vec!["macos".into()],
                status: "busy".into(),
                current_job: Some("job-orphan-1".into()),
                last_seen: Utc::now(),
                last_seen_mono: Some(Instant::now() - Duration::from_secs(120)),
                online: true,
                telemetry: WorkerTelemetry::default(),
            });
            let mut jobs = state.jobs.lock().await;
            jobs.push(Job {
                id: "job-orphan-1".into(),
                target: "macos".into(),
                title: "macOS".into(),
                runner: "macos".into(),
                status: JobStatus::Running,
                worker_id: Some("mac-1".into()),
                commit: "abc".into(),
                created_at: Utc::now(),
                started_at: Some(Utc::now()),
                finished_at: None,
                duration_secs: None,
                exit_code: None,
                summary: "Running...".into(),
                logs: vec![],
                artifacts: vec![],
                screenshots: vec![],
                metrics: None,
            });
        }
        sweep_stale_workers_and_jobs(&state).await;
        {
            let jobs = state.jobs.lock().await;
            assert_eq!(jobs[0].status, JobStatus::Failed);
            assert!(jobs[0].summary.contains("disconnected"));
        }

        server.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
