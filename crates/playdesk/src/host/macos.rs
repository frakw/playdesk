//! macOS desktop host: the Accessibility API (AXUIElement) for the tree and semantic actions,
//! CoreGraphics events for mouse and keyboard, `screencapture` for PNG verification shots,
//! and `ps`/`system_profiler` for metrics.
//!
//! Requires Accessibility permission for the app that runs the host (the terminal, or whatever
//! launched it) in System Settings → Privacy & Security → Accessibility. `shot` additionally
//! needs Screen Recording.

use crate::host::Platform;
use crate::proto::Node;
use anyhow::{Context, Result, bail};
use base64::Engine;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::c_void;
use std::process::Command;
use std::time::{Duration, Instant};

type CFTypeRef = *const c_void;
type AXError = i32;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFStringCreateWithBytes(alloc: CFTypeRef, bytes: *const u8, len: isize, encoding: u32, external: u8) -> CFTypeRef;
    fn CFStringGetLength(s: CFTypeRef) -> isize;
    fn CFStringGetMaximumSizeForEncoding(len: isize, encoding: u32) -> isize;
    fn CFStringGetCString(s: CFTypeRef, buf: *mut u8, size: isize, encoding: u32) -> u8;
    fn CFArrayGetCount(a: CFTypeRef) -> isize;
    fn CFArrayGetValueAtIndex(a: CFTypeRef, i: isize) -> CFTypeRef;
    fn CFNumberGetValue(n: CFTypeRef, kind: isize, out: *mut c_void) -> u8;
    fn CFBooleanGetValue(b: CFTypeRef) -> u8;
    fn CFDictionaryGetValue(d: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
    fn AXUIElementCreateSystemWide() -> CFTypeRef;
    fn AXUIElementSetMessagingTimeout(el: CFTypeRef, seconds: f32) -> AXError;
    fn AXUIElementCopyAttributeValue(el: CFTypeRef, attr: CFTypeRef, out: *mut CFTypeRef) -> AXError;
    fn AXUIElementSetAttributeValue(el: CFTypeRef, attr: CFTypeRef, value: CFTypeRef) -> AXError;
    fn AXUIElementCopyActionNames(el: CFTypeRef, out: *mut CFTypeRef) -> AXError;
    fn AXUIElementPerformAction(el: CFTypeRef, action: CFTypeRef) -> AXError;
    fn AXValueGetValue(value: CFTypeRef, kind: u32, out: *mut c_void) -> u8;
    fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> CFTypeRef;
    fn CGEventCreateMouseEvent(source: CFTypeRef, kind: u32, pos: CGPoint, button: u32) -> CFTypeRef;
    fn CGEventCreateKeyboardEvent(source: CFTypeRef, keycode: u16, down: u8) -> CFTypeRef;
    fn CGEventKeyboardSetUnicodeString(event: CFTypeRef, len: usize, text: *const u16);
    fn CGEventSetFlags(event: CFTypeRef, flags: u64);
    fn CGEventSourceCreate(state: i32) -> CFTypeRef;
    fn CGEventSetIntegerValueField(event: CFTypeRef, field: u32, value: i64);
    fn CGEventPost(tap: u32, event: CFTypeRef);
}

const UTF8: u32 = 0x0800_0100;
const AX_VALUE_POINT: u32 = 1;
const AX_VALUE_SIZE: u32 = 2;
const CF_NUMBER_DOUBLE: isize = 13;
const NO_PERMISSION: &str = "macOS Accessibility permission is missing: in System Settings → Privacy & Security → Accessibility, enable the app that runs `playdesk host` (your terminal, or the app that launched it)";

/// An owned CoreFoundation object, released on drop
struct Cf(CFTypeRef);

impl Drop for Cf {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a non-null object this value owns one reference to
        unsafe { CFRelease(self.0) }
    }
}

impl Cf {
    /// Take ownership of a +1 reference; `None` for null
    fn owned(p: CFTypeRef) -> Option<Self> {
        (!p.is_null()).then_some(Self(p))
    }

    /// Retain a borrowed reference
    fn retained(p: CFTypeRef) -> Option<Self> {
        // SAFETY: `p` is checked non-null and points to a live CF object borrowed from its container
        (!p.is_null()).then(|| Self(unsafe { CFRetain(p) }))
    }

