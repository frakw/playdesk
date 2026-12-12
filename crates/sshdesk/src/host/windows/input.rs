//! Synthetic input with SendInput. Only works while the session has an active input desktop
//! (not when the session is disconnected or locked); prefer accessibility actions.

use anyhow::{Result, bail};
use std::time::Instant;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN};

fn send(inputs: &[INPUT]) -> Result<()> {
    let n = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if n as usize != inputs.len() {
        bail!("SendInput delivered {n} of {} events (is the session disconnected or locked? use accessibility actions instead)", inputs.len());
    }
    Ok(())
}

fn mouse(dx: i32, dy: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 } } }
}

/// Click at screen coordinates; returns how long the injection took in ms.
pub fn click(x: i32, y: i32, button: &str) -> Result<f64> {
    let (vx, vy, vw, vh) = unsafe {
        (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN), GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN))
    };
    if vw <= 0 || vh <= 0 {
        bail!("no virtual screen");
    }
    let ax = ((x - vx) as i64 * 65535 / (vw - 1).max(1) as i64) as i32;
    let ay = ((y - vy) as i64 * 65535 / (vh - 1).max(1) as i64) as i32;
    let (down, up) = match button {
        "left" => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        b => bail!("unknown button {b}"),
    };
    let abs = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    let t = Instant::now();
    send(&[mouse(ax, ay, abs), mouse(ax, ay, abs | down), mouse(ax, ay, abs | up)])?;
    Ok(t.elapsed().as_secs_f64() * 1000.0)
}

fn unicode(c: u16, up: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE;
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(0), wScan: c, dwFlags: flags, time: 0, dwExtraInfo: 0 } } }
}

fn vk(k: VIRTUAL_KEY, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: k, wScan: 0, dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) }, time: 0, dwExtraInfo: 0 } },
    }
}

/// Type text as Unicode characters (bypasses the keyboard layout and IME).
pub fn type_text(text: &str) -> Result<()> {
    let mut ev = Vec::new();
    for c in text.encode_utf16() {
        ev.push(unicode(c, false));
        ev.push(unicode(c, true));
    }
    send(&ev)
}

fn key_of(name: &str) -> Result<VIRTUAL_KEY> {
    let n = name.to_lowercase();
    Ok(match n.as_str() {
        "ctrl" | "control" => VK_CONTROL,
        "shift" => VK_SHIFT,
        "alt" => VK_MENU,
        "win" | "super" | "cmd" => VK_LWIN,
        "enter" | "return" => VK_RETURN,
        "esc" | "escape" => VK_ESCAPE,
        "tab" => VK_TAB,
        "space" => VK_SPACE,
        "backspace" => VK_BACK,
        "delete" | "del" => VK_DELETE,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" => VK_PRIOR,
        "pagedown" => VK_NEXT,
        f if f.starts_with('f') && f.len() <= 3 && f[1..].parse::<u16>().is_ok_and(|x| (1..=24).contains(&x)) => VIRTUAL_KEY(VK_F1.0 + f[1..].parse::<u16>()? - 1),
        c if c.len() == 1 && c.as_bytes()[0].is_ascii_alphanumeric() => VIRTUAL_KEY(c.to_ascii_uppercase().as_bytes()[0] as u16),
        other => bail!("unknown key `{other}`"),
    })
}

/// "ctrl+shift+t", "enter", "alt+f4"
pub fn key_combo(combo: &str) -> Result<()> {
    let keys = combo.split('+').map(str::trim).filter(|s| !s.is_empty()).map(key_of).collect::<Result<Vec<_>>>()?;
    let mut ev: Vec<INPUT> = keys.iter().map(|k| vk(*k, false)).collect();
    ev.extend(keys.iter().rev().map(|k| vk(*k, true)));
    send(&ev)
}
