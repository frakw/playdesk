//! The host: runs in the interactive desktop session and answers requests on the local pipe.
//!
//! Multiple concurrent IPC clients (e.g., an open MCP session plus ad-hoc CLI commands) are
//! accepted on dedicated reader threads and serialized through an mpsc channel onto the single
//! thread that owns the platform driver (required because Windows UI Automation COM objects are
//! apartment-threaded).

use crate::pipe;
use crate::proto::{Request, Response};
use anyhow::{Context, Result, bail};
use interprocess::local_socket::{ListenerOptions, prelude::*};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

pub mod android;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

/// Platform side of the host.
pub trait Platform {
    fn handle(&mut self, method: &str, params: &Value) -> Result<Value>;
}

#[allow(dead_code)]
struct Unsupported;
impl Platform for Unsupported {
    fn handle(&mut self, method: &str, _: &Value) -> Result<Value> {
        anyhow::bail!("`{method}` is not supported on this platform yet")
    }
}

fn platform(adb_serial: Option<Option<String>>) -> Result<Box<dyn Platform>> {
    if let Some(serial) = adb_serial {
        return Ok(Box::new(android::Android::new(serial)));
    }
    #[cfg(windows)]
    {
        Ok(Box::new(windows::Win::new()?))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(linux::Lin::new()?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos::Mac::new()?))
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        Ok(Box::new(Unsupported))
    }
}

/// Dispatch request to either the in-app `playdesk-probe` IPC bridge or the OS `Platform`.
pub fn dispatch(plat: &mut dyn Platform, method: &str, params: &Value) -> Result<Value> {
    if let Some(probe_op) = method.strip_prefix("probe_") {
        let app = params
            .get("app")
            .and_then(Value::as_str)
            .context("missing `app` parameter for probe query")?;
        return playdesk_probe::query_probe(app, probe_op, params.clone());
    }
    plat.handle(method, params)
}

struct HostCmd {
    conn_id: u64,
    method: String,
    params: Value,
    reply: mpsc::SyncSender<Result<Value>>,
}

/// Tracks tree snapshot generations across concurrent connections so one client refreshing
/// `tree`/`windows` causes stale `invoke`/`set_value`/etc. calls from another client to fail
/// loudly instead of acting on the wrong element.
struct HostDispatcher {
    tree_gen: u64,
    conn_gen: HashMap<u64, u64>,
}

impl HostDispatcher {
    fn new() -> Self {
        Self { tree_gen: 0, conn_gen: HashMap::new() }
    }

    fn needs_fresh_id(method: &str, params: &Value) -> bool {
        match method {
            "invoke" | "toggle" | "select" | "focus" | "set_value" | "expand" | "scroll_into_view" => true,
            "click" | "shot" | "type" => params.get("id").is_some(),
            _ => false,
        }
    }

    fn execute(&mut self, plat: &mut dyn Platform, conn_id: u64, method: &str, params: &Value) -> Result<Value> {
        if Self::needs_fresh_id(method, params) {
            if let Some(req_gen) = params.get("tree_gen").and_then(Value::as_u64)
                && req_gen != self.tree_gen
            {
                bail!("stale element id (requested tree_gen {req_gen}, current {}); re-run `tree`", self.tree_gen);
            }
            if let Some(&seen_gen) = self.conn_gen.get(&conn_id)
                && seen_gen != self.tree_gen
            {
                bail!(
                    "stale element id: another client refreshed the UI tree (your gen {seen_gen}, current {}); re-run `tree`",
                    self.tree_gen
                );
            }
        }

        let no_cache = params.get("no_cache").and_then(Value::as_bool).unwrap_or(false);
        let mut res = dispatch(plat, method, params)?;
        // `commit_staged` promotes the snapshot of an earlier `no_cache` tree to the live cache,
        // so it advances the generation exactly like a cached `tree`.
        if (matches!(method, "tree" | "windows") && !no_cache) || method == "commit_staged" {
            self.tree_gen += 1;
            self.conn_gen.insert(conn_id, self.tree_gen);
            if let Some(obj) = res.as_object_mut() {
                obj.insert("tree_gen".into(), json!(self.tree_gen));
            }
        }
        Ok(res)
    }

