//! Android driver over `adb`: exposes the exact same `Platform` protocol as Windows/Linux/macOS
//! so `playdesk --adb`, `playdesk host --adb`, and `playdesk mcp --adb` share one unified interface.

use crate::host::{Platform, Written, clip};
use crate::proto::Node;
use anyhow::{Context, Result, bail};
use base64::Engine;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

const KEY_END: &str = "123";
const KEY_DELETE: &str = "67";

pub struct Android {
    adb_bin: String,
    serial: Option<String>,
    nodes: HashMap<u32, Node>,
    /// Monotonic element ID counter persisted across CLI invocations so stale IDs are never reused
    next_id: u32,
    cache_path: PathBuf,
    /// Nodes of the last `no_cache` dump, promoted to the live cache by `commit_staged`
    staged: Option<Vec<Node>>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct AndroidNodeCache {
    next_id: u32,
    nodes: Vec<Node>,
}

impl Android {
    pub fn new(serial: Option<String>) -> Self {
        let adb_bin = resolve_adb();
        let cache_path = node_cache_path(serial.as_deref());
        let (nodes, next_id) = load_node_cache(&cache_path);
        Self { adb_bin, serial, nodes, next_id, cache_path, staged: None }
    }

    fn adb_cmd(&self) -> Command {
        let mut c = Command::new(&self.adb_bin);
        if let Some(s) = &self.serial
            && !s.is_empty()
        {
            c.args(["-s", s]);
        }
        c
    }

    fn adb_text(&self, args: &[&str]) -> Result<String> {
        let out = self
            .adb_cmd()
            .args(args)
            .output()
            .with_context(|| format!("run `{} {}`", self.adb_bin, args.join(" ")))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            bail!("adb {} failed: {}", args.join(" "), if err.is_empty() { "non-zero exit" } else { &err });
        }
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    }

