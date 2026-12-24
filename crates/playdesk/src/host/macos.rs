//! macOS desktop host using Accessibility (System Events via JXA/osascript),
//! `screencapture` for PNG verification shots, and `ps`/`system_profiler` for metrics.
//!
//! Requires Accessibility permission for the terminal/host binary in
//! System Settings → Privacy & Security → Accessibility.

use crate::host::Platform;
use crate::proto::Node;
use anyhow::{Context, Result, bail};
use base64::Engine;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::process::Command;
use std::time::{Duration, Instant};

pub struct Mac {
    nodes: HashMap<u32, Node>,
    node_paths: HashMap<u32, Vec<usize>>,
    tree_pid: Option<u32>,
    tree_window_index: Option<usize>,
    tree_window_title: Option<String>,
    /// Monotonic element ID counter so stale IDs from older trees are never reused
    next_id: u32,
    /// Raw result of the last `no_cache` tree, promoted to the live cache by `commit_staged`
    staged: Option<(Value, Vec<Node>)>,
}

impl Mac {
    pub fn new() -> Result<Self> {
        Ok(Self {
            nodes: HashMap::new(),
            node_paths: HashMap::new(),
            tree_pid: None,
            tree_window_index: None,
            tree_window_title: None,
            next_id: 1,
            staged: None,
        })
    }