    fn forget_conn(&mut self, conn_id: u64) {
        self.conn_gen.remove(&conn_id);
    }
}

enum HostMsg {
    Cmd(HostCmd),
    Disconnect(u64),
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

pub fn run(adb_serial: Option<Option<String>>) -> Result<()> {
    // Started by the logon task, the host would otherwise keep a console window open on the desktop
    #[cfg(windows)]
    unsafe {
        let _ = ::windows::Win32::System::Console::FreeConsole();
    }
    let mut plat = platform(adb_serial)?;
    let listener = match ListenerOptions::new().name(pipe::pipe_name()?).create_sync() {
        // A taken name is "address in use" on Unix and "access denied" on a Windows named pipe.
        Err(e) if matches!(e.kind(), std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied) => {
            if interprocess::local_socket::Stream::connect(pipe::pipe_name()?).is_ok() {
                anyhow::bail!("a playdesk host is already running for {}", pipe::user_name());
            }
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                return Err(e.into());
            }
            // Nobody answers: a host that was killed left its socket file behind (macOS, BSD).
            ListenerOptions::new().name(pipe::pipe_name()?).try_overwrite(true).create_sync()?
        }
        Err(e) => return Err(e.into()),
        Ok(l) => l,
    };
    // Only after the name is ours: a second host that fails to bind must not replace the
    // token the running host's clients are using.
    let token = Arc::new(pipe::new_token()?);
    eprintln!("playdesk host: listening for {}", pipe::user_name());

    let (tx, rx) = mpsc::channel::<HostMsg>();
    let accept_token = Arc::clone(&token);
    let next_conn_id = Arc::new(AtomicU64::new(1));
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let conn = match conn {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("accept: {e}");
                    continue;
                }
            };
            let tx_c = tx.clone();
            let tok_c = Arc::clone(&accept_token);
            let cid = next_conn_id.fetch_add(1, Ordering::Relaxed);
            std::thread::spawn(move || {
                if let Err(e) = serve_connection(conn, cid, &tok_c, &tx_c) {
                    eprintln!("connection: {e}");
                }
                let _ = tx_c.send(HostMsg::Disconnect(cid));
            });
        }
    });

    let mut dispatcher = HostDispatcher::new();
    while let Ok(msg) = rx.recv() {
        match msg {
            HostMsg::Cmd(cmd) => {
                let res = dispatcher.execute(plat.as_mut(), cmd.conn_id, &cmd.method, &cmd.params);
                let _ = cmd.reply.send(res);
            }
            HostMsg::Disconnect(cid) => dispatcher.forget_conn(cid),
        }
    }
    Ok(())
}

fn send_cmd(tx: &mpsc::Sender<HostMsg>, conn_id: u64, method: String, params: Value) -> Result<Value> {
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    tx.send(HostMsg::Cmd(HostCmd {
        conn_id,
        method,
        params,
        reply: reply_tx,
    }))
    .map_err(|_| anyhow::anyhow!("host shutting down"))?;
    reply_rx.recv().map_err(|_| anyhow::anyhow!("host worker dropped reply"))?
}

