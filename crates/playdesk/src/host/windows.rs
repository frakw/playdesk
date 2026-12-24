//! Windows host: UI Automation for the tree and semantic actions, SendInput as a fallback,
//! PrintWindow for captures, PDH / DXGI for process and GPU numbers.

use super::Platform;
use crate::proto::Node;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use uiautomation::UIAutomation;
use uiautomation::UIElement;
use uiautomation::UITreeWalker;
use uiautomation::core::UICacheRequest;
use uiautomation::types::{TreeScope, UIProperty};
use uiautomation::patterns::{UIExpandCollapsePattern, UIInvokePattern, UIScrollItemPattern, UISelectionItemPattern, UITogglePattern, UIValuePattern};

/// Everything `node_cached` reads
const CACHED: &[UIProperty] = &[
    UIProperty::Name,
    UIProperty::AutomationId,
    UIProperty::ControlType,
    UIProperty::BoundingRectangle,
    UIProperty::ProcessId,
    UIProperty::IsEnabled,
    UIProperty::HasKeyboardFocus,
    UIProperty::IsOffscreen,
    UIProperty::IsInvokePatternAvailable,
    UIProperty::IsValuePatternAvailable,
    UIProperty::ValueValue,
    UIProperty::ValueIsReadOnly,
    UIProperty::IsTogglePatternAvailable,
    UIProperty::ToggleToggleState,
    UIProperty::IsExpandCollapsePatternAvailable,
    UIProperty::IsSelectionItemPatternAvailable,
    UIProperty::SelectionItemIsSelected,
    UIProperty::IsScrollItemPatternAvailable,
];

mod capture;
mod input;
mod perf;

pub struct Win {
    uia: UIAutomation,
    walker: UITreeWalker,
    /// Fetches an element's children with every property `node` needs in one cross-process
    /// call; `None` if the request could not be built, in which case the walker is used
    kids_request: Option<UICacheRequest>,
    /// Elements from the last `tree` / `windows` call, by id
    cache: HashMap<u32, UIElement>,
    /// Monotonic element ID counter so stale IDs from older trees are never reused
    next_id: u32,
    /// Snapshot of the last `no_cache` tree, promoted to `cache` by `commit_staged`
    staged: Option<HashMap<u32, UIElement>>,
}

impl Win {
    pub fn new() -> Result<Self> {
        let uia = UIAutomation::new().map_err(|e| anyhow!("UI Automation: {e}"))?;
        let walker = uia.get_control_view_walker().map_err(|e| anyhow!("{e}"))?;
        let kids_request = Self::children_request(&uia).ok();
        Ok(Win { uia, walker, kids_request, cache: HashMap::new(), next_id: 1, staged: None })
    }

    /// A cache request for the control-view children of an element, with the properties in `CACHED`
    fn children_request(uia: &UIAutomation) -> uiautomation::Result<UICacheRequest> {
        let req = uia.create_cache_request()?;
        for prop in CACHED {
            req.add_property(*prop)?;
        }
        req.set_tree_filter(uia.get_control_view_condition()?)?;
        req.set_tree_scope(TreeScope::Children)?;
        Ok(req)
    }

