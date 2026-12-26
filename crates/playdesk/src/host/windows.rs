//! Windows host: UI Automation for the tree and semantic actions, SendInput as a fallback,
//! PrintWindow for captures, PDH / DXGI for process and GPU numbers.

use super::{BARE_WINDOW, MINIMIZED, Platform, Recent, Written, no_window, pick_window, stale, until};
use crate::proto::Node;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use ::windows::Win32::Foundation::HWND;
use ::windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use ::windows::Win32::UI::Accessibility::{CUIAutomation8, IUIAutomation, IUIAutomation2};
use ::windows::core::Interface;
use uiautomation::UIAutomation;
use uiautomation::UIElement;
use uiautomation::UITreeWalker;
use uiautomation::core::UICacheRequest;
use uiautomation::types::{ExpandCollapseState, TreeScope, UIProperty};
use uiautomation::patterns::{UIExpandCollapsePattern, UIInvokePattern, UIScrollItemPattern, UISelectionItemPattern, UITogglePattern, UIValuePattern};

/// Everything `node_cached` reads
const CACHED: &[UIProperty] = &[
    UIProperty::Name,
    UIProperty::AutomationId,
    UIProperty::ControlType,
    UIProperty::BoundingRectangle,
    UIProperty::ProcessId,
    UIProperty::NativeWindowHandle,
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
    /// Elements of the last few `tree` / `windows` calls
    recent: Recent<Snapshot>,
    /// Monotonic element ID counter so stale IDs from older trees are never reused
    next_id: u32,
    /// Snapshot of the last `no_cache` tree, promoted to `recent` by `commit_staged`
    staged: Option<Snapshot>,
    /// By window handle, the ids of elements read while that window was minimized
    /// (see `forget_minimized`)
    while_minimized: HashMap<isize, Vec<u32>>,
    /// Windows that had time to draw, with their process (see `let_new_windows_draw`)
    seen: RefCell<HashMap<isize, u32>>,
}

/// Elements of one tree walk, by id, with what they were at the time
type Snapshot = HashMap<u32, (UIElement, Node)>;

/// How long the first window of an application gets to draw before it is read. A small GPUI
/// app that was read as it started came out whole in 0 of 5 starts with 150 ms, 4 of 7 with 300,
/// 6 of 7 with 600, and 7 of 7 with a second.
const NEW_APP: Duration = Duration::from_secs(1);
/// The same for its other windows, which open faster
const NEW_WINDOW: Duration = Duration::from_millis(300);

/// UIA_E_TIMEOUT: the application did not answer in time
const TIMED_OUT: i32 = 0x8013_1505_u32 as i32;

fn e(err: uiautomation::Error) -> anyhow::Error {
    if err.code() == TIMED_OUT { anyhow!("the application did not answer in time (it may be busy); re-run `tree` to see whether this took effect") } else { anyhow!("{err}") }
}

/// The same UI Automation, but one that gives up on applications that do not answer. The plain
/// one waits for a hanging application as long as that takes, and every other request with it.
fn impatient() -> ::windows::core::Result<UIAutomation> {
    // SAFETY: COM was initialized on this thread by `UIAutomation::new`
    unsafe {
        let uia: IUIAutomation2 = CoCreateInstance(&CUIAutomation8, None, CLSCTX_ALL)?;
        uia.SetConnectionTimeout(2000)?;
        uia.SetTransactionTimeout(5000)?;
        Ok(UIAutomation::from(uia.cast::<IUIAutomation>()?))
    }
}