    fn str(s: &str) -> Self {
        // SAFETY: the pointer and length describe `s`, which is valid UTF-8; the call copies the bytes
        Self(unsafe { CFStringCreateWithBytes(std::ptr::null(), s.as_ptr(), s.len() as isize, UTF8, 0) })
    }

    fn is(&self, type_id: usize) -> bool {
        // SAFETY: `self.0` is a live CF object
        unsafe { CFGetTypeID(self.0) == type_id }
    }

    /// Strings, numbers and booleans as text; `None` for anything else
    fn text(&self) -> Option<String> {
        // SAFETY: each branch checks the dynamic type before calling the accessor for that type,
        // and the buffers passed are sized as the API asks
        unsafe {
            if self.is(CFStringGetTypeID()) {
                let cap = CFStringGetMaximumSizeForEncoding(CFStringGetLength(self.0), UTF8) + 1;
                let mut buf = vec![0u8; cap as usize];
                if CFStringGetCString(self.0, buf.as_mut_ptr(), cap, UTF8) == 0 {
                    return None;
                }
                let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                buf.truncate(end);
                String::from_utf8(buf).ok()
            } else if self.is(CFBooleanGetTypeID()) {
                Some(if CFBooleanGetValue(self.0) != 0 { "1" } else { "0" }.to_string())
            } else if self.is(CFNumberGetTypeID()) {
                let mut v = 0f64;
                CFNumberGetValue(self.0, CF_NUMBER_DOUBLE, (&raw mut v).cast());
                Some(if v.fract() == 0.0 && v.abs() < 1e15 { format!("{}", v as i64) } else { format!("{v}") })
            } else {
                None
            }
        }
    }

    fn truthy(&self) -> bool {
        self.text().is_some_and(|t| t == "1")
    }

    /// Items of a CFArray, each retained
    fn items(&self) -> Vec<Cf> {
        // SAFETY: the type is checked first, and indices stay below the reported count
        unsafe {
            if !self.is(CFArrayGetTypeID()) {
                return Vec::new();
            }
            (0..CFArrayGetCount(self.0)).filter_map(|i| Cf::retained(CFArrayGetValueAtIndex(self.0, i))).collect()
        }
    }

    // --- AXUIElement helpers (valid when `self` is an AXUIElementRef) ---

    fn attr(&self, name: &str) -> Option<Cf> {
        let key = Cf::str(name);
        let mut out: CFTypeRef = std::ptr::null();
        // SAFETY: both arguments are live objects and `out` is a valid place for the result
        let err = unsafe { AXUIElementCopyAttributeValue(self.0, key.0, &mut out) };
        if err != 0 {
            return None;
        }
        Cf::owned(out)
    }

    fn attr_text(&self, name: &str) -> String {
        self.attr(name).and_then(|v| v.text()).unwrap_or_default()
    }

    /// An AXValue-wrapped CGPoint or CGSize attribute as two numbers
    fn attr_pair(&self, name: &str, kind: u32) -> [i32; 2] {
        let mut p = CGPoint::default();
        if let Some(v) = self.attr(name) {
            // SAFETY: CGPoint and CGSize are both two f64s; a type mismatch makes the call fail and leave `p` zeroed
            unsafe { AXValueGetValue(v.0, kind, (&raw mut p).cast()) };
        }
        [p.x as i32, p.y as i32]
    }

    fn rect(&self) -> [i32; 4] {
        let [x, y] = self.attr_pair("AXPosition", AX_VALUE_POINT);
        let [w, h] = self.attr_pair("AXSize", AX_VALUE_SIZE);
        [x, y, w, h]
    }

    fn action_names(&self) -> Vec<String> {
        let mut out: CFTypeRef = std::ptr::null();
        // SAFETY: `self.0` is a live element and `out` is a valid place for the result
        if unsafe { AXUIElementCopyActionNames(self.0, &mut out) } != 0 {
            return Vec::new();
        }
        Cf::owned(out).map(|a| a.items().iter().filter_map(Cf::text).collect()).unwrap_or_default()
    }

    fn perform(&self, action: &str) -> Result<()> {
        let name = Cf::str(action);
        // SAFETY: both arguments are live objects
        ax_result(unsafe { AXUIElementPerformAction(self.0, name.0) })
    }

