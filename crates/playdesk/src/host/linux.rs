//! Linux host: AT-SPI (the accessibility bus GTK, Qt, Electron/Chromium, Firefox and GPUI/AccessKit
//! publish to) for the tree and semantic actions; X11 (`xdotool`, `import`/`scrot`) for synthetic
//! input and screenshots; `/proc` for process numbers.
//!
//! Wayland-native synthetic input / portal screenshots are not implemented yet.

use super::{Platform, Recent, Written, no_window, pick_window, png_dimensions, stale};
use crate::proto::Node;
use anyhow::{Context, Result, anyhow, bail};
use atspi::proxy::accessible::{AccessibleProxy, ObjectRefExt};
use atspi::proxy::proxy_ext::ProxyExt;
use atspi::{AccessibilityConnection, CoordType, Interface, ObjectRefOwned, ScrollType, State, StateSet};
use base64::Engine;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::process::Command;
use std::time::{Duration, Instant};

pub struct Lin {
    conn: AccessibilityConnection,
    /// Elements of the last few `tree` / `windows` calls
    recent: Recent<Snapshot>,
    /// Monotonic element ID counter so stale IDs from older trees are never reused
    next_id: u32,
    /// Snapshot of the last `no_cache` tree, promoted to `recent` by `commit_staged`
    staged: Option<Snapshot>,
    /// Bus names of applications whose first read has already been given time to fill in
    settled: Vec<String>,
}

/// Elements of one tree walk, by id, with what they were at the time
type Snapshot = HashMap<u32, (ObjectRefOwned, Node)>;

/// Longest an application may take to answer about one element
const ANSWER: Duration = Duration::from_secs(2);
/// Longest any request may wait for answers
const REQUEST: Duration = Duration::from_secs(30);
/// Longest text read from one element
const MAX_TEXT: i32 = 20_000;

/// `work`, unless it takes longer than `limit`. AT-SPI calls themselves never time out, so one
/// hanging application would block the host for good.
async fn within<T>(limit: Duration, work: impl Future<Output = T>) -> Option<T> {
    futures_lite::future::or(async { Some(work.await) }, async {
        async_io::Timer::after(limit).await;
        None
    })
    .await
}