    fn adb_bytes(&self, args: &[&str]) -> Result<Vec<u8>> {
        let out = self
            .adb_cmd()
            .args(args)
            .output()
            .with_context(|| format!("run `{} {}`", self.adb_bin, args.join(" ")))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            bail!("adb {} failed: {}", args.join(" "), err);
        }
        Ok(out.stdout)
    }

    /// The screen as XML. `uiautomator` fails while the screen keeps changing, and when another one
    /// runs; a file from an earlier time must not pass for the screen of now.
    ///
    /// One reading takes about 2 seconds, and `uiautomator` gives up after 10 if the screen does
    /// not come to rest. With `within`, there is one attempt, stopped after that time or 3 seconds.
    fn read_screen(&self, within: Option<Duration>) -> Result<String> {
        let limit = within.map_or(15, |d| d.as_secs().clamp(3, 15));
        // Android 7 and older have no `timeout`
        let read = format!(
            "f=/sdcard/playdesk_ui_$$.xml; rm -f $f; t=\"timeout {limit}\"; command -v timeout >/dev/null || t=; $t uiautomator dump $f 2>&1 || echo \"exit $?\"; cat $f 2>/dev/null; rm -f $f"
        );
        let start = Instant::now();
        let restless = |why: &str| why.contains("idle state") || why.ends_with("exit 124") || why.ends_with("exit 143");
        let why = loop {
            // An error here is `adb` failing: no device
            let out = self.adb_text(&["shell", &read]).context("the screen could not be read")?;
            if out.contains("<node ") {
                return Ok(out.split_once("<hierarchy").map_or_else(String::new, |(_, x)| format!("<hierarchy{x}")));
            }
            // A quick failure is worth another attempt: another reader was in the way, or the
            // screen is between two activities
            if within.is_some() || restless(out.trim()) || start.elapsed() > Duration::from_secs(4) {
                break out.trim().to_string();
            }
            std::thread::sleep(Duration::from_millis(300));
        };
        if restless(&why) {
            bail!("the screen could not be read because it never stops changing (an animation, a video or a progress bar?)");
        }
        bail!("the screen could not be read: {}", if why.is_empty() { "uiautomator gave no answer" } else { &why })
    }

    fn dump_tree(&mut self, max_nodes: usize, include_all: bool, no_cache: bool) -> Result<(Vec<Node>, bool)> {
        let xml = self.read_screen(None)?;
        self.number_tree(&xml, max_nodes, include_all, no_cache)
    }

    fn number_tree(&mut self, xml: &str, max_nodes: usize, include_all: bool, no_cache: bool) -> Result<(Vec<Node>, bool)> {
        // Lock per-device cache across processes (e.g. concurrent `--adb` CLI and `--adb mcp`),
        // reload the latest `next_id`, number nodes monotonically, and atomically persist.
        let _lock = acquire_cache_lock(&self.cache_path)?;
        let (_, disk_next_id) = load_node_cache(&self.cache_path);
        let start_id = self.next_id.max(disk_next_id).max(1);
        let all_nodes = parse_uiautomator_xml_from(xml, include_all, start_id);
        let truncated = all_nodes.len() > max_nodes;
        let nodes: Vec<Node> = all_nodes.into_iter().take(max_nodes).collect();
        if let Some(max_seen) = nodes.iter().map(|n| n.id).max() {
            self.next_id = max_seen.checked_add(1).unwrap_or(1);
        }
        if no_cache {
            // Reserve the ids on disk without touching the cached elements, so another process
            // cannot hand out the same ids before this snapshot is (maybe) committed.
            let (disk_nodes, _) = load_node_cache(&self.cache_path);
            let mut kept: Vec<Node> = disk_nodes.into_values().collect();
            kept.sort_by_key(|n| n.id);
            save_node_cache(&self.cache_path, self.next_id, &kept)?;
            self.staged = Some(nodes.clone());
        } else {
            self.nodes.clear();
            for n in &nodes {
                self.nodes.insert(n.id, n.clone());
            }
            save_node_cache(&self.cache_path, self.next_id, &nodes)?;
            self.staged = None;
        }
        Ok((nodes, truncated))
    }

    /// Promote the staged `no_cache` dump to the live cache, but only if it holds `id`.
    fn commit_staged(&mut self, id: u32) -> Result<()> {
        let Some(nodes) = self.staged.take().filter(|ns| ns.iter().any(|n| n.id == id)) else {
            bail!("staged snapshot is gone; run `tree`");
        };
        let _lock = acquire_cache_lock(&self.cache_path)?;
        let (_, disk_next_id) = load_node_cache(&self.cache_path);
        self.next_id = self.next_id.max(disk_next_id);
        self.nodes = nodes.iter().map(|n| (n.id, n.clone())).collect();
        save_node_cache(&self.cache_path, self.next_id, &nodes)
    }

    /// Reserve one id for the `windows` node and persist the counter, so a later `tree` in this or
    /// another process can never hand the same id to an element. Cached elements are kept as is.
    fn alloc_window_id(&mut self) -> Result<u32> {
        let _lock = acquire_cache_lock(&self.cache_path)?;
        let (disk_nodes, disk_next_id) = load_node_cache(&self.cache_path);
        let id = self.next_id.max(disk_next_id).max(1);
        self.next_id = id.checked_add(1).unwrap_or(1);
        let mut nodes: Vec<Node> = disk_nodes.into_values().collect();
        nodes.sort_by_key(|n| n.id);
        save_node_cache(&self.cache_path, self.next_id, &nodes)?;
        Ok(id)
    }

    fn tap_xy(&self, x: i32, y: i32) -> Result<Value> {
        self.adb_text(&["shell", "input", "tap", &x.to_string(), &y.to_string()])?;
        Ok(json!({ "ok": format!("tapped ({x}, {y})") }))
    }

    /// Tap an element. The tap is all that is known: the application may not react, or be
    /// somewhere else than it says.
    fn tap(&self, x: i32, y: i32) -> Result<Value> {
        let mut res = self.tap_xy(x, y)?;
        res["note"] = json!("this does not say whether the app reacted; `then_tree` (`--then-tree`) does");
        Ok(res)
    }

    fn tap_element(&self, id: u32) -> Result<Value> {
        let (x, y) = self.node_center(id)?;
        self.tap(x, y)
    }

    /// Tap a switch or check box and read its new state
    fn toggle(&mut self, id: u32) -> Result<Value> {
        let was = self.nodes.get(&id).cloned().with_context(|| format!("unknown element id {id}; run `tree` first"))?;
        let state = |n: &Node| n.states.iter().find(|s| ["on", "off"].contains(&s.as_str())).cloned();
        let Some(before) = state(&was) else { return self.tap_element(id) };
        let (x, y) = self.node_center(id)?;
        self.tap_xy(x, y)?;
        let mut now = None;
        for _ in 0..2 {
            now = self.look().and_then(|nodes| same_element(&nodes, &was).and_then(state));
            if now.as_ref() != Some(&before) {
                break;
            }
        }
        match now {
            Some(now) if now != before => Ok(json!({ "ok": format!("toggled #{id} {now}") })),
            Some(_) => bail!("tapped #{id} at ({x}, {y}), but it is still {before}; if its position is wrong, `click --x --y` can reach it"),
            None => Ok(json!({ "ok": format!("tapped #{id}, whose state cannot be read back"), "verified": false })),
        }
    }

    /// The screen for checking an action; `None` if it cannot be read
    fn look(&mut self) -> Option<Vec<Node>> {
        self.dump_tree(usize::MAX, true, true).ok().map(|(nodes, _)| nodes)
    }

    /// Type into the element `id`, or where the focus is, and read the text back. `replace` puts
    /// the text in place of what the field holds.
    fn write_text(&mut self, id: Option<u32>, text: &str, replace: bool) -> Result<Value> {
        let escaped = escape_android_input_text(text)?;
        if let Some(c) = text.chars().find(|c| !c.is_ascii()) {
            bail!("Android's `input` cannot type {c:?}, only unaccented Latin letters, digits and signs; nothing was changed");
        }
        let mut to = id.map_or("the focused field".to_string(), |id| format!("#{id}"));
        let cached = match id {
            Some(id) => {
                let node = self.nodes.get(&id).cloned().with_context(|| format!("unknown element id {id}; run `tree` first"))?;
                let (x, y) = self.node_center(id)?;
                self.tap_xy(x, y)?;
                std::thread::sleep(Duration::from_millis(150));
                Some(node)
            }
            None => None,
        };
        // The screen before, when no field is known to get the text
        let mut seen = None;
        let mut was = match cached {
            // Replaced text is judged by what the field reads afterwards alone
            Some(node) if replace && is_field(&node) => Some(node),
            // Added text is judged against what the field reads now, which an earlier tree does
            // not tell; and an element that is no field may have put the focus in one
            cached => {
                let shown = self.look();
                let nodes = shown.as_deref().unwrap_or_default();
                let tapped = cached.as_ref().filter(|n| is_field(n)).and_then(|n| same_element(nodes, n));
                let field = tapped.or_else(|| focused_field(nodes)).cloned();
                if let (Some(id), true) = (id, field.is_some() && cached.as_ref().is_some_and(|n| !is_field(n))) {
                    to = format!("the focused field (#{id} is not a field)");
                }
                if field.is_none() {
                    seen = shown;
                }
                field
            }
        };
        let mut field = None;
        let mut shown = None;
        let mut held = was.as_ref().map_or(0, |n| n.name.chars().count());
        for attempt in 0..2 {
            if replace || id.is_some() {
                // The tap put the cursor in the middle of the text
                self.adb_text(&["shell", "input", "keyevent", KEY_END])?;
            }
            if replace {
                // All in one call, because each takes a moment to start
                for part in vec![KEY_DELETE; held].chunks(200) {
                    self.adb_text(&[&["shell", "input", "keyevent"], part].concat())?;
                }
            }
            if !text.is_empty() {
                self.adb_text(&["shell", "input", "text", &escaped])?;
            }
            for _ in 0..2 {
                shown = self.look();
                field = shown.as_ref().and_then(|nodes| written_field(nodes, was.as_ref()).cloned());
                if field.as_ref().is_none_or(|f| written(text, was.as_ref(), f, replace) == Written::Yes) {
                    break;
                }
            }
            // The field held more than the tree said, so some of it is left: clear what it holds now
            match &field {
                Some(f) if replace && attempt == 0 && matches!(written(text, was.as_ref(), f, replace), Written::Other(_)) => held = f.name.chars().count(),
                _ => break,
            }
        }
        // No field says it has the focus: the one whose text is different now got it
        if let (None, Some(before)) = (&field, &seen) {
            for again in [false, true] {
                if again {
                    shown = self.look();
                }
                let Some(now) = &shown else { break };
                let got = now.iter().filter(|n| is_field(n)).find_map(|n| same_element(before, n).filter(|b| b.name != n.name).map(|b| (b.clone(), n.clone())));
                if let Some((b, n)) = got {
                    (was, field) = (Some(b), Some(n));
                    to = "a field".into();
                    break;
                }
                let face = |n: &Node| (n.role.clone(), n.name.clone(), n.value.clone(), n.rect, n.states.clone());
                if !now.iter().any(is_field) || !now.iter().map(face).eq(before.iter().map(face)) {
                    break;
                }
                if again {
                    bail!("the text was sent, but nothing on the screen changed: no field has the focus, or the app only accepts text from an on-screen keyboard. Tap a field first");
                }
            }
        }
        let unchecked = || Ok(json!({ "ok": format!("text sent to {to}, which cannot be read back to check"), "verified": false }));
        let Some(field) = field else { return unchecked() };
        match written(text, was.as_ref(), &field, replace) {
            Written::Yes if replace => Ok(json!({ "ok": format!("value of {to} set") })),
            Written::Yes => Ok(json!({ "ok": format!("typed into {to}") })),
            Written::Unreadable => unchecked(),
            Written::Other(now) if replace => bail!("{to} now reads {:?} instead of the given text", clip(&now)),
            Written::Other(now) => bail!("{to} now reads {:?}, which does not hold the given text; the on-screen keyboard may turn the keys into something else", clip(&now)),
            Written::Unchanged => bail!("{to} did not take the text; it still reads {:?}. The app may only accept text from an on-screen keyboard, or the tap missed the field", clip(&field.name)),
        }
    }

    fn node_center(&self, id: u32) -> Result<(i32, i32)> {
        let n = self.nodes.get(&id).with_context(|| format!("unknown element id {id}; run `tree` first"))?;
        if n.rect[2] <= 0 || n.rect[3] <= 0 {
            bail!("element {id} has no position on the screen; re-run `tree`");
        }
        Ok((n.rect[0] + n.rect[2] / 2, n.rect[1] + n.rect[3] / 2))
    }

    /// What is in front as `package/activity`, which `launch` takes, with its process and the screen
    fn current_activity(&self) -> (String, Option<u32>, [i32; 4]) {
        let size_out = self.adb_text(&["shell", "wm", "size"]).unwrap_or_default();
        let (mut w, mut h) = (1080, 2400);
        if let Some(dim) = size_out.lines().rev().find_map(|l| l.split(':').nth(1)) {
            let mut parts = dim.trim().split('x');
            if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
                w = a.trim().parse().unwrap_or(w);
                h = b.trim().parse().unwrap_or(h);
            }
        }
        let act_out = self
            .adb_text(&["shell", "dumpsys", "activity", "activities"])
            .unwrap_or_default();
        let focused = act_out
            .lines()
            .find(|l| l.contains("mResumedActivity") || l.contains("topResumedActivity"))
            .and_then(|l| l.split_whitespace().find(|w| w.contains('/')))
            .map(|w| w.trim_end_matches('}').to_string());
        let pid = focused.as_ref().and_then(|f| self.adb_text(&["shell", "pidof", f.split('/').next()?]).ok()?.split_whitespace().next()?.parse().ok());
        (focused.unwrap_or_else(|| "Android Screen".into()), pid, [0, 0, w, h])
    }
}