/// Non-blocking `wait`: polls `tree` with `no_cache: true` while sleeping on the connection thread
/// so other clients' caches are never disturbed during waiting. Once a match appears, the snapshot
/// of that same poll is promoted to the live cache (`commit_staged`), so the returned element `id`
/// and `tree_gen` are immediately actionable without walking the tree a second time. If the staged
/// snapshot is gone (another client polled in between), falls back to one fresh cached `tree`.
fn run_wait_nonblocking(tx: &mpsc::Sender<HostMsg>, conn_id: u64, params: &Value) -> Result<Value> {
    let text = params.get("text").and_then(Value::as_str).context("missing text")?.to_lowercase();
    let timeout = Duration::from_millis(params.get("timeout_ms").and_then(Value::as_u64).unwrap_or(10_000));
    let mut poll_params = params.clone();
    if let Some(obj) = poll_params.as_object_mut() {
        obj.entry("all".to_string()).or_insert(json!(true));
        obj.insert("no_cache".into(), json!(true));
    }
    let mut commit_params = params.clone();
    if let Some(obj) = commit_params.as_object_mut() {
        obj.entry("all".to_string()).or_insert(json!(true));
        obj.remove("no_cache");
    }
    let matches_text = |n: &Value| {
        n.get("name").and_then(Value::as_str).is_some_and(|s| s.to_lowercase().contains(&text))
            || n.get("value").and_then(Value::as_str).is_some_and(|s| s.to_lowercase().contains(&text))
    };
    let start = Instant::now();
    loop {
        if let Ok(v) = send_cmd(tx, conn_id, "tree".into(), poll_params.clone())
            && let Some(hit) = v.get("nodes").and_then(Value::as_array).and_then(|nodes| nodes.iter().find(|n| matches_text(n)))
        {
            if let Some(hit_id) = hit.get("id").and_then(Value::as_u64)
                && let Ok(done) = send_cmd(tx, conn_id, "commit_staged".into(), json!({ "id": hit_id }))
                && let Some(tgen) = done.get("tree_gen").and_then(Value::as_u64)
            {
                return Ok(json!({
                    "node": hit,
                    "elapsed_ms": start.elapsed().as_millis() as u64,
                    "tree_gen": tgen,
                }));
            }
            if let Ok(fresh) = send_cmd(tx, conn_id, "tree".into(), commit_params.clone())
            && let Some(found) = fresh.get("nodes").and_then(Value::as_array).and_then(|nodes| nodes.iter().find(|n| matches_text(n)))
        {
            return Ok(json!({
                "node": found,
                "elapsed_ms": start.elapsed().as_millis() as u64,
                "tree_gen": fresh.get("tree_gen").cloned().unwrap_or(Value::Null),
            }));
            }
        }
        if start.elapsed() >= timeout {
            bail!("timed out waiting for `{text}`");
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn serve_connection(conn: interprocess::local_socket::Stream, conn_id: u64, token: &str, tx: &mpsc::Sender<HostMsg>) -> Result<()> {
    let mut reader = BufReader::new(conn);
    let mut authed = false;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let resp = match serde_json::from_str::<Request>(&line) {
            Err(e) => Response::err(0, format!("bad request: {e}")),
            Ok(req) if req.method == "hello" => {
                authed = req.params.get("token").and_then(Value::as_str).is_some_and(|t| ct_eq(t, token));
                if authed {
                    Response::ok(req.id, json!({ "version": env!("CARGO_PKG_VERSION"), "platform": std::env::consts::OS }))
                } else {
                    Response::err(req.id, "bad token")
                }
            }
            Ok(req) if !authed => Response::err(req.id, "say hello with the token first"),
            Ok(req) if req.method == "wait" => match run_wait_nonblocking(tx, conn_id, &req.params) {
                Ok(v) => Response::ok(req.id, v),
                Err(e) => Response::err(req.id, format!("{e:#}")),
            },
            Ok(req) => match send_cmd(tx, conn_id, req.method, req.params) {
                Ok(v) => Response::ok(req.id, v),
                Err(e) => Response::err(req.id, format!("{e:#}")),
            },
        };
        let mut out = serde_json::to_string(&resp)?;
        out.push('\n');
        reader.get_mut().write_all(out.as_bytes())?;
        if !authed {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EchoPlatform {
        calls: u32,
    }
    impl Platform for EchoPlatform {
        fn handle(&mut self, method: &str, params: &Value) -> Result<Value> {
            self.calls += 1;
            if method == "tree" {
                return Ok(json!({
                    "nodes": [{ "id": 1, "name": "Demo Button", "value": null }],
                    "truncated": false
                }));
            }
            Ok(json!({ "method": method, "calls": self.calls, "params": params }))
        }
    }

    /// Counts tree walks and can refuse `commit_staged`, to check both `wait` paths.
    struct CountingPlatform {
        trees: std::sync::Arc<std::sync::atomic::AtomicU64>,
        accept_commit: bool,
    }

    impl Platform for CountingPlatform {
        fn handle(&mut self, method: &str, _params: &Value) -> Result<Value> {
            match method {
                "tree" => {
                    self.trees.fetch_add(1, Ordering::Relaxed);
                    Ok(json!({ "nodes": [{ "id": 7, "name": "Save", "value": null }], "truncated": false }))
                }
                "commit_staged" if self.accept_commit => Ok(json!({ "ok": true })),
                "commit_staged" => bail!("staged snapshot is gone; run `tree`"),
                _ => Ok(json!({ "ok": true })),
            }
        }
    }

    fn wait_with(accept_commit: bool) -> (Value, u64) {
        let trees = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (tx, rx) = mpsc::channel::<HostMsg>();
        let trees_w = trees.clone();
        let worker = std::thread::spawn(move || {
            let mut plat = CountingPlatform { trees: trees_w, accept_commit };
            let mut disp = HostDispatcher::new();
            while let Ok(HostMsg::Cmd(cmd)) = rx.recv() {
                let res = disp.execute(&mut plat, cmd.conn_id, &cmd.method, &cmd.params);
                let _ = cmd.reply.send(res);
            }
        });
        let found = run_wait_nonblocking(&tx, 1, &json!({ "text": "save", "timeout_ms": 500 })).unwrap();
        // The returned id must be usable with the returned generation.
        let tgen = found["tree_gen"].as_u64().expect("wait returns a tree_gen");
        send_cmd(&tx, 1, "invoke".into(), json!({ "id": found["node"]["id"], "tree_gen": tgen })).unwrap();
        drop(tx);
        worker.join().unwrap();
        (found, trees.load(Ordering::Relaxed))
    }

    #[test]
    fn wait_promotes_the_polled_snapshot_instead_of_walking_the_tree_twice() {
        let (found, trees) = wait_with(true);
        assert_eq!(found["node"]["id"], 7);
        assert_eq!(trees, 1, "one tree walk is enough when the staged snapshot commits");
    }

    #[test]
    fn wait_falls_back_to_a_fresh_tree_when_the_staged_snapshot_is_gone() {
        let (found, trees) = wait_with(false);
        assert_eq!(found["node"]["id"], 7);
        assert_eq!(trees, 2, "poll plus one cached tree");
    }

    #[test]
    fn host_channel_serves_multiple_concurrent_clients() {
        let (tx, rx) = mpsc::channel::<HostMsg>();
        let worker = std::thread::spawn(move || {
            let mut plat = EchoPlatform { calls: 0 };
            let mut disp = HostDispatcher::new();
            while let Ok(msg) = rx.recv() {
                match msg {
                    HostMsg::Cmd(cmd) => {
                        let res = disp.execute(&mut plat, cmd.conn_id, &cmd.method, &cmd.params);
                        let _ = cmd.reply.send(res);
                    }
                    HostMsg::Disconnect(cid) => disp.forget_conn(cid),
                }
            }
        });

        let mut handles = Vec::new();
        for i in 1..=4u64 {
            let tx_c = tx.clone();
            handles.push(std::thread::spawn(move || {
                let v = send_cmd(&tx_c, i, "ping".into(), json!({ "client": i })).unwrap();
                assert_eq!(v["params"]["client"], i);
            }));
        }
        drop(tx);
        for h in handles {
            h.join().unwrap();
        }
        worker.join().unwrap();
    }

    #[test]
    fn stale_tree_gen_rejects_cross_client_invoke() {
        let mut plat = EchoPlatform { calls: 0 };
        let mut disp = HostDispatcher::new();
        let t1 = disp.execute(&mut plat, 1, "tree", &json!({})).unwrap();
        assert_eq!(t1["tree_gen"], 1);
        // Client 2 refreshes tree on a different window -> tree_gen advances to 2
        let t2 = disp.execute(&mut plat, 2, "tree", &json!({})).unwrap();
        assert_eq!(t2["tree_gen"], 2);
        // Client 1's invoke using stale gen 1 MUST be rejected instead of acting on Client 2's elements
        let err = disp.execute(&mut plat, 1, "invoke", &json!({ "id": 1 })).unwrap_err();
        assert!(err.to_string().contains("stale element id"), "{err}");
        // One-shot CLI connection (conn 99) carrying stale tree_gen 1 is also rejected for expand / scroll_into_view / invoke
        for m in ["invoke", "expand", "scroll_into_view"] {
            let e = disp.execute(&mut plat, 99, m, &json!({ "id": 1, "tree_gen": 1 })).unwrap_err();
            assert!(e.to_string().contains("stale element id"), "{m}: {e}");
        }
        // Client 2's invoke with fresh gen 2 succeeds
        assert!(disp.execute(&mut plat, 2, "invoke", &json!({ "id": 1 })).is_ok());
        assert!(disp.execute(&mut plat, 99, "expand", &json!({ "id": 1, "tree_gen": 2 })).is_ok());
        assert!(disp.execute(&mut plat, 99, "scroll_into_view", &json!({ "id": 1, "tree_gen": 2 })).is_ok());
    }

    #[test]
    fn nonblocking_wait_does_not_invalidate_other_clients_tree_or_block() {
        let (tx, rx) = mpsc::channel::<HostMsg>();
        let worker = std::thread::spawn(move || {
            let mut plat = EchoPlatform { calls: 0 };
            let mut disp = HostDispatcher::new();
            while let Ok(msg) = rx.recv() {
                if let HostMsg::Cmd(cmd) = msg {
                    let res = disp.execute(&mut plat, cmd.conn_id, &cmd.method, &cmd.params);
                    let _ = cmd.reply.send(res);
                }
            }
        });

        let tx_wait = tx.clone();
        let wait_handle = std::thread::spawn(move || {
            let res = run_wait_nonblocking(&tx_wait, 1, &json!({ "text": "never-exists", "timeout_ms": 900 }));
            assert!(res.is_err());
        });

        std::thread::sleep(Duration::from_millis(50));
        // Client 2 runs tree, waits 350ms while Client 1's wait is polling every 250ms, then invokes — must succeed!
        let t = send_cmd(&tx, 2, "tree".into(), json!({})).unwrap();
        let tgen = t["tree_gen"].as_u64().unwrap();
        std::thread::sleep(Duration::from_millis(350));
        let inv = send_cmd(&tx, 2, "invoke".into(), json!({ "id": 1, "tree_gen": tgen })).unwrap();
        assert_eq!(inv["method"], "invoke");

        wait_handle.join().unwrap();

        // When wait DOES find a node, it commits a fresh snapshot with a valid tree_gen so
        // immediately invoking the returned node id succeeds!
        let found = run_wait_nonblocking(&tx, 3, &json!({ "text": "Demo Button", "timeout_ms": 500 })).unwrap();
        let found_gen = found["tree_gen"].as_u64().expect("wait must return committed tree_gen");
        let found_id = found["node"]["id"].as_u64().unwrap();
        let inv2 = send_cmd(&tx, 3, "invoke".into(), json!({ "id": found_id, "tree_gen": found_gen })).unwrap();
        assert_eq!(inv2["method"], "invoke");

        drop(tx);
        worker.join().unwrap();
    }
}