impl Win {
    pub fn new() -> Result<Self> {
        let uia = UIAutomation::new().map_err(|e| anyhow!("UI Automation: {e}"))?;
        let uia = impatient().unwrap_or(uia);
        let walker = uia.get_control_view_walker().map_err(|e| anyhow!("{e}"))?;
        let kids_request = Self::children_request(&uia).ok();
        // These have long been open
        let seen = input::framed_windows().into_iter().collect();
        Ok(Win { uia, walker, kids_request, recent: Recent::new(), next_id: 1, staged: None, while_minimized: HashMap::new(), seen: RefCell::new(seen) })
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
    /// Fails only if the application does not answer.
    fn children(&self, e: &UIElement) -> Result<(Vec<UIElement>, bool)> {
        if let Some(req) = &self.kids_request {
            match e.build_updated_cache(req).and_then(|c| c.get_cached_children()) {
                Ok(kids) => return Ok((kids, true)),
                Err(err) if err.code() == TIMED_OUT => bail!("the application is not responding"),
                Err(_) => {}
            }
        }
        let mut kids = Vec::new();
        let mut cur = self.walker.get_first_child(e).ok();
        while let Some(k) = cur {
            cur = self.walker.get_next_sibling(&k).ok();
            kids.push(k);
        }
        Ok((kids, false))
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).unwrap_or(1);
        id
    }

    fn remember_minimized(&mut self, hwnd: isize, ids: impl Iterator<Item = u32>) {
        let mut all = self.while_minimized.remove(&hwnd).unwrap_or_default();
        all.retain(|id| self.recent.find(|snap| snap.get(id)).is_some());
        all.extend(ids);
        self.while_minimized.insert(hwnd, all);
    }

    /// Let go of the elements read while a window was minimized. If that was the first
    /// anyone read of an AccessKit window, UI Automation keeps answering with its
    /// title bar only, also after it is restored, for as long as this process holds any of them.
    fn forget_minimized(&mut self, hwnd: isize) {
        let ids = self.while_minimized.remove(&hwnd).unwrap_or_default();
        for snap in self.recent.iter_mut().chain(&mut self.staged) {
            ids.iter().for_each(|id| drop(snap.remove(id)));
        }
    }

    fn el(&self, params: &Value) -> Result<(u32, &UIElement, &Node)> {
        let id = params.get("id").and_then(Value::as_u64).context("missing id")? as u32;
        let ((el, node), newest) = self.recent.find(|snap| snap.get(&id)).with_context(|| format!("no element {id}; run `tree` first"))?;
        // Lists reuse their rows, so an element from an older tree may stand for something else now
        if !newest && node.depth > 0 {
            let role = el.get_control_type().map(|t| format!("{t:?}").to_lowercase()).unwrap_or_default();
            if role != node.role || el.get_name().unwrap_or_default() != node.name {
                return Err(stale(id, &format!("{} {:?}", node.role, node.name)));
            }
        }
        Ok((id, el, node))
    }

    /// Bring a window to the front. Synthetic keys go to whatever is there.
    fn bring_forward(&self, win: &UIElement) -> Result<()> {
        let hwnd = win.get_native_window_handle().map_err(e)?.into();
        if !input::bring_forward(hwnd) {
            bail!("could not bring the window to the front, so no input was sent");
        }
        Ok(())
    }

    /// Bring the window named in the request, if there is one, to the front, ready for keys
    fn aim_keys(&self, p: &Value) -> Result<()> {
        if p.get("window").is_none() && p.get("pid").is_none() {
            return Ok(());
        }
        self.bring_forward(&self.find_window(p).context("no keys were sent")?)
    }

    /// Give an element the keyboard focus, and check that it or something inside it has it
    fn focus(&self, id: u32, el: &UIElement) -> Result<()> {
        self.bring_forward(&self.window_of(el)?)?;
        let asked = el.set_focus();
        let focused = || {
            if el.has_keyboard_focus().unwrap_or(false) {
                return Some(());
            }
            let mut cur = self.uia.get_focused_element().ok()?;
            for _ in 0..16 {
                if self.uia.compare_elements(&cur, el).unwrap_or(false) {
                    return Some(());
                }
                cur = self.walker.get_parent(&cur).ok()?;
            }
            None
        };
        if until(Duration::from_millis(500), focused).is_none() {
            asked.map_err(e)?;
            bail!("element #{id} did not take the keyboard focus");
        }
        Ok(())
    }

