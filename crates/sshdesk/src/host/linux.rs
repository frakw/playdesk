//! Linux host: AT-SPI (the accessibility bus GTK, Qt, Electron/Chromium, Firefox and GPUI/AccessKit
//! publish to) for the tree and semantic actions; /proc for process numbers.
//!
//! Synthetic input and captures (XTest / Wayland portals) are not implemented yet; accessibility
//! actions cover buttons, menus, links and text fields.

use super::Platform;
use crate::proto::Node;
use anyhow::{Context, Result, anyhow, bail};
use atspi::proxy::accessible::{AccessibleProxy, ObjectRefExt};
use atspi::proxy::proxy_ext::ProxyExt;
use atspi::{AccessibilityConnection, CoordType, Interface, ObjectRefOwned, State};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub struct Lin {
    conn: AccessibilityConnection,
    /// Elements from the last `tree` / `windows` call, by id
    cache: HashMap<u32, ObjectRefOwned>,
}

fn e(err: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("{err}")
}

impl Lin {
    pub fn new() -> Result<Self> {
        // Toolkits only publish their tree while session accessibility is on
        let _ = pollster::block_on(atspi::connection::set_session_accessibility(true));
        let conn = pollster::block_on(AccessibilityConnection::new()).map_err(|err| anyhow!("AT-SPI bus: {err} (is at-spi2-core running in this session?)"))?;
        Ok(Lin { conn, cache: HashMap::new() })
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
            if let Some(want) = pid {
                if self.pid_of(&w).await != Some(want) {
                    continue;
                }
            }
            return Ok(w);
        }
        bail!("no matching window (try `sshdesk windows`)")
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
        if ifaces.contains(Interface::Action) {
            if let Ok(a) = px.action().await {
                if a.n_actions().await.unwrap_or(0) > 0 {
                    actions.push(if st.contains(State::Checkable) { "toggle".to_string() } else { "invoke".to_string() });
                }
            }
        }
        let mut value = None;
        if ifaces.contains(Interface::EditableText) && st.contains(State::Editable) {
            actions.push("set_value".into());
        }
        if ifaces.contains(Interface::Text) {
            if let Ok(t) = px.text().await {
                let n = t.character_count().await.unwrap_or(0);
                if n > 0 || actions.iter().any(|a| a == "set_value") {
                    let s = t.get_text(0, n.min(500)).await.unwrap_or_default();
                    value = Some(s);
                }
            }
        }
        let mut rect = [0, 0, 0, 0];
        if ifaces.contains(Interface::Component) {
            if let Ok(c) = px.component().await {
                if let Ok((x, y, w, h)) = c.get_extents(CoordType::Screen).await {
                    rect = [x, y, w, h];
                }
                if st.contains(State::Focusable) {
                    actions.push("focus".into());
                }
            }
        }
        let role = p.get_role_name().await.unwrap_or_else(|_| "unknown".into()).replace(' ', "_");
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

    async fn tree(&mut self, params: &Value) -> Result<Value> {
        let win = self.find_window(params).await?;
        let max_depth = params.get("depth").and_then(Value::as_u64).unwrap_or(14) as u16;
        let max_nodes = params.get("max").and_then(Value::as_u64).unwrap_or(400) as usize;
        let all = params.get("all").and_then(Value::as_bool).unwrap_or(false);
        self.cache.clear();
        let mut nodes = Vec::new();
        let mut stack = vec![(win, 0u16)];
        let mut truncated = false;
        while let Some((r, depth)) = stack.pop() {
            if nodes.len() >= max_nodes {
                truncated = true;
                break;
            }
            let id = nodes.len() as u32 + 1;
            let Ok((node, showing)) = self.node(&r, id, depth).await else { continue };
            if !all && depth > 0 && !showing {
                continue;
            }
            nodes.push(node);
            if depth < max_depth {
                if let Ok(p) = self.proxy(&r).await {
                    for k in self.children(&p).await.into_iter().rev() {
                        stack.push((k, depth + 1));
                    }
                }
            }
            self.cache.insert(id, r);
        }
        Ok(json!({ "nodes": nodes, "truncated": truncated }))
    }

    async fn windows(&mut self) -> Result<Value> {
        self.cache.clear();
        let mut out = Vec::new();
        for (i, w) in self.top_windows().await?.into_iter().enumerate() {
            let id = i as u32 + 1;
            if let Ok((mut n, _)) = self.node(&w, id, 0).await {
                n.actions.clear();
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
            "click" | "type" | "key" | "shot" | "gpu" => bail!("`{method}` is not supported on Linux yet; use invoke / set_value / focus"),
            _ => bail!("unknown method `{method}`"),
        }
    }
}

impl Platform for Lin {
    fn handle(&mut self, method: &str, params: &Value) -> Result<Value> {
        pollster::block_on(self.act(method, params))
    }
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
