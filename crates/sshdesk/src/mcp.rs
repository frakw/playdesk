//! `sshdesk mcp [--ssh HOST]`: a Model Context Protocol server on stdio.
//!
//! Each tool maps to one host method. With `--ssh`, requests go through
//! `ssh HOST sshdesk bridge`; without it, to the host on this machine.

use crate::pipe;
use crate::proto::{self, Node};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// Where host requests go
enum Upstream {
    Local(pipe::Client),
    Ssh { _child: Child, stdin: ChildStdin, stdout: BufReader<ChildStdout>, next: u64 },
}

impl Upstream {
    fn open(ssh: Option<&str>, remote_bin: &str) -> Result<Upstream> {
        match ssh {
            None => Ok(Upstream::Local(pipe::Client::connect()?)),
            Some(host) => {
                let mut child = Command::new("ssh")
                    .args(["-T", host, remote_bin, "bridge"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .context("start ssh")?;
                let stdin = child.stdin.take().unwrap();
                let stdout = BufReader::new(child.stdout.take().unwrap());
                Ok(Upstream::Ssh { _child: child, stdin, stdout, next: 1 })
            }
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        match self {
            Upstream::Local(c) => c.call(method, params),
            Upstream::Ssh { stdin, stdout, next, .. } => {
                let id = *next;
                *next += 1;
                writeln!(stdin, "{}", json!({ "id": id, "method": method, "params": params }))?;
                stdin.flush()?;
                let mut line = String::new();
                if stdout.read_line(&mut line)? == 0 {
                    bail!("ssh bridge closed (is `sshdesk host` running in the desktop session?)");
                }
                let r: proto::Response = serde_json::from_str(&line)?;
                match (r.result, r.error) {
                    (_, Some(e)) => bail!("{e}"),
                    (r, None) => Ok(r.unwrap_or(Value::Null)),
                }
            }
        }
    }
}

fn tool(name: &str, description: &str, props: Value, required: &[&str]) -> Value {
    json!({ "name": name, "description": description, "inputSchema": { "type": "object", "properties": props, "required": required } })
}

fn tools() -> Vec<Value> {
    let id = json!({ "type": "integer", "description": "element id from the last tree call" });
    let win = json!({ "type": "string", "description": "part of the window title" });
    vec![
        tool("windows", "List top-level windows (title, pid, size).", json!({}), &[]),
        tool("tree", "Accessibility tree of a window as compact text: one line per element with [id] role \"name\" value= states. Ids stay valid until the next tree call.", json!({ "window": win, "pid": { "type": "integer" }, "depth": { "type": "integer" }, "max": { "type": "integer" }, "all": { "type": "boolean", "description": "include off-screen elements" } }), &[]),
        tool("wait", "Wait until an element whose name or value contains text appears in the window.", json!({ "text": { "type": "string" }, "window": win, "pid": { "type": "integer" }, "timeout_ms": { "type": "integer" } }), &["text"]),
        tool("invoke", "Activate an element (button, link, menu item) through accessibility. Works without a visible desktop.", json!({ "id": id }), &["id"]),
        tool("set_value", "Set the text of an edit field through accessibility.", json!({ "id": id, "value": { "type": "string" } }), &["id", "value"]),
        tool("toggle", "Toggle a checkbox or switch.", json!({ "id": id }), &["id"]),
        tool("expand", "Expand (or collapse) a combo box, tree item or menu.", json!({ "id": id, "collapse": { "type": "boolean" } }), &["id"]),
        tool("select", "Select a list or tab item.", json!({ "id": id }), &["id"]),
        tool("focus", "Move keyboard focus to an element.", json!({ "id": id }), &["id"]),
        tool("click", "Mouse click at an element's center or at screen x/y. Needs an active (not disconnected) desktop; prefer invoke.", json!({ "id": id, "x": { "type": "integer" }, "y": { "type": "integer" }, "button": { "type": "string", "enum": ["left", "right", "middle"] } }), &[]),
        tool("type", "Type text into the focused element (or focus id first).", json!({ "text": { "type": "string" }, "id": id }), &["text"]),
        tool("key", "Press keys, e.g. \"ctrl+l\", \"enter\", \"alt+f4\".", json!({ "keys": { "type": "string" } }), &["keys"]),
        tool("shot", "Screenshot of a window or one element, returned as an image. Use for visual checks, not for finding elements.", json!({ "window": win, "pid": { "type": "integer" }, "id": id }), &[]),
        tool("launch", "Start a program in the desktop session; returns its pid.", json!({ "cmd": { "type": "string" }, "args": { "type": "array", "items": { "type": "string" } } }), &["cmd"]),
        tool("kill", "End a process and its children.", json!({ "pid": { "type": "integer" } }), &["pid"]),
        tool("proc", "CPU %, memory and GPU use (engines %, dedicated/shared video memory) of a process and all its children, sampled over sample_ms.", json!({ "pid": { "type": "integer" }, "sample_ms": { "type": "integer" } }), &["pid"]),
        tool("gpu", "Graphics adapters on the machine.", json!({}), &[]),
    ]
}

fn text_result(method: &str, v: &Value) -> String {
    match method {
        "tree" | "windows" => {
            let nodes: Vec<Node> = serde_json::from_value(v["nodes"].clone()).unwrap_or_default();
            let mut s = proto::format_tree(&nodes);
            if v["truncated"].as_bool() == Some(true) {
                s.push_str("… (truncated; pass max or depth)\n");
            }
            s
        }
        _ => serde_json::to_string(v).unwrap_or_default(),
    }
}

pub fn run(ssh: Option<String>, remote_bin: String) -> Result<()> {
    let mut up: Option<Upstream> = None;
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let Some(id) = msg.get("id").cloned() else { continue }; // notifications need no reply
        let method = msg["method"].as_str().unwrap_or_default();
        let result = match method {
            "initialize" => Ok(json!({
                "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "sshdesk", "version": env!("CARGO_PKG_VERSION") },
                "instructions": "Drive desktop apps with text: call tree to see a window, act on [id]s with invoke/set_value/toggle, re-run tree to check the result. Use proc for CPU/memory/GPU numbers and shot only for visual checks.",
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools() })),
            "tools/call" => {
                let name = msg["params"]["name"].as_str().unwrap_or_default().to_string();
                let mut args = msg["params"].get("arguments").cloned().unwrap_or(json!({}));
                let host_method = name.clone();
                if name == "shot" {
                    args["inline"] = json!(true);
                }
                let r = (|| -> Result<Value> {
                    if up.is_none() {
                        up = Some(Upstream::open(ssh.as_deref(), &remote_bin)?);
                    }
                    up.as_mut().unwrap().call(&host_method, args)
                })();
                Ok(match r {
                    Ok(v) if name == "shot" && v["png_base64"].is_string() => json!({ "content": [
                        { "type": "image", "data": v["png_base64"], "mimeType": "image/png" },
                        { "type": "text", "text": format!("{}x{}", v["width"], v["height"]) },
                    ] }),
                    Ok(v) => json!({ "content": [{ "type": "text", "text": text_result(&name, &v) }] }),
                    Err(e) => {
                        // a broken connection is re-opened on the next call
                        up = None;
                        json!({ "content": [{ "type": "text", "text": format!("error: {e:#}") }], "isError": true })
                    }
                })
            }
            other => Err(format!("unknown method {other}")),
        };
        let reply = match result {
            Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
            Err(e) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": e } }),
        };
        writeln!(out, "{reply}")?;
        out.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn tool_names_are_unique() {
        let t = super::tools();
        let mut names: Vec<_> = t.iter().map(|x| x["name"].as_str().unwrap().to_string()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), t.len());
    }
}