impl Platform for Android {
    /// The probe runs inside the app on the device: reach it through a port forwarded by `adb`
    fn probe(&mut self, app: &str, op: &str, params: &Value) -> Result<Value> {
        let target = format!("localabstract:{}", playdesk_probe::android_socket_name(app));
        let port: u16 = self.adb_text(&["forward", "tcp:0", &target])?.trim().parse().context("read the port `adb forward` chose")?;
        let reply = std::net::TcpStream::connect(("127.0.0.1", port))
            .map_err(anyhow::Error::from)
            .and_then(|s| {
                s.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
                playdesk_probe::query_probe_on(s, op, params.clone())
            })
            .with_context(|| format!("query playdesk-probe for `{app}` on the device"));
        let _ = self.adb_text(&["forward", "--remove", &format!("tcp:{port}")]);
        reply
    }

    fn handle(&mut self, method: &str, p: &Value) -> Result<Value> {
        match method {
            "windows" => {
                let (title, pid, rect) = self.current_activity();
                let id = self.alloc_window_id()?;
                let node = Node {
                    id,
                    depth: 0,
                    role: "window".into(),
                    name: title,
                    value: None,
                    automation_id: String::new(),
                    rect,
                    states: vec![],
                    actions: vec![],
                    pid,
                };
                Ok(json!({ "nodes": [node] }))
            }
            "commit_staged" => {
                let id = p.get("id").and_then(Value::as_u64).context("missing id")? as u32;
                self.commit_staged(id)?;
                Ok(json!({ "ok": true }))
            }
            "tree" => {
                let max = p.get("max").and_then(Value::as_u64).unwrap_or(400) as usize;
                let all = p.get("all").and_then(Value::as_bool).unwrap_or(false);
                let no_cache = p.get("no_cache").and_then(Value::as_bool).unwrap_or(false);
                let (nodes, truncated) = self.dump_tree(max, all, no_cache)?;
                if nodes.is_empty() {
                    bail!("the screen has nothing with a name on it yet; the app may still be starting. Read it again, or use `all` (`--all`) to see every element");
                }
                // `uiautomator` reads only once the screen has been still for a moment
                Ok(json!({ "nodes": nodes, "truncated": truncated, "settled": true }))
            }
            "wait" => {
                let text = p.get("text").and_then(Value::as_str).context("missing text")?.to_lowercase();
                let timeout = Duration::from_millis(p.get("timeout_ms").and_then(Value::as_u64).unwrap_or(10_000));
                let matches_text = |n: &Node| {
                    n.name.to_lowercase().contains(&text)
                        || n.value.as_deref().is_some_and(|v| v.to_lowercase().contains(&text))
                };
                let start = Instant::now();
                loop {
                    let read = self.read_screen(Some(timeout.saturating_sub(start.elapsed()))).and_then(|xml| self.number_tree(&xml, 400, true, true)).map(|(nodes, _)| nodes.into_iter().find(matches_text));
                    if let Ok(Some(found)) = read {
                        // Promote this same dump so the returned id is actionable right away,
                        // instead of dumping the hierarchy a second time.
                        self.commit_staged(found.id)?;
                        return Ok(json!({ "node": found, "elapsed_ms": start.elapsed().as_millis() as u64 }));
                    }
                    // A reading takes about 2 seconds: one that starts this late only overruns
                    if start.elapsed() + Duration::from_secs(1) >= timeout {
                        if let Err(e) = read {
                            bail!("timed out waiting for `{text}` on Android: {e:#}");
                        }
                        bail!("timed out waiting for `{text}` on Android");
                    }
                    std::thread::sleep(Duration::from_millis(400));
                }
            }
            "invoke" | "select" | "focus" => self.tap_element(p.get("id").and_then(Value::as_u64).context("missing id")? as u32),
            "toggle" => self.toggle(p.get("id").and_then(Value::as_u64).context("missing id")? as u32),
            "click" => {
                if let Some(id) = p.get("id").and_then(Value::as_u64) {
                    self.tap_element(id as u32)
                } else {
                    let x = p.get("x").and_then(Value::as_i64).context("click needs id or x/y")? as i32;
                    let y = p.get("y").and_then(Value::as_i64).context("click needs id or x/y")? as i32;
                    self.tap(x, y)
                }
            }
            "set_value" | "type" => {
                let text = p
                    .get("value")
                    .or_else(|| p.get("text"))
                    .and_then(Value::as_str)
                    .context("missing text/value")?;
                self.write_text(p.get("id").and_then(Value::as_u64).map(|id| id as u32), text, method == "set_value")
            }
            "key" => {
                let keys = p.get("keys").and_then(Value::as_str).context("missing keys")?.to_lowercase();
                let code = match keys.as_str() {
                    "back" | "escape" | "esc" => "4",
                    "home" => "3",
                    "enter" | "return" => "66",
                    "tab" => "61",
                    "backspace" | "del" => "67",
                    "up" => "19",
                    "down" => "20",
                    "left" => "21",
                    "right" => "22",
                    "menu" => "82",
                    other => {
                        if other.is_empty() || !other.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                            bail!("invalid Android keyevent `{other}`");
                        }
                        other
                    }
                };
                self.adb_text(&["shell", "input", "keyevent", code])?;
                Ok(json!({ "ok": format!("keyevent {code}") }))
            }
            "shot" => {
                let png = self.adb_bytes(&["exec-out", "screencap", "-p"])?;
                if let Some(path) = p.get("path").and_then(Value::as_str) {
                    std::fs::write(path, &png).with_context(|| format!("write {path}"))?;
                    Ok(json!({ "path": path, "bytes": png.len() }))
                } else {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
                    let (_, _, rect) = self.current_activity();
                    Ok(json!({ "png_base64": b64, "width": rect[2], "height": rect[3], "bytes": png.len() }))
                }
            }
            "launch" => {
                let cmd = p.get("cmd").and_then(Value::as_str).context("missing package or component in cmd")?;
                if cmd.is_empty()
                    || !cmd
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/' | b'$'))
                {
                    bail!("invalid Android package or component `{cmd}`");
                }
                if cmd.contains('/') {
                    self.adb_text(&["shell", "am", "start", "-n", cmd])?;
                } else {
                    self.adb_text(&["shell", "monkey", "-p", cmd, "-c", "android.intent.category.LAUNCHER", "1"])?;
                }
                Ok(json!({ "ok": format!("launched {cmd}") }))
            }
            "kill" => {
                let pid = p.get("pid").and_then(Value::as_u64).context("missing numeric pid")?;
                let _ = self.adb_text(&["shell", "kill", &pid.to_string()]);
                Ok(json!({ "ok": true }))
            }
            "proc" => {
                let pid = p.get("pid").and_then(Value::as_u64).context("missing pid")?;
                let mem = self.adb_text(&["shell", "dumpsys", "meminfo", &pid.to_string()]).unwrap_or_default();
                let pss_kb = mem
                    .lines()
                    .find(|l| l.contains("TOTAL PSS:") || l.trim_start().starts_with("TOTAL "))
                    .and_then(|l| l.split_whitespace().find_map(|tok| tok.parse::<u64>().ok()))
                    .unwrap_or(0);
                Ok(json!({
                    "pid": pid,
                    "processes": [{ "pid": pid, "name": "android" }],
                    "cpu_percent": Value::Null,
                    "working_set_mb": (pss_kb as f64 / 1024.0 * 10.0).round() / 10.0,
                    "private_mb": Value::Null,
                    "gpu_engines_percent": {},
                    "gpu_dedicated_mb": Value::Null,
                    "gpu_shared_mb": Value::Null,
                }))
            }
            "gpu" => {
                let gl = self.adb_text(&["shell", "getprop", "ro.hardware.egl"]).unwrap_or_default();
                Ok(json!({ "adapters": [{ "name": gl.trim() }] }))
            }
            _ => bail!("`{method}` is not supported on Android"),
        }
    }
}

