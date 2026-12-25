//! macOS desktop host: the Accessibility API (AXUIElement) for the tree and semantic actions,
//! CoreGraphics events for mouse and keyboard, `screencapture` for PNG verification shots,
//! and `ps`/`system_profiler` for metrics.
//!
//! Requires Accessibility permission for the app that runs the host (the terminal, or whatever
//! launched it) in System Settings → Privacy & Security → Accessibility. `shot` additionally
//! needs Screen Recording.

use crate::host::{COVERED, MINIMIZED, Platform, Recent, Written, covered, no_window, pick_window, png_dimensions, stale, until};
use crate::proto::Node;
use anyhow::{Context, Result, bail};
use base64::Engine;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::c_void;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

type CFTypeRef = *const c_void;
type AXError = i32;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

/// Characters of a text, in UTF-16 units
#[repr(C)]
struct CFRange {
    location: isize,
    length: isize,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: CFTypeRef;
    static kCFBooleanFalse: CFTypeRef;
    fn CFEqual(a: CFTypeRef, b: CFTypeRef) -> u8;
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
    fn AXUIElementIsAttributeSettable(el: CFTypeRef, attr: CFTypeRef, out: *mut u8) -> AXError;
    fn AXUIElementSetAttributeValue(el: CFTypeRef, attr: CFTypeRef, value: CFTypeRef) -> AXError;
    fn AXUIElementCopyActionNames(el: CFTypeRef, out: *mut CFTypeRef) -> AXError;
    fn AXUIElementPerformAction(el: CFTypeRef, action: CFTypeRef) -> AXError;
    fn AXValueCreate(kind: u32, value: *const c_void) -> CFTypeRef;
    fn AXValueGetValue(value: CFTypeRef, kind: u32, out: *mut c_void) -> u8;
    fn CGSessionCopyCurrentDictionary() -> CFTypeRef;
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
const AX_VALUE_RANGE: u32 = 4;
/// Longest a single request to an application may take
const ANSWER_SECS: f32 = 1.5;
/// Longest reading one window may take
const WALK_LIMIT: Duration = Duration::from_secs(20);
/// Longest text read from one element
const MAX_TEXT: usize = 20_000;
/// Reads that ran into `ANSWER_SECS` since this was last reset
static UNANSWERED: AtomicU32 = AtomicU32::new(0);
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
        let start = Instant::now();
        // SAFETY: both arguments are live objects and `out` is a valid place for the result
        let err = unsafe { AXUIElementCopyAttributeValue(self.0, key.0, &mut out) };
        if err != 0 {
            if err == -25204 && start.elapsed() > Duration::from_secs(1) {
                UNANSWERED.fetch_add(1, Ordering::Relaxed);
            }
            return None;
        }
        Cf::owned(out)
    }

    fn attr_text(&self, name: &str) -> String {
        self.attr(name).and_then(|v| v.text()).unwrap_or_default()
    }

    /// An AXValue-wrapped CGPoint or CGSize attribute as two numbers
    fn attr_pair(&self, name: &str, kind: u32) -> Option<[i32; 2]> {
        let v = self.attr(name)?;
        let mut p = CGPoint::default();
        // SAFETY: CGPoint and CGSize are both two f64s; a type mismatch makes the call fail
        let ok = unsafe { AXValueGetValue(v.0, kind, (&raw mut p).cast()) } != 0;
        ok.then_some([p.x as i32, p.y as i32])
    }

    fn rect(&self) -> Option<[i32; 4]> {
        let [x, y] = self.attr_pair("AXPosition", AX_VALUE_POINT)?;
        let [w, h] = self.attr_pair("AXSize", AX_VALUE_SIZE)?;
        Some([x, y, w, h])
    }

    /// The element's text or state, cut at `MAX_TEXT`
    fn value(&self) -> Option<String> {
        self.attr("AXValue").and_then(|v| v.text()).map(|mut s| {
            if let Some((end, _)) = s.char_indices().nth(MAX_TEXT) {
                s.truncate(end);
            }
            s
        })
    }

    fn can_set(&self, attr: &str) -> bool {
        let (key, mut out) = (Cf::str(attr), 0u8);
        // SAFETY: both arguments are live objects and `out` is a valid place for the result
        unsafe { AXUIElementIsAttributeSettable(self.0, key.0, &mut out) == 0 && out != 0 }
    }

    fn same(&self, other: &Cf) -> bool {
        // SAFETY: both are live CF objects
        unsafe { CFEqual(self.0, other.0) != 0 }
    }

    /// The element and everything that contains it, innermost first
    fn lineage(&self) -> impl Iterator<Item = Cf> {
        std::iter::successors(Cf::retained(self.0), |e| e.attr("AXParent")).take(64)
    }

    /// Role, subrole and name
    fn identity(&self) -> (String, String, String) {
        let role = self.attr_text("AXRole").trim_start_matches("AX").to_lowercase();
        let subrole = self.attr_text("AXSubrole");
        // A tab is a radio button to macOS; the subrole tells them apart
        let role = match (subrole.as_str(), role.as_str()) {
            ("AXTabButton", _) => "tab".to_string(),
            (_, "") => "element".to_string(),
            _ => role,
        };
        let mut name = self.attr_text("AXTitle");
        if name.is_empty() {
            name = self.attr_text("AXDescription");
        }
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
        (role, subrole, name)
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
        -25204 => bail!("the application did not answer in time (it may be busy or gone); re-run `tree` to see whether this took effect"),
        -25212 => bail!("the element has no value for this"),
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

/// Behind the lock screen applications do not show their windows to anyone
fn screen_locked() -> bool {
    // SAFETY: no arguments; the result is an owned CFDictionary, or null outside a desktop session
    let Some(session) = Cf::owned(unsafe { CGSessionCopyCurrentDictionary() }) else { return false };
    let key = Cf::str("CGSSessionScreenIsLocked");
    // SAFETY: `session` is a CFDictionary and `key` a CFString
    Cf::retained(unsafe { CFDictionaryGetValue(session.0, key.0) }).is_some_and(|v| v.truthy())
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

/// Why nobody can see the window of `pid` at `rect`, if that is so. Applications stop drawing such
/// a window, and those that draw everything themselves (GPUI) stop updating its elements too.
fn unseen(pid: u32, win: &Cf) -> Option<&'static str> {
    if win.attr("AXMinimized").is_some_and(|v| v.truthy()) {
        return Some(MINIMIZED);
    }
    let rect = win.rect().filter(|r| r[2] > 0 && r[3] > 0)?;
    // SAFETY: option 1 lists the windows on screen, front to back; the result is an owned CFArray
    let list = Cf::owned(unsafe { CGWindowListCopyWindowInfo(1, 0) })?;
    let get = |d: &Cf, k: &str| -> Option<f64> {
        let k = Cf::str(k);
        // SAFETY: `d` is a CFDictionary and `k` a CFString key
        Cf::retained(unsafe { CFDictionaryGetValue(d.0, k.0) })?.text()?.parse().ok()
    };
    let mut above = Vec::new();
    for w in list.items() {
        let bounds = Cf::str("kCGWindowBounds");
        // SAFETY: `w` is a CFDictionary from the window list and `bounds` a CFString key
        let Some(b) = Cf::retained(unsafe { CFDictionaryGetValue(w.0, bounds.0) }) else { continue };
        let [x, y, width, height] = ["X", "Y", "Width", "Height"].map(|k| get(&b, k).unwrap_or_default().round() as i32);
        let same = [x, y, width, height].iter().zip(rect).all(|(a, b)| (a - b).abs() <= 1);
        if same && get(&w, "kCGWindowOwnerPID") == Some(f64::from(pid)) {
            return covered(rect, &above).then_some(COVERED);
        }
        // Normal and floating windows. What lies above those (menu bar, Dock, overlays) is
        // small, or large and mostly transparent.
        if get(&w, "kCGWindowLayer").is_some_and(|l| (0.0..=3.0).contains(&l)) && get(&w, "kCGWindowAlpha").is_none_or(|a| a >= 1.0) {
            above.push([x, y, width, height]);
        }
    }
    None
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
    // Web content offers to scroll to every element
    if n.actions.iter().any(|a| a != "scroll_into_view") || !n.automation_id.is_empty() || !n.name.is_empty() {
        return false;
    }
    let private_use = |c: char| matches!(c as u32, 0xE000..=0xF8FF | 0xF0000..=0x10FFFF);
    match n.role.as_str() {
        "group" | "unknown" | "element" => n.value.is_none(),
        "statictext" | "image" => n.value.as_deref().is_none_or(|v| v.chars().all(|c| private_use(c) || c.is_whitespace())),
        _ => false,
    }
}

/// The part of `clip` inside `r`
fn intersect(clip: [i32; 4], r: [i32; 4]) -> [i32; 4] {
    let (x, y) = (clip[0].max(r[0]), clip[1].max(r[1]));
    [x, y, (clip[0] + clip[2]).min(r[0] + r[2]) - x, (clip[1] + clip[3]).min(r[1] + r[3]) - y]
}

/// Whether nothing of `r` shows inside `clip`. An element without a size says nothing about
/// where its content is.
fn outside(clip: [i32; 4], r: [i32; 4]) -> bool {
    let i = intersect(clip, r);
    r[2] > 0 && r[3] > 0 && (i[2] <= 0 || i[3] <= 0)
}

/// Limits and results of one tree walk
struct Walk {
    max_depth: u32,
    max_nodes: usize,
    /// Include what is scrolled out of view
    all: bool,
    start: Instant,
    nodes: Vec<Node>,
    snap: Snapshot,
    truncated: bool,
    /// Elements left out because they are scrolled out of view
    hidden: usize,
}

/// An element looked up by id
struct Target<'a> {
    id: u32,
    el: &'a Cf,
    node: &'a Node,
    snap: &'a Snapshot,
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
    /// The snapshots element ids resolve against
    recent: Recent<Snapshot>,
    /// Monotonic element ID counter so stale IDs from older trees are never reused
    next_id: u32,
    /// Result of the last `no_cache` tree, promoted to `recent` by `commit_staged`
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
            unsafe { AXUIElementSetMessagingTimeout(sys.0, ANSWER_SECS) };
        }
        Ok(Self { recent: Recent::new(), next_id: 1, staged: None, web_ax_enabled: Vec::new(), settled: Vec::new() })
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
        let mut snap = Snapshot::default();
        for (pid, w, title) in Self::all_windows(None) {
            let id = self.alloc_id();
            let node = Node {
                id,
                depth: 0,
                role: "window".into(),
                name: title,
                value: None,
                automation_id: String::new(),
                rect: w.rect().unwrap_or_default(),
                states: vec![],
                actions: vec![],
                pid: Some(pid),
            };
            snap.nodes.insert(id, node.clone());
            snap.els.insert(id, w);
            nodes.push(node);
        }
        self.recent.push(snap);
        Ok(nodes)
    }

    fn describe(&mut self, el: &Cf, depth: u32, pid: Option<u32>) -> Node {
        let (role, subrole, name) = el.identity();
        let is_tab = role == "tab";
        let editable = ["textfield", "textarea", "combobox", "searchfield"].iter().any(|r| role.contains(r));
        // Web content reports an empty value on nearly every element; keep it only where it means something
        let value = el.value().filter(|v| editable || !v.is_empty());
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
        let offered = el.action_names();
        if offered.iter().any(|a| a == "AXPress") {
            actions.push(if toggles { "toggle" } else { "invoke" }.to_string());
        }
        if editable {
            actions.push("set_value".to_string());
        }
        if matches!(role.as_str(), "popupbutton" | "menubutton" | "combobox" | "disclosuretriangle") {
            actions.push("expand".to_string());
        }
        if offered.iter().any(|a| a == "AXScrollToVisible") {
            actions.push("scroll_into_view".to_string());
        }
        Node {
            id: self.alloc_id(),
            depth: depth as u16,
            role,
            name,
            value,
            automation_id: el.attr_text("AXIdentifier"),
            rect: el.rect().unwrap_or_default(),
            states,
            actions,
            pid,
        }
    }

    /// Read `el` and what is below it. `clip` is the visible part of the scroll area around it.
    fn walk(&mut self, el: Cf, depth: u32, pid: Option<u32>, clip: Option<[i32; 4]>, w: &mut Walk) {
        if w.nodes.len() >= w.max_nodes || w.start.elapsed() > WALK_LIMIT || UNANSWERED.load(Ordering::Relaxed) > 1 {
            w.truncated = true;
            return;
        }
        let mut node = self.describe(&el, depth, pid);
        if clip.is_some_and(|c| outside(c, node.rect)) {
            if !w.all {
                w.hidden += 1;
                return;
            }
            node.states.push("offscreen".to_string());
        }
        let clip = match node.role.as_str() {
            "scrollarea" if node.rect[2] > 0 && node.rect[3] > 0 => Some(clip.map_or(node.rect, |c| intersect(c, node.rect))),
            // These open on top of the area they belong to
            "menu" | "popover" | "sheet" | "window" => None,
            _ => clip,
        };
        let kids = if depth < w.max_depth { el.attr("AXChildren").map(|c| c.items()).unwrap_or_default() } else { Vec::new() };
        // Web and Electron apps wrap everything in dozens of anonymous containers and draw icons as
        // private-use glyphs. Neither tells an agent anything, so leave them out; a container's
        // children take its place at the same depth.
        let child_depth = if depth > 0 && is_noise(&node) {
            depth
        } else {
            w.snap.nodes.insert(node.id, node.clone());
            w.snap.els.insert(node.id, el);
            w.nodes.push(node);
            depth + 1
        };
        for k in kids {
            self.walk(k, child_depth, None, clip, w);
        }
    }

    fn find_window(window: Option<&str>, pid: Option<u32>) -> Result<(u32, Cf)> {
        UNANSWERED.store(0, Ordering::Relaxed);
        let windows = Self::all_windows(pid).into_iter().map(|(pid, win, title)| ((pid, win), title));
        let found = pick_window(windows, window.unwrap_or(""));
        match (found, UNANSWERED.load(Ordering::Relaxed)) {
            (Some(found), _) => Ok(found),
            (None, _) if screen_locked() => bail!("the screen is locked, so no windows can be read; unlock the Mac first"),
            (None, silent) => Err(no_window(silent as usize)),
        }
    }

    fn tree(&mut self, p: &Value) -> Result<Value> {
        ensure_trusted()?;
        let (window, pid) = window_params(p);
        let number = |key: &str, default: u64| p.get(key).and_then(Value::as_u64).unwrap_or(default);
        let flag = |key: &str| p.get(key).and_then(Value::as_bool).unwrap_or(false);
        let mut walk = Walk {
            max_depth: number("depth", 14) as u32,
            max_nodes: number("max", 400) as usize,
            all: flag("all"),
            start: Instant::now(),
            nodes: Vec::new(),
            snap: Snapshot::default(),
            truncated: false,
            hidden: 0,
        };
        let (wpid, win) = Self::find_window(window, pid)?;
        // Only this application's silence counts, not that of others passed on the way here
        UNANSWERED.store(0, Ordering::Relaxed);
        self.enable_web_accessibility(wpid, &win);
        let unseen = unseen(wpid, &win);
        // Nothing appears in a window that is not drawn; wait for it once it can be seen
        if unseen.is_none() {
            self.settle_first_read(wpid, &win);
        }
        walk.start = Instant::now();
        walk.snap.pid = Some(wpid);
        self.walk(win, 0, Some(wpid), None, &mut walk);
        if UNANSWERED.load(Ordering::Relaxed) > 1 {
            bail!("the application (pid {wpid}) is not responding");
        }
        walk.snap.window = walk.nodes.first().map(|n| n.id);
        if let (Some(why), Some(first)) = (unseen, walk.nodes.first_mut()) {
            first.states.push(why.to_string());
        }
        if flag("no_cache") {
            self.staged = Some(walk.snap);
        } else {
            self.recent.push(walk.snap);
            self.staged = None;
        }
        Ok(json!({ "nodes": walk.nodes, "truncated": walk.truncated, "hidden": walk.hidden }))
    }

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

    /// Electron and other Chromium apps expose only an empty shell until an assistive client asks
    /// for more. `AXManualAccessibility` is that request; other apps reject the attribute.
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
                self.recent.push(snap);
                Ok(())
            }
            _ => bail!("staged snapshot is gone; run `tree`"),
        }
    }

    fn el(&self, p: &Value) -> Result<Target<'_>> {
        let id = p.get("id").and_then(Value::as_u64).context("missing id")? as u32;
        let (target, newest) = self
            .recent
            .find(|snap| Some(Target { id, el: snap.els.get(&id)?, node: snap.nodes.get(&id)?, snap }))
            .with_context(|| format!("unknown id {id}; run `tree` first"))?;
        // Lists reuse their rows, so an element from an older tree may stand for something else now
        if !newest && target.node.depth > 0 {
            let (role, _, name) = target.el.identity();
            if (role.as_str(), name.as_str()) != (target.node.role.as_str(), target.node.name.as_str()) {
                return Err(stale(id, &format!("{} {:?}", target.node.role, target.node.name)));
            }
        }
        Ok(target)
    }

    /// Bring a window and its application to the front. Synthetic mouse and key events go to
    /// whatever is on top, so they are only sent once this has happened. With `keys`, also make
    /// sure it is this window of the application that gets them.
    fn bring_forward(pid: Option<u32>, win: Option<&Cf>, keys: bool) -> Result<()> {
        // SAFETY: kCFBooleanTrue is an immortal constant
        let yes = unsafe { kCFBooleanTrue };
        if let Some(win) = win {
            let _ = win.perform("AXRaise");
        }
        let Some(app) = pid.and_then(app_element) else { return Ok(()) };
        let _ = app.set("AXFrontmost", yes);
        // Activation is asynchronous. Keys posted before it finishes go to whichever
        // application is still in front, so wait for it and refuse to type blind.
        until(Duration::from_secs(2), || app.attr("AXFrontmost").filter(Cf::truthy))
            .context("could not bring the application to the front, so no input was sent")?;
        if keys && let Some(win) = win {
            let _ = win.set("AXMain", yes);
            let front = until(Duration::from_millis(500), || {
                let (key, main) = (app.attr("AXFocusedWindow"), app.attr("AXMainWindow"));
                let unknown = key.is_none() && main.is_none();
                (unknown || key.is_some_and(|w| w.same(win)) || main.is_some_and(|w| w.same(win))).then_some(())
            });
            front.context("another window of the application has the keyboard, so no keys were sent")?;
        }
        Ok(())
    }

    fn activate(t: &Target, keys: bool) -> Result<()> {
        let win = t.snap.window.map_or(Some(t.el), |id| t.snap.els.get(&id));
        Self::bring_forward(t.snap.pid.or(t.node.pid), win, keys)
    }

    /// Whether key events reach `t`: it, or something inside it, has the keyboard focus
    fn is_focused(t: &Target) -> bool {
        t.el.attr("AXFocused").is_some_and(|v| v.truthy())
            || t.snap
                .pid
                .or(t.node.pid)
                .and_then(app_element)
                .and_then(|app| app.attr("AXFocusedUIElement"))
                .is_some_and(|f| f.lineage().any(|e| e.same(t.el)))
    }

    /// Bring the window of `t` to the front and give it the keyboard focus
    fn focus(t: &Target) -> Result<()> {
        Self::activate(t, true)?;
        // SAFETY: kCFBooleanTrue is an immortal constant
        let asked = t.el.set("AXFocused", unsafe { kCFBooleanTrue });
        let focused = |ms| until(Duration::from_millis(ms), || Self::is_focused(t).then_some(())).is_some();
        if !focused(500) {
            // A click does what an ignored request did not, and in a text field it does nothing else
            if t.node.actions.iter().any(|a| a == "set_value") {
                let (x, y) = Self::click_point(t)?;
                post_mouse(x, y, false);
            }
            if !focused(500) {
                asked?;
                bail!("element #{} did not take the keyboard focus", t.id);
            }
        }
        std::thread::sleep(Duration::from_millis(100));
        Ok(())
    }

    /// The live rectangle of `t`; an error if it has none, which is not the same as (0, 0)
    fn bounds(t: &Target) -> Result<[i32; 4]> {
        t.el.rect()
            .filter(|r| r[2] > 0 && r[3] > 0)
            .with_context(|| format!("element #{} has no position on the screen; re-run `tree`, or use an action that needs none, such as `invoke`", t.id))
    }

    /// Whether the center of `el` shows, given the scroll areas and the window around it
    fn in_view(el: &Cf, r: [i32; 4]) -> bool {
        let (x, y) = (r[0] + r[2] / 2, r[1] + r[3] / 2);
        for up in el.lineage().skip(1) {
            let role = up.attr_text("AXRole");
            if role == "AXMenu" {
                break;
            }
            if matches!(role.as_str(), "AXScrollArea" | "AXWindow")
                && let Some(a) = up.rect()
                && !((a[0]..a[0] + a[2]).contains(&x) && (a[1]..a[1] + a[3]).contains(&y))
            {
                return false;
            }
        }
        true
    }

    /// Where to click `t`. Its position is read live, because the window may have moved since `tree`.
    fn click_point(t: &Target) -> Result<(i32, i32)> {
        let r = Self::bounds(t)?;
        if !Self::in_view(t.el, r) {
            bail!("element #{} is scrolled out of view, so a click would hit something else; use `scroll-into-view` first", t.id);
        }
        Ok((r[0] + r[2] / 2, r[1] + r[3] / 2))
    }

    fn toggle(t: &Target) -> Result<Value> {
        let id = t.id;
        if !t.node.actions.iter().any(|a| a == "toggle") {
            bail!("element #{id} is a {}, not something that toggles", t.node.role);
        }
        let name = |v: &str| match v {
            "0" => "off".to_string(),
            "1" => "on".to_string(),
            "2" => "mixed".to_string(),
            v => v.to_string(),
        };
        let before = t.el.value();
        if t.node.role == "radiobutton" && before.as_deref() == Some("1") {
            return Ok(json!({ "ok": format!("#{id} is already on") }));
        }
        t.el.perform("AXPress")?;
        // The press is only queued; the new state shows up a moment later
        let changed = until(Duration::from_secs(1), || t.el.value().filter(|v| Some(v) != before.as_ref()));
        match (changed, before) {
            (Some(now), _) => Ok(json!({ "ok": format!("toggled #{id} {}", name(&now)) })),
            (None, Some(before)) if t.el.value().is_some() => {
                bail!("pressed #{id}, but it still reads {}; re-run `tree` to see what the application did", name(&before))
            }
            _ => Ok(json!({ "ok": format!("pressed #{id}, whose state cannot be read back"), "verified": false })),
        }
    }

    /// Select everything in a text field, so that typing replaces it
    fn select_all(el: &Cf, current: &str) {
        if current.is_empty() {
            return;
        }
        let range = CFRange { location: 0, length: current.encode_utf16().count() as isize };
        // SAFETY: `range` is a live CFRange, which is what kind 4 asks for; the call copies it
        let value = Cf::owned(unsafe { AXValueCreate(AX_VALUE_RANGE, (&raw const range).cast()) });
        let selected = value.is_some_and(|v| el.set("AXSelectedTextRange", v.0).is_ok())
            && until(Duration::from_millis(300), || (el.attr_text("AXSelectedText") == current).then_some(())).is_some();
        if !selected {
            // Cmd+A works through the Edit menu, which not every application has
            post_key(0, 0x0010_0000, None);
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn set_value(t: &Target, text: &str) -> Result<Value> {
        let before = t.el.value();
        let secure = t.el.attr_text("AXSubrole") == "AXSecureTextField";
        let result = |limit: u64| {
            let read = || {
                let now = t.el.value();
                // A password field shows one dot per character
                match &now {
                    Some(v) if secure && v.chars().count() == text.chars().count() => Written::Yes,
                    Some(_) if secure => Written::Unreadable,
                    // An empty field may read as its placeholder
                    Some(v) if text.is_empty() && *v == t.el.attr_text("AXPlaceholderValue") => Written::Yes,
                    _ => Written::judge(text, before.as_deref(), now.as_deref()),
                }
            };
            until(Duration::from_millis(limit), || Some(read()).filter(|w| *w == Written::Yes)).unwrap_or_else(read)
        };
        let editable = t.node.actions.iter().any(|a| a == "set_value");
        // Web views ignore the new value of a field without the focus, or take it without telling
        // the page. Focus within the window is enough; it need not be in front.
        if editable {
            // SAFETY: kCFBooleanTrue is an immortal constant
            let _ = t.el.set("AXFocused", unsafe { kCFBooleanTrue });
            until(Duration::from_millis(200), || t.el.attr("AXFocused").filter(Cf::truthy));
        }
        // A password field of a web page always takes it without telling the page, so type those
        if !secure && t.el.set("AXValue", Cf::str(text).0).is_ok() {
            let written = result(500);
            if !matches!(written, Written::Unchanged | Written::Unreadable) {
                return written.reply(t.id);
            }
        }
        if !editable {
            bail!("element #{} is a {}, not a text field; to choose from a list, `invoke` it and then the item", t.id, t.node.role);
        }
        // Type over it, as a person would
        Self::focus(t)?;
        Self::select_all(t.el, before.as_deref().unwrap_or_default());
        if text.is_empty() {
            post_key(51, 0, None);
        } else {
            post_text(text);
        }
        result(1500).reply(t.id)
    }

    fn type_text(t: &Target, text: &str) -> Result<Value> {
        Self::focus(t)?;
        let before = t.el.value();
        post_text(text);
        // A newline may submit and clear the field, so an unchanged value proves nothing then
        if !text.is_empty() && !text.contains('\n') && t.node.actions.iter().any(|a| a == "set_value") && before.is_some() {
            until(Duration::from_millis(1500), || (t.el.value() != before).then_some(()))
                .with_context(|| format!("typed, but the text of #{} did not change", t.id))?;
        }
        Ok(json!({ "ok": "typed" }))
    }

    fn expand(t: &Target, open: bool) -> Result<Value> {
        let (el, id) = (t.el, t.id);
        let word = if open { "expanded" } else { "collapsed" };
        let done = || Ok(json!({ "ok": format!("#{id} {word}") }));
        // SAFETY: both are immortal constants
        let want = unsafe { if open { kCFBooleanTrue } else { kCFBooleanFalse } };
        // The triangle of a web page's <details> is only its label; what opens is around it
        let around = if t.node.role == "disclosuretriangle" { el.attr("AXParent") } else { None };
        for e in std::iter::once(el).chain(&around) {
            for attr in ["AXDisclosing", "AXExpanded", "AXValue"] {
                let state = || e.attr(attr).map(|v| v.truthy());
                let Some(now) = state() else { continue };
                let settable = attr != "AXValue" && e.can_set(attr);
                let means_it = match attr {
                    "AXValue" => t.node.role == "disclosuretriangle" && e.same(el) && el.action_names().iter().any(|a| a == "AXPress"),
                    // WebKit reports "not expanded" for every element, the page itself included
                    _ => settable || !e.lineage().skip(1).any(|up| up.attr_text("AXRole") == "AXWebArea" && up.attr(attr).is_some()),
                };
                if !means_it {
                    continue;
                }
                if now == open {
                    return Ok(json!({ "ok": format!("#{id} is already {word}") }));
                }
                let settled = || until(Duration::from_millis(500), || (state() == Some(open)).then_some(())).is_some();
                if (settable && e.set(attr, want).is_ok() && settled()) || (e.perform("AXPress").is_ok() && settled()) {
                    return done();
                }
                bail!("element #{id} could not be {word}");
            }
        }
        // Pop-up buttons report no state; their menu is there or it is not
        let menu = || el.attr("AXChildren").and_then(|c| c.items().into_iter().find(|k| k.attr_text("AXRole") == "AXMenu"));
        if menu().is_some() == open && t.node.actions.iter().any(|a| a == "expand") {
            return Ok(json!({ "ok": format!("#{id} is already {word}") }));
        }
        if !t.node.actions.iter().any(|a| a == "expand") {
            bail!("element #{id} is a {}, which does not expand", t.node.role);
        }
        // An open menu can keep the request from returning, so judge by the menu alone
        let asked = match menu() {
            Some(menu) => menu.perform("AXCancel"),
            None => el.perform("AXPress").or_else(|_| el.perform("AXShowMenu")),
        };
        if until(Duration::from_secs(1), || (menu().is_some() == open).then_some(())).is_some() {
            return done();
        }
        asked?;
        bail!("element #{id} could not be {word}")
    }

    fn scroll_into_view(t: &Target) -> Result<Value> {
        let visible = || Self::bounds(t).is_ok_and(|r| Self::in_view(t.el, r));
        if visible() {
            return Ok(json!({ "ok": format!("#{} is in view", t.id) }));
        }
        t.el.perform("AXScrollToVisible")?;
        until(Duration::from_secs(1), || visible().then_some(())).with_context(|| format!("asked to scroll to #{}, but it is still out of view", t.id))?;
        Ok(json!({ "ok": format!("scrolled to #{}", t.id) }))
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
  const title = String(w.kCGWindowName || w.kCGWindowOwnerName || "").toLowerCase();
  // An exact title wins over one that contains it
  if (!wantTitle || title === wantTitle) {{
    found = w.kCGWindowNumber;
    break;
  }}
  if (found === null && title.includes(wantTitle)) found = w.kCGWindowNumber;
}}
found === null ? "" : String(found);
"#
        );
        Self::run_jxa(&script).ok().and_then(|s| s.trim().parse::<u32>().ok())
    }
}