    fn set_value(&self, p: &Value) -> Result<Value> {
        let v = p.get("value").and_then(Value::as_str).context("missing value")?;
        let (id, el, node) = self.el(p)?;
        let Ok(pat) = el.get_pattern::<UIValuePattern>() else {
            bail!("element #{id} is a {}, which has no text to set; to choose from a list, `expand` it and `select` the item", node.role);
        };
        if pat.is_readonly().unwrap_or(false) {
            bail!("element #{id} is read-only");
        }
        // A password field does not say what it holds
        let secure = el.is_password().unwrap_or(false);
        let read = || if secure { None } else { pat.get_value().ok() };
        let before = read();
        let result = |limit: u64| {
            let judge = || Written::judge(v, before.as_deref(), read().as_deref());
            until(Duration::from_millis(limit), || Some(judge()).filter(|w| secure || *w == Written::Yes)).unwrap_or_else(judge)
        };
        if pat.set_value(v).is_ok() {
            let written = result(500);
            if !matches!(written, Written::Unchanged) {
                return written.reply(id);
            }
        }
        // Type over it, as a person would
        self.focus(id, el)?;
        input::key_combo("ctrl+a")?;
        if v.is_empty() { input::key_combo("backspace")? } else { input::type_text(v)? }
        result(1500).reply(id)
    }

    fn type_text(&self, p: &Value, text: &str) -> Result<Value> {
        let (id, el, _) = self.el(p)?;
        self.focus(id, el)?;
        let read = || el.get_pattern::<UIValuePattern>().ok().filter(|v| !v.is_readonly().unwrap_or(true)).and_then(|v| v.get_value().ok());
        let before = read();
        input::type_text(text)?;
        // A newline may submit and clear the field, so an unchanged value proves nothing then
        if before.is_some() && !text.is_empty() && !text.contains('\n') && !el.is_password().unwrap_or(false) {
            until(Duration::from_millis(1500), || (read() != before).then_some(())).with_context(|| format!("typed, but the text of #{id} did not change"))?;
        }
        Ok(json!({ "ok": "typed" }))
    }

    fn toggle(&self, p: &Value) -> Result<Value> {
        let (id, el, _) = self.el(p)?;
        let pat = el.get_pattern::<UITogglePattern>().map_err(|_| anyhow!("element is not toggleable"))?;
        let read = || pat.get_toggle_state().ok().map(|s| format!("{s:?}").to_lowercase());
        let before = read();
        pat.toggle().map_err(e)?;
        match (until(Duration::from_secs(1), || read().filter(|s| Some(s) != before.as_ref())), before) {
            (Some(now), _) => Ok(json!({ "ok": format!("toggled #{id} {now}") })),
            (None, Some(before)) if read().is_some() => {
                bail!("toggled #{id}, but it still reads {before}; re-run `tree` to see what the application did")
            }
            _ => Ok(json!({ "ok": format!("toggled #{id}, whose state cannot be read back"), "verified": false })),
        }
    }

    fn expand(&self, p: &Value) -> Result<Value> {
        let (id, el, _) = self.el(p)?;
        let pat = el.get_pattern::<UIExpandCollapsePattern>().map_err(|_| anyhow!("element cannot expand"))?;
        let open = p.get("collapse").and_then(Value::as_bool) != Some(true);
        let word = if open { "expanded" } else { "collapsed" };
        let shows = || pat.get_state().ok().map(|s| !matches!(s, ExpandCollapseState::Collapsed | ExpandCollapseState::LeafNode));
        if open { pat.expand() } else { pat.collapse() }.map_err(e)?;
        until(Duration::from_secs(1), || shows().filter(|s| *s == open)).with_context(|| format!("element #{id} could not be {word}"))?;
        Ok(json!({ "ok": format!("#{id} {word}") }))
    }