fn resolve_adb() -> String {
    if let Ok(home) = std::env::var("HOME") {
        let cand = format!("{home}/android/sdk/platform-tools/adb");
        if std::path::Path::new(&cand).exists() {
            return cand;
        }
    }
    "adb".into()
}

fn node_cache_path(serial: Option<&str>) -> PathBuf {
    let key: String = serial
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '_' })
        .collect();
    std::env::temp_dir().join(format!("playdesk-adb-nodes-{key}.json"))
}

fn load_node_cache(path: &PathBuf) -> (HashMap<u32, Node>, u32) {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return (HashMap::new(), 1);
    };
    if let Ok(cache) = serde_json::from_str::<AndroidNodeCache>(&raw) {
        let map = cache.nodes.into_iter().map(|n| (n.id, n)).collect();
        return (map, cache.next_id.max(1));
    }
    if let Ok(nodes) = serde_json::from_str::<Vec<Node>>(&raw) {
        let next = nodes.iter().map(|n| n.id).max().and_then(|m| m.checked_add(1)).unwrap_or(1);
        let map = nodes.into_iter().map(|n| (n.id, n)).collect();
        return (map, next);
    }
    (HashMap::new(), 1)
}

struct CacheLockGuard {
    lock_path: PathBuf,
}

impl Drop for CacheLockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.lock_path);
    }
}