    fn run_jxa(script: &str) -> Result<String> {
        let out = Command::new("osascript")
            .args(["-l", "JavaScript", "-e", script])
            .output()
            .context("run osascript (JXA)")?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            bail!("macOS Accessibility error: {err}");
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn list_windows(&mut self) -> Result<Vec<Node>> {
        let start_id = self.next_id;
        let script = format!(
            r#"
const se = Application("System Events");
const out = [];
let id = {start_id};
for (const p of se.applicationProcesses.whose({{ backgroundOnly: false }})()) {{
  let pid = 0;
  try {{ pid = p.unixId(); }} catch (e) {{}}
  let pname = "";
  try {{ pname = p.name(); }} catch (e) {{}}
  let wins = [];
  try {{ wins = p.windows(); }} catch (e) {{}}
  for (const w of wins) {{
    let title = pname;
    try {{ const t = w.name(); if (t) title = t; }} catch (e) {{}}
    let pos = [0, 0], sz = [0, 0];
    try {{ pos = w.position(); sz = w.size(); }} catch (e) {{}}
    out.push({{ id: id++, depth: 0, role: "window", name: title, rect: [pos[0]|0, pos[1]|0, sz[0]|0, sz[1]|0], states: [], actions: [], pid: pid }});
  }}
}}
JSON.stringify(out);
"#
        );
        let raw = Self::run_jxa(&script)?;
        let nodes: Vec<Node> = serde_json::from_str(&raw).unwrap_or_default();
        if let Some(max_seen) = nodes.iter().map(|n| n.id).max() {
            self.next_id = max_seen.checked_add(1).unwrap_or(1);
        }
        Ok(nodes)
    }

    fn tree(&mut self, window: Option<&str>, pid: Option<u32>, max_depth: u32, max_nodes: usize, no_cache: bool) -> Result<(Vec<Node>, bool)> {
        let win_filter = serde_json::to_string(&window.unwrap_or(""))?;
        let pid_filter = pid.map(|v| v.to_string()).unwrap_or_else(|| "null".into());
        let start_id = self.next_id;
        let script = format!(
            r#"
const se = Application("System Events");
const wantTitle = {win_filter}.toLowerCase();
const wantPid = {pid_filter};
const maxDepth = {max_depth};
const maxNodes = {max_nodes};
let targetWin = null;
let targetPid = null;
let targetWinIdx = null;
let targetWinTitle = "";
for (const p of se.applicationProcesses.whose({{ backgroundOnly: false }})()) {{
  let ppid = 0; try {{ ppid = p.unixId(); }} catch (e) {{}}
  if (wantPid !== null && ppid !== wantPid) continue;
  let wins = []; try {{ wins = p.windows(); }} catch (e) {{}}
  for (let wi = 0; wi < wins.length; wi++) {{
    const w = wins[wi];
    let title = ""; try {{ title = String(w.name() || ""); }} catch (e) {{}}
    if (!wantTitle || title.toLowerCase().includes(wantTitle)) {{
      targetWin = w; targetPid = ppid; targetWinIdx = wi; targetWinTitle = title; break;
    }}
  }}
  if (targetWin) break;
}}
if (!targetWin) {{ JSON.stringify({{ nodes: [], paths: {{}}, pid: null, win_idx: null, win_title: null, truncated: false }}); }}
else {{
  const out = [];
  const paths = {{}};
  let nextId = {start_id};
  let truncated = false;
  function walk(el, depth, path) {{
    if (out.length >= maxNodes) {{ truncated = true; return; }}
    let role = "element", name = "", val = null, pos = [0, 0], sz = [0, 0], actions = [];
    try {{ role = String(el.role() || "element").replace(/^AX/, "").toLowerCase(); }} catch (e) {{}}
    try {{ name = String(el.title() || el.description() || el.name() || ""); }} catch (e) {{}}
    try {{ const v = el.value(); if (v !== null && v !== undefined && String(v).length < 200) val = String(v); }} catch (e) {{}}
    try {{ pos = el.position(); sz = el.size(); }} catch (e) {{}}
    try {{
      const actNames = el.actions.name();
      if (actNames && actNames.includes("AXPress")) actions.push("invoke");
    }} catch (e) {{}}
    if (role.includes("textfield") || role.includes("textarea") || role.includes("combobox") || role.includes("searchfield")) {{
      actions.push("set_value");
    }}
    const curId = nextId++;
    paths[String(curId)] = path;
    out.push({{ id: curId, depth, role, name, value: val, automation_id: "", rect: [pos[0]|0, pos[1]|0, sz[0]|0, sz[1]|0], states: [], actions, pid: depth === 0 ? targetPid : null }});
    if (depth < maxDepth) {{
      let kids = [];
      try {{ kids = el.uiElements(); }} catch (e) {{}}
      for (let i = 0; i < kids.length; i++) walk(kids[i], depth + 1, path.concat([i]));
    }}
  }}
  walk(targetWin, 0, []);
  JSON.stringify({{ nodes: out, paths, pid: targetPid, win_idx: targetWinIdx, win_title: targetWinTitle, truncated }});
}}
"#
        );
        let raw = Self::run_jxa(&script)?;
        let v: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({ "nodes": [], "truncated": false }));
        let nodes: Vec<Node> = serde_json::from_value(v["nodes"].clone()).unwrap_or_default();
        let truncated = v["truncated"].as_bool().unwrap_or(false);
        if let Some(max_seen) = nodes.iter().map(|n| n.id).max() {
            self.next_id = max_seen.checked_add(1).unwrap_or(1);
        }
        if no_cache {
            self.staged = Some((v, nodes.clone()));
        } else {
            self.apply_snapshot(&v, &nodes);
            self.staged = None;
        }
        Ok((nodes, truncated))
    }

    /// Make one tree result the live cache that element ids resolve against.
    fn apply_snapshot(&mut self, v: &Value, nodes: &[Node]) {
        self.tree_pid = v["pid"].as_u64().map(|x| x as u32);
        self.tree_window_index = v["win_idx"].as_u64().map(|x| x as usize);
        self.tree_window_title = v["win_title"].as_str().map(String::from);
        self.nodes.clear();
        self.node_paths.clear();
        for n in nodes {
            self.nodes.insert(n.id, n.clone());
        }
        if let Some(obj) = v["paths"].as_object() {
            for (k, arr) in obj {
                if let (Ok(id), Ok(path)) = (k.parse::<u32>(), serde_json::from_value::<Vec<usize>>(arr.clone())) {
                    self.node_paths.insert(id, path);
                }
            }
        }
    }