    fn scroll_into_view(&self, p: &Value) -> Result<Value> {
        let (id, el, _) = self.el(p)?;
        let shows = || el.is_offscreen().ok().filter(|off| !off);
        let Ok(pat) = el.get_pattern::<UIScrollItemPattern>() else {
            bail!("element #{id} cannot be scrolled to; the application does not support it");
        };
        let asked = pat.scroll_into_view();
        if until(Duration::from_secs(1), shows).is_none() {
            asked.map_err(e)?;
            bail!("asked to scroll to #{id}, but it is still out of view");
        }
        Ok(json!({ "ok": format!("#{id} is in view") }))
    }

    /// Wait a moment if a window has just appeared. UI Automation asks every window it lists for
    /// its contents, and a GPUI window asked before it has drawn answers with its title bar only,
    /// for as long as this process runs. Nothing tells from outside when it has drawn.
    fn let_new_windows_draw(&self) {
        let mut seen = self.seen.borrow_mut();
        // Again, because another window may have opened meanwhile
        for _ in 0..3 {
            let now: HashMap<isize, u32> = input::framed_windows().into_iter().collect();
            let new = now.iter().filter(|(w, _)| !seen.contains_key(w));
            let wait = new.map(|(_, pid)| if seen.values().any(|p| p == pid) { NEW_WINDOW } else { NEW_APP }).max();
            *seen = now;
            match wait {
                Some(t) => std::thread::sleep(t),
                None => break,
            }
        }
    }

    fn top_windows_cached(&self) -> Result<(Vec<UIElement>, bool)> {
        self.let_new_windows_draw();
        let root = self.uia.get_root_element().map_err(|e| anyhow!("{e}"))?;
        self.children(&root)
    }

    fn find_window(&self, params: &Value) -> Result<UIElement> {
        let title = params.get("window").and_then(Value::as_str);
        let pid = params.get("pid").and_then(Value::as_u64).map(|p| p as u32);
        if title.is_none() && pid.is_none() {
            bail!("give a window title (part of it) or a pid");
        }
        let (windows, cached) = self.top_windows_cached()?;
        let mut named = Vec::new();
        for w in windows {
            let (name, wpid) = if cached {
                (w.get_cached_name(), w.get_cached_process_id().ok().map(|p| p as u32))
            } else {
                (w.get_name(), w.get_process_id().ok())
            };
            if pid.is_none_or(|p| wpid == Some(p)) {
                named.push((w, name.unwrap_or_default()));
            }
        }
        // A hanging application does not even tell its windows' names
        pick_window(named, title.unwrap_or("")).ok_or_else(|| no_window(input::hung_apps()))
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
        let hwnd: isize = win.get_native_window_handle().map(Into::into).unwrap_or_default();
        let minimized = input::minimized(HWND(hwnd as *mut _));
        let mut snap = Snapshot::new();
        let mut nodes = Vec::new();
        let mut hidden = 0;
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
                hidden += 1;
                continue;
            }
            let id = self.alloc_id();
            let node = if cached { self.node_cached(&e, id, depth) } else { self.node(&e, id, depth) };
            nodes.push(node.clone());
            if depth < max_depth {
                let (kids, kids_cached) = self.children(&e)?;
                for k in kids.into_iter().rev() {
                    stack.push((k, depth + 1, kids_cached));
                }
            }
            snap.insert(id, (e, node));
        }
        if minimized {
            self.remember_minimized(hwnd, snap.keys().copied());
            if let Some(window) = nodes.first_mut() {
                window.states.push(MINIMIZED.into());
            }
        } else if nodes.len() <= BARE_WINDOW && self.while_minimized.contains_key(&hwnd) {
            // These hold on to the same outdated state
            drop((stack, snap));
            self.forget_minimized(hwnd);
            // Just restored, it may not have drawn yet
            let known = nodes.iter().filter(|n: &&Node| n.depth == 1).count();
            until(Duration::from_millis(1200), || self.children(&self.find_window(params).ok()?).ok().filter(|(kids, _)| kids.len() > known).map(drop));
            return self.tree(params);
        }
        if no_cache {
            self.staged = Some(snap);
        } else {
            self.recent.push(snap);
            self.staged = None;
        }
        Ok(json!({ "nodes": nodes, "truncated": truncated, "hidden": hidden }))
    }

    fn windows(&mut self) -> Result<Value> {
        let mut snap = Snapshot::new();
        let mut out = Vec::new();
        let mut minimized = Vec::new();
        let (windows, cached) = self.top_windows_cached()?;
        for w in windows {
            let id = self.alloc_id();
            let hwnd: isize = if cached { w.get_cached_native_window_handle() } else { w.get_native_window_handle() }.map(Into::into).unwrap_or_default();
            if input::minimized(HWND(hwnd as *mut _)) {
                minimized.push(hwnd);
            }
            let mut n = if cached { self.node_cached(&w, id, 0) } else { self.node(&w, id, 0) };
            n.actions.clear();
            out.push(n.clone());
            snap.insert(id, (w, n));
        }
        // Elements fetched together keep each other alive
        for hwnd in minimized {
            self.remember_minimized(hwnd, snap.keys().copied());
        }
        self.recent.push(snap);
        Ok(json!({ "nodes": out }))
    }
}