    fn set(&self, attr: &str, value: CFTypeRef) -> Result<()> {
        let key = Cf::str(attr);
        // SAFETY: all three arguments are live objects
        ax_result(unsafe { AXUIElementSetAttributeValue(self.0, key.0, value) })
    }
}

fn ax_result(err: AXError) -> Result<()> {
    match err {
        0 => Ok(()),
        -25202 => bail!("the element is gone; re-run `tree`"),
        -25205 | -25206 => bail!("the element does not support this"),
        -25211 => bail!("{NO_PERMISSION}"),
        -25212 => bail!("the application did not answer in time"),
        e => bail!("the application refused (AXError {e})"),
    }
}

fn ensure_trusted() -> Result<()> {
    // SAFETY: no arguments, no preconditions
    if unsafe { AXIsProcessTrusted() } == 0 {
        bail!("{NO_PERMISSION}");
    }
    Ok(())
}

fn app_element(pid: u32) -> Option<Cf> {
    // SAFETY: any pid is accepted; an element for a dead process just fails later calls
    Cf::owned(unsafe { AXUIElementCreateApplication(pid as i32) })
}

/// Pids that own a normal (layer 0) window, front to back, without duplicates
fn window_owner_pids() -> Vec<u32> {
    // SAFETY: option 0 lists all windows; the result is an owned CFArray of CFDictionary
    let Some(list) = Cf::owned(unsafe { CGWindowListCopyWindowInfo(0, 0) }) else {
        return Vec::new();
    };
    let (pid_key, layer_key) = (Cf::str("kCGWindowOwnerPID"), Cf::str("kCGWindowLayer"));
    let num = |d: &Cf, k: &Cf| -> Option<i64> {
        // SAFETY: `d` is a CFDictionary from the window list and `k` a CFString key
        Cf::retained(unsafe { CFDictionaryGetValue(d.0, k.0) })?.text()?.parse().ok()
    };
    let mut pids = Vec::new();
    for w in list.items() {
        if num(&w, &layer_key) != Some(0) {
            continue;
        }
        if let Some(pid) = num(&w, &pid_key).and_then(|p| u32::try_from(p).ok())
            && !pids.contains(&pid)
        {
            pids.push(pid);
        }
    }
    pids
}

/// An event source with its own modifier state. Events made from the default (null) source
/// inherit whatever modifiers earlier synthetic events left "held": after one `cmd+s`, every later
/// click was a Cmd-click and every typed letter a shortcut.
fn private_source() -> Option<Cf> {
    // SAFETY: -1 is kCGEventSourceStatePrivate; the result is an owned reference or null
    Cf::owned(unsafe { CGEventSourceCreate(-1) })
}

