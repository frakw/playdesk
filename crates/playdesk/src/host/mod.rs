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
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::sync::{Arc, mpsc};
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

    /// Query the in-app `playdesk-probe` of `app`, running on the machine this platform drives
    fn probe(&mut self, app: &str, op: &str, params: &Value) -> Result<Value> {
        playdesk_probe::query_probe(app, op, params.clone())
    }
}

/// How many tree snapshots stay usable, so clients that read different windows in turn do not
/// invalidate each other's element ids
const KEEP_SNAPSHOTS: usize = 32;

/// The last few tree snapshots, newest first. Element ids are never reused while the host runs,
/// so an id leads to its own element however many windows have been read since.
pub struct Recent<S>(VecDeque<S>);

#[allow(dead_code)]
impl<S> Recent<S> {
    pub fn new() -> Self {
        Self(VecDeque::new())
    }

    pub fn push(&mut self, snap: S) {
        self.0.push_front(snap);
        self.0.truncate(KEEP_SNAPSHOTS);
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut S> {
        self.0.iter_mut()
    }

    /// Look `id` up in every snapshot. The bool says whether it came from the newest one; an
    /// element found in an older one may have been reused for something else in the meantime.
    pub fn find<'a, T>(&'a self, get: impl Fn(&'a S) -> Option<T>) -> Option<(T, bool)> {
        self.0.iter().enumerate().find_map(|(i, s)| get(s).map(|t| (t, i == 0)))
    }
}

/// The window a title asks for: one called exactly that, or else the first that contains it.
/// `Notes` means the application, even while a browser showing a page about it is in front.
#[allow(dead_code)]
pub fn pick_window<T>(windows: impl IntoIterator<Item = (T, String)>, want: &str) -> Option<T> {
    let want = want.to_lowercase();
    let mut partial = None;
    for (window, title) in windows {
        let title = title.to_lowercase();
        if want.is_empty() || title == want {
            return Some(window);
        }
        if partial.is_none() && title.contains(&want) {
            partial = Some(window);
        }
    }
    partial
}

/// Error for a window that was not found, when `silent` applications did not say what they have
#[allow(dead_code)]
pub fn no_window(silent: usize) -> anyhow::Error {
    if silent == 0 {
        return anyhow::anyhow!("no matching window (try `playdesk windows`)");
    }
    anyhow::anyhow!("no matching window, but {silent} application(s) did not respond when asked for their windows; the one you want may be hanging")
}

/// Error for an element that is no longer what it was when its id was handed out
#[allow(dead_code)]
pub fn stale(id: u32, was: &str) -> anyhow::Error {
    anyhow::anyhow!("stale element id {id}: it was {was} and has changed since; re-run `tree`")
}

/// Width and height from the header of a PNG
#[allow(dead_code)]
fn png_dimensions(png: &[u8]) -> (u32, u32) {
    if png.len() >= 24 && &png[0..8] == b"\x89PNG\r\n\x1a\n" {
        let w = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
        let h = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
        return (w, h);
    }
    (0, 0)
}

/// Ask `f` every 20 ms until it answers or `limit` has passed
#[allow(dead_code)]
pub fn until<T>(limit: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let start = Instant::now();
    loop {
        if let Some(v) = f() {
            return Some(v);
        }
        if start.elapsed() >= limit {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What a field reads after it was written to
#[allow(dead_code)]
#[derive(Debug, PartialEq)]
pub enum Written {
    Yes,
    /// Still what it was before: the application ignored the write
    Unchanged,
    /// Something else: reformatted, cut short, or mixed with the old text
    Other(String),
    /// The field cannot be read back
    Unreadable,
}

#[allow(dead_code)]
impl Written {
    pub fn judge(want: &str, before: Option<&str>, now: Option<&str>) -> Self {
        // Line endings, and the newline many editors keep at the end, are not a difference
        let plain = |s: &str| s.replace("\r\n", "\n").replace('\r', "\n").trim_end_matches('\n').to_string();
        match now {
            None => Written::Unreadable,
            Some(now) if plain(now) == plain(want) => Written::Yes,
            Some(now) if Some(now) == before => Written::Unchanged,
            Some(now) => Written::Other(now.to_string()),
        }
    }

    /// The reply for `set_value`: only a text that was read back counts as set
    pub fn reply(self, id: u32) -> Result<Value> {
        match self {
            Written::Yes => Ok(json!({ "ok": format!("value of #{id} set") })),
            Written::Unreadable => Ok(json!({ "ok": format!("text sent to #{id}, which cannot be read back to check"), "verified": false })),
            Written::Unchanged => bail!("element #{id} did not take the text; its value is unchanged"),
            Written::Other(now) => bail!("element #{id} now reads {:?} instead of the given text", clip(&now)),
        }
    }
}

/// Longest name or value a tree shows
const SHOWN_CHARS: usize = 500;

/// Shorten long text for display
pub fn clip(s: &str) -> String {
    match s.char_indices().nth(SHOWN_CHARS) {
        Some((end, _)) => format!("{}…", &s[..end]),
        None => s.to_string(),
    }
}

/// A tree this small holds a window, its title bar and next to nothing else
pub const BARE_WINDOW: usize = 8;

/// States of a window that nobody can see. Applications do not draw such a window, and those that
/// draw everything themselves then stop updating what they tell accessibility clients.
pub const COVERED: &str = "covered";
pub const MINIMIZED: &str = "minimized";

/// Whether the windows in front of `rect` hide all of it; rectangles are x, y, width, height
#[allow(dead_code)]
pub fn covered(rect: [i32; 4], in_front: &[[i32; 4]]) -> bool {
    let mut visible = vec![rect];
    for c in in_front {
        let (cx2, cy2) = (c[0] + c[2], c[1] + c[3]);
        visible = visible
            .into_iter()
            .flat_map(|[x, y, w, h]| {
                let (x2, y2) = (x + w, y + h);
                if c[0] >= x2 || cx2 <= x || c[1] >= y2 || cy2 <= y {
                    return vec![[x, y, w, h]];
                }
                let (top, bottom) = (y.max(c[1]), y2.min(cy2));
                // What is left above, below, to the left and to the right of the cover
                [[x, y, w, top - y], [x, bottom, w, y2 - bottom], [x, top, c[0] - x, bottom - top], [cx2, top, x2 - cx2, bottom - top]]
                    .into_iter()
                    .filter(|r| r[2] > 0 && r[3] > 0)
                    .collect()
            })
            .collect();
    }
    visible.is_empty()
}

/// What to tell a client whose window cannot be seen, given a tree of it. `id_is_usable`: the
/// client gets that tree too, and can act on its ids.
fn unseen_note(tree: &Value, id_is_usable: bool) -> Option<String> {
    let window = tree["nodes"].get(0)?;
    let why = window["states"].as_array()?.iter().filter_map(Value::as_str).find(|s| [COVERED, MINIMIZED].contains(s))?;
    let why = if why == COVERED { "covered by other windows" } else { why };
    let how = if id_is_usable { format!("`focus` its window element (#{})", window["id"]) } else { "run `tree`, `focus` the window element".to_string() };
    Some(format!("this window is {why}, so its contents may be missing or out of date; {how} and read it again"))
}

fn clip_node(node: &mut Value) {
    for key in ["name", "value"] {
        if let Some(Value::String(s)) = node.get_mut(key) {
            *s = clip(s);
        }
    }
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
/// Platforms return names and values in full; a `tree` shows them shortened unless `full_text`.
pub fn dispatch(plat: &mut dyn Platform, method: &str, params: &Value) -> Result<Value> {
    if let Some(probe_op) = method.strip_prefix("probe_") {
        let app = params
            .get("app")
            .and_then(Value::as_str)
            .context("missing `app` parameter for probe query")?;
        return plat.probe(app, probe_op, params);
    }
    let mut res = plat.handle(method, params)?;
    if method == "tree"
        && params.get("full_text").and_then(Value::as_bool) != Some(true)
        && let Some(nodes) = res.get_mut("nodes").and_then(Value::as_array_mut)
    {
        nodes.iter_mut().for_each(clip_node);
    }
    // Little more than a title bar, in a window that is not being drawn
    if method == "tree"
        && res["nodes"].as_array().is_some_and(|n| n.len() <= BARE_WINDOW)
        && let Some(note) = unseen_note(&res, true)
    {
        res["note"] = json!(note);
    }
    Ok(res)
}

struct HostCmd {
    method: String,
    params: Value,
    reply: mpsc::SyncSender<Result<Value>>,
}

/// Where the ids of one tree came from
struct Source {
    tree_gen: u64,
    ids: std::ops::RangeInclusive<u64>,
    /// Parameters that read the same window again; `None` for a list of windows
    params: Option<Value>,
}

/// Numbers every tree handed out (`tree_gen`) and remembers the last few. A request made with an
/// id from an older tree, or from a host that has since restarted, fails loudly instead of acting
/// on the wrong element.
struct HostDispatcher {
    tree_gen: u64,
    recent: Recent<Source>,
    /// The last `no_cache` tree, which `commit_staged` may turn into a numbered one
    staged: Option<Source>,
}

impl HostDispatcher {
    fn new() -> Self {
        Self { tree_gen: 0, recent: Recent::new(), staged: None }
    }

    fn needs_fresh_id(method: &str, params: &Value) -> bool {
        match method {
            "invoke" | "toggle" | "select" | "focus" | "set_value" | "expand" | "scroll_into_view" => true,
            "click" | "shot" | "type" => params.get("id").is_some(),
            _ => false,
        }
    }

    /// The ids in a `tree` or `windows` reply, and how to read that window again
    fn source(method: &str, params: &Value, res: &Value) -> Source {
        let nodes = res.get("nodes").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        let ids = || nodes.iter().filter_map(|n| n.get("id").and_then(Value::as_u64));
        let again = (method == "tree").then(|| {
            let mut again = params.clone();
            if let Some(obj) = again.as_object_mut() {
                obj.remove("no_cache");
                if let Some(pid) = nodes.first().and_then(|n| n.get("pid")).filter(|p| p.is_u64()) {
                    obj.insert("pid".into(), pid.clone());
                }
            }
            again
        });
        Source { tree_gen: 0, ids: ids().min().unwrap_or(1)..=ids().max().unwrap_or(0), params: again }
    }

    /// Parameters for the `tree` that shows what an action did: the window it names, or else the
    /// one its element id came from
    fn tree_source(&self, params: &Value) -> Result<Value> {
        if params.get("window").is_some() || params.get("pid").is_some() {
            return Ok(json!({ "window": params.get("window"), "pid": params.get("pid") }));
        }
        let id = params.get("id").and_then(Value::as_u64).context("say which window to show: give `window` or `pid`")?;
        let found = self.recent.find(|s| s.ids.contains(&id).then_some(s.params.as_ref()));
        found.and_then(|(p, _)| p).cloned().with_context(|| format!("no element {id}; run `tree` first"))
    }

    fn execute(&mut self, plat: &mut dyn Platform, method: &str, params: &Value) -> Result<Value> {
        if method == "tree_source" {
            return self.tree_source(params);
        }
        if Self::needs_fresh_id(method, params)
            && let Some(req_gen) = params.get("tree_gen").and_then(Value::as_u64)
            && self.recent.find(|s| (s.tree_gen == req_gen).then_some(())).is_none()
        {
            bail!("stale element id (requested tree_gen {req_gen}, current {}); re-run `tree`", self.tree_gen);
        }

        let no_cache = params.get("no_cache").and_then(Value::as_bool).unwrap_or(false);
        let mut res = dispatch(plat, method, params)?;
        // `commit_staged` promotes the snapshot of an earlier `no_cache` tree to the live cache,
        // so it advances the generation exactly like a cached `tree`.
        let fresh = match method {
            "tree" if no_cache => {
                self.staged = Some(Self::source(method, params, &res));
                None
            }
            "tree" | "windows" => Some(Self::source(method, params, &res)),
            "commit_staged" => Some(self.staged.take().unwrap_or_else(|| Self::source(method, params, &res))),
            _ => None,
        };
        if let Some(source) = fresh {
            self.tree_gen += 1;
            self.recent.push(Source { tree_gen: self.tree_gen, ..source });
            if let Some(obj) = res.as_object_mut() {
                obj.insert("tree_gen".into(), json!(self.tree_gen));
            }
        }
        Ok(res)
    }
}

/// What a tree shows, without the parts that differ between two readings of the same screen
fn fingerprint(tree: &Value) -> Vec<Value> {
    let mut nodes = tree.get("nodes").and_then(Value::as_array).cloned().unwrap_or_default();
    for obj in nodes.iter_mut().filter_map(Value::as_object_mut) {
        obj.remove("id");
        if let Some(states) = obj.get_mut("states").and_then(Value::as_array_mut) {
            states.retain(|s| s != "focused");
        }
    }
    nodes
}

/// Run an action, wait for the window to settle, and add its new tree to the reply together with
/// `changed`: whether anything in it differs from before. An accepted action is not proof that
/// the application did something. `source` reads the window (see `HostDispatcher::tree_source`).
fn act_then_tree(call: &mut dyn FnMut(&str, Value) -> Result<Value>, method: &str, params: &Value, source: &Value) -> Result<Value> {
    const NO_CHANGE: Duration = Duration::from_millis(1000);
    const LIMIT: Duration = Duration::from_millis(3000);
    let mut read = source.clone();
    if let Some(obj) = read.as_object_mut() {
        obj.retain(|_, v| !v.is_null());
        obj.insert("no_cache".into(), json!(true));
        obj.insert("full_text".into(), json!(true));
    }
    let before = call("tree", read.clone()).ok().map(|t| fingerprint(&t));
    let mut res = call(method, params.clone())?;
    if let Some(obj) = res.as_object_mut() {
        // About the action alone; `changed` says more
        obj.remove("note");
    }
    let start = Instant::now();
    let mut last = None;
    let (tree, changed) = loop {
        std::thread::sleep(Duration::from_millis(60));
        let mut now = call("tree", read.clone());
        // The action may have renamed the window; its process still finds it
        if now.is_err() && read.get("window").is_some() && read.get("pid").is_some() {
            let mut by_pid = read.clone();
            by_pid.as_object_mut().map(|o| o.remove("window"));
            now = call("tree", by_pid);
        }
        let seen = now.as_ref().ok().map(fingerprint);
        let changed = seen != before;
        // Android reads only a screen that has come to rest, and takes seconds to do it
        let settled = last.as_ref() == Some(&seen) || now.as_ref().is_ok_and(|t| t["settled"] == true);
        // No change is said only after a second look: an application may take a moment to react
        let twice = last.is_some();
        if (settled && (changed || (twice && start.elapsed() >= NO_CHANGE))) || (twice && start.elapsed() >= LIMIT) {
            break (now, changed);
        }
        last = Some(seen);
    };
    let Some(obj) = res.as_object_mut() else { return Ok(res) };
    match tree.as_ref().ok().filter(|_| !changed).and_then(|t| unseen_note(t, true)) {
        // It may well have changed, without showing it
        Some(note) => obj.insert("note".into(), json!(note)),
        // Two readings are needed to compare. Only a window can be gone, which is a change;
        // a single screen (Android) that gives no answer says nothing.
        None if before.is_none() || (tree.is_err() && read.get("window").is_none() && read.get("pid").is_none()) => None,
        None => obj.insert("changed".into(), json!(changed)),
    };
    match tree {
        Ok(mut tree) => {
            tree["nodes"].as_array_mut().into_iter().flatten().for_each(clip_node);
            let first = tree["nodes"].get(0).map(|n| n["id"].clone());
            if let Some(id) = first
                && let Ok(done) = call("commit_staged", json!({ "id": id }))
                && let Some(tree_gen) = done.get("tree_gen")
            {
                obj.insert("tree_gen".into(), tree_gen.clone());
            }
            obj.insert("nodes".into(), tree["nodes"].clone());
            obj.insert("truncated".into(), tree["truncated"].clone());
            obj.insert("hidden".into(), tree["hidden"].clone());
        }
        Err(e) => {
            obj.insert("tree_error".into(), json!(format!("{e:#}")));
        }
    }
    Ok(res)
}

/// Whether `method` acts on the desktop, so that there is something to see afterwards
pub fn is_action(method: &str) -> bool {
    matches!(
        method,
        "invoke" | "toggle" | "select" | "focus" | "set_value" | "expand" | "scroll_into_view" | "click" | "type" | "key"
    )
}

/// `dispatch` for a platform used directly instead of through a host: one with a single screen,
/// which is therefore the one to show for `then_tree`
pub fn dispatch_action(plat: &mut dyn Platform, method: &str, mut params: Value) -> Result<Value> {
    if !take_then_tree(&mut params) {
        return dispatch(plat, method, &params);
    }
    act_then_tree(&mut |m, p| dispatch(plat, m, &p), method, &params, &json!({}))
}

/// Remove and return the `then_tree` option of a request
fn take_then_tree(params: &mut Value) -> bool {
    params.as_object_mut().and_then(|o| o.remove("then_tree")).and_then(|v| v.as_bool()).unwrap_or(false)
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

    let (tx, rx) = mpsc::channel::<HostCmd>();
    let accept_token = Arc::clone(&token);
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
            std::thread::spawn(move || {
                if let Err(e) = serve_connection(conn, &tok_c, &tx_c) {
                    eprintln!("connection: {e}");
                }
            });
        }
    });

    let mut dispatcher = HostDispatcher::new();
    // Continue from the clock, so numbers handed out before a restart are not valid again after it
    dispatcher.tree_gen = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() % 1_000_000);
    while let Ok(cmd) = rx.recv() {
        let res = dispatcher.execute(plat.as_mut(), &cmd.method, &cmd.params);
        let _ = cmd.reply.send(res);
    }
    Ok(())
}

fn send_cmd(tx: &mpsc::Sender<HostCmd>, method: String, params: Value) -> Result<Value> {
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    tx.send(HostCmd {
        method,
        params,
        reply: reply_tx,
    })
    .map_err(|_| anyhow::anyhow!("host shutting down"))?;
    reply_rx.recv().map_err(|_| anyhow::anyhow!("host worker dropped reply"))?
}

/// Non-blocking `wait`: polls `tree` with `no_cache: true` while sleeping on the connection thread
/// so other clients' caches are never disturbed during waiting. Once a match appears, the snapshot
/// of that same poll is promoted to the live cache (`commit_staged`), so the returned element `id`
/// and `tree_gen` are immediately actionable without walking the tree a second time. If the staged
/// snapshot is gone (another client polled in between), falls back to one fresh cached `tree`.
fn run_wait_nonblocking(tx: &mpsc::Sender<HostCmd>, params: &Value) -> Result<Value> {
    let text = params.get("text").and_then(Value::as_str).context("missing text")?.to_lowercase();
    let timeout = Duration::from_millis(params.get("timeout_ms").and_then(Value::as_u64).unwrap_or(10_000));
    let mut poll_params = params.clone();
    if let Some(obj) = poll_params.as_object_mut() {
        obj.entry("all".to_string()).or_insert(json!(true));
        obj.insert("no_cache".into(), json!(true));
        // Match on the whole text, not on the shortened one
        obj.insert("full_text".into(), json!(true));
    }
    let mut commit_params = params.clone();
    if let Some(obj) = commit_params.as_object_mut() {
        obj.entry("all".to_string()).or_insert(json!(true));
        obj.remove("no_cache");
        obj.insert("full_text".into(), json!(true));
    }
    let matches_text = |n: &Value| {
        n.get("name").and_then(Value::as_str).is_some_and(|s| s.to_lowercase().contains(&text))
            || n.get("value").and_then(Value::as_str).is_some_and(|s| s.to_lowercase().contains(&text))
    };
    let start = Instant::now();
    loop {
        let read = send_cmd(tx, "tree".into(), poll_params.clone());
        if let Ok(v) = &read
            && let Some(hit) = v.get("nodes").and_then(Value::as_array).and_then(|nodes| nodes.iter().find(|n| matches_text(n)))
        {
            if let Some(hit_id) = hit.get("id").and_then(Value::as_u64)
                && let Ok(done) = send_cmd(tx, "commit_staged".into(), json!({ "id": hit_id }))
                && let Some(tgen) = done.get("tree_gen").and_then(Value::as_u64)
            {
                let mut hit = hit.clone();
                clip_node(&mut hit);
                return Ok(json!({
                    "node": hit,
                    "elapsed_ms": start.elapsed().as_millis() as u64,
                    "tree_gen": tgen,
                }));
            }
            if let Ok(fresh) = send_cmd(tx, "tree".into(), commit_params.clone())
                && let Some(found) = fresh.get("nodes").and_then(Value::as_array).and_then(|nodes| nodes.iter().find(|n| matches_text(n)))
            {
                let mut found = found.clone();
                clip_node(&mut found);
                return Ok(json!({
                    "node": found,
                    "elapsed_ms": start.elapsed().as_millis() as u64,
                    "tree_gen": fresh.get("tree_gen").cloned().unwrap_or(Value::Null),
                }));
            }
        }
        if start.elapsed() >= timeout {
            // A window that never appeared or a missing permission is not the same as missing text
            match read {
                Err(e) => bail!("timed out waiting for `{text}`: the window could not be read: {e:#}"),
                Ok(v) if v["truncated"] == true => {
                    let seen = v["nodes"].as_array().map_or(0, Vec::len);
                    bail!("timed out waiting for `{text}` (the window has more elements than the {seen} searched)")
                }
                Ok(v) => match unseen_note(&v, false) {
                    Some(note) => bail!("timed out waiting for `{text}`: {note}"),
                    None => bail!("timed out waiting for `{text}`"),
                },
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn serve_connection(conn: interprocess::local_socket::Stream, token: &str, tx: &mpsc::Sender<HostCmd>) -> Result<()> {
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
            Ok(req) if req.method == "wait" => match run_wait_nonblocking(tx, &req.params) {
                Ok(v) => Response::ok(req.id, v),
                Err(e) => Response::err(req.id, format!("{e:#}")),
            },
            Ok(mut req) => {
                let res = if take_then_tree(&mut req.params) && is_action(&req.method) {
                    let mut call = |method: &str, params: Value| send_cmd(tx, method.into(), params);
                    call("tree_source", req.params.clone()).and_then(|source| act_then_tree(&mut call, &req.method, &req.params, &source))
                } else {
                    send_cmd(tx, req.method, req.params)
                };
                match res {
                    Ok(v) => Response::ok(req.id, v),
                    Err(e) => Response::err(req.id, format!("{e:#}")),
                }
            }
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
    use std::sync::atomic::Ordering;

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
        let (tx, rx) = mpsc::channel::<HostCmd>();
        let trees_w = trees.clone();
        let worker = std::thread::spawn(move || {
            let mut plat = CountingPlatform { trees: trees_w, accept_commit };
            let mut disp = HostDispatcher::new();
            while let Ok(cmd) = rx.recv() {
                let res = disp.execute(&mut plat, &cmd.method, &cmd.params);
                let _ = cmd.reply.send(res);
            }
        });
        let found = run_wait_nonblocking(&tx, &json!({ "text": "save", "timeout_ms": 500 })).unwrap();
        // The returned id must be usable with the returned generation.
        let tgen = found["tree_gen"].as_u64().expect("wait returns a tree_gen");
        send_cmd(&tx, "invoke".into(), json!({ "id": found["node"]["id"], "tree_gen": tgen })).unwrap();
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
        let (tx, rx) = mpsc::channel::<HostCmd>();
        let worker = std::thread::spawn(move || {
            let mut plat = EchoPlatform { calls: 0 };
            let mut disp = HostDispatcher::new();
            while let Ok(cmd) = rx.recv() {
                let res = disp.execute(&mut plat, &cmd.method, &cmd.params);
                let _ = cmd.reply.send(res);
            }
        });

        let mut handles = Vec::new();
        for i in 1..=4u64 {
            let tx_c = tx.clone();
            handles.push(std::thread::spawn(move || {
                let v = send_cmd(&tx_c, "ping".into(), json!({ "client": i })).unwrap();
                assert_eq!(v["params"]["client"], i);
            }));
        }
        drop(tx);
        for h in handles {
            h.join().unwrap();
        }
        worker.join().unwrap();
    }

    /// Hands out new ids for every tree, like the real platforms, and shows how often it was poked
    struct CounterPlatform {
        next_id: u64,
        count: u64,
        works: bool,
    }

    impl Platform for CounterPlatform {
        fn handle(&mut self, method: &str, params: &Value) -> Result<Value> {
            match method {
                "tree" => {
                    self.next_id += 2;
                    let (window, button) = (self.next_id - 1, self.next_id);
                    Ok(json!({ "nodes": [
                        { "id": window, "name": params["window"], "pid": 77 },
                        { "id": button, "name": format!("count {}", self.count), "states": ["focused"] },
                    ], "truncated": false }))
                }
                "invoke" => {
                    self.count += u64::from(self.works);
                    Ok(json!({ "ok": "invoked" }))
                }
                _ => Ok(json!({ "ok": true })),
            }
        }
    }

    #[test]
    fn ids_stay_usable_while_other_windows_are_read_and_then_expire() {
        let mut plat = CounterPlatform { next_id: 0, count: 0, works: true };
        let mut disp = HostDispatcher::new();
        let first = disp.execute(&mut plat, "tree", &json!({ "window": "A" })).unwrap();
        let invoke = json!({ "id": first["nodes"][1]["id"], "tree_gen": first["tree_gen"] });
        for _ in 1..KEEP_SNAPSHOTS {
            disp.execute(&mut plat, "tree", &json!({ "window": "B" })).unwrap();
            assert!(disp.execute(&mut plat, "invoke", &invoke).is_ok());
        }
        disp.execute(&mut plat, "tree", &json!({ "window": "B" })).unwrap();
        for m in ["invoke", "expand", "scroll_into_view"] {
            let e = disp.execute(&mut plat, m, &invoke).unwrap_err();
            assert!(e.to_string().contains("stale element id"), "{m}: {e}");
        }
        // A number this host never handed out comes from before it was restarted
        let e = disp.execute(&mut plat, "invoke", &json!({ "id": 1, "tree_gen": 999 })).unwrap_err();
        assert!(e.to_string().contains("stale element id"), "{e}");
    }

    fn invoke_then_tree(works: bool) -> Value {
        let mut plat = CounterPlatform { next_id: 0, count: 0, works };
        let mut disp = HostDispatcher::new();
        let a = disp.execute(&mut plat, "tree", &json!({ "window": "A", "depth": 5 })).unwrap();
        disp.execute(&mut plat, "tree", &json!({ "window": "B" })).unwrap();
        let params = json!({ "id": a["nodes"][1]["id"] });
        let source = disp.execute(&mut plat, "tree_source", &params).unwrap();
        assert_eq!(source, json!({ "window": "A", "depth": 5, "pid": 77 }), "shows the window the id came from");
        let mut call = |m: &str, p: Value| disp.execute(&mut plat, m, &p);
        let res = act_then_tree(&mut call, "invoke", &params, &source).unwrap();
        assert_eq!(res["ok"], "invoked");
        // The ids in the reply can be used right away
        call("invoke", json!({ "id": res["nodes"][1]["id"], "tree_gen": res["tree_gen"] })).unwrap();
        res
    }

    #[test]
    fn an_action_can_return_the_new_tree_and_say_whether_it_did_anything() {
        let res = invoke_then_tree(true);
        assert_eq!((&res["changed"], &res["nodes"][1]["name"]), (&json!(true), &json!("count 1")));
        let res = invoke_then_tree(false);
        assert_eq!((&res["changed"], &res["nodes"][1]["name"]), (&json!(false), &json!("count 0")));
    }

    #[test]
    fn an_application_that_reacts_late_is_still_seen_to_change() {
        // Android: every reading is of a screen at rest, and the first one comes too early
        let mut reads = 0;
        let mut call = |method: &str, _: Value| {
            if method == "tree" {
                reads += 1;
                return Ok(json!({ "nodes": [{ "id": 1, "name": if reads < 3 { "a" } else { "b" } }], "settled": true }));
            }
            Ok(json!({ "ok": "tapped" }))
        };
        let res = act_then_tree(&mut call, "click", &json!({ "id": 1 }), &json!({})).unwrap();
        assert_eq!((&res["changed"], &res["nodes"][0]["name"]), (&json!(true), &json!("b")));
    }

    #[test]
    fn a_screen_that_cannot_be_read_is_not_reported_as_changed() {
        let changed = |source: Value| {
            let mut acted = false;
            let mut call = |method: &str, _: Value| match method {
                "tree" if acted => bail!("no answer"),
                "tree" => Ok(json!({ "nodes": [{ "id": 1, "name": "a" }] })),
                _ => {
                    acted = true;
                    Ok(json!({ "ok": "tapped" }))
                }
            };
            act_then_tree(&mut call, "click", &json!({ "id": 1 }), &source).unwrap()
        };
        let screen = changed(json!({}));
        assert!(screen.get("changed").is_none() && screen["tree_error"].is_string(), "{screen}");
        assert_eq!(changed(json!({ "pid": 5 }))["changed"], true, "the window is gone");
    }

    #[test]
    fn an_exact_window_title_wins_over_one_that_contains_it() {
        let windows = || [(1, "Wall · Notes - Edge".to_string()), (2, "Notes".to_string())];
        assert_eq!(pick_window(windows(), "notes"), Some(2));
        assert_eq!(pick_window(windows(), "wall"), Some(1));
        assert_eq!(pick_window(windows(), ""), Some(1));
        assert_eq!(pick_window(windows(), "zed"), None);
    }

    #[test]
    fn a_window_is_covered_only_when_none_of_it_shows() {
        let w = [100, 100, 200, 100];
        assert!(!covered(w, &[]));
        assert!(covered(w, &[[0, 0, 1000, 1000]]));
        assert!(covered(w, &[w]));
        assert!(!covered(w, &[[100, 100, 199, 100]]), "a strip on the right shows");
        assert!(!covered(w, &[[120, 120, 50, 50]]), "a hole in the middle");
        assert!(covered(w, &[[0, 0, 200, 500], [200, 0, 500, 500]]), "two windows side by side");
        assert!(!covered(w, &[[300, 100, 50, 50]]), "next to it");
    }

    #[test]
    fn an_empty_tree_of_a_covered_window_says_why() {
        let tree = |states: Value| json!({ "nodes": [{ "id": 7, "states": states }] });
        assert_eq!(unseen_note(&tree(json!(["focused"])), true), None);
        assert!(unseen_note(&tree(json!([COVERED])), true).unwrap().contains("(#7)"));
        assert!(unseen_note(&tree(json!([MINIMIZED])), false).unwrap().contains("is minimized"));
    }

    #[test]
    fn a_write_counts_only_when_it_reads_back() {
        assert_eq!(Written::judge("a\nb", Some("x"), Some("a\r\nb\n")), Written::Yes);
        assert_eq!(Written::judge("new", Some("old"), Some("old")), Written::Unchanged);
        assert_eq!(Written::judge("new", Some("old"), Some("oldnew")), Written::Other("oldnew".into()));
        assert_eq!(Written::judge("new", None, None), Written::Unreadable);
        assert!(Written::Unchanged.reply(3).is_err());
        assert!(Written::Other("oldnew".into()).reply(3).unwrap_err().to_string().contains("oldnew"));
        assert_eq!(Written::Unreadable.reply(3).unwrap()["verified"], false);
    }

    #[test]
    fn long_text_is_shortened_by_characters_but_wait_searches_all_of_it() {
        struct LongText;
        impl Platform for LongText {
            fn handle(&mut self, method: &str, _: &Value) -> Result<Value> {
                Ok(match method {
                    "tree" => json!({ "nodes": [{ "id": 4, "name": "", "value": format!("{}end", "公告".repeat(400)) }], "truncated": false }),
                    _ => json!({ "ok": true }),
                })
            }
        }
        let shown = dispatch(&mut LongText, "tree", &json!({})).unwrap()["nodes"][0]["value"].as_str().unwrap().to_string();
        assert_eq!((shown.chars().count(), shown.ends_with('…')), (501, true));
        let (tx, rx) = mpsc::channel::<HostCmd>();
        let worker = std::thread::spawn(move || {
            let mut disp = HostDispatcher::new();
            while let Ok(cmd) = rx.recv() {
                let _ = cmd.reply.send(disp.execute(&mut LongText, &cmd.method, &cmd.params));
            }
        });
        let found = run_wait_nonblocking(&tx, &json!({ "text": "END", "timeout_ms": 1 })).unwrap();
        assert_eq!(found["node"]["value"].as_str().unwrap().chars().count(), 501);
        drop(tx);
        worker.join().unwrap();
    }

    #[test]
    fn wait_says_when_the_window_could_not_be_read() {
        struct NoPermission;
        impl Platform for NoPermission {
            fn handle(&mut self, _: &str, _: &Value) -> Result<Value> {
                bail!("permission is missing")
            }
        }
        let (tx, rx) = mpsc::channel::<HostCmd>();
        let worker = std::thread::spawn(move || {
            while let Ok(cmd) = rx.recv() {
                let _ = cmd.reply.send(HostDispatcher::new().execute(&mut NoPermission, &cmd.method, &cmd.params));
            }
        });
        let e = run_wait_nonblocking(&tx, &json!({ "text": "x", "timeout_ms": 1 })).unwrap_err();
        assert!(e.to_string().contains("permission is missing"), "{e}");
        drop(tx);
        worker.join().unwrap();
    }

    #[test]
    fn nonblocking_wait_does_not_invalidate_other_clients_tree_or_block() {
        let (tx, rx) = mpsc::channel::<HostCmd>();
        let worker = std::thread::spawn(move || {
            let mut plat = EchoPlatform { calls: 0 };
            let mut disp = HostDispatcher::new();
            while let Ok(cmd) = rx.recv() {
                let res = disp.execute(&mut plat, &cmd.method, &cmd.params);
                let _ = cmd.reply.send(res);
            }
        });

        let tx_wait = tx.clone();
        let wait_handle = std::thread::spawn(move || {
            let res = run_wait_nonblocking(&tx_wait, &json!({ "text": "never-exists", "timeout_ms": 900 }));
            assert!(res.is_err());
        });

        std::thread::sleep(Duration::from_millis(50));
        // Client 2 runs tree, waits 350ms while Client 1's wait is polling every 250ms, then invokes — must succeed!
        let t = send_cmd(&tx, "tree".into(), json!({})).unwrap();
        let tgen = t["tree_gen"].as_u64().unwrap();
        std::thread::sleep(Duration::from_millis(350));
        let inv = send_cmd(&tx, "invoke".into(), json!({ "id": 1, "tree_gen": tgen })).unwrap();
        assert_eq!(inv["method"], "invoke");

        wait_handle.join().unwrap();

        // When wait DOES find a node, it commits a fresh snapshot with a valid tree_gen so
        // immediately invoking the returned node id succeeds!
        let found = run_wait_nonblocking(&tx, &json!({ "text": "Demo Button", "timeout_ms": 500 })).unwrap();
        let found_gen = found["tree_gen"].as_u64().expect("wait must return committed tree_gen");
        let found_id = found["node"]["id"].as_u64().unwrap();
        let inv2 = send_cmd(&tx, "invoke".into(), json!({ "id": found_id, "tree_gen": found_gen })).unwrap();
        assert_eq!(inv2["method"], "invoke");

        drop(tx);
        worker.join().unwrap();
    }
}