/// Where to click an element; an error if it does not show, instead of a click on something else
fn center(id: u32, el: &UIElement) -> Result<(i32, i32)> {
    let r = el.get_bounding_rectangle().map_err(e)?;
    if r.get_width() <= 0 || r.get_height() <= 0 {
        bail!("element #{id} has no position on the screen; re-run `tree`, or use an action that needs none, such as `invoke`");
    }
    if el.is_offscreen().unwrap_or(false) {
        bail!("element #{id} is out of view, so a click would hit something else; use `scroll-into-view` first");
    }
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
                    Some(snap) if snap.contains_key(&id) => {
                        self.recent.push(snap);
                        Ok(json!({ "ok": true }))
                    }
                    _ => bail!("staged snapshot is gone; run `tree`"),
                }
            }
            "invoke" => {
                self.el(p)?.1.get_pattern::<UIInvokePattern>().map_err(|_| anyhow!("element has no invoke action; try `click`"))?.invoke().map_err(e)?;
                done("invoked")
            }
            "set_value" => self.set_value(p),
            "toggle" => self.toggle(p),
            "expand" => self.expand(p),
            "scroll_into_view" => self.scroll_into_view(p),
            "select" => {
                self.el(p)?.1.get_pattern::<UISelectionItemPattern>().map_err(|_| anyhow!("element is not selectable"))?.select().map_err(e)?;
                done("selected")
            }
            "focus" => {
                let (id, el, _) = self.el(p)?;
                self.focus(id, el)?;
                done("focused")
            }
            "click" => {
                let (x, y) = match (p.get("x").and_then(Value::as_i64), p.get("y").and_then(Value::as_i64)) {
                    (Some(x), Some(y)) => (x as i32, y as i32),
                    _ => {
                        let (id, el, _) = self.el(p)?;
                        center(id, el)?
                    }
                };
                let ms = input::click(x, y, p.get("button").and_then(Value::as_str).unwrap_or("left"))?;
                Ok(json!({ "ok": "clicked", "x": x, "y": y, "inject_ms": ms }))
            }
            "type" => {
                let t = p.get("text").and_then(Value::as_str).context("missing text")?;
                if p.get("id").is_some() {
                    return self.type_text(p, t);
                }
                self.aim_keys(p)?;
                input::type_text(t)?;
                done("typed")
            }
            "key" => {
                self.aim_keys(p)?;
                input::key_combo(p.get("keys").and_then(Value::as_str).context("missing keys")?)?;
                done("sent")
            }
            "shot" => {
                let path = p.get("path").and_then(Value::as_str).map(String::from).unwrap_or_else(|| {
                    std::env::temp_dir().join(format!("playdesk-{}.png", std::process::id())).to_string_lossy().into_owned()
                });
                let (win, crop) = if p.get("id").is_some() {
                    let (_, e, _) = self.el(p)?;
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