/// Ask `f` every 20 ms until it answers or `limit` has passed
async fn until<T>(limit: Duration, mut f: impl AsyncFnMut() -> Option<T>) -> Option<T> {
    let start = Instant::now();
    loop {
        if let Some(v) = f().await {
            return Some(v);
        }
        if start.elapsed() >= limit {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Run an X11 tool and return what it printed; an error if it fails or takes over five seconds
fn tool(name: &str, args: &[&str]) -> Result<String> {
    use std::io::Read;
    let mut child = Command::new(name)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("run `{name}` (install it for input and screenshots on X11)"))?;
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if start.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("`{name} {}` did not finish", args.first().unwrap_or(&""));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let mut out = String::new();
    child.stdout.take().context("no output")?.read_to_string(&mut out)?;
    if !status.success() {
        bail!("`{name} {}` failed", args.first().unwrap_or(&""));
    }
    Ok(out)
}

/// The X11 window with this title that belongs to `pid`
fn x_window(pid: Option<u32>, title: &str) -> Result<String> {
    let named = |id: &str| tool("xdotool", &["getwindowname", id]).map(|n| n.trim_end_matches('\n').to_string()).unwrap_or_default();
    let mut ids: Vec<String> = Vec::new();
    if let Some(pid) = pid {
        let out = tool("xdotool", &["search", "--onlyvisible", "--pid", &pid.to_string()]).unwrap_or_default();
        ids.extend(out.lines().map(String::from));
    }
    if ids.is_empty() && !title.is_empty() {
        // Not every toolkit tells X11 its pid. The name is a regular expression.
        let pattern: String = title.chars().flat_map(|c| (!c.is_alphanumeric() && c.is_ascii() && c != ' ').then_some('\\').into_iter().chain([c])).collect();
        let out = tool("xdotool", &["search", "--onlyvisible", "--name", &format!("^{pattern}$")]).unwrap_or_default();
        ids.extend(out.lines().map(String::from));
    }
    let names: Vec<(String, String)> = ids.into_iter().map(|id| (named(&id), id)).collect();
    let pick = names.iter().find(|(n, _)| n == title).or_else(|| names.iter().rfind(|(n, _)| !n.is_empty()));
    pick.map(|(_, id)| id.clone()).with_context(|| format!("window {title:?} was not found on the X11 display (Wayland windows are not supported here)"))
}

/// Bring an X11 window to the front and give it the keyboard
fn x_activate(id: &str) -> Result<()> {
    let has_keys = || {
        ["getactivewindow", "getwindowfocus"].iter().any(|q| tool("xdotool", &[q]).is_ok_and(|w| w.trim() == id))
    };
    if has_keys() {
        return Ok(());
    }
    // The second way is for sessions without a window manager
    for ask in [&["windowactivate", id][..], &["windowraise", id, "windowfocus", id][..]] {
        let _ = tool("xdotool", ask);
        if super::until(Duration::from_millis(1000), || has_keys().then_some(())).is_some() {
            return Ok(());
        }
    }
    bail!("could not bring the window to the front, so no input was sent")
}

/// Translate `ctrl+pageup`, `enter`, `cmd+a` … into the key names X11 uses
fn x_keys(keys: &str) -> String {
    let name = |k: &str| {
        let lower = k.to_lowercase();
        match lower.as_str() {
            "enter" | "return" => "Return",
            "escape" | "esc" => "Escape",
            "tab" => "Tab",
            "backspace" | "back" => "BackSpace",
            "delete" | "del" => "Delete",
            "space" => "space",
            "up" => "Up",
            "down" => "Down",
            "left" => "Left",
            "right" => "Right",
            "home" => "Home",
            "end" => "End",
            "pageup" | "pgup" => "Prior",
            "pagedown" | "pgdn" => "Next",
            "control" | "ctrl" => "ctrl",
            "alt" | "option" | "opt" => "alt",
            "shift" => "shift",
            "cmd" | "command" | "win" | "super" | "meta" => "super",
            f if f.len() > 1 && f.starts_with('f') && f[1..].parse::<u8>().is_ok() => return f.to_uppercase(),
            _ => return k.to_string(),
        }
        .to_string()
    };
    keys.split('+').map(|k| name(k.trim())).collect::<Vec<_>>().join("+")
}

/// Off, on or in between, for elements that have such a state
fn switch_state(st: StateSet) -> &'static str {
    if st.contains(State::Indeterminate) {
        "mixed"
    } else if st.contains(State::Checked) || st.contains(State::Pressed) {
        "on"
    } else {
        "off"
    }
}

fn e(err: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("{err}")
}

impl Lin {
    pub fn new() -> Result<Self> {
        // Toolkits only publish their tree while session accessibility is on
        let _ = pollster::block_on(atspi::connection::set_session_accessibility(true));
        let conn = pollster::block_on(AccessibilityConnection::new()).map_err(|err| anyhow!("AT-SPI bus: {err} (is at-spi2-core running in this session?)"))?;
        Ok(Lin { conn, recent: Recent::new(), next_id: 1, staged: None, settled: Vec::new() })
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

    /// Children of an element; `None` if the application does not answer
    async fn children(&self, p: &AccessibleProxy<'_>) -> Option<Vec<ObjectRefOwned>> {
        let kids = within(ANSWER, p.get_children()).await?;
        Some(kids.unwrap_or_default().into_iter().filter(|c| !c.is_null()).collect())
    }

    async fn role_of(p: &AccessibleProxy<'_>) -> String {
        // AccessKit (GPUI, egui and others) implements only the numeric role, not its name
        match p.get_role_name().await {
            Ok(n) if !n.is_empty() => n,
            _ => p.get_role().await.map_or_else(|_| "unknown".to_string(), |r| r.name().to_string()),
        }
        .replace(' ', "_")
    }

    /// The text an element holds, if it is one that holds text
    async fn text_of(&self, r: &ObjectRefOwned) -> Option<String> {
        let p = self.proxy(r).await.ok()?;
        let t = p.proxies().await.ok()?.text().await.ok()?;
        let n = t.character_count().await.ok()?;
        if n == 0 { Some(String::new()) } else { t.get_text(0, n.min(MAX_TEXT)).await.ok() }
    }

    async fn states_of(&self, r: &ObjectRefOwned) -> Option<StateSet> {
        self.proxy(r).await.ok()?.get_state().await.ok()
    }

    async fn pid_of(&self, r: &ObjectRefOwned) -> Option<u32> {
        let name = r.name()?.to_string();
        let dbus = zbus::fdo::DBusProxy::new(self.z()).await.ok()?;
        dbus.get_connection_unix_process_id(name.as_str().try_into().ok()?).await.ok()
    }

    /// Top-level windows: children of every application on the registry. Also returns how many
    /// applications did not answer.
    async fn top_windows(&self) -> Result<(Vec<ObjectRefOwned>, usize)> {
        let root = self.conn.root_accessible_on_registry().await.map_err(e)?;
        let (mut out, mut silent) = (Vec::new(), 0);
        for app in self.children(&root).await.context("the accessibility bus does not respond")? {
            match within(ANSWER, self.proxy(&app)).await {
                Some(Ok(ap)) => match self.children(&ap).await {
                    Some(windows) => out.extend(windows),
                    None => silent += 1,
                },
                Some(Err(_)) => {}
                None => silent += 1,
            }
        }
        Ok((out, silent))
    }

    async fn find_window(&self, params: &Value) -> Result<ObjectRefOwned> {
        let title = params.get("window").and_then(Value::as_str);
        let pid = params.get("pid").and_then(Value::as_u64).map(|p| p as u32);
        if title.is_none() && pid.is_none() {
            bail!("give a window title (part of it) or a pid");
        }
        let (windows, silent) = self.top_windows().await?;
        let mut named = Vec::new();
        for w in windows {
            let Some(Ok(p)) = within(ANSWER, self.proxy(&w)).await else { continue };
            let name = p.name().await.unwrap_or_default();
            if let Some(want) = pid
                && self.pid_of(&w).await != Some(want) {
                    continue;
                }
            named.push((w, name));
        }
        pick_window(named, title.unwrap_or("")).ok_or_else(|| no_window(silent))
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
        if st.contains(State::Expanded) {
            states.push("expanded".into());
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
        if st.contains(State::Expandable) {
            actions.push("expand".into());
        }
        let mut value = None;
        let role = Self::role_of(&p).await;
        // AccessKit (GPUI, egui) offers no EditableText; `set_value` types into such a field
        let is_field = ifaces.contains(Interface::EditableText) || ["entry", "password_text"].contains(&role.as_str());
        if is_field && st.contains(State::Editable) {
            actions.push("set_value".into());
        }
        if ifaces.contains(Interface::Text)
            && let Ok(t) = px.text().await {
                let n = t.character_count().await.unwrap_or(0);
                if n > 0 || actions.iter().any(|a| a == "set_value") {
                    let s = t.get_text(0, n.min(MAX_TEXT)).await.unwrap_or_default();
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
        while self.children(&p).await.is_some_and(|k| k.is_empty()) && start.elapsed() < Duration::from_secs(3) {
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
        let mut snap = Snapshot::new();
        let mut nodes = Vec::new();
        let mut hidden = 0;
        let mut stack = vec![(win, 0u16)];
        let mut truncated = false;
        while let Some((r, depth)) = stack.pop() {
            if nodes.len() >= max_nodes {
                truncated = true;
                break;
            }
            let id = self.alloc_id();
            let Some(read) = within(ANSWER, self.node(&r, id, depth)).await else {
                bail!("the application is not responding");
            };
            let Ok((node, showing)) = read else { continue };
            if !all && depth > 0 && !showing {
                hidden += 1;
                continue;
            }
            nodes.push(node.clone());
            if depth < max_depth
                && let Ok(p) = self.proxy(&r).await
            {
                for k in self.children(&p).await.context("the application is not responding")?.into_iter().rev() {
                    stack.push((k, depth + 1));
                }
            }
            snap.insert(id, (r, node));
        }
        if no_cache {
            self.staged = Some(snap);
        } else {
            self.recent.push(snap);
            self.staged = None;
        }
        Ok(json!({ "nodes": nodes, "truncated": truncated, "hidden": hidden }))
    }

    async fn windows(&mut self) -> Result<Value> {
        let mut snap = Snapshot::new();
        let mut out = Vec::new();
        for w in self.top_windows().await?.0 {
            let id = self.alloc_id();
            if let Some(Ok((mut n, _))) = within(ANSWER, self.node(&w, id, 0)).await {
                n.actions.clear();
                out.push(n.clone());
                snap.insert(id, (w, n));
            }
        }
        self.recent.push(snap);
        Ok(json!({ "nodes": out }))
    }

    async fn el(&self, params: &Value) -> Result<(u32, &ObjectRefOwned, &Node)> {
        let id = params.get("id").and_then(Value::as_u64).context("missing id")? as u32;
        let ((r, node), newest) = self.recent.find(|snap| snap.get(&id)).with_context(|| format!("no element {id}; run `tree` first"))?;
        // Toolkits reuse list rows, so an element from an older tree may stand for something else now
        if !newest && node.depth > 0 {
            let p = self.proxy(r).await?;
            if Self::role_of(&p).await != node.role || p.name().await.unwrap_or_default() != node.name {
                return Err(stale(id, &format!("{} {:?}", node.role, node.name)));
            }
        }
        Ok((id, r, node))
    }

    async fn extents(&self, r: &ObjectRefOwned) -> Option<[i32; 4]> {
        let c = self.proxy(r).await.ok()?.proxies().await.ok()?.component().await.ok()?;
        let (x, y, w, h) = c.get_extents(CoordType::Screen).await.ok()?;
        (w > 0 && h > 0).then_some([x, y, w, h])
    }

    /// Where an element is now, and the X11 window that is measured from (`root` is the screen);
    /// an error if it has no place, which is not (0, 0)
    async fn bounds(&self, id: u32, r: &ObjectRefOwned) -> Result<([i32; 4], String)> {
        let rect = self
            .extents(r)
            .await
            .with_context(|| format!("element #{id} has no position on the screen; re-run `tree`, or use an action that needs none, such as `invoke`"))?;
        // GPUI does not tell AccessKit where its window is. The window then has no extents, and
        // everything in it is placed as if the window were at the corner of the screen.
        let from = match self.window_of(r).await {
            Some(win) if self.extents(&win).await.is_none() => self.x_window_of(&win).await?,
            _ => "root".to_string(),
        };
        Ok((rect, from))
    }

    /// The X11 window of the top-level window `win`
    async fn x_window_of(&self, win: &ObjectRefOwned) -> Result<String> {
        let title = self.proxy(win).await?.name().await.unwrap_or_default();
        x_window(self.pid_of(win).await, &title)
    }

    /// Bring the window named in the request, if there is one, to the front, ready for keys
    async fn aim_keys(&self, p: &Value) -> Result<()> {
        if p.get("window").is_none() && p.get("pid").is_none() {
            return Ok(());
        }
        let win = self.find_window(p).await.context("no keys were sent")?;
        x_activate(&self.x_window_of(&win).await?)
    }

    /// The top-level window an element belongs to
    async fn window_of(&self, r: &ObjectRefOwned) -> Option<ObjectRefOwned> {
        let mut cur = r.clone();
        for _ in 0..64 {
            let parent = self.proxy(&cur).await.ok()?.parent().await.ok()?;
            let up = self.proxy(&parent).await.ok()?;
            if up.get_role().await.ok()? == atspi::Role::Application {
                return Some(cur);
            }
            cur = parent;
        }
        None
    }

    /// Give an element the keyboard focus, and check that it has it
    async fn focus(&self, id: u32, r: &ObjectRefOwned, node: &Node) -> Result<()> {
        // Without its window in front an element does not get any keys
        let front = match self.window_of(r).await {
            Some(win) => self.x_window_of(&win).await.and_then(|x| x_activate(&x)),
            None => Err(anyhow!("element #{id} is in no window")),
        };
        if node.depth == 0 {
            return front;
        }
        let px = self.proxy(r).await?;
        let c = px.proxies().await.map_err(e)?.component().await.map_err(|_| anyhow!("element cannot take focus"))?;
        c.grab_focus().await.map_err(e)?;
        let focused = async || self.states_of(r).await.filter(|s| s.contains(State::Focused));
        if until(Duration::from_millis(500), focused).await.is_none() {
            front?;
            let hint = if node.actions.iter().any(|a| a == "set_value") { "; try `click` on it and then `type`" } else { "" };
            bail!("element #{id} did not take the keyboard focus{hint}");
        }
        Ok(())
    }

    async fn set_value(&self, p: &Value) -> Result<Value> {
        let v = p.get("value").or_else(|| p.get("text")).and_then(Value::as_str).context("missing value")?;
        let (id, r, node) = self.el(p).await?;
        let before = self.text_of(r).await;
        let secure = node.role == "password_text";
        let result = async |limit: u64| {
            let mut last = Written::Unreadable;
            until(Duration::from_millis(limit), async || {
                last = match self.text_of(r).await {
                    // A password field shows one dot per character, or nothing
                    Some(now) if secure => if now.chars().count() == v.chars().count() { Written::Yes } else { Written::Unreadable },
                    now => Written::judge(v, before.as_deref(), now.as_deref()),
                };
                (last == Written::Yes).then_some(())
            })
            .await;
            last
        };
        let px = self.proxy(r).await?;
        let direct = match px.proxies().await.map_err(e)?.editable_text().await {
            Ok(t) => t.set_text_contents(v).await.unwrap_or(false),
            Err(_) => false,
        };
        if direct {
            let written = result(500).await;
            if !matches!(written, Written::Unchanged) {
                return written.reply(id);
            }
        } else if !node.actions.iter().any(|a| a == "set_value") {
            bail!("element #{id} is a {}, not a text field; to choose from a list, `invoke` it and then the item", node.role);
        }
        // Type over it, as a person would
        self.focus(id, r, node).await?;
        tool("xdotool", &["key", "--clearmodifiers", "ctrl+a"])?;
        if v.is_empty() {
            tool("xdotool", &["key", "--clearmodifiers", "BackSpace"])?;
        } else {
            type_keys(v)?;
        }
        result(1500).await.reply(id)
    }

    async fn type_text(&self, p: &Value, text: &str) -> Result<Value> {
        let (id, r, node) = self.el(p).await?;
        let before = self.text_of(r).await;
        let editable = node.actions.iter().any(|a| a == "set_value");
        // A newline may submit and clear the field, so an unchanged value proves nothing then
        let check = editable && before.is_some() && !text.is_empty() && !text.contains('\n');
        let changed = async |ms| until(Duration::from_millis(ms), async || (self.text_of(r).await != before).then_some(())).await.is_some();
        match self.focus(id, r, node).await {
            Ok(()) => type_keys(text)?,
            // Without X11 there are no keys, but the text can still go in where the caret is
            Err(no_keys) => {
                let px = self.proxy(r).await?;
                let ifaces = px.proxies().await.map_err(e)?;
                let (Ok(t), Ok(edit)) = (ifaces.text().await, ifaces.editable_text().await) else { return Err(no_keys) };
                let end = t.character_count().await.unwrap_or(0);
                let at = t.caret_offset().await.ok().filter(|c| (0..=end).contains(c)).unwrap_or(end);
                if !edit.insert_text(at, text, text.len() as i32).await.unwrap_or(false) || (check && !changed(500).await) {
                    return Err(no_keys);
                }
            }
        }
        if check && !changed(1500).await {
            bail!("typed, but the text of #{id} did not change");
        }
        Ok(json!({ "ok": "typed" }))
    }

    async fn toggle(&self, p: &Value) -> Result<Value> {
        let (id, r, _) = self.el(p).await?;
        let before = self.states_of(r).await.context("the element is gone; re-run `tree`")?;
        self.press(r, &[]).await?;
        // The press is only queued; the new state shows up a moment later
        let now = until(Duration::from_secs(1), async || self.states_of(r).await.map(switch_state).filter(|s| *s != switch_state(before))).await;
        match now {
            Some(now) => Ok(json!({ "ok": format!("toggled #{id} {now}") })),
            None if before.contains(State::Checkable) && self.states_of(r).await.is_some() => {
                bail!("pressed #{id}, but it still reads {}; re-run `tree` to see what the application did", switch_state(before))
            }
            None => Ok(json!({ "ok": format!("pressed #{id}, whose state cannot be read back"), "verified": false })),
        }
    }

    /// Do the first action of an element whose name contains one of `names`, or else its default one
    async fn press(&self, r: &ObjectRefOwned, names: &[&str]) -> Result<()> {
        let px = self.proxy(r).await?;
        let a = px.proxies().await.map_err(e)?.action().await.map_err(|_| anyhow!("element has no action"))?;
        let mut index = 0;
        for i in 0..if names.is_empty() { 0 } else { a.n_actions().await.unwrap_or(0) } {
            let name = a.get_name(i).await.unwrap_or_default().to_lowercase();
            if names.iter().any(|n| name.contains(n)) {
                index = i;
                break;
            }
        }
        if !a.do_action(index).await.map_err(e)? {
            bail!("the application refused the action");
        }
        Ok(())
    }

    async fn expand(&self, p: &Value) -> Result<Value> {
        let open = p.get("collapse").and_then(Value::as_bool) != Some(true);
        let word = if open { "expanded" } else { "collapsed" };
        let (id, r, node) = self.el(p).await?;
        let expanded = async || self.states_of(r).await.map(|s| s.contains(State::Expanded));
        let st = self.states_of(r).await.context("the element is gone; re-run `tree`")?;
        if !st.contains(State::Expandable) && !st.contains(State::Expanded) {
            bail!("element #{id} is a {}, which does not expand", node.role);
        }
        if st.contains(State::Expanded) == open {
            return Ok(json!({ "ok": format!("#{id} is already {word}") }));
        }
        self.press(r, if open { &["expand", "open", "toggle"] } else { &["collapse", "contract", "close", "toggle"] }).await?;
        until(Duration::from_secs(1), async || expanded().await.filter(|now| *now == open))
            .await
            .with_context(|| format!("element #{id} could not be {word}"))?;
        Ok(json!({ "ok": format!("#{id} {word}") }))
    }

    async fn scroll_into_view(&self, p: &Value) -> Result<Value> {
        let (id, r, _) = self.el(p).await?;
        let px = self.proxy(r).await?;
        let c = px.proxies().await.map_err(e)?.component().await.map_err(|_| anyhow!("element #{id} cannot be scrolled to"))?;
        let shows = async |ms| until(Duration::from_millis(ms), async || self.states_of(r).await.filter(|s| s.contains(State::Showing))).await.is_some();
        let done = || Ok(json!({ "ok": format!("#{id} is in view") }));
        let asked = c.scroll_to(ScrollType::Anywhere).await.unwrap_or(false);
        if shows(if asked { 1000 } else { 100 }).await {
            return done();
        }
        // GTK 3 does not implement scrolling, but shows what gets the focus
        if self.states_of(r).await.is_some_and(|s| s.contains(State::Focusable)) && c.grab_focus().await.unwrap_or(false) && shows(1000).await {
            return done();
        }
        if !asked {
            bail!("element #{id} cannot be scrolled to; the application does not support it");
        }
        bail!("asked to scroll to #{id}, but it is still out of view")
    }

    async fn act(&mut self, method: &str, p: &Value) -> Result<Value> {
        match method {
            "windows" => self.windows().await,
            "tree" => self.tree(p).await,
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
            "invoke" | "select" => {
                let (id, r, _) = self.el(p).await?;
                self.press(r, &[]).await?;
                Ok(json!({ "ok": format!("invoked #{id}") }))
            }
            "toggle" => self.toggle(p).await,
            "expand" => self.expand(p).await,
            "scroll_into_view" => self.scroll_into_view(p).await,
            "set_value" => self.set_value(p).await,
            "focus" => {
                let (id, r, node) = self.el(p).await?;
                self.focus(id, r, node).await?;
                Ok(json!({ "ok": format!("focused #{id}") }))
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
                let (x, y, from) = if p.get("id").is_some() {
                    let (id, r, _) = self.el(p).await?;
                    let (rect, from) = self.bounds(id, r).await?;
                    if !self.states_of(r).await.is_some_and(|s| s.contains(State::Showing)) {
                        bail!("element #{id} is out of view, so a click would hit something else; use `scroll-into-view` first");
                    }
                    (rect[0] + rect[2] / 2, rect[1] + rect[3] / 2, from)
                } else {
                    (
                        p.get("x").and_then(Value::as_i64).context("click needs id or x/y")? as i32,
                        p.get("y").and_then(Value::as_i64).context("click needs id or x/y")? as i32,
                        "root".to_string(),
                    )
                };
                let btn = match p.get("button").and_then(Value::as_str).unwrap_or("left") {
                    "right" => "3",
                    "middle" => "2",
                    _ => "1",
                };
                let (px, py) = (x.to_string(), y.to_string());
                let mut to = vec!["mousemove"];
                if from != "root" {
                    to.extend(["--window", &from]);
                }
                to.extend([&px, &py, "click", btn]);
                let st = Command::new("xdotool")
                    // No `--sync`: it waits for a pointer-motion event, which never arrives when the
                    // pointer is already at the target, so every repeated click stalled for ~15 s.
                    .args(to)
                    .status()
                    .context("run `xdotool` (install xdotool for synthetic mouse clicks on X11)")?;
                if !st.success() {
                    bail!("xdotool click failed");
                }
                let place = if from == "root" { "" } else { " in its window" };
                Ok(json!({ "ok": format!("clicked ({x}, {y}){place}") }))
            }
            "type" => {
                let text = p.get("text").and_then(Value::as_str).context("missing text")?;
                if p.get("id").is_some() {
                    return self.type_text(p, text).await;
                }
                self.aim_keys(p).await?;
                type_keys(text)?;
                Ok(json!({ "ok": "typed" }))
            }
            "key" => {
                let keys = p.get("keys").and_then(Value::as_str).context("missing keys")?;
                let xkey = x_keys(keys);
                self.aim_keys(p).await?;
                tool("xdotool", &["key", "--clearmodifiers", &xkey])?;
                Ok(json!({ "ok": format!("key {xkey}") }))
            }
            "shot" => {
                let of = if p.get("id").is_some() {
                    let (id, r, _) = self.el(p).await?;
                    let (rect, from) = self.bounds(id, r).await?;
                    ShotOf::Area(rect, from)
                } else if p.get("window").is_some() || p.get("pid").is_some() {
                    let win = self.find_window(p).await?;
                    ShotOf::Window(self.x_window_of(&win).await?)
                } else {
                    ShotOf::Screen
                };
                linux_shot(p, of)
            }
            "gpu" => linux_gpu(),
            _ => bail!("unknown method `{method}`"),
        }
    }
}

impl Platform for Lin {
    fn handle(&mut self, method: &str, params: &Value) -> Result<Value> {
        let limit = Duration::from_millis(params.get("sample_ms").and_then(Value::as_u64).unwrap_or(0)) + REQUEST;
        pollster::block_on(within(limit, self.act(method, params))).with_context(|| format!("`{method}` got no answer from the application within {} s", limit.as_secs()))?
    }
}

fn type_keys(text: &str) -> Result<()> {
    // Long text takes xdotool a while, so hand it over in pieces
    let chars: Vec<char> = text.chars().collect();
    for part in chars.chunks(100) {
        tool("xdotool", &["type", "--clearmodifiers", "--", &part.iter().collect::<String>()])?;
    }
    Ok(())
}

enum ShotOf {
    Screen,
    /// An X11 window id
    Window(String),
    /// Part of an X11 window, or of the screen (`root`)
    Area([i32; 4], String),
}

fn linux_shot(p: &Value, of: ShotOf) -> Result<Value> {
    let out_path = p
        .get("path")
        .and_then(Value::as_str)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join(format!("playdesk-shot-{}.png", std::process::id())));
    let file = out_path.to_string_lossy();
    let ok = match of {
        ShotOf::Window(id) => tool("import", &["-window", &id, &file]).is_ok(),
        ShotOf::Area([x, y, w, h], from) => tool("import", &["-window", &from, "-crop", &format!("{w}x{h}+{x}+{y}"), "+repage", &file]).is_ok(),
        ShotOf::Screen => {
            tool("import", &["-window", "root", &file]).is_ok() || tool("scrot", &["-o", &file]).is_ok() || tool("gnome-screenshot", &["-f", &file]).is_ok()
        }
    };
    if !ok {
        bail!("Linux screenshot failed (install `imagemagick` (`import`) or `scrot` on X11)");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_names_become_the_ones_x11_knows() {
        assert_eq!(x_keys("enter"), "Return");
        assert_eq!(x_keys("ctrl+shift+PageUp"), "ctrl+shift+Prior");
        assert_eq!(x_keys("cmd+a"), "super+a");
        assert_eq!(x_keys("alt+f4"), "alt+F4");
        assert_eq!(x_keys("f"), "f");
    }

    #[test]
    fn a_call_that_never_answers_is_given_up() {
        let got = pollster::block_on(within(Duration::from_millis(30), std::future::pending::<()>()));
        assert!(got.is_none());
        assert_eq!(pollster::block_on(within(Duration::from_secs(5), async { 7 })), Some(7));
    }

    #[test]
    fn a_tool_that_fails_is_an_error() {
        assert_eq!(tool("echo", &["hi"]).unwrap(), "hi\n");
        assert!(tool("false", &[]).is_err());
        assert!(tool("no-such-tool-here", &[]).is_err());
    }
}