    /// Children of `e` in the control view. The bool says whether they carry cached properties
    /// (one call for all of them) or came from the walker (one call per child, properties live).
    fn children(&self, e: &UIElement) -> (Vec<UIElement>, bool) {
        if let Some(req) = &self.kids_request
            && let Ok(kids) = e.build_updated_cache(req).and_then(|c| c.get_cached_children())
        {
            return (kids, true);
        }
        let mut kids = Vec::new();
        let mut cur = self.walker.get_first_child(e).ok();
        while let Some(k) = cur {
            cur = self.walker.get_next_sibling(&k).ok();
            kids.push(k);
        }
        (kids, false)
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).unwrap_or(1);
        id
    }

    fn el(&self, params: &Value) -> Result<&UIElement> {
        let id = params.get("id").and_then(Value::as_u64).context("missing id")? as u32;
        self.cache.get(&id).with_context(|| format!("no element {id} (run `tree` again; ids last until the next tree)"))
    }

    fn top_windows_cached(&self) -> Result<(Vec<UIElement>, bool)> {
        let root = self.uia.get_root_element().map_err(|e| anyhow!("{e}"))?;
        Ok(self.children(&root))
    }

    fn find_window(&self, params: &Value) -> Result<UIElement> {
        let title = params.get("window").and_then(Value::as_str).map(str::to_lowercase);
        let pid = params.get("pid").and_then(Value::as_u64).map(|p| p as u32);
        if title.is_none() && pid.is_none() {
            bail!("give a window title (part of it) or a pid");
        }
        let (windows, cached) = self.top_windows_cached()?;
        for w in windows {
            let (name, wpid) = if cached {
                (w.get_cached_name(), w.get_cached_process_id().ok().map(|p| p as u32))
            } else {
                (w.get_name(), w.get_process_id().ok())
            };
            let name = name.unwrap_or_default().to_lowercase();
            if title.as_ref().is_none_or(|t| name.contains(t)) && pid.is_none_or(|p| wpid == Some(p)) {
                return Ok(w);
            }
        }
        bail!("no matching window (try `playdesk windows`)")
    }

    fn node(&self, e: &UIElement, id: u32, depth: u16) -> Node {
        let r = e.get_bounding_rectangle().ok();
        let rect = r.map(|r| [r.get_left(), r.get_top(), r.get_width(), r.get_height()]).unwrap_or_default();
        let mut states = Vec::new();
        if e.is_enabled().map(|b| !b).unwrap_or(false) {
            states.push("disabled".into());
        }
        if e.has_keyboard_focus().unwrap_or(false) {
            states.push("focused".into());
        }
        if e.is_offscreen().unwrap_or(false) {
            states.push("offscreen".into());
        }
        let mut actions = Vec::new();
        let mut value = None;
        if e.get_pattern::<UIInvokePattern>().is_ok() {
            actions.push("invoke".into());
        }
        if let Ok(p) = e.get_pattern::<UIValuePattern>() {
            actions.push("set_value".into());
            value = p.get_value().ok();
            if p.is_readonly().unwrap_or(false) {
                states.push("readonly".into());
            }
        }
        if let Ok(p) = e.get_pattern::<UITogglePattern>() {
            actions.push("toggle".into());
            if let Ok(s) = p.get_toggle_state() {
                states.push(format!("{s:?}").to_lowercase());
            }
        }
        if e.get_pattern::<UIExpandCollapsePattern>().is_ok() {
            actions.push("expand".into());
        }
        if let Ok(p) = e.get_pattern::<UISelectionItemPattern>() {
            actions.push("select".into());
            if p.is_selected().unwrap_or(false) {
                states.push("selected".into());
            }
        }
        if e.get_pattern::<UIScrollItemPattern>().is_ok() {
            actions.push("scroll_into_view".into());
        }
        let role = e
            .get_control_type()
            .map(|t| format!("{t:?}").to_lowercase())
            .unwrap_or_else(|_| "unknown".into());
        Node {
            id,
            depth,
            role,
            name: e.get_name().unwrap_or_default(),
            value,
            automation_id: e.get_automation_id().unwrap_or_default(),
            rect,
            states,
            actions,
            pid: if depth == 0 { e.get_process_id().ok() } else { None },
        }
    }

    /// `node`, read from the properties cached by `children_request` instead of one call each
    fn node_cached(&self, e: &UIElement, id: u32, depth: u16) -> Node {
        let flag = |p: UIProperty| e.get_cached_property_value(p).ok().and_then(|v| TryInto::<bool>::try_into(v).ok()).unwrap_or(false);
        let rect = e
            .get_cached_bounding_rectangle()
            .map(|r| [r.get_left(), r.get_top(), r.get_width(), r.get_height()])
            .unwrap_or_default();
        let mut states = Vec::new();
        if e.is_cached_enabled().map(|b| !b).unwrap_or(false) {
            states.push("disabled".into());
        }
        if e.has_cached_keyboard_focus().unwrap_or(false) {
            states.push("focused".into());
        }
        if e.is_cached_offscreen().unwrap_or(false) {
            states.push("offscreen".into());
        }
        let mut actions = Vec::new();
        let mut value = None;
        if flag(UIProperty::IsInvokePatternAvailable) {
            actions.push("invoke".into());
        }
        if flag(UIProperty::IsValuePatternAvailable) {
            actions.push("set_value".into());
            value = e.get_cached_property_value(UIProperty::ValueValue).ok().and_then(|v| TryInto::<String>::try_into(v).ok());
            if flag(UIProperty::ValueIsReadOnly) {
                states.push("readonly".into());
            }
        }
        if flag(UIProperty::IsTogglePatternAvailable) {
            actions.push("toggle".into());
            let state = e.get_cached_property_value(UIProperty::ToggleToggleState).ok().and_then(|v| TryInto::<i32>::try_into(v).ok());
            match state {
                Some(0) => states.push("off".into()),
                Some(1) => states.push("on".into()),
                Some(2) => states.push("indeterminate".into()),
                _ => {}
            }
        }
        if flag(UIProperty::IsExpandCollapsePatternAvailable) {
            actions.push("expand".into());
        }
        if flag(UIProperty::IsSelectionItemPatternAvailable) {
            actions.push("select".into());
            if flag(UIProperty::SelectionItemIsSelected) {
                states.push("selected".into());
            }
        }
        if flag(UIProperty::IsScrollItemPatternAvailable) {
            actions.push("scroll_into_view".into());
        }
        let role = e
            .get_cached_control_type()
            .map(|t| format!("{t:?}").to_lowercase())
            .unwrap_or_else(|_| "unknown".into());
        Node {
            id,
            depth,
            role,
            name: e.get_cached_name().unwrap_or_default(),
            value,
            automation_id: e.get_cached_automation_id().unwrap_or_default(),
            rect,
            states,
            actions,
            pid: if depth == 0 { e.get_cached_process_id().ok().map(|p| p as u32) } else { None },
        }
    }

    fn tree(&mut self, params: &Value) -> Result<Value> {
        let win = self.find_window(params)?;
        let max_depth = params.get("depth").and_then(Value::as_u64).unwrap_or(14) as u16;
        let max_nodes = params.get("max").and_then(Value::as_u64).unwrap_or(400) as usize;
        let all = params.get("all").and_then(Value::as_bool).unwrap_or(false);
        let no_cache = params.get("no_cache").and_then(Value::as_bool).unwrap_or(false);
        let mut cache = HashMap::new();
        let mut nodes = Vec::new();
        // The window itself is read live; everything below it arrives with its properties
        // already cached, one cross-process call per parent instead of about fifteen per element.
        let mut stack = vec![(win, 0u16, false)];
        let mut truncated = false;
        while let Some((e, depth, cached)) = stack.pop() {
            if nodes.len() >= max_nodes {
                truncated = true;
                break;
            }
            let offscreen = if cached { e.is_cached_offscreen() } else { e.is_offscreen() };
            if !all && depth > 0 && offscreen.unwrap_or(false) {
                continue;
            }
            let id = self.alloc_id();
            nodes.push(if cached { self.node_cached(&e, id, depth) } else { self.node(&e, id, depth) });
            if depth < max_depth {
                let (kids, kids_cached) = self.children(&e);
                for k in kids.into_iter().rev() {
                    stack.push((k, depth + 1, kids_cached));
                }
            }
            cache.insert(id, e);
        }
        if no_cache {
            self.staged = Some(cache);
        } else {
            self.cache = cache;
            self.staged = None;
        }
        Ok(json!({ "nodes": nodes, "truncated": truncated }))
    }

    fn windows(&mut self) -> Result<Value> {
        self.cache.clear();
        let mut out = Vec::new();
        let (windows, cached) = self.top_windows_cached()?;
        for w in windows {
            let id = self.alloc_id();
            let mut n = if cached { self.node_cached(&w, id, 0) } else { self.node(&w, id, 0) };
            n.actions.clear();
            out.push(n);
            self.cache.insert(id, w);
        }
        Ok(json!({ "nodes": out }))
    }

    fn wait(&mut self, params: &Value) -> Result<Value> {
        let text = params.get("text").and_then(Value::as_str).context("missing text")?.to_lowercase();
        let timeout = Duration::from_millis(params.get("timeout_ms").and_then(Value::as_u64).unwrap_or(10_000));
        let start = Instant::now();
        loop {
            if let Ok(t) = self.tree(params) {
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
}

fn center(e: &UIElement) -> Result<(i32, i32)> {
    let r = e.get_bounding_rectangle().map_err(|e| anyhow!("{e}"))?;
    Ok((r.get_left() + r.get_width() / 2, r.get_top() + r.get_height() / 2))
}

impl Platform for Win {
    fn handle(&mut self, method: &str, p: &Value) -> Result<Value> {
        let done = |what: &str| Ok(json!({ "ok": what }));
        match method {
            "windows" => self.windows(),
            "tree" => self.tree(p),
            "commit_staged" => {
                let id = p.get("id").and_then(Value::as_u64).context("missing id")? as u32;
                match self.staged.take() {
                    Some(cache) if cache.contains_key(&id) => {
                        self.cache = cache;
                        Ok(json!({ "ok": true }))
                    }
                    _ => bail!("staged snapshot is gone; run `tree`"),
                }
            }
            "wait" => self.wait(p),
            "invoke" => {
                self.el(p)?.get_pattern::<UIInvokePattern>().map_err(|_| anyhow!("element has no invoke action; try `click`"))?.invoke().map_err(|e| anyhow!("{e}"))?;
                done("invoked")
            }
            "set_value" => {
                let v = p.get("value").and_then(Value::as_str).context("missing value")?;
                self.el(p)?.get_pattern::<UIValuePattern>().map_err(|_| anyhow!("element has no value"))?.set_value(v).map_err(|e| anyhow!("{e}"))?;
                done("value set")
            }
            "toggle" => {
                self.el(p)?.get_pattern::<UITogglePattern>().map_err(|_| anyhow!("element is not toggleable"))?.toggle().map_err(|e| anyhow!("{e}"))?;
                done("toggled")
            }
            "expand" => {
                let pat = self.el(p)?.get_pattern::<UIExpandCollapsePattern>().map_err(|_| anyhow!("element cannot expand"))?;
                if p.get("collapse").and_then(Value::as_bool).unwrap_or(false) {
                    pat.collapse().map_err(|e| anyhow!("{e}"))?;
                } else {
                    pat.expand().map_err(|e| anyhow!("{e}"))?;
                }
                done("done")
            }
            "select" => {
                self.el(p)?.get_pattern::<UISelectionItemPattern>().map_err(|_| anyhow!("element is not selectable"))?.select().map_err(|e| anyhow!("{e}"))?;
                done("selected")
            }
            "scroll_into_view" => {
                self.el(p)?.get_pattern::<UIScrollItemPattern>().map_err(|_| anyhow!("element cannot scroll into view"))?.scroll_into_view().map_err(|e| anyhow!("{e}"))?;
                done("scrolled")
            }
            "focus" => {
                self.el(p)?.set_focus().map_err(|e| anyhow!("{e}"))?;
                done("focused")
            }
            "click" => {
                let (x, y) = match (p.get("x").and_then(Value::as_i64), p.get("y").and_then(Value::as_i64)) {
                    (Some(x), Some(y)) => (x as i32, y as i32),
                    _ => center(self.el(p)?)?,
                };
                let ms = input::click(x, y, p.get("button").and_then(Value::as_str).unwrap_or("left"))?;
                Ok(json!({ "ok": "clicked", "x": x, "y": y, "inject_ms": ms }))
            }
            "type" => {
                let t = p.get("text").and_then(Value::as_str).context("missing text")?;
                if p.get("id").is_some() {
                    self.el(p)?.set_focus().map_err(|e| anyhow!("{e}"))?;
                }
                input::type_text(t)?;
                done("typed")
            }
            "key" => {
                input::key_combo(p.get("keys").and_then(Value::as_str).context("missing keys")?)?;
                done("sent")
            }
            "shot" => {
                let path = p.get("path").and_then(Value::as_str).map(String::from).unwrap_or_else(|| {
                    std::env::temp_dir().join(format!("playdesk-{}.png", std::process::id())).to_string_lossy().into_owned()
                });
                let (win, crop) = if p.get("id").is_some() {
                    let e = self.el(p)?;
                    let r = e.get_bounding_rectangle().map_err(|e| anyhow!("{e}"))?;
                    (self.window_of(e)?, Some([r.get_left(), r.get_top(), r.get_width(), r.get_height()]))
                } else {
                    (self.find_window(p)?, None)
                };
                let hwnd = win.get_native_window_handle().map_err(|e| anyhow!("{e}"))?;
                let (w, h) = capture::window_png(hwnd.into(), crop, &path)?;
                if p.get("inline").and_then(Value::as_bool).unwrap_or(false) {
                    let bytes = std::fs::read(&path)?;
                    let _ = std::fs::remove_file(&path);
                    use base64::Engine;
                    return Ok(json!({ "png_base64": base64::engine::general_purpose::STANDARD.encode(bytes), "width": w, "height": h }));
                }
                Ok(json!({ "path": path, "width": w, "height": h }))
            }
            "launch" => {
                let cmd = p.get("cmd").and_then(Value::as_str).context("missing cmd")?;
                let args: Vec<String> = p.get("args").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
                let t = Instant::now();
                // The host has no console (see host::run), so children cannot inherit stdio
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
                let st = std::process::Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).stdin(std::process::Stdio::null()).output()?;
                Ok(json!({ "ok": st.status.success() }))
            }
            "proc" => perf::process(p.get("pid").and_then(Value::as_u64).context("missing pid")? as u32, p.get("sample_ms").and_then(Value::as_u64).unwrap_or(1000)),
            "gpu" => perf::adapters(),
            _ => bail!("unknown method `{method}`"),
        }
    }
}

impl Win {
    /// The top-level window an element belongs to
    fn window_of(&self, e: &UIElement) -> Result<UIElement> {
        let root = self.uia.get_root_element().map_err(|e| anyhow!("{e}"))?;
        let mut cur = e.clone();
        loop {
            let parent = self.walker.get_parent(&cur).map_err(|e| anyhow!("{e}"))?;
            if self.uia.compare_elements(&parent, &root).unwrap_or(false) {
                return Ok(cur);
            }
            cur = parent;
        }
    }
}
