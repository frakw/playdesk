//! The host: runs in the interactive desktop session and answers requests on the local pipe.
//!
//! Connections are served one at a time on the thread that owns the platform state
//! (UI Automation objects are tied to the thread that created them).

use crate::pipe;
use crate::proto::{Request, Response};
use anyhow::{Context, Result};
use interprocess::local_socket::{ListenerOptions, prelude::*};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};

pub mod android;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

/// Platform side of the host.
pub trait Platform {
    fn handle(&mut self, method: &str, params: &Value) -> Result<Value>;
}

#[allow(dead_code)]
struct Unsupported;
impl Platform for Unsupported {
    fn handle(&mut self, method: &str, _: &Value) -> Result<Value> {
        anyhow::bail!("`{method}` is not supported on this platform yet")
    }
}

fn platform(adb_serial: Option<Option<String>>) -> Result<Box<dyn Platform>> {
    if let Some(serial) = adb_serial {
        return Ok(Box::new(android::Android::new(serial)));
    }
    #[cfg(windows)]
    {
        Ok(Box::new(windows::Win::new()?))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(linux::Lin::new()?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos::Mac::new()?))
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        Ok(Box::new(Unsupported))
    }
}

/// Dispatch request to either the in-app `playdesk-probe` IPC bridge or the OS `Platform`.
pub fn dispatch(plat: &mut dyn Platform, method: &str, params: &Value) -> Result<Value> {
    if let Some(probe_op) = method.strip_prefix("probe_") {
        let app = params
            .get("app")
            .and_then(Value::as_str)
            .context("missing `app` parameter for probe query")?;
        return playdesk_probe::query_probe(app, probe_op, params.clone());
    }
    plat.handle(method, params)
}

pub fn run(adb_serial: Option<Option<String>>) -> Result<()> {
    // Started by the logon task, the host would otherwise keep a console window open on the desktop
    #[cfg(windows)]
    unsafe {
        let _ = ::windows::Win32::System::Console::FreeConsole();
    }
    let token = pipe::new_token()?;
    let mut plat = platform(adb_serial)?;
    let listener = ListenerOptions::new().name(pipe::pipe_name()?).create_sync()?;
    eprintln!("playdesk host: listening for {}", pipe::user_name());
    for conn in listener.incoming() {
        let conn = match conn {
            Ok(c) => c,
            Err(e) => {
                eprintln!("accept: {e}");
                continue;
            }
        };
        if let Err(e) = serve(conn, &token, plat.as_mut()) {
            eprintln!("connection: {e}");
        }
    }
    Ok(())
}

fn serve(conn: interprocess::local_socket::Stream, token: &str, plat: &mut dyn Platform) -> Result<()> {
    let mut reader = BufReader::new(conn);
    let mut authed = false;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let resp = match serde_json::from_str::<Request>(&line) {
            Err(e) => Response::err(0, format!("bad request: {e}")),
            Ok(req) if req.method == "hello" => {
                authed = req.params.get("token").and_then(Value::as_str) == Some(token);
                if authed {
                    Response::ok(req.id, json!({ "version": env!("CARGO_PKG_VERSION"), "platform": std::env::consts::OS }))
                } else {
                    Response::err(req.id, "bad token")
                }
            }
            Ok(req) if !authed => Response::err(req.id, "say hello with the token first"),
            Ok(req) => match dispatch(plat, &req.method, &req.params) {
                Ok(v) => Response::ok(req.id, v),
                Err(e) => Response::err(req.id, format!("{e:#}")),
            },
        };
        let mut out = serde_json::to_string(&resp)?;
        out.push('\n');
        reader.get_mut().write_all(out.as_bytes())?;
        if !authed {
            return Ok(());
        }
    }
}
