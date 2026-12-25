//! Linux host: AT-SPI (the accessibility bus GTK, Qt, Electron/Chromium, Firefox and GPUI/AccessKit
//! publish to) for the tree and semantic actions; X11 (`xdotool`, `import`/`scrot`) for synthetic
//! input and screenshots; `/proc` for process numbers.
//!
//! Wayland-native synthetic input / portal screenshots are not implemented yet.

use super::Platform;
use crate::proto::Node;
use anyhow::{Context, Result, anyhow, bail};
use atspi::proxy::accessible::{AccessibleProxy, ObjectRefExt};
use atspi::proxy::proxy_ext::ProxyExt;
use atspi::{AccessibilityConnection, CoordType, Interface, ObjectRefOwned, State};
use base64::Engine;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::process::Command;
use std::time::{Duration, Instant};

pub struct Lin {
    conn: AccessibilityConnection,
    /// Elements from the last `tree` / `windows` call, by id
    cache: HashMap<u32, ObjectRefOwned>,
    /// Bounding rects from the last `tree` / `windows` call, by id
    rects: HashMap<u32, [i32; 4]>,
    /// Monotonic element ID counter so stale IDs from older trees are never reused
    next_id: u32,
    /// Snapshot of the last `no_cache` tree, promoted to `cache`/`rects` by `commit_staged`
    staged: Option<Snapshot>,
    /// Bus names of applications whose first read has already been given time to fill in
    settled: Vec<String>,
}

/// Elements and bounding rects of one tree walk, by id
struct Snapshot {
    cache: HashMap<u32, ObjectRefOwned>,
    rects: HashMap<u32, [i32; 4]>,
}

fn e(err: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("{err}")
}