    /// Promote the staged `no_cache` snapshot, but only if it is the one that holds `id`.
    fn commit_staged(&mut self, id: u32) -> Result<()> {
        match self.staged.take() {
            Some((v, nodes)) if nodes.iter().any(|n| n.id == id) => {
                self.apply_snapshot(&v, &nodes);
                Ok(())
            }
            _ => bail!("staged snapshot is gone; run `tree`"),
        }
    }

    fn resolve_cg_window_id(&self, window: Option<&str>, pid: Option<u32>) -> Option<u32> {
        let win_filter = serde_json::to_string(&window.unwrap_or("")).ok()?;
        let pid_filter = pid.map(|v| v.to_string()).unwrap_or_else(|| "null".into());
        let script = format!(
            r#"
ObjC.import('CoreGraphics');
const wantTitle = {win_filter}.toLowerCase();
const wantPid = {pid_filter};
const rawRef = $.CGWindowListCopyWindowInfo($.kCGWindowListOptionOnScreenOnly | $.kCGWindowListExcludeDesktopElements, $.kCGNullWindowID);
const list = rawRef ? (ObjC.deepUnwrap(ObjC.castRefToObject(rawRef)) || []) : [];
let found = null;
for (const w of list) {{
  if ((w.kCGWindowLayer || 0) !== 0) continue;
  const wpid = w.kCGWindowOwnerPID || 0;
  if (wantPid !== null && wpid !== wantPid) continue;
  const title = String(w.kCGWindowName || w.kCGWindowOwnerName || "");
  if (!wantTitle || title.toLowerCase().includes(wantTitle)) {{
    found = w.kCGWindowNumber;
    break;
  }}
}}
found === null ? "" : String(found);
"#
        );
        Self::run_jxa(&script).ok().and_then(|s| s.trim().parse::<u32>().ok())
    }

    fn perform_ax_on_node(&self, id: u32, action_js: &str) -> Result<String> {
        let pid = self.tree_pid.context("no window selected; run `tree` first")?;
        let win_idx = self.tree_window_index.context("no window selected; run `tree` first")?;
        let path = self.node_paths.get(&id).with_context(|| format!("unknown id {id}; run `tree` first"))?;
        let node = self.nodes.get(&id).with_context(|| format!("unknown id {id}; run `tree` first"))?;
        let path_json = serde_json::to_string(path)?;
        let expected_win_title = serde_json::to_string(self.tree_window_title.as_deref().unwrap_or(""))?;
        let expected_role = serde_json::to_string(&node.role)?;
        let expected_name = serde_json::to_string(&node.name)?;
        let script = format!(
            r#"
const se = Application("System Events");
const procs = se.applicationProcesses.whose({{ unixId: {pid} }})();
if (!procs.length) throw new Error("target process no longer running");
const wins = procs[0].windows();
if ({win_idx} >= wins.length) throw new Error("target window no longer open");
let el = wins[{win_idx}];
let liveWinTitle = "";
try {{ liveWinTitle = String(el.name() || ""); }} catch (e) {{}}
if ({expected_win_title} && liveWinTitle !== {expected_win_title}) {{
  throw new Error("window order or title changed; re-run tree");
}}
for (const idx of {path_json}) {{
  const kids = el.uiElements();
  if (idx >= kids.length) throw new Error("UI element path changed; re-run tree");
  el = kids[idx];
}}
let liveRole = "element", liveName = "";
try {{ liveRole = String(el.role() || "element").replace(/^AX/, "").toLowerCase(); }} catch (e) {{}}
try {{ liveName = String(el.title() || el.description() || el.name() || ""); }} catch (e) {{}}
if (liveRole !== {expected_role} || ({expected_name} && liveName !== {expected_name})) {{
  throw new Error("UI element changed at path (expected " + {expected_role} + " " + {expected_name} + ", got " + liveRole + " " + liveName + "); re-run tree");
}}
{action_js}
"#
        );
        Self::run_jxa(&script)
    }
}