fn acquire_cache_lock(cache_path: &std::path::Path) -> Result<CacheLockGuard> {
    let lock_path = cache_path.with_extension("lock");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match std::fs::OpenOptions::new().create_new(true).write(true).open(&lock_path) {
            Ok(_) => return Ok(CacheLockGuard { lock_path }),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // Recover from a stale lock left behind by a crashed process (>10s old)
                if let Ok(meta) = std::fs::metadata(&lock_path)
                    && let Ok(mod_t) = meta.modified()
                    && mod_t.elapsed().unwrap_or_default() > Duration::from_secs(10)
                {
                    let _ = std::fs::remove_file(&lock_path);
                    continue;
                }
                if Instant::now() >= deadline {
                    bail!("timed out acquiring Android node cache lock {}", lock_path.display());
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(e) => return Err(e).with_context(|| format!("create lock {}", lock_path.display())),
        }
    }
}

fn save_node_cache(path: &PathBuf, next_id: u32, nodes: &[Node]) -> Result<()> {
    let cache = AndroidNodeCache { next_id, nodes: nodes.to_vec() };
    let json = serde_json::to_string(&cache)?;
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    std::fs::write(&tmp, json).with_context(|| format!("write Android node cache {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("commit Android node cache {}", path.display()))?;
    Ok(())
}

/// Safely encode text for `adb shell input text <arg>`.
///
/// `adb shell` joins arguments with spaces and runs them through `/system/bin/sh -c` on the device.
/// We encode spaces as `%s` (Android `input text` convention) and wrap the entire value in POSIX
/// single quotes (`'` escaped as `'\''`) so shell metacharacters like `;`, `&`, `|`, `$()`, `` ` ``,
/// and quotes are never interpreted by the device shell.
pub fn escape_android_input_text(text: &str) -> Result<String> {
    if text.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r') {
        bail!("control characters (NUL/CR/LF) are not supported in `input text`");
    }
    let with_spaces = text.replace(' ', "%s");
    let quoted = with_spaces.replace('\'', r"'\''");
    Ok(format!("'{quoted}'"))
}

const PASSWORD: &str = "password";

fn is_field(n: &Node) -> bool {
    n.actions.iter().any(|a| a == "set_value")
}

/// The element of an earlier reading in a new one: what it is and is called, or else where it is
fn same_element<'a>(nodes: &'a [Node], was: &Node) -> Option<&'a Node> {
    let alike = |n: &&Node| n.role == was.role && n.automation_id == was.automation_id;
    // A field with text has its label as the value, an empty one as the name
    let name = |n: &Node| n.value.clone().filter(|_| is_field(n)).unwrap_or_else(|| n.name.clone());
    nodes.iter().filter(alike).find(|n| n.rect == was.rect).or_else(|| {
        let mut same = nodes.iter().filter(alike).filter(|n| name(n) == name(was));
        // Two of a kind cannot be told apart
        same.next().filter(|_| same.next().is_none())
    })
}

/// The field that should have got the text: the one that was tapped, or else the focused one,
/// because a tap on a search box may open another
fn written_field<'a>(nodes: &'a [Node], was: Option<&Node>) -> Option<&'a Node> {
    was.filter(|w| is_field(w))
        .and_then(|w| same_element(nodes, w))
        .or_else(|| focused_field(nodes))
}

fn focused_field<'a>(nodes: impl IntoIterator<Item = &'a Node>) -> Option<&'a Node> {
    nodes.into_iter().find(|n| is_field(n) && n.states.iter().any(|s| s == "focused"))
}

/// Whether `field` holds what was written to it. An empty field reads as its hint.
fn written(text: &str, was: Option<&Node>, field: &Node, replace: bool) -> Written {
    let before = was.map(|w| w.name.as_str());
    if field.states.iter().any(|s| s == PASSWORD) {
        // One dot per character; anything else is the hint of an empty field
        let dots = |s: &str| if s.chars().any(char::is_alphanumeric) { 0 } else { s.chars().count() };
        let old = if replace { 0 } else { before.map_or(0, dots) };
        return match dots(&field.name) {
            n if n == old + text.chars().count() => Written::Yes,
            0 => Written::Unchanged,
            _ => Written::Unreadable,
        };
    }
    if text.is_empty() {
        return if field.name.is_empty() || before != Some(&field.name) { Written::Yes } else { Written::Unreadable };
    }
    // A field may format what it gets (a phone number), so only letters and digits are compared
    let plain = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>();
    if !replace {
        // The text is somewhere in the field; a change alone may be a keyboard writing something else
        return match before {
            None => Written::Unreadable,
            Some(b) if b == field.name => Written::Unchanged,
            Some(_) if field.name.contains(text) || (!plain(text).is_empty() && plain(&field.name).contains(&plain(text))) => Written::Yes,
            Some(_) => Written::Other(field.name.clone()),
        };
    }
    match Written::judge(text, before, Some(&field.name)) {
        Written::Other(now) if !plain(text).is_empty() && plain(&now) == plain(text) => Written::Yes,
        judged => judged,
    }
}