impl Lin {
    pub fn new() -> Result<Self> {
        // Toolkits only publish their tree while session accessibility is on
        let _ = pollster::block_on(atspi::connection::set_session_accessibility(true));
        let conn = pollster::block_on(AccessibilityConnection::new()).map_err(|err| anyhow!("AT-SPI bus: {err} (is at-spi2-core running in this session?)"))?;
        Ok(Lin { conn, cache: HashMap::new(), rects: HashMap::new(), next_id: 1, staged: None, settled: Vec::new() })
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).unwrap_or(1);
        id
    }

    fn z(&self) -> &zbus::Connection {
        self.conn.connection()
    }

    async fn proxy(&self, r: &ObjectRefOwned) -> Result<AccessibleProxy<'_>> {
        r.clone().into_accessible_proxy(self.z()).await.map_err(e)
    }

    async fn children(&self, p: &AccessibleProxy<'_>) -> Vec<ObjectRefOwned> {
        p.get_children().await.unwrap_or_default().into_iter().filter(|c| !c.is_null()).collect()
    }

    async fn pid_of(&self, r: &ObjectRefOwned) -> Option<u32> {
        let name = r.name()?.to_string();
        let dbus = zbus::fdo::DBusProxy::new(self.z()).await.ok()?;
        dbus.get_connection_unix_process_id(name.as_str().try_into().ok()?).await.ok()
    }

    /// Top-level windows: children of every application on the registry
    async fn top_windows(&self) -> Result<Vec<ObjectRefOwned>> {
        let root = self.conn.root_accessible_on_registry().await.map_err(e)?;
        let mut out = Vec::new();
        for app in self.children(&root).await {
            if let Ok(ap) = self.proxy(&app).await {
                out.extend(self.children(&ap).await);
            }
        }
        Ok(out)
    }

    async fn find_window(&self, params: &Value) -> Result<ObjectRefOwned> {
        let title = params.get("window").and_then(Value::as_str).map(str::to_lowercase);
        let pid = params.get("pid").and_then(Value::as_u64).map(|p| p as u32);
        if title.is_none() && pid.is_none() {
            bail!("give a window title (part of it) or a pid");
        }
        for w in self.top_windows().await? {
            let Ok(p) = self.proxy(&w).await else { continue };
            let name = p.name().await.unwrap_or_default().to_lowercase();
            if title.as_ref().is_some_and(|t| !name.contains(t)) {
                continue;
            }
            if let Some(want) = pid
                && self.pid_of(&w).await != Some(want) {
                    continue;
                }
            return Ok(w);
        }
        bail!("no matching window (try `playdesk windows`)")
    }

    async fn node(&self, r: &ObjectRefOwned, id: u32, depth: u16) -> Result<(Node, bool)> {
        let p = self.proxy(r).await?;
        let st = p.get_state().await.unwrap_or_default();
        let ifaces = p.get_interfaces().await.unwrap_or_default();
        let mut states = Vec::new();
        if !st.contains(State::Enabled) && !st.contains(State::Sensitive) {
            states.push("disabled".into());
        }
        if st.contains(State::Focused) {
            states.push("focused".into());
        }
        if st.contains(State::Checked) {
            states.push("checked".into());
        }
        if st.contains(State::Selected) {
            states.push("selected".into());
        }
        let showing = st.contains(State::Showing);
        if !showing {
            states.push("offscreen".into());
        }
        let mut actions = Vec::new();
        let px = p.proxies().await.map_err(e)?;
        if ifaces.contains(Interface::Action)
            && let Ok(a) = px.action().await
                && a.n_actions().await.unwrap_or(0) > 0 {
                    actions.push(if st.contains(State::Checkable) { "toggle".to_string() } else { "invoke".to_string() });
                }
        let mut value = None;
        if ifaces.contains(Interface::EditableText) && st.contains(State::Editable) {
            actions.push("set_value".into());
        }
        if ifaces.contains(Interface::Text)
            && let Ok(t) = px.text().await {
                let n = t.character_count().await.unwrap_or(0);
                if n > 0 || actions.iter().any(|a| a == "set_value") {
                    let s = t.get_text(0, n.min(500)).await.unwrap_or_default();
                    value = Some(s);
                }
            }
        let mut rect = [0, 0, 0, 0];
        if ifaces.contains(Interface::Component)
            && let Ok(c) = px.component().await {
                if let Ok((x, y, w, h)) = c.get_extents(CoordType::Screen).await {
                    rect = [x, y, w, h];
                }
                if st.contains(State::Focusable) {
                    actions.push("focus".into());
                }
            }
        // AccessKit (GPUI, egui and others) implements only the numeric role, not its name
        let role = match p.get_role_name().await {
            Ok(n) if !n.is_empty() => n,
            _ => p.get_role().await.map_or_else(|_| "unknown".to_string(), |r| r.name().to_string()),
        }
        .replace(' ', "_");
        let name = p.name().await.unwrap_or_default();
        // Text that only repeats the name adds nothing
        if value.as_deref() == Some(name.as_str()) {
            value = None;
        }
        let node = Node {
            id,
            depth,
            role,
            name,
            value,
            automation_id: p.accessible_id().await.unwrap_or_default(),
            rect,
            states,
            actions,
            pid: if depth == 0 { self.pid_of(r).await } else { None },
        };
        Ok((node, showing))
    }

    /// Frameworks that build their accessibility tree on demand (AccessKit, used by GPUI, egui
    /// and others) answer the first query with a bare window and fill it in on a later frame.
    /// The first time an application is read, give an empty window a moment to grow.
    async fn settle_first_read(&mut self, win: &ObjectRefOwned) {
        let Some(app) = win.name().map(|n| n.to_string()) else { return };
        if self.settled.contains(&app) {
            return;
        }
        self.settled.push(app);
        let Ok(p) = self.proxy(win).await else { return };
        let start = Instant::now();
        while self.children(&p).await.is_empty() && start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(60));
        }
    }

    async fn tree(&mut self, params: &Value) -> Result<Value> {
        let win = self.find_window(params).await?;
        self.settle_first_read(&win).await;
        let max_depth = params.get("depth").and_then(Value::as_u64).unwrap_or(14) as u16;
        let max_nodes = params.get("max").and_then(Value::as_u64).unwrap_or(400) as usize;
        let all = params.get("all").and_then(Value::as_bool).unwrap_or(false);
        let no_cache = params.get("no_cache").and_then(Value::as_bool).unwrap_or(false);
        let mut cache = HashMap::new();
        let mut rects = HashMap::new();
        let mut nodes = Vec::new();
        let mut stack = vec![(win, 0u16)];
        let mut truncated = false;
        while let Some((r, depth)) = stack.pop() {
            if nodes.len() >= max_nodes {
                truncated = true;
                break;
            }
            let id = self.alloc_id();
            let Ok((node, showing)) = self.node(&r, id, depth).await else { continue };
            if !all && depth > 0 && !showing {
                continue;
            }
            rects.insert(id, node.rect);
            nodes.push(node);
            if depth < max_depth
                && let Ok(p) = self.proxy(&r).await {
                    for k in self.children(&p).await.into_iter().rev() {
                        stack.push((k, depth + 1));
                    }
                }
            cache.insert(id, r);
        }
        if no_cache {
            self.staged = Some(Snapshot { cache, rects });
        } else {
            self.cache = cache;
            self.rects = rects;
            self.staged = None;
        }
        Ok(json!({ "nodes": nodes, "truncated": truncated }))
    }

    async fn windows(&mut self) -> Result<Value> {
        self.cache.clear();
        self.rects.clear();
        let mut out = Vec::new();
        for w in self.top_windows().await? {
            let id = self.alloc_id();
            if let Ok((mut n, _)) = self.node(&w, id, 0).await {
                n.actions.clear();
                self.rects.insert(id, n.rect);
                out.push(n);
                self.cache.insert(id, w);
            }
        }
        Ok(json!({ "nodes": out }))
    }

    fn el(&self, params: &Value) -> Result<ObjectRefOwned> {
        let id = params.get("id").and_then(Value::as_u64).context("missing id")? as u32;
        self.cache.get(&id).cloned().with_context(|| format!("no element {id} (run `tree` again; ids last until the next tree)"))
    }

    async fn act(&mut self, method: &str, p: &Value) -> Result<Value> {
        match method {
            "windows" => self.windows().await,
            "tree" => self.tree(p).await,
            "commit_staged" => {
                let id = p.get("id").and_then(Value::as_u64).context("missing id")? as u32;
                match self.staged.take() {
                    Some(snap) if snap.cache.contains_key(&id) => {
                        self.cache = snap.cache;
                        self.rects = snap.rects;
                        Ok(json!({ "ok": true }))
                    }
                    _ => bail!("staged snapshot is gone; run `tree`"),
                }
            }
            "wait" => {
                let text = p.get("text").and_then(Value::as_str).context("missing text")?.to_lowercase();
                let timeout = Duration::from_millis(p.get("timeout_ms").and_then(Value::as_u64).unwrap_or(10_000));
                let start = Instant::now();
                loop {
                    if let Ok(t) = self.tree(p).await {
                        let hit = t["nodes"].as_array().into_iter().flatten().find(|n| {
                            n["name"].as_str().is_some_and(|s| s.to_lowercase().contains(&text))
                                || n["value"].as_str().is_some_and(|s| s.to_lowercase().contains(&text))
                        });
                        if let Some(n) = hit {
                            return Ok(json!({ "found": n, "ms": start.elapsed().as_millis() as u64 }));
                        }
                    }
                    if start.elapsed() >= timeout {
                        bail!("`{text}` did not appear within {} ms", timeout.as_millis());
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            "invoke" | "toggle" | "select" => {
                let r = self.el(p)?;
                let px = self.proxy(&r).await?;
                let a = px.proxies().await.map_err(e)?.action().await.map_err(|_| anyhow!("element has no action"))?;
                if !a.do_action(0).await.map_err(e)? {
                    bail!("the application refused the action");
                }
                Ok(json!({ "ok": "invoked" }))
            }
            "set_value" | "type" if p.get("id").is_some() => {
                let v = p.get("value").or_else(|| p.get("text")).and_then(Value::as_str).context("missing value")?;
                let r = self.el(p)?;
                let px = self.proxy(&r).await?;
                let t = px.proxies().await.map_err(e)?.editable_text().await.map_err(|_| anyhow!("element is not editable"))?;
                if !t.set_text_contents(v).await.map_err(e)? {
                    bail!("the application refused the text");
                }
                Ok(json!({ "ok": "value set" }))
            }
            "focus" => {
                let r = self.el(p)?;
                let px = self.proxy(&r).await?;
                let c = px.proxies().await.map_err(e)?.component().await.map_err(|_| anyhow!("element cannot take focus"))?;
                c.grab_focus().await.map_err(e)?;
                Ok(json!({ "ok": "focused" }))
            }
            "launch" => {
                let cmd = p.get("cmd").and_then(Value::as_str).context("missing cmd")?;
                let args: Vec<String> = p.get("args").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
                let t = Instant::now();
                let child = std::process::Command::new(cmd)
                    .args(&args)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .with_context(|| format!("start {cmd}"))?;
                Ok(json!({ "pid": child.id(), "spawn_ms": t.elapsed().as_millis() as u64 }))
            }
            "kill" => {
                let pid = p.get("pid").and_then(Value::as_u64).context("missing pid")?;
                let ok = std::process::Command::new("kill").arg(pid.to_string()).status()?.success();
                Ok(json!({ "ok": ok }))
            }
            "proc" => procfs::process(p.get("pid").and_then(Value::as_u64).context("missing pid")? as u32, p.get("sample_ms").and_then(Value::as_u64).unwrap_or(1000)),
            "click" => {
                let (x, y) = if let Some(id) = p.get("id").and_then(Value::as_u64) {
                    let rect = self.rects.get(&(id as u32)).with_context(|| format!("no bounds for element {id}; run `tree` first"))?;
                    (rect[0] + rect[2] / 2, rect[1] + rect[3] / 2)
                } else {
                    (
                        p.get("x").and_then(Value::as_i64).context("click needs id or x/y")? as i32,
                        p.get("y").and_then(Value::as_i64).context("click needs id or x/y")? as i32,
                    )
                };
                let btn = match p.get("button").and_then(Value::as_str).unwrap_or("left") {
                    "right" => "3",
                    "middle" => "2",
                    _ => "1",
                };
                let st = Command::new("xdotool")
                    // No `--sync`: it waits for a pointer-motion event, which never arrives when the
                    // pointer is already at the target, so every repeated click stalled for ~15 s.
                    .args(["mousemove", &x.to_string(), &y.to_string(), "click", btn])
                    .status()
                    .context("run `xdotool` (install xdotool for synthetic mouse clicks on X11)")?;
                if !st.success() {
                    bail!("xdotool click failed");
                }
                Ok(json!({ "ok": format!("clicked ({x}, {y})") }))
            }
            "type" => {
                let text = p.get("text").and_then(Value::as_str).context("missing text")?;
                let st = Command::new("xdotool")
                    .args(["type", "--clearmodifiers", "--", text])
                    .status()
                    .context("run `xdotool` (install xdotool for typing without an element id)")?;
                if !st.success() {
                    bail!("xdotool type failed");
                }
                Ok(json!({ "ok": "typed" }))
            }
            "key" => {
                let keys = p.get("keys").and_then(Value::as_str).context("missing keys")?;
                let xkey = match keys.to_lowercase().as_str() {
                    "enter" | "return" => "Return".to_string(),
                    "escape" | "esc" => "Escape".to_string(),
                    "tab" => "Tab".to_string(),
                    "backspace" => "BackSpace".to_string(),
                    "space" => "space".to_string(),
                    "up" => "Up".to_string(),
                    "down" => "Down".to_string(),
                    "left" => "Left".to_string(),
                    "right" => "Right".to_string(),
                    _ => keys.to_string(),
                };
                let st = Command::new("xdotool")
                    .args(["key", "--clearmodifiers", &xkey])
                    .status()
                    .context("run `xdotool` (install xdotool for key injection on X11)")?;
                if !st.success() {
                    bail!("xdotool key failed");
                }
                Ok(json!({ "ok": format!("key {xkey}") }))
            }
            "shot" => linux_shot(p, &self.rects),
            "gpu" => linux_gpu(),
            _ => bail!("unknown method `{method}`"),
        }
    }
}

impl Platform for Lin {
    fn handle(&mut self, method: &str, params: &Value) -> Result<Value> {
        pollster::block_on(self.act(method, params))
    }
}

fn linux_shot(p: &Value, rects: &HashMap<u32, [i32; 4]>) -> Result<Value> {
    let tmp = std::env::temp_dir().join(format!("playdesk-shot-{}.png", std::process::id()));
    let out_path = p
        .get("path")
        .and_then(Value::as_str)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| tmp.clone());

    let crop = p
        .get("id")
        .and_then(Value::as_u64)
        .and_then(|id| rects.get(&(id as u32)).copied());

    let ok = if let Some([x, y, w, h]) = crop
        && w > 0
        && h > 0
    {
        Command::new("import")
            .args(["-window", "root", "-crop", &format!("{w}x{h}+{x}+{y}"), &out_path.to_string_lossy()])
            .status()
            .is_ok_and(|s| s.success())
    } else {
        Command::new("import")
            .args(["-window", "root", &out_path.to_string_lossy()])
            .status()
            .is_ok_and(|s| s.success())
            || Command::new("scrot")
                .args(["-o", &out_path.to_string_lossy()])
                .status()
                .is_ok_and(|s| s.success())
            || Command::new("gnome-screenshot")
                .args(["-f", &out_path.to_string_lossy()])
                .status()
                .is_ok_and(|s| s.success())
    };
    if !ok {
        bail!("Linux screenshot failed (install `imagemagick` (`import`) or `scrot` on X11)");
    }

    if p.get("path").is_some() {
        let bytes = std::fs::metadata(&out_path)?.len();
        Ok(json!({ "path": out_path, "bytes": bytes }))
    } else {
        let png = std::fs::read(&out_path)?;
        let _ = std::fs::remove_file(&out_path);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        Ok(json!({ "png_base64": b64, "width": crop.map_or(0, |r| r[2]), "height": crop.map_or(0, |r| r[3]), "bytes": png.len() }))
    }
}

fn linux_gpu() -> Result<Value> {
    let mut adapters = Vec::new();
    if let Ok(out) = Command::new("lspci").output()
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            if line.contains("VGA") || line.contains("3D controller") || line.contains("Display controller") {
                adapters.push(json!({ "name": line.trim() }));
            }
        }
    }
    Ok(json!({ "adapters": adapters }))
}