fn window_params(p: &Value) -> (Option<&str>, Option<u32>) {
    (p.get("window").and_then(Value::as_str), p.get("pid").and_then(Value::as_u64).map(|x| x as u32))
}

/// Bring the window named in the request, if there is one, to the front, ready for keys
fn aim_keys(p: &Value) -> Result<()> {
    let (window, pid) = window_params(p);
    if window.is_none() && pid.is_none() {
        return Ok(());
    }
    let (pid, win) = Mac::find_window(window, pid).context("no keys were sent")?;
    Mac::bring_forward(Some(pid), Some(&win), true)
}

impl Platform for Mac {
    fn handle(&mut self, method: &str, p: &Value) -> Result<Value> {
        match method {
            "windows" => Ok(json!({ "nodes": self.list_windows()? })),
            "tree" => self.tree(p),
            "commit_staged" => {
                let id = p.get("id").and_then(Value::as_u64).context("missing id")? as u32;
                self.commit_staged(id)?;
                Ok(json!({ "ok": true }))
            }
            "invoke" | "select" => {
                let t = self.el(p)?;
                t.el.perform("AXPress")?;
                Ok(json!({ "ok": format!("invoked #{}", t.id) }))
            }
            "toggle" => Self::toggle(&self.el(p)?),
            "expand" => Self::expand(&self.el(p)?, p.get("collapse").and_then(Value::as_bool) != Some(true)),
            "scroll_into_view" => Self::scroll_into_view(&self.el(p)?),
            "focus" => {
                let t = self.el(p)?;
                Self::focus(&t)?;
                Ok(json!({ "ok": format!("focused #{}", t.id) }))
            }
            "click" => {
                ensure_trusted()?;
                let (x, y) = if p.get("id").is_some() {
                    let t = self.el(p)?;
                    // The element is only clickable if its window is on top
                    Self::activate(&t, false)?;
                    std::thread::sleep(Duration::from_millis(120));
                    Self::click_point(&t)?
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
                let text = p.get("value").or_else(|| p.get("text")).and_then(Value::as_str).context("missing value")?;
                Self::set_value(&self.el(p)?, text)
            }
            "type" => {
                ensure_trusted()?;
                let text = p.get("text").or_else(|| p.get("value")).and_then(Value::as_str).context("missing text")?;
                if p.get("id").is_some() {
                    return Self::type_text(&self.el(p)?, text);
                }
                aim_keys(p)?;
                post_text(text);
                Ok(json!({ "ok": "typed" }))
            }
            "key" => {
                ensure_trusted()?;
                let keys = p.get("keys").and_then(Value::as_str).context("missing keys")?.to_lowercase();
                let (code, flags) = parse_keys(&keys)?;
                aim_keys(p)?;
                post_key(code, flags, None);
                Ok(json!({ "ok": format!("key {keys}") }))
            }
            "shot" => {
                let tmp = std::env::temp_dir().join(format!("playdesk-shot-{}.png", std::process::id()));
                let out_path = p.get("path").and_then(Value::as_str).map(std::path::PathBuf::from).unwrap_or_else(|| tmp.clone());
                let mut cmd = Command::new("screencapture");
                cmd.arg("-x");
                if p.get("id").is_some() {
                    let r = Self::bounds(&self.el(p)?)?;
                    cmd.args(["-R", &format!("{},{},{},{}", r[0], r[1], r[2], r[3])]);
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
    fn only_elements_wholly_outside_the_scroll_area_are_off_screen() {
        let area = [100, 100, 200, 100];
        assert!(!outside(area, [100, 180, 50, 40]), "partly visible");
        assert!(outside(area, [100, 200, 50, 40]), "just below");
        assert!(!outside(area, [0, 0, 0, 0]), "no size, nothing known");
        assert!(outside(intersect(area, [0, 0, 150, 150]), [160, 110, 10, 10]), "nested areas");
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