fn unescape_xml(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

fn attr(tag: &str, key: &str) -> String {
    let pat = format!("{key}=\"");
    let Some(start) = tag.find(&pat) else { return String::new() };
    let rest = &tag[start + pat.len()..];
    let Some(end) = rest.find('"') else { return String::new() };
    unescape_xml(&rest[..end])
}

fn parse_bounds(s: &str) -> Option<[i32; 4]> {
    let nums: Vec<i32> = s
        .split(|c: char| !c.is_ascii_digit() && c != '-')
        .filter(|p| !p.is_empty())
        .filter_map(|p| p.parse().ok())
        .collect();
    if nums.len() != 4 {
        return None;
    }
    Some([nums[0], nums[1], (nums[2] - nums[0]).max(0), (nums[3] - nums[1]).max(0)])
}

#[cfg(test)]
pub fn parse_uiautomator_xml(xml: &str, include_all: bool) -> Vec<Node> {
    parse_uiautomator_xml_from(xml, include_all, 1)
}

pub fn parse_uiautomator_xml_from(xml: &str, include_all: bool, start_id: u32) -> Vec<Node> {
    let mut out = Vec::new();
    let mut id_counter: u32 = start_id.max(1);
    let mut depth: u16 = 0;
    let mut pos = 0;
    while let Some(rel) = xml[pos..].find('<') {
        let start = pos + rel;
        let Some(end_rel) = xml[start..].find('>') else { break };
        let end = start + end_rel;
        let tag = &xml[start + 1..end];
        pos = end + 1;

        if tag.starts_with("/node") {
            depth = depth.saturating_sub(1);
            continue;
        }
        if !tag.starts_with("node ") {
            continue;
        }
        let self_closing = tag.ends_with('/');
        let cls_raw = attr(tag, "class");
        let cls = cls_raw.rsplit('.').next().unwrap_or("view").to_lowercase();
        let text = attr(tag, "text");
        let desc = attr(tag, "content-desc");
        let res_raw = attr(tag, "resource-id");
        let res_id = res_raw.rsplit('/').next().unwrap_or("");
        let clickable = attr(tag, "clickable") == "true";
        let enabled = attr(tag, "enabled") != "false";
        let focused = attr(tag, "focused") == "true";
        let checkable = attr(tag, "checkable") == "true";
        let checked = attr(tag, "checked") == "true";
        let password = attr(tag, "password") == "true";
        let scrollable = attr(tag, "scrollable") == "true";
        let rect = parse_bounds(&attr(tag, "bounds")).unwrap_or([0, 0, 0, 0]);

        let name = if !text.is_empty() { text.as_str() } else { desc.as_str() };
        let keep = include_all || !name.is_empty() || clickable || scrollable || !res_id.is_empty();
        if keep && (include_all || (rect[2] > 0 && rect[3] > 0)) {
            let mut states = Vec::new();
            if !enabled {
                states.push("disabled".into());
            }
            if focused {
                states.push("focused".into());
            }
            if checkable || checked {
                states.push(if checked { "on" } else { "off" }.into());
            }
            if password {
                states.push(PASSWORD.into());
            }
            let mut actions = Vec::new();
            if clickable {
                actions.push("invoke".into());
            }
            if checkable {
                actions.push("toggle".into());
            }
            if scrollable {
                actions.push("scroll".into());
            }
            if cls.contains("edittext") {
                actions.push("set_value".into());
            }
            out.push(Node {
                id: id_counter,
                depth,
                role: cls,
                name: name.to_string(),
                value: if !text.is_empty() && !desc.is_empty() && text != desc {
                    Some(desc.to_string())
                } else {
                    None
                },
                automation_id: res_id.to_string(),
                rect,
                states,
                actions,
                pid: None,
            });
            id_counter += 1;
        }
        if !self_closing {
            depth = depth.saturating_add(1);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_bounds_works() {
        assert_eq!(parse_bounds("[10,20][110,70]"), Some([10, 20, 100, 50]));
        assert_eq!(parse_bounds("invalid"), None);
    }

    #[test]
    fn parse_uiautomator_extracts_clickable_and_text_nodes() {
        let xml = r#"<hierarchy rotation="0">
            <node class="android.widget.FrameLayout" bounds="[0,0][1080,2400]">
                <node class="android.widget.Button" text="Login" resource-id="com.demo:id/btn_login" clickable="true" enabled="true" bounds="[100,200][500,320]" />
                <node class="android.widget.EditText" content-desc="Username" clickable="true" focused="true" bounds="[100,400][900,500]" />
            </node>
        </hierarchy>"#;
        let nodes = parse_uiautomator_xml(xml, false);
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].role, "button");
        assert_eq!(nodes[0].name, "Login");
        assert_eq!(nodes[0].automation_id, "btn_login");
        assert_eq!(nodes[0].rect, [100, 200, 400, 120]);
        assert_eq!(nodes[1].role, "edittext");
        assert_eq!(nodes[1].name, "Username");
        assert!(nodes[1].actions.contains(&"set_value".to_string()));
    }

    #[test]
    fn escape_android_input_text_neutralizes_shell_metachars() {
        assert_eq!(escape_android_input_text("hello world").unwrap(), "'hello%sworld'");
        let malicious = "a; id && echo 'pwn' $(whoami) | `cat`";
        let escaped = escape_android_input_text(malicious).unwrap();
        assert!(escaped.starts_with('\'') && escaped.ends_with('\''));
        assert!(escaped.contains(r"'\''pwn'\''"));
        assert!(!escaped.contains(' '));
        assert!(escape_android_input_text("line1\nline2").is_err());
    }

    #[test]
    fn node_cache_persists_across_android_cli_invocations() {
        let serial = format!("test-serial-{}", std::process::id());
        let path = node_cache_path(Some(&serial));
        let sample = vec![Node {
            id: 1,
            depth: 0,
            role: "button".into(),
            name: "Submit".into(),
            value: None,
            automation_id: "btn_submit".into(),
            rect: [100, 200, 300, 100],
            states: vec![],
            actions: vec!["invoke".into()],
            pid: None,
        }];
        save_node_cache(&path, 51, &sample).unwrap();
        let drv = Android::new(Some(serial));
        assert_eq!(drv.node_center(1).unwrap(), (250, 250));
        assert_eq!(drv.next_id, 51);
        // A second process writing next_id=80 is observed via lock + reload before numbering
        {
            let _guard = acquire_cache_lock(&path).unwrap();
            save_node_cache(&path, 80, &sample).unwrap();
        }
        let (_, reloaded_next) = load_node_cache(&path);
        let xml = r#"<hierarchy><node class="android.widget.Button" text="DeleteAll" clickable="true" bounds="[0,0][100,50]" /></hierarchy>"#;
        let next_nodes = parse_uiautomator_xml_from(xml, false, drv.next_id.max(reloaded_next));
        assert_eq!(next_nodes[0].id, 80);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn window_id_is_persisted_and_never_reused_by_a_later_tree() {
        let serial = format!("test-window-id-{}", std::process::id());
        let path = node_cache_path(Some(&serial));
        let sample = vec![Node {
            id: 7,
            depth: 0,
            role: "button".into(),
            name: "Submit".into(),
            value: None,
            automation_id: String::new(),
            rect: [100, 200, 300, 100],
            states: vec![],
            actions: vec!["invoke".into()],
            pid: None,
        }];
        save_node_cache(&path, 8, &sample).unwrap();
        let mut drv = Android::new(Some(serial.clone()));
        assert_eq!(drv.alloc_window_id().unwrap(), 8);
        // A fresh process (new driver) sees the reserved id and keeps the cached elements.
        let other = Android::new(Some(serial));
        assert_eq!(other.next_id, 9);
        assert_eq!(other.node_center(7).unwrap(), (250, 250));
        assert!(other.node_center(8).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn kill_rejects_non_numeric_pid_string_injection() {
        let mut drv = Android::new(Some("nonexistent-test-serial".into()));
        let err = drv.handle("kill", &json!({ "pid": "123; id" })).unwrap_err();
        assert!(err.to_string().contains("numeric pid"), "{err}");
    }

    #[test]
    fn uiautomator_xml_decodes_entities() {
        let xml = r#"<hierarchy><node class="android.widget.TextView" text="Tom &amp; Jerry &lt;3&gt;" content-desc="&quot;Show&quot;" bounds="[0,0][200,50]" /></hierarchy>"#;
        let nodes = parse_uiautomator_xml(xml, false);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].name, "Tom & Jerry <3>");
        assert_eq!(nodes[0].value.as_deref(), Some("\"Show\""));
    }

    /// A device that shows `screen` files: `tapped` after a tap, `typed` after typing
    #[cfg(unix)]
    struct Device(PathBuf, Android);

    #[cfg(unix)]
    impl Device {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;
            let dir = std::env::temp_dir().join(format!("playdesk-fake-adb-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let adb = dir.join("adb");
            std::fs::write(
                &adb,
                r#"#!/bin/sh
d=$(dirname "$0"); echo "$*" >> "$d/log"
case "$*" in
  *uiautomator*) cat "$d/screen" ;;
  *"input tap"*) [ ! -f "$d/tapped" ] || cp "$d/tapped" "$d/screen" ;;
  *"input text"*) [ ! -f "$d/typed" ] || cp "$d/typed" "$d/screen" ;;
esac
"#,
            )
            .unwrap();
            std::fs::set_permissions(&adb, std::fs::Permissions::from_mode(0o755)).unwrap();
            // Another test that starts a program at this moment keeps the new file open for a while
            for _ in 0..200 {
                if Command::new(&adb).output().is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let mut drv = Android::new(Some(format!("fake-{}", std::process::id())));
            drv.adb_bin = adb.to_str().unwrap().into();
            Device(dir, drv)
        }

        /// Show `now`, read it, and return the id of its only element
        fn show(&mut self, now: &str, tapped: Option<&str>, typed: Option<&str>) -> u64 {
            let _ = std::fs::remove_file(self.0.join("log"));
            for (file, node) in [("screen", Some(now)), ("tapped", tapped), ("typed", typed)] {
                let path = self.0.join(file);
                match node {
                    Some(n) => std::fs::write(path, format!("UI hierchary dumped to: x\n<?xml version='1.0'?><hierarchy><node {n} bounds=\"[0,0][100,50]\" /></hierarchy>")).unwrap(),
                    None => drop(std::fs::remove_file(path)),
                }
            }
            self.1.handle("tree", &json!({})).unwrap()["nodes"][0]["id"].as_u64().unwrap()
        }

        fn log(&self) -> String {
            std::fs::read_to_string(self.0.join("log")).unwrap()
        }
    }

    #[cfg(unix)]
    impl Drop for Device {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
            let _ = std::fs::remove_file(&self.1.cache_path);
        }
    }

    // One test, because a script that was just written cannot run while another thread forks
    #[cfg(unix)]
    #[test]
    fn an_action_succeeds_only_if_the_screen_shows_it() {
        let mut d = Device::new();
        let field = |text: &str, more: &str| format!(r#"class="android.widget.EditText" text="{text}" content-desc="Name" focused="true" {more}"#);
        let switch = |on: bool| format!(r#"class="android.widget.Switch" content-desc="Wi-Fi" checkable="true" checked="{on}""#);

        let id = d.show(&field("old", ""), None, Some(&field("new", "")));
        let res = d.1.handle("set_value", &json!({ "id": id, "value": "new" })).unwrap();
        assert_eq!(res, json!({ "ok": format!("value of #{id} set") }));
        assert!(d.log().contains("keyevent 67 67 67\n"), "the old text goes first: {}", d.log());

        // The application ignored the keys, or kept some of the old text
        for (typed, why) in [(None, "did not take the text"), (Some(field("oldnew", "")), "now reads \"oldnew\" instead")] {
            let id = d.show(&field("old", ""), None, typed.as_deref());
            let err = d.1.handle("set_value", &json!({ "id": id, "value": "new" })).unwrap_err().to_string();
            assert!(err.contains(why), "{err}");
        }
        assert_eq!(d.log().matches("input text").count(), 2, "cleared and written once more: {}", d.log());
        // Text that was already there before `type` is no proof
        let id = d.show(&field("new", ""), None, None);
        assert!(d.1.handle("type", &json!({ "id": id, "text": "new" })).unwrap_err().to_string().contains("still reads"));
        d.show(&field("old", ""), None, None);
        assert!(d.1.handle("type", &json!({ "text": "new" })).is_err());
        d.show(&field("old", ""), None, Some(&field("oldnew", "")));
        assert_eq!(d.1.handle("type", &json!({ "text": "new" })).unwrap()["ok"], "typed into the focused field");
        // The keyboard wrote something else
        d.show(&field("old", ""), None, Some(&field("oldㄇㄖ", "")));
        assert!(d.1.handle("type", &json!({ "text": "new" })).unwrap_err().to_string().contains("does not hold the given text"));
        // A field that formats what it gets
        let id = d.show(&field("", ""), None, Some(&field("555-1234", "")));
        assert!(d.1.handle("set_value", &json!({ "id": id, "value": "5551234" })).is_ok());
        d.show(&field("", ""), None, Some(&field("555-1234", "")));
        assert!(d.1.handle("type", &json!({ "text": "5551234" })).is_ok());
        // No field says it has the focus: the one that changed got the text, and none is a failure
        let idle = |text: &str| format!(r#"class="android.widget.EditText" text="{text}" content-desc="Name""#);
        d.show(&idle("old"), None, Some(&idle("oldnew")));
        assert_eq!(d.1.handle("type", &json!({ "text": "new" })).unwrap()["ok"], "typed into a field");
        d.show(&idle("old"), None, None);
        assert!(d.1.handle("type", &json!({ "text": "new" })).unwrap_err().to_string().contains("nothing on the screen changed"));

        // A password shows dots, and its hint while it is empty
        let secret = r#"password="true""#;
        let id = d.show(&field("Password", secret), None, Some(&field("••••••••", secret)));
        assert!(d.1.handle("set_value", &json!({ "id": id, "value": "12345678" })).is_ok());
        let id = d.show(&field("Password", secret), None, None);
        assert!(d.1.handle("set_value", &json!({ "id": id, "value": "12345678" })).is_err());

        // Nothing to read back is not a success either
        let label = r#"class="android.view.View" text="Canvas""#;
        let id = d.show(label, None, None);
        assert_eq!(d.1.handle("set_value", &json!({ "id": id, "value": "x" })).unwrap()["verified"], false);
        assert!(d.1.handle("set_value", &json!({ "id": id, "value": "中" })).unwrap_err().to_string().contains("nothing was changed"));
        assert!(d.1.handle("type", &json!({ "text": "é" })).is_err());

        // The tapped element is no field: the text goes where the focus is, and the reply says so
        let id = d.show(label, Some(&field("old", "")), Some(&field("new", "")));
        let res = d.1.handle("set_value", &json!({ "id": id, "value": "new" })).unwrap();
        assert!(res["ok"].as_str().unwrap().contains(&format!("#{id} is not a field")), "{res}");
        assert!(d.log().contains("keyevent 67 67 67\n"), "only as much as that field held: {}", d.log());

        let id = d.show(&switch(false), Some(&switch(true)), None);
        assert_eq!(d.1.handle("toggle", &json!({ "id": id })).unwrap()["ok"], format!("toggled #{id} on"));
        let id = d.show(&switch(false), None, None);
        assert!(d.1.handle("toggle", &json!({ "id": id })).unwrap_err().to_string().contains("still off"));

        // `wait` tells each reading how long it may take, and does not outlast its limit by much
        d.show(label, None, None);
        assert_eq!(d.1.handle("wait", &json!({ "text": "canvas", "timeout_ms": 7500 })).unwrap()["node"]["name"], "Canvas");
        assert!(d.log().contains("timeout 7\""), "{}", d.log());
        let start = Instant::now();
        assert!(d.1.handle("wait", &json!({ "text": "absent", "timeout_ms": 500 })).unwrap_err().to_string().contains("timed out"));
        assert!(start.elapsed().as_millis() < 3000, "{:?}", start.elapsed());
        std::fs::write(d.0.join("screen"), "<hierarchy><node class=\"android.widget.FrameLayout\" bounds=\"[0,0][100,50]\" /></hierarchy>").unwrap();
        assert!(d.1.handle("tree", &json!({})).unwrap_err().to_string().contains("may still be starting"));

        // The text went out, but the screen then gives no answer: not a failure, and not a success
        let id = d.show(&field("old", ""), None, None);
        std::fs::write(d.0.join("typed"), "ERROR: could not get idle state.").unwrap();
        assert_eq!(d.1.handle("set_value", &json!({ "id": id, "value": "new" })).unwrap()["verified"], false);

        std::fs::write(d.0.join("screen"), "ERROR: could not get idle state.").unwrap();
        assert!(d.1.handle("tree", &json!({})).unwrap_err().to_string().contains("never stops changing"));
    }
}