fn png_dimensions(png: &[u8]) -> (u32, u32) {
    if png.len() >= 24 && &png[0..8] == b"\x89PNG\r\n\x1a\n" {
        let w = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
        let h = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
        return (w, h);
    }
    (0, 0)
}

impl Platform for Mac {
    fn handle(&mut self, method: &str, p: &Value) -> Result<Value> {
        match method {
            "windows" => Ok(json!({ "nodes": self.list_windows()? })),
            "tree" => {
                let win = p.get("window").and_then(Value::as_str);
                let pid = p.get("pid").and_then(Value::as_u64).map(|x| x as u32);
                let depth = p.get("depth").and_then(Value::as_u64).unwrap_or(8) as u32;
                let max = p.get("max").and_then(Value::as_u64).unwrap_or(300) as usize;
                let no_cache = p.get("no_cache").and_then(Value::as_bool).unwrap_or(false);
                let (nodes, truncated) = self.tree(win, pid, depth, max, no_cache)?;
                Ok(json!({ "nodes": nodes, "truncated": truncated }))
            }
            "commit_staged" => {
                let id = p.get("id").and_then(Value::as_u64).context("missing id")? as u32;
                self.commit_staged(id)?;
                Ok(json!({ "ok": true }))
            }
            "wait" => {
                let text = p.get("text").and_then(Value::as_str).context("missing text")?.to_lowercase();
                let win = p.get("window").and_then(Value::as_str);
                let pid = p.get("pid").and_then(Value::as_u64).map(|x| x as u32);
                let timeout = Duration::from_millis(p.get("timeout_ms").and_then(Value::as_u64).unwrap_or(10_000));
                let start = Instant::now();
                loop {
                    if let Ok((nodes, _)) = self.tree(win, pid, 8, 300, true)
                        && let Some(found) = nodes.into_iter().find(|n| {
                            n.name.to_lowercase().contains(&text)
                                || n.value.as_deref().is_some_and(|v| v.to_lowercase().contains(&text))
                        })
                    {
                        // Make the returned id actionable right away.
                        self.commit_staged(found.id)?;
                        return Ok(json!({ "node": found, "elapsed_ms": start.elapsed().as_millis() as u64 }));
                    }
                    if start.elapsed() >= timeout {
                        bail!("timed out waiting for `{text}`");
                    }
                    std::thread::sleep(Duration::from_millis(300));
                }
            }
            "invoke" => {
                let id = p.get("id").and_then(Value::as_u64).context("missing id")? as u32;
                // Perform native AXPress / AX click on the resolved node. If the UI tree changed,
                // surface the error immediately instead of silently clicking stale coordinates.
                let res = self.perform_ax_on_node(
                    id,
                    r#"
try {
  el.actions.byName("AXPress").perform();
  "ax_press";
} catch (e1) {
  try {
    el.click();
    "ax_click";
  } catch (e2) {
    let pos = [0, 0], sz = [0, 0];
    try { pos = el.position(); sz = el.size(); } catch (e3) {}
    JSON.stringify({ fallback: [ (pos[0] + sz[0] / 2) | 0, (pos[1] + sz[1] / 2) | 0 ] });
  }
}
"#,
                )?;
                if let Ok(v) = serde_json::from_str::<Value>(&res)
                    && let Some(arr) = v.get("fallback").and_then(Value::as_array)
                    && arr.len() == 2
                {
                    let (x, y) = (arr[0].as_i64().unwrap_or(0) as i32, arr[1].as_i64().unwrap_or(0) as i32);
                    let script = format!(
                        r#"ObjC.import('CoreGraphics');
const p = {{x: {x}, y: {y}}};
const down = $.CGEventCreateMouseEvent(null, $.kCGEventLeftMouseDown, p, $.kCGMouseButtonLeft);
const up = $.CGEventCreateMouseEvent(null, $.kCGEventLeftMouseUp, p, $.kCGMouseButtonLeft);
$.CGEventPost($.kCGHIDEventTap, down);
$.CGEventPost($.kCGHIDEventTap, up);"#
                    );
                    Self::run_jxa(&script)?;
                    return Ok(json!({ "ok": format!("clicked live bounds ({x}, {y})") }));
                }
                Ok(json!({ "ok": format!("invoked #{id} ({res})") }))
            }
            "click" => {
                let (x, y) = if let Some(id) = p.get("id").and_then(Value::as_u64) {
                    let n = self.nodes.get(&(id as u32)).with_context(|| format!("unknown id {id}; run tree first"))?;
                    (n.rect[0] + n.rect[2] / 2, n.rect[1] + n.rect[3] / 2)
                } else {
                    (
                        p.get("x").and_then(Value::as_i64).context("missing id or x/y")? as i32,
                        p.get("y").and_then(Value::as_i64).context("missing id or x/y")? as i32,
                    )
                };
                if Command::new("cliclick").arg(format!("c:{x},{y}")).status().is_ok_and(|s| s.success()) {
                    return Ok(json!({ "ok": format!("clicked ({x}, {y})") }));
                }
                let script = format!(
                    r#"ObjC.import('CoreGraphics');
const p = {{x: {x}, y: {y}}};
const down = $.CGEventCreateMouseEvent(null, $.kCGEventLeftMouseDown, p, $.kCGMouseButtonLeft);
const up = $.CGEventCreateMouseEvent(null, $.kCGEventLeftMouseUp, p, $.kCGMouseButtonLeft);
$.CGEventPost($.kCGHIDEventTap, down);
$.CGEventPost($.kCGHIDEventTap, up);"#
                );
                Self::run_jxa(&script)?;
                Ok(json!({ "ok": format!("clicked ({x}, {y})") }))
            }
            "set_value" => {
                let id = p.get("id").and_then(Value::as_u64).context("missing id")? as u32;
                let text = p.get("value").or_else(|| p.get("text")).and_then(Value::as_str).context("missing value")?;
                let escaped = serde_json::to_string(text)?;
                let mode = self.perform_ax_on_node(
                    id,
                    &format!(
                        r#"
procs[0].frontmost = true;
try {{ el.focused = true; }} catch (e) {{}}
try {{
  el.value = {escaped};
  "ax_value";
}} catch (e) {{
  el.click();
  se.keystroke("a", {{ using: "command down" }});
  se.keystroke({escaped});
  "keystroke_fallback";
}}
"#
                    ),
                )?;
                Ok(json!({ "ok": format!("set_value #{id} ({mode})") }))
            }
            "type" => {
                let text = p.get("text").or_else(|| p.get("value")).and_then(Value::as_str).context("missing text")?;
                let escaped = serde_json::to_string(text)?;
                if let Some(id) = p.get("id").and_then(Value::as_u64) {
                    self.perform_ax_on_node(
                        id as u32,
                        "procs[0].frontmost = true; try { el.focused = true; } catch (e) { el.click(); }",
                    )?;
                }
                Self::run_jxa(&format!(r#"Application("System Events").keystroke({escaped});"#))?;
                Ok(json!({ "ok": "typed" }))
            }
            "key" => {
                let keys = p.get("keys").and_then(Value::as_str).context("missing keys")?.to_lowercase();
                let code = match keys.as_str() {
                    "enter" | "return" => 36,
                    "escape" | "esc" => 53,
                    "tab" => 48,
                    "space" => 49,
                    "backspace" | "delete" => 51,
                    "up" => 126,
                    "down" => 125,
                    "left" => 123,
                    "right" => 124,
                    _ => bail!("unsupported key `{keys}` on macOS"),
                };
                Self::run_jxa(&format!(r#"Application("System Events").keyCode({code});"#))?;
                Ok(json!({ "ok": format!("key {keys}") }))
            }
            "shot" => {
                let tmp = std::env::temp_dir().join(format!("playdesk-shot-{}.png", std::process::id()));
                let out_path = p.get("path").and_then(Value::as_str).map(std::path::PathBuf::from).unwrap_or_else(|| tmp.clone());
                let mut cmd = Command::new("screencapture");
                cmd.arg("-x");
                if let Some(id) = p.get("id").and_then(Value::as_u64) {
                    let n = self.nodes.get(&(id as u32)).with_context(|| format!("unknown id {id}; run tree first"))?;
                    cmd.args(["-R", &format!("{},{},{},{}", n.rect[0], n.rect[1], n.rect[2], n.rect[3])]);
                } else {
                    let win = p.get("window").and_then(Value::as_str);
                    let pid = p.get("pid").and_then(Value::as_u64).map(|x| x as u32);
                    if win.is_some() || pid.is_some() {
                        if let Some(wid) = self.resolve_cg_window_id(win, pid) {
                            cmd.args(["-l", &wid.to_string()]);
                        } else {
                            // Fall back to window bounds from Accessibility rather than silently capturing full screen
                            let want = win.map(str::to_lowercase);
                            let matched = self.list_windows()?.into_iter().find(|w| {
                                pid.is_none_or(|p_id| w.pid == Some(p_id))
                                    && want.as_ref().is_none_or(|t| w.name.to_lowercase().contains(t))
                            });
                            let Some(w) = matched else {
                                bail!("target window not found for screenshot");
                            };
                            cmd.args(["-R", &format!("{},{},{},{}", w.rect[0], w.rect[1], w.rect[2], w.rect[3])]);
                        }
                    }
                }
                cmd.arg(&out_path);
                let st = cmd.status().context("run screencapture")?;
                if !st.success() {
                    bail!("screencapture failed (grant Screen Recording permission in System Settings)");
                }
                let png = std::fs::read(&out_path)?;
                let (width, height) = png_dimensions(&png);
                if p.get("path").is_some() {
                    Ok(json!({ "path": out_path, "width": width, "height": height, "bytes": png.len() }))
                } else {
                    let _ = std::fs::remove_file(&out_path);
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
                    Ok(json!({ "png_base64": b64, "width": width, "height": height, "bytes": png.len() }))
                }
            }
            "launch" => {
                let cmd = p.get("cmd").and_then(Value::as_str).context("missing cmd")?;
                let args: Vec<String> = p
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                    .unwrap_or_default();
                let child = Command::new(cmd)
                    .args(&args)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .with_context(|| format!("start {cmd}"))?;
                Ok(json!({ "pid": child.id() }))
            }
            "kill" => {
                let pid = p.get("pid").and_then(Value::as_u64).context("missing pid")?;
                let ok = Command::new("kill").arg(pid.to_string()).status()?.success();
                Ok(json!({ "ok": ok }))
            }
            "proc" => {
                let pid = p.get("pid").and_then(Value::as_u64).context("missing pid")?;
                let out = Command::new("ps")
                    .args(["-o", "pcpu=,rss=", "-p", &pid.to_string()])
                    .output()?;
                let line = String::from_utf8_lossy(&out.stdout);
                let mut parts = line.split_whitespace();
                let cpu: f64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0.0);
                let rss_kb: f64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0.0);
                Ok(json!({
                    "pid": pid,
                    "processes": [{ "pid": pid, "name": "macos" }],
                    "cpu_percent": cpu,
                    "working_set_mb": (rss_kb / 1024.0 * 10.0).round() / 10.0,
                    "private_mb": Value::Null,
                    "gpu_engines_percent": {},
                    "gpu_dedicated_mb": Value::Null,
                    "gpu_shared_mb": Value::Null,
                }))
            }
            "gpu" => {
                let out = Command::new("system_profiler").args(["SPDisplaysDataType", "-json"]).output()?;
                let raw = String::from_utf8_lossy(&out.stdout);
                let v: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
                Ok(json!({ "adapters": v["SPDisplaysDataType"] }))
            }
            _ => bail!("`{method}` is not supported on macOS"),
        }
    }
}
