//! `playdesk mcp [--ssh HOST | --adb]`: a Model Context Protocol server on stdio.
//!
//! Each tool maps to one host method (or an in-app `playdesk-probe` query).
//! Supports local desktop hosts, remote hosts over SSH (`--ssh`), and Android devices (`--adb`).

use crate::host::{self, android::Android};
use crate::pipe;
use crate::proto::{self, Node};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

enum Upstream {
    Local(pipe::Client),
    Android(Android),
    Ssh { _child: Child, stdin: ChildStdin, stdout: BufReader<ChildStdout>, next: u64 },
}

impl Upstream {
    fn open(ssh: Option<&str>, remote_bin: &str, adb: Option<Option<String>>) -> Result<Upstream> {
        if let Some(serial) = adb {
            return Ok(Upstream::Android(Android::new(serial)));
        }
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
            Upstream::Android(a) => host::dispatch(a, method, &params),
            Upstream::Ssh { stdin, stdout, next, .. } => {
                let id = *next;
                *next += 1;
                writeln!(stdin, "{}", json!({ "id": id, "method": method, "params": params }))?;
                stdin.flush()?;
                let mut line = String::new();
                if stdout.read_line(&mut line)? == 0 {
                    bail!("ssh bridge closed (is `playdesk host` running in the desktop session?)");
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
    let tree_gen = json!({ "type": "integer", "description": "optional tree_gen from the last tree call to guard against stale IDs" });
    let win = json!({ "type": "string", "description": "part of the window title" });
    let app = json!({ "type": "string", "description": "app name passed to playdesk_probe::Probe::start(app)" });
    vec![
        tool("windows", "List top-level windows (title, pid, size).", json!({}), &[]),
        tool("tree", "Accessibility tree of a window as compact text: one line per element with [id] role \"name\" value= states. Includes tree_gen so stale IDs from concurrent clients are rejected.", json!({ "window": win, "pid": { "type": "integer" }, "depth": { "type": "integer" }, "max": { "type": "integer" }, "all": { "type": "boolean", "description": "include off-screen elements" } }), &[]),
        tool("wait", "Wait until an element whose name or value contains text appears in the window.", json!({ "text": { "type": "string" }, "window": win, "pid": { "type": "integer" }, "timeout_ms": { "type": "integer" } }), &["text"]),
        tool("invoke", "Activate an element (button, link, menu item) through accessibility. Works without a visible desktop.", json!({ "id": id, "tree_gen": tree_gen }), &["id"]),
        tool("set_value", "Set the text of an edit field through accessibility.", json!({ "id": id, "value": { "type": "string" }, "tree_gen": tree_gen }), &["id", "value"]),
        tool("toggle", "Toggle a checkbox or switch.", json!({ "id": id, "tree_gen": tree_gen }), &["id"]),
        tool("expand", "Expand (or collapse) a combo box, tree item or menu.", json!({ "id": id, "collapse": { "type": "boolean" }, "tree_gen": tree_gen }), &["id"]),
        tool("select", "Select a list or tab item.", json!({ "id": id, "tree_gen": tree_gen }), &["id"]),
        tool("focus", "Move keyboard focus to an element.", json!({ "id": id, "tree_gen": tree_gen }), &["id"]),
        tool("scroll_into_view", "Scroll an element into view through accessibility.", json!({ "id": id, "tree_gen": tree_gen }), &["id"]),
        tool("click", "Mouse click / tap at an element's center or at screen x/y.", json!({ "id": id, "tree_gen": tree_gen, "x": { "type": "integer" }, "y": { "type": "integer" }, "button": { "type": "string", "enum": ["left", "right", "middle"] } }), &[]),
        tool("type", "Type text into the focused element (or focus id first).", json!({ "text": { "type": "string" }, "id": id, "tree_gen": tree_gen }), &["text"]),
        tool("key", "Press keys, e.g. \"ctrl+l\", \"enter\", \"alt+f4\", \"back\".", json!({ "keys": { "type": "string" } }), &["keys"]),
        tool("shot", "Screenshot of a window, screen, or one element, returned as an image. Use for visual checks, not for finding elements.", json!({ "window": win, "pid": { "type": "integer" }, "id": id, "tree_gen": tree_gen }), &[]),
        tool("launch", "Start a program in the desktop session (or Android package with --adb).", json!({ "cmd": { "type": "string" }, "args": { "type": "array", "items": { "type": "string" } } }), &["cmd"]),
        tool("kill", "End a process and its children.", json!({ "pid": { "type": "integer" } }), &["pid"]),
        tool("proc", "CPU %, memory and GPU use of a process and all its children.", json!({ "pid": { "type": "integer" }, "sample_ms": { "type": "integer" } }), &["pid"]),
        tool("gpu", "Graphics adapters on the machine.", json!({}), &[]),
        tool("probe_metrics", "Read live FPS, p50/p95/p99 frame time, dropped frames, and input-to-frame latency from an app embedding `playdesk-probe`.", json!({ "app": app }), &["app"]),
        tool("probe_tree", "Read custom semantic UI nodes published by an app embedding `playdesk-probe`.", json!({ "app": app }), &["app"]),
        tool("probe_state", "Read structured app state published by an app embedding `playdesk-probe`.", json!({ "app": app }), &["app"]),
        tool("probe_action", "Invoke a named semantic action registered in an app embedding `playdesk-probe`.", json!({ "app": app, "name": { "type": "string" }, "args": { "type": "object" } }), &["app", "name"]),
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
            if let Some(tgen) = v.get("tree_gen").and_then(Value::as_u64) {
                s.push_str(&format!("# tree_gen={tgen}\n"));
            }
            s
        }
        _ => serde_json::to_string(v).unwrap_or_default(),
    }
}

pub fn run(ssh: Option<String>, remote_bin: String, adb: Option<Option<String>>) -> Result<()> {
    let mut up: Option<Upstream> = None;
    let mut last_tree_gen: Option<u64> = None;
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
        let Some(id) = msg.get("id").cloned() else { continue };
        let method = msg["method"].as_str().unwrap_or_default();
        let result = match method {
            "initialize" => Ok(json!({
                "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "playdesk", "version": env!("CARGO_PKG_VERSION") },
                "instructions": "Drive native apps with text: call tree to see elements, act on [id]s with invoke/set_value/toggle/click, re-run tree to verify. Use probe_metrics/proc for performance numbers and shot only for visual checks.",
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
                let uses_id = matches!(
                    name.as_str(),
                    "invoke" | "set_value" | "toggle" | "expand" | "select" | "focus" | "scroll_into_view"
                ) || (matches!(name.as_str(), "click" | "type" | "shot") && args.get("id").is_some());
                if uses_id
                    && let Some(tgen) = last_tree_gen
                    && let Some(obj) = args.as_object_mut()
                {
                    obj.entry("tree_gen".to_string()).or_insert(json!(tgen));
                }
                let r = (|| -> Result<Value> {
                    if up.is_none() {
                        up = Some(Upstream::open(ssh.as_deref(), &remote_bin, adb.clone())?);
                    }
                    up.as_mut().unwrap().call(&host_method, args)
                })();
                if let Ok(ref v) = r
                    && matches!(name.as_str(), "tree" | "windows" | "wait")
                    && let Some(tgen) = v.get("tree_gen").and_then(Value::as_u64)
                {
                    last_tree_gen = Some(tgen);
                }
                Ok(match r {
                    Ok(v) if name == "shot" && v["png_base64"].is_string() => json!({ "content": [
                        { "type": "image", "data": v["png_base64"], "mimeType": "image/png" },
                        { "type": "text", "text": format!("{}x{}", v["width"], v["height"]) },
                    ] }),
                    Ok(v) => json!({ "content": [{ "type": "text", "text": text_result(&name, &v) }] }),
                    Err(e) => {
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