fn post_mouse(x: i32, y: i32, right: bool) {
    let p = CGPoint { x: x as f64, y: y as f64 };
    let (down, up, button) = if right { (3, 4, 1) } else { (1, 2, 0) };
    let source = private_source();
    let source_ref = source.as_ref().map_or(std::ptr::null(), |s| s.0);
    for kind in [5, down, up] {
        // SAFETY: the source is live or null; the event is owned here and released by `Cf`
        if let Some(ev) = Cf::owned(unsafe { CGEventCreateMouseEvent(source_ref, kind, p, button) }) {
            // SAFETY: `ev` is a live event; field 1 is the click count, which web content reads
            // to tell a click from a bare press; tap 0 is the HID event tap
            unsafe {
                CGEventSetFlags(ev.0, 0);
                if kind != 5 {
                    CGEventSetIntegerValueField(ev.0, 1, 1);
                }
                CGEventPost(0, ev.0);
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn post_key(code: u16, flags: u64, text: Option<&[u16]>) {
    let source = private_source();
    let source_ref = source.as_ref().map_or(std::ptr::null(), |s| s.0);
    for down in [1u8, 0] {
        // SAFETY: the source is live or null; the event is owned here and released by `Cf`
        if let Some(ev) = Cf::owned(unsafe { CGEventCreateKeyboardEvent(source_ref, code, down) }) {
            // SAFETY: `ev` is a live event, and `text` (when given) outlives the call, which copies it
            unsafe {
                // Always explicit, so nothing is inherited: the modifiers asked for, or none
                CGEventSetFlags(ev.0, if text.is_some() { 0 } else { flags });
                if let Some(t) = text {
                    CGEventKeyboardSetUnicodeString(ev.0, t.len(), t.as_ptr());
                }
                CGEventPost(0, ev.0);
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

/// Type text as Unicode key events, which do not go through the keyboard layout or input method
fn post_text(text: &str) {
    let mut chunk: Vec<u16> = Vec::new();
    let flush = |chunk: &mut Vec<u16>| {
        if !chunk.is_empty() {
            post_key(0, 0, Some(chunk));
            chunk.clear();
        }
    };
    for ch in text.chars() {
        if ch == '\n' {
            flush(&mut chunk);
            post_key(36, 0, None);
            continue;
        }
        let mut buf = [0u16; 2];
        chunk.extend_from_slice(ch.encode_utf16(&mut buf));
        if chunk.len() >= 16 {
            flush(&mut chunk);
        }
    }
    flush(&mut chunk);
}

/// Parse `cmd+shift+a`, `enter`, `alt+f4` … into a virtual key code and modifier flags
fn parse_keys(keys: &str) -> Result<(u16, u64)> {
    let mut flags = 0u64;
    let mut code = None;
    for part in keys.split('+').map(str::trim) {
        match part {
            "cmd" | "command" | "meta" | "win" | "super" => flags |= 0x0010_0000,
            "shift" => flags |= 0x0002_0000,
            "ctrl" | "control" => flags |= 0x0004_0000,
            "alt" | "option" | "opt" => flags |= 0x0008_0000,
            k => code = Some(key_code(k).with_context(|| format!("unsupported key `{k}` on macOS"))?),
        }
    }
    Ok((code.with_context(|| format!("`{keys}` names no key, only modifiers"))?, flags))
}

fn key_code(k: &str) -> Option<u16> {
    const ANSI: &[(char, u16)] = &[
        ('a', 0), ('s', 1), ('d', 2), ('f', 3), ('h', 4), ('g', 5), ('z', 6), ('x', 7), ('c', 8), ('v', 9),
        ('b', 11), ('q', 12), ('w', 13), ('e', 14), ('r', 15), ('y', 16), ('t', 17), ('1', 18), ('2', 19),
        ('3', 20), ('4', 21), ('6', 22), ('5', 23), ('=', 24), ('9', 25), ('7', 26), ('-', 27), ('8', 28),
        ('0', 29), (']', 30), ('o', 31), ('u', 32), ('[', 33), ('i', 34), ('p', 35), ('l', 37), ('j', 38),
        ('\'', 39), ('k', 40), (';', 41), ('\\', 42), (',', 43), ('/', 44), ('n', 45), ('m', 46), ('.', 47),
        ('`', 50),
    ];
    Some(match k {
        "enter" | "return" => 36,
        "tab" => 48,
        "space" => 49,
        "backspace" | "back" => 51,
        "delete" | "del" => 117,
        "escape" | "esc" => 53,
        "home" => 115,
        "end" => 119,
        "pageup" | "pgup" => 116,
        "pagedown" | "pgdn" => 121,
        "left" => 123,
        "right" => 124,
        "down" => 125,
        "up" => 126,
        "f1" => 122,
        "f2" => 120,
        "f3" => 99,
        "f4" => 118,
        "f5" => 96,
        "f6" => 97,
        "f7" => 98,
        "f8" => 100,
        "f9" => 101,
        "f10" => 109,
        "f11" => 103,
        "f12" => 111,
        _ => {
            let mut it = k.chars();
            let (c, None) = (it.next()?, it.next()) else { return None };
            ANSI.iter().find(|(ch, _)| *ch == c).map(|(_, code)| *code)?
        }
    })
}

/// Number of elements under `el`, itself included, counting no further than `cap`
fn count_elements(el: &Cf, cap: usize) -> usize {
    let mut n = 1;
    for k in el.attr("AXChildren").map(|c| c.items()).unwrap_or_default() {
        if n >= cap {
            break;
        }
        n += count_elements(&k, cap - n);
    }
    n
}

/// An element that carries no information of its own: an unnamed container, or an icon-font glyph
fn is_noise(n: &Node) -> bool {
    if !n.actions.is_empty() || !n.automation_id.is_empty() || !n.name.is_empty() {
        return false;
    }
    let private_use = |c: char| matches!(c as u32, 0xE000..=0xF8FF | 0xF0000..=0x10FFFF);
    match n.role.as_str() {
        "group" | "unknown" | "element" => n.value.is_none(),
        "statictext" | "image" => n.value.as_deref().is_none_or(|v| v.chars().all(|c| private_use(c) || c.is_whitespace())),
        _ => false,
    }
}

/// Nodes and live elements of one tree walk, by id
#[derive(Default)]
struct Snapshot {
    nodes: HashMap<u32, Node>,
    els: HashMap<u32, Cf>,
    pid: Option<u32>,
    /// Id of the window element the walk started from
    window: Option<u32>,
}

pub struct Mac {
    /// The snapshot element ids resolve against
    live: Snapshot,
    /// Monotonic element ID counter so stale IDs from older trees are never reused
    next_id: u32,
    /// Result of the last `no_cache` tree, promoted to `live` by `commit_staged`
    staged: Option<Snapshot>,
    /// Chromium/Electron processes already asked to build their accessibility tree
    web_ax_enabled: Vec<u32>,
    /// Processes whose first read has already been given time to fill in
    settled: Vec<u32>,
}

impl Mac {
    pub fn new() -> Result<Self> {
        // Do not let one unresponsive application stall every call for the default 6 s per attribute.
        // SAFETY: the system-wide element is a valid target for the process-wide timeout
        if let Some(sys) = Cf::owned(unsafe { AXUIElementCreateSystemWide() }) {
            unsafe { AXUIElementSetMessagingTimeout(sys.0, 1.5) };
        }
        Ok(Self { live: Snapshot::default(), next_id: 1, staged: None, web_ax_enabled: Vec::new(), settled: Vec::new() })
    }

    fn run_jxa(script: &str) -> Result<String> {
        let out = Command::new("osascript")
            .args(["-l", "JavaScript", "-e", script])
            .output()
            .context("run osascript (JXA)")?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            bail!("macOS scripting error: {err}");
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).unwrap_or(1);
        id
    }

    /// Every top-level window as (pid, element, title), front application first
    fn all_windows(pid: Option<u32>) -> Vec<(u32, Cf, String)> {
        let mut out = Vec::new();
        for p in window_owner_pids().into_iter().filter(|p| pid.is_none_or(|want| want == *p)) {
            let Some(app) = app_element(p) else { continue };
            let Some(wins) = app.attr("AXWindows") else { continue };
            let app_name = app.attr_text("AXTitle");
            for w in wins.items() {
                let title = w.attr_text("AXTitle");
                out.push((p, w, if title.is_empty() { app_name.clone() } else { title }));
            }
        }
        out
    }

    fn list_windows(&mut self) -> Result<Vec<Node>> {
        ensure_trusted()?;
        let mut nodes = Vec::new();
        for (pid, w, title) in Self::all_windows(None) {
            let id = self.alloc_id();
            nodes.push(Node {
                id,
                depth: 0,
                role: "window".into(),
                name: title,
                value: None,
                automation_id: String::new(),
                rect: w.rect(),
                states: vec![],
                actions: vec![],
                pid: Some(pid),
            });
        }
        Ok(nodes)
    }

    fn describe(&mut self, el: &Cf, depth: u32, pid: Option<u32>) -> Node {
        let role = el.attr_text("AXRole").trim_start_matches("AX").to_lowercase();
        let role = if role.is_empty() { "element".to_string() } else { role };
        let mut name = el.attr_text("AXTitle");
        if name.is_empty() {
            name = el.attr_text("AXDescription");
        }
        let subrole = el.attr_text("AXSubrole");
        // A tab is a radio button to macOS; the subrole tells them apart
        let is_tab = subrole == "AXTabButton";
        let role = if is_tab { "tab".to_string() } else { role };
        if name.is_empty() {
            // The window's title-bar buttons carry no title, only a subrole
            name = match subrole.as_str() {
                "AXCloseButton" => "close",
                "AXMinimizeButton" => "minimize",
                "AXZoomButton" | "AXFullScreenButton" => "zoom",
                _ => "",
            }
            .to_string();
        }
        let editable = ["textfield", "textarea", "combobox", "searchfield"].iter().any(|r| role.contains(r));
        // Web content reports an empty value on nearly every element; keep it only where it means something
        let value = el.attr("AXValue").and_then(|v| v.text()).filter(|v| v.len() < 200 && (editable || !v.is_empty()));
        let toggles = matches!(role.as_str(), "checkbox" | "radiobutton") || subrole == "AXSwitch";
        let mut states = Vec::new();
        if el.attr("AXFocused").is_some_and(|v| v.truthy()) {
            states.push("focused".to_string());
        }
        if el.attr("AXEnabled").is_some_and(|v| !v.truthy()) {
            states.push("disabled".to_string());
        }
        if value.as_deref() == Some("1") {
            if is_tab {
                states.push("selected".to_string());
            } else if toggles {
                states.push("on".to_string());
            }
        }
        let mut actions = Vec::new();
        if el.action_names().iter().any(|a| a == "AXPress") {
            actions.push(if toggles { "toggle" } else { "invoke" }.to_string());
        }
        if editable {
            actions.push("set_value".to_string());
        }
        Node {
            id: self.alloc_id(),
            depth: depth as u16,
            role,
            name,
            value,
            automation_id: el.attr_text("AXIdentifier"),
            rect: el.rect(),
            states,
            actions,
            pid,
        }
    }

    fn walk(&mut self, el: Cf, depth: u32, limits: (u32, usize), pid: Option<u32>, out: &mut Vec<Node>, snap: &mut Snapshot) -> bool {
        if out.len() >= limits.1 {
            return true;
        }
        let node = self.describe(&el, depth, pid);
        let kids = if depth < limits.0 { el.attr("AXChildren").map(|c| c.items()).unwrap_or_default() } else { Vec::new() };
        // Web and Electron apps wrap everything in dozens of anonymous containers and draw icons as
        // private-use glyphs. Neither tells an agent anything, so leave them out; a container's
        // children take its place at the same depth.
        let child_depth = if depth > 0 && is_noise(&node) {
            depth
        } else {
            snap.nodes.insert(node.id, node.clone());
            snap.els.insert(node.id, el);
            out.push(node);
            depth + 1
        };
        let mut truncated = false;
        for k in kids {
            truncated |= self.walk(k, child_depth, limits, None, out, snap);
        }
        truncated
    }

    fn tree(&mut self, window: Option<&str>, pid: Option<u32>, max_depth: u32, max_nodes: usize, no_cache: bool) -> Result<(Vec<Node>, bool)> {
        ensure_trusted()?;
        let want = window.unwrap_or("").to_lowercase();
        let target = Self::all_windows(pid).into_iter().find(|(_, _, title)| want.is_empty() || title.to_lowercase().contains(&want));
        let mut nodes = Vec::new();
        let mut snap = Snapshot::default();
        let mut truncated = false;
        if let Some((wpid, win, _)) = target {
            self.enable_web_accessibility(wpid, &win);
            self.settle_first_read(wpid, &win);
            snap.pid = Some(wpid);
            truncated = self.walk(win, 0, (max_depth, max_nodes), Some(wpid), &mut nodes, &mut snap);
            snap.window = nodes.first().map(|n| n.id);
        }
        if no_cache {
            self.staged = Some(snap);
        } else {
            self.live = snap;
            self.staged = None;
        }
        Ok((nodes, truncated))
    }

    /// Electron and other Chromium apps expose only an empty shell until an assistive client asks
    /// for more. `AXManualAccessibility` is that request; other apps reject the attribute.
    /// Frameworks that build their accessibility tree on demand (AccessKit, used by GPUI, egui
    /// and others) answer the first query with a bare window and fill it in on the next frame.
    /// The first time a process is read, give a nearly empty window a moment to grow.
    fn settle_first_read(&mut self, pid: u32, win: &Cf) {
        if self.settled.contains(&pid) {
            return;
        }
        self.settled.push(pid);
        let first = count_elements(win, 600);
        if first > 8 {
            return;
        }
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(1200) {
            std::thread::sleep(Duration::from_millis(60));
            if count_elements(win, 600) > first {
                // Growing: one more frame to finish
                std::thread::sleep(Duration::from_millis(60));
                break;
            }
        }
    }

    fn enable_web_accessibility(&mut self, pid: u32, win: &Cf) {
        if self.web_ax_enabled.contains(&pid) {
            return;
        }
        // SAFETY: kCFBooleanTrue is an immortal constant
        let yes = unsafe { kCFBooleanTrue };
        if !app_element(pid).is_some_and(|app| app.set("AXManualAccessibility", yes).is_ok()) {
            // Not a Chromium app, or one still starting up: ask again on the next read.
            return;
        }
        self.web_ax_enabled.push(pid);
        // The app builds its tree asynchronously after the first request, over several seconds
        // for a large window. Reading before it settles returns a shell or half a tree, so wait
        // until the element count stops growing.
        let start = Instant::now();
        let (mut last, mut stable) = (0, 0);
        while start.elapsed() < Duration::from_secs(8) {
            std::thread::sleep(Duration::from_millis(250));
            let n = count_elements(win, 600);
            stable = if n == last { stable + 1 } else { 0 };
            last = n;
            // Populated and unchanged for half a second. A window that stays tiny costs the
            // full eight seconds, once per process.
            if n > 30 && stable >= 2 {
                break;
            }
        }
    }

    /// Promote the staged `no_cache` snapshot, but only if it is the one that holds `id`.
    fn commit_staged(&mut self, id: u32) -> Result<()> {
        match self.staged.take() {
            Some(snap) if snap.nodes.contains_key(&id) => {
                self.live = snap;
                Ok(())
            }
            _ => bail!("staged snapshot is gone; run `tree`"),
        }
    }

    fn el(&self, p: &Value) -> Result<(u32, &Cf, &Node)> {
        let id = p.get("id").and_then(Value::as_u64).context("missing id")? as u32;
        let el = self.live.els.get(&id).with_context(|| format!("unknown id {id}; run `tree` first"))?;
        let node = self.live.nodes.get(&id).with_context(|| format!("unknown id {id}; run `tree` first"))?;
        Ok((id, el, node))
    }

    /// Bring the application of the current tree to the front and focus `el`, so key events reach it
    fn focus(&self, el: &Cf) -> Result<()> {
        self.activate()?;
        // SAFETY: kCFBooleanTrue is an immortal constant
        el.set("AXFocused", unsafe { kCFBooleanTrue })?;
        std::thread::sleep(Duration::from_millis(150));
        Ok(())
    }

    /// Bring the application and window of the current tree to the front. Synthetic mouse and key
    /// events go to whatever is on top, so they are only sent once this has happened.
    fn activate(&self) -> Result<()> {
        // SAFETY: kCFBooleanTrue is an immortal constant
        let yes = unsafe { kCFBooleanTrue };
        if let Some(win) = self.live.window.and_then(|id| self.live.els.get(&id)) {
            let _ = win.perform("AXRaise");
        }
        if let Some(app) = self.live.pid.and_then(app_element) {
            let _ = app.set("AXFrontmost", yes);
            // Activation is asynchronous. Keys posted before it finishes go to whichever
            // application is still in front, so wait for it and refuse to type blind.
            let start = Instant::now();
            while !app.attr("AXFrontmost").is_some_and(|v| v.truthy()) {
                if start.elapsed() > Duration::from_millis(2000) {
                    bail!("could not bring the application to the front, so no input was sent");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        Ok(())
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
                    let (nodes, _) = self.tree(win, pid, 8, 300, true)?;
                    if let Some(found) = nodes.into_iter().find(|n| {
                        n.name.to_lowercase().contains(&text) || n.value.as_deref().is_some_and(|v| v.to_lowercase().contains(&text))
                    }) {
                        // Make the returned id actionable right away.
                        self.commit_staged(found.id)?;
                        return Ok(json!({ "node": found, "elapsed_ms": start.elapsed().as_millis() as u64 }));
                    }
                    if start.elapsed() >= timeout {
                        bail!("timed out waiting for `{text}`");
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            "invoke" | "toggle" | "select" => {
                let (id, el, node) = self.el(p)?;
                if method == "toggle" && !node.actions.iter().any(|a| a == "toggle") {
                    bail!("element #{id} is a {}, not something that toggles", node.role);
                }
                el.perform("AXPress")?;
                if method == "toggle" {
                    let on = el.attr("AXValue").is_some_and(|v| v.truthy());
                    return Ok(json!({ "ok": format!("toggled #{id} {}", if on { "on" } else { "off" }) }));
                }
                Ok(json!({ "ok": format!("invoked #{id}") }))
            }
            "focus" => {
                let (id, el, _) = self.el(p)?;
                self.focus(el)?;
                Ok(json!({ "ok": format!("focused #{id}") }))
            }
            "click" => {
                ensure_trusted()?;
                let (x, y) = if p.get("id").is_some() {
                    // The element is only clickable if its window is on top, and its position
                    // is read live because the window may have moved since `tree`.
                    self.activate()?;
                    std::thread::sleep(Duration::from_millis(120));
                    let (_, el, _) = self.el(p)?;
                    let r = el.rect();
                    (r[0] + r[2] / 2, r[1] + r[3] / 2)
                } else {
                    (
                        p.get("x").and_then(Value::as_i64).context("missing id or x/y")? as i32,
                        p.get("y").and_then(Value::as_i64).context("missing id or x/y")? as i32,
                    )
                };
                post_mouse(x, y, p.get("button").and_then(Value::as_str) == Some("right"));
                Ok(json!({ "ok": format!("clicked ({x}, {y})") }))
            }
            "set_value" => {
                let (id, el, _) = self.el(p)?;
                let text = p.get("value").or_else(|| p.get("text")).and_then(Value::as_str).context("missing value")?;
                if el.set("AXValue", Cf::str(text).0).is_ok() {
                    return Ok(json!({ "ok": format!("set_value #{id}") }));
                }
                // Not settable through Accessibility: focus it, select all and type over it.
                self.focus(el)?;
                post_key(0, 0x0010_0000, None);
                post_text(text);
                Ok(json!({ "ok": format!("set_value #{id} (typed)") }))
            }
            "type" => {
                ensure_trusted()?;
                let text = p.get("text").or_else(|| p.get("value")).and_then(Value::as_str).context("missing text")?;
                if p.get("id").is_some() {
                    let (_, el, _) = self.el(p)?;
                    self.focus(el)?;
                }
                post_text(text);
                Ok(json!({ "ok": "typed" }))
            }
            "key" => {
                ensure_trusted()?;
                let keys = p.get("keys").and_then(Value::as_str).context("missing keys")?.to_lowercase();
                let (code, flags) = parse_keys(&keys)?;
                post_key(code, flags, None);
                Ok(json!({ "ok": format!("key {keys}") }))
            }
            "shot" => {
                let tmp = std::env::temp_dir().join(format!("playdesk-shot-{}.png", std::process::id()));
                let out_path = p.get("path").and_then(Value::as_str).map(std::path::PathBuf::from).unwrap_or_else(|| tmp.clone());
                let mut cmd = Command::new("screencapture");
                cmd.arg("-x");
                if let Some(id) = p.get("id").and_then(Value::as_u64) {
                    let n = self.live.nodes.get(&(id as u32)).with_context(|| format!("unknown id {id}; run tree first"))?;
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
                let spawn = |prog: &str, args: &[String]| {
                    Command::new(prog)
                        .args(args)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                };
                let child = match spawn(cmd, &args) {
                    // A bare application name such as `Calculator` is not on PATH: hand it to `open -a`.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound && !cmd.contains('/') => {
                        let mut open_args = vec!["-a".to_string(), cmd.to_string()];
                        if !args.is_empty() {
                            open_args.push("--args".to_string());
                            open_args.extend(args.iter().cloned());
                        }
                        let st = Command::new("open").args(&open_args).stderr(std::process::Stdio::null()).status().context("run open")?;
                        if !st.success() {
                            bail!("start {cmd}: no such program or application");
                        }
                        return Ok(json!({ "ok": format!("opened application {cmd}") }));
                    }
                    r => r.with_context(|| format!("start {cmd}"))?,
                };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_names_and_modifiers_parse() {
        assert_eq!(parse_keys("enter").unwrap(), (36, 0));
        assert_eq!(parse_keys("back").unwrap(), parse_keys("backspace").unwrap());
        assert_eq!(parse_keys("cmd+a").unwrap(), (0, 0x0010_0000));
        assert_eq!(parse_keys("ctrl+shift+l").unwrap(), (37, 0x0006_0000));
        assert_eq!(parse_keys("alt+f4").unwrap(), (118, 0x0008_0000));
        assert!(parse_keys("cmd").is_err());
        assert!(parse_keys("hyperkey").is_err());
    }

    #[test]
    fn cf_values_convert_to_text() {
        let s = Cf::str("héllo ✓");
        assert_eq!(s.text().as_deref(), Some("héllo ✓"));
        // SAFETY: kCFBooleanTrue is an immortal constant
        let t = Cf::retained(unsafe { kCFBooleanTrue }).unwrap();
        assert!(t.truthy());
        assert!(s.items().is_empty());
    }
}
