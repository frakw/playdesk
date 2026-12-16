//! The host: runs in the interactive desktop session and answers requests on the local pipe.
//!
//! Multiple concurrent IPC clients (e.g., an open MCP session plus ad-hoc CLI commands) are
//! accepted on dedicated reader threads and serialized through an mpsc channel onto the single
//! thread that owns the platform driver (required because Windows UI Automation COM objects are
//! apartment-threaded).

use crate::pipe;
use crate::proto::{Request, Response};
use anyhow::{Context, Result};
use interprocess::local_socket::{ListenerOptions, prelude::*};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::sync::{Arc, mpsc};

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

struct HostCmd {
    method: String,
    params: Value,
    reply: mpsc::SyncSender<Result<Value>>,
}

fn ct_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn run(adb_serial: Option<Option<String>>) -> Result<()> {
    // Started by the logon task, the host would otherwise keep a console window open on the desktop
    #[cfg(windows)]
    unsafe {
        let _ = ::windows::Win32::System::Console::FreeConsole();
    }
    let token = Arc::new(pipe::new_token()?);
    let mut plat = platform(adb_serial)?;
    let listener = ListenerOptions::new().name(pipe::pipe_name()?).create_sync()?;
    eprintln!("playdesk host: listening for {}", pipe::user_name());

    let (tx, rx) = mpsc::channel::<HostCmd>();
    let accept_token = Arc::clone(&token);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let conn = match conn {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("accept: {e}");
                    continue;
                }
            };
            let tx_c = tx.clone();
            let tok_c = Arc::clone(&accept_token);
            std::thread::spawn(move || {
                if let Err(e) = serve_connection(conn, &tok_c, &tx_c) {
                    eprintln!("connection: {e}");
                }
            });
        }
    });

    while let Ok(cmd) = rx.recv() {
        let res = dispatch(plat.as_mut(), &cmd.method, &cmd.params);
        let _ = cmd.reply.send(res);
    }
    Ok(())
}

fn serve_connection(conn: interprocess::local_socket::Stream, token: &str, tx: &mpsc::Sender<HostCmd>) -> Result<()> {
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
                authed = req.params.get("token").and_then(Value::as_str).is_some_and(|t| ct_eq(t, token));
                if authed {
                    Response::ok(req.id, json!({ "version": env!("CARGO_PKG_VERSION"), "platform": std::env::consts::OS }))
                } else {
                    Response::err(req.id, "bad token")
                }
            }
            Ok(req) if !authed => Response::err(req.id, "say hello with the token first"),
            Ok(req) => {
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                if tx
                    .send(HostCmd {
                        method: req.method,
                        params: req.params,
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    Response::err(req.id, "host shutting down")
                } else {
                    match reply_rx.recv() {
                        Ok(Ok(v)) => Response::ok(req.id, v),
                        Ok(Err(e)) => Response::err(req.id, format!("{e:#}")),
                        Err(_) => Response::err(req.id, "host worker dropped reply"),
                    }
                }
            }
        };
        let mut out = serde_json::to_string(&resp)?;
        out.push('\n');
        reader.get_mut().write_all(out.as_bytes())?;
        if !authed {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EchoPlatform {
        calls: u32,
    }
    impl Platform for EchoPlatform {
        fn handle(&mut self, method: &str, params: &Value) -> Result<Value> {
            self.calls += 1;
            Ok(json!({ "method": method, "calls": self.calls, "params": params }))
        }
    }

    #[test]
    fn host_channel_serves_multiple_concurrent_clients() {
        let (tx, rx) = mpsc::channel::<HostCmd>();
        let worker = std::thread::spawn(move || {
            let mut plat = EchoPlatform { calls: 0 };
            while let Ok(cmd) = rx.recv() {
                let res = dispatch(&mut plat, &cmd.method, &cmd.params);
                let _ = cmd.reply.send(res);
            }
        });

        let mut handles = Vec::new();
        for i in 0..4 {
            let tx_c = tx.clone();
            handles.push(std::thread::spawn(move || {
                let (rtx, rrx) = mpsc::sync_channel(1);
                tx_c.send(HostCmd {
                    method: "ping".into(),
                    params: json!({ "client": i }),
                    reply: rtx,
                })
                .unwrap();
                let v = rrx.recv().unwrap().unwrap();
                assert_eq!(v["params"]["client"], i);
            }));
        }
        drop(tx);
        for h in handles {
            h.join().unwrap();
        }
        worker.join().unwrap();
    }
}