/// Process numbers from /proc: a process and its descendants
mod procfs {
    use anyhow::Result;
    use serde_json::{Value, json};
    use std::collections::HashSet;
    use std::time::{Duration, Instant};

    fn stat(pid: u32) -> Option<(u32, u64, String)> {
        let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let close = s.rfind(')')?;
        let name = s[s.find('(')? + 1..close].to_string();
        let f: Vec<&str> = s[close + 2..].split_whitespace().collect();
        let ppid = f.get(1)?.parse().ok()?;
        let ticks = f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?;
        Some((ppid, ticks, name))
    }

    fn rss_kb(pid: u32) -> u64 {
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()
            .and_then(|s| s.lines().find(|l| l.starts_with("VmRSS:")).and_then(|l| l.split_whitespace().nth(1)?.parse().ok()))
            .unwrap_or(0)
    }

    fn family(root: u32) -> Vec<(u32, String)> {
        let all: Vec<(u32, u32, String)> = std::fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|d| d.file_name().to_str()?.parse::<u32>().ok())
            .filter_map(|pid| stat(pid).map(|(ppid, _, name)| (pid, ppid, name)))
            .collect();
        let mut set: HashSet<u32> = HashSet::from([root]);
        loop {
            let before = set.len();
            for (pid, ppid, _) in &all {
                if set.contains(ppid) {
                    set.insert(*pid);
                }
            }
            if set.len() == before {
                break;
            }
        }
        all.into_iter().filter(|(p, _, _)| set.contains(p)).map(|(p, _, n)| (p, n)).collect()
    }

    pub fn process(pid: u32, sample_ms: u64) -> Result<Value> {
        let fam = family(pid);
        let ticks = |fam: &[(u32, String)]| fam.iter().filter_map(|(p, _)| stat(*p)).map(|(_, t, _)| t).sum::<u64>();
        let before = ticks(&fam);
        let t = Instant::now();
        std::thread::sleep(Duration::from_millis(sample_ms.clamp(100, 10_000)));
        let after = ticks(&fam);
        let wall = t.elapsed().as_secs_f64();
        let hz = 100.0; // USER_HZ on Linux
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
        let rss: u64 = fam.iter().map(|(p, _)| rss_kb(*p)).sum();
        Ok(json!({
            "pid": pid,
            "processes": fam.iter().map(|(p, n)| json!({ "pid": p, "name": n })).collect::<Vec<_>>(),
            "cpu_percent": ((after.saturating_sub(before)) as f64 / hz / wall / cores * 1000.0).round() / 10.0,
            "working_set_mb": (rss as f64 / 1024.0 * 10.0).round() / 10.0,
            "private_mb": Value::Null,
            "gpu_engines_percent": {},
            "gpu_dedicated_mb": Value::Null,
            "gpu_shared_mb": Value::Null,
            "sample_ms": (wall * 1000.0) as u64,
        }))
    }
}
