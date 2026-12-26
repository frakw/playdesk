//! `playdesk mcp [--ssh HOST | --adb]`: a Model Context Protocol server on stdio.
//!
//! Each tool maps to one host method (or an in-app `playdesk-probe` query).
//! Supports local desktop hosts, remote hosts over SSH (`--ssh`), and Android devices (`--adb`).

use crate::host::{self, android::Android};
use crate::hub;
use crate::pipe;
use crate::proto;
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
            Upstream::Android(a) => host::dispatch_action(a, method, params),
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

/// MCP tool annotations (spec 2025-03-26+). Every tool states all four hints explicitly so
/// hosts never fall back to the spec defaults (which assume destructive + open world).
#[derive(Clone, Copy)]
struct Hints {
    read_only: bool,
    destructive: bool,
    idempotent: bool,
    open_world: bool,
}

/// Only observes the desktop, device, process or in-app probe.
const READ: Hints = Hints { read_only: true, destructive: false, idempotent: true, open_world: false };
/// Changes UI presentation only (expand/collapse, scroll); repeating it is a no-op.
const VIEW: Hints = Hints { read_only: false, destructive: false, idempotent: true, open_world: false };
/// Drives an arbitrary app: whatever the target does in response (delete, send, submit) is
/// out of our hands. On Android invoke/toggle/select/focus are a plain tap, and on Linux
/// toggle/select run the element's default action, so they are classed with click.
const ACT: Hints = Hints { read_only: false, destructive: true, idempotent: false, open_world: true };
/// Ends a local process; pid reuse means a repeat call may hit a different process.
const KILL: Hints = Hints { read_only: false, destructive: true, idempotent: false, open_world: false };

/// Runs the project's own build scripts on the hub's machines.
const BUILD: Hints = Hints { read_only: false, destructive: false, idempotent: false, open_world: true };

fn tool(name: &str, description: &str, props: Value, required: &[&str], h: Hints) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": { "type": "object", "properties": props, "required": required },
        "annotations": {
            "readOnlyHint": h.read_only,
            "destructiveHint": h.destructive,
            "idempotentHint": h.idempotent,
            "openWorldHint": h.open_world,
        },
    })
}

fn tools() -> Vec<Value> {
    let id = json!({ "type": "integer", "description": "element id from a tree call" });
    let tree_gen = json!({ "type": "integer", "description": "optional tree_gen from the last tree call to guard against stale IDs" });
    let win = json!({ "type": "string", "description": "part of the window title" });
    let front = json!({ "type": "string", "description": "part of the title of the window to bring forward first; without window or pid, input goes to whatever has the focus" });
    let app = json!({ "type": "string", "description": "app name passed to playdesk_probe::Probe::start(app)" });
    let mut list = vec![
        tool("windows", "List top-level windows (title, pid, size).", json!({}), &[], READ),
        tool("tree", "Accessibility tree of a window as compact text: one line per element with [id] role \"name\" value= states. Includes tree_gen so stale IDs from concurrent clients are rejected.", json!({ "window": win, "pid": { "type": "integer" }, "depth": { "type": "integer" }, "max": { "type": "integer" }, "all": { "type": "boolean", "description": "include elements scrolled out of view or otherwise off-screen" }, "full_text": { "type": "boolean", "description": "return names and values longer than 500 characters in full" } }), &[], READ),
        tool("wait", "Wait until an element whose name or value contains text appears in the window.", json!({ "text": { "type": "string" }, "window": win, "pid": { "type": "integer" }, "timeout_ms": { "type": "integer" } }), &["text"], READ),
        tool("invoke", "Activate an element (button, link, menu item) through accessibility. Works without a visible desktop.", json!({ "id": id, "tree_gen": tree_gen }), &["id"], ACT),
        tool("set_value", "Replace the text of an edit field. Succeeds only if the new text reads back. To choose from a pop-up list, invoke the list and then the item.", json!({ "id": id, "value": { "type": "string" }, "tree_gen": tree_gen }), &["id", "value"], ACT),
        tool("toggle", "Toggle a checkbox or switch and report its new state.", json!({ "id": id, "tree_gen": tree_gen }), &["id"], ACT),
        tool("expand", "Expand (or collapse) a combo box, tree item or menu.", json!({ "id": id, "collapse": { "type": "boolean" }, "tree_gen": tree_gen }), &["id"], VIEW),
        tool("select", "Select a list or tab item.", json!({ "id": id, "tree_gen": tree_gen }), &["id"], ACT),
        tool("focus", "Move keyboard focus to an element.", json!({ "id": id, "tree_gen": tree_gen }), &["id"], ACT),
        tool("scroll_into_view", "Scroll an element into view through accessibility.", json!({ "id": id, "tree_gen": tree_gen }), &["id"], VIEW),
        tool("click", "Mouse click / tap at an element's center or at screen x/y.", json!({ "id": id, "tree_gen": tree_gen, "x": { "type": "integer" }, "y": { "type": "integer" }, "button": { "type": "string", "enum": ["left", "right", "middle"] } }), &[], ACT),
        tool("type", "Type text into the focused element (or focus id first).", json!({ "text": { "type": "string" }, "id": id, "tree_gen": tree_gen, "window": front, "pid": { "type": "integer" } }), &["text"], ACT),
        tool("key", "Press keys, e.g. \"ctrl+l\", \"enter\", \"alt+f4\", \"back\".", json!({ "keys": { "type": "string" }, "window": front, "pid": { "type": "integer" } }), &["keys"], ACT),
        tool("shot", "Screenshot of a window, screen, or one element, returned as an image. Use for visual checks, not for finding elements.", json!({ "window": win, "pid": { "type": "integer" }, "id": id, "tree_gen": tree_gen }), &[], READ),
        tool("launch", "Start a program in the desktop session (or Android package with --adb).", json!({ "cmd": { "type": "string" }, "args": { "type": "array", "items": { "type": "string" } } }), &["cmd"], ACT),
        tool("kill", "End a process and its children.", json!({ "pid": { "type": "integer" } }), &["pid"], KILL),
        tool("proc", "CPU %, memory and GPU use of a process and all its children.", json!({ "pid": { "type": "integer" }, "sample_ms": { "type": "integer" } }), &["pid"], READ),
        tool("gpu", "Graphics adapters on the machine.", json!({}), &[], READ),
        tool("probe_metrics", "Read live FPS, p50/p95/p99 frame time, dropped frames, and input-to-frame latency from an app embedding `playdesk-probe`.", json!({ "app": app }), &["app"], READ),
        tool("probe_tree", "Read custom semantic UI nodes published by an app embedding `playdesk-probe`.", json!({ "app": app }), &["app"], READ),
        tool("probe_state", "Read structured app state published by an app embedding `playdesk-probe`.", json!({ "app": app }), &["app"], READ),
        tool("probe_action", "Invoke a named semantic action registered in an app embedding `playdesk-probe`.", json!({ "app": app, "name": { "type": "string" }, "args": { "type": "object" } }), &["app", "name"], ACT),
        tool("hub_status", "What the playdesk-hub can build, how the last build of each target ended, and which machines are connected.", json!({}), &[], READ),
        tool("hub_build", "Build the app on other platforms through the playdesk-hub, from the hub's checkout of the source. Failed builds come with the end of their output. Call it after changing code that other platforms compile.", json!({ "target": { "type": "string", "description": "a target from hub_status; without it, everything whose machine is connected" }, "wait_secs": { "type": "integer", "description": "how long to wait for the end (default 45, at most 600); after that use hub_job" } }), &[], BUILD),
        tool("hub_job", "State of a hub build and the end of its output.", json!({ "job": { "type": "string" }, "tail": { "type": "integer", "description": "lines of output (default 60)" }, "wait_secs": { "type": "integer", "description": "wait up to this long for the build to end (default 0, at most 600)" } }), &["job"], READ),
        tool("hub_logs", "Logs and crashes that installed apps, also on phones, sent to the hub through `playdesk-probe`.", json!({ "device": { "type": "string", "description": "part of the device name" }, "level": { "type": "string", "enum": ["info", "warn", "error"], "description": "warn and error include what is more severe" }, "limit": { "type": "integer" } }), &[], READ),
    ];
    for t in list.iter_mut().filter(|t| t["name"].as_str().is_some_and(host::is_action)) {
        t["inputSchema"]["properties"]["then_tree"] = json!({
            "type": "boolean",
            "description": "afterwards, wait for the window to settle and return its new tree and whether it `changed`; saves a tree call",
        });
    }
    list
}

/// The tools a client sees: those for a hub only where one is set up
fn listed(with_hub: bool) -> Vec<Value> {
    tools().into_iter().filter(|t| with_hub || !t["name"].as_str().is_some_and(|n| n.starts_with("hub_"))).collect()
}

fn text_result(method: &str, v: &Value) -> String {
    match method {
        "tree" | "windows" => proto::format_reply(v),
        _ => proto::format_result(v),
    }
}

/// Validate and adjust MCP `arguments` before they reach the host. Missing or `null` means no
/// arguments; anything else that is not an object is rejected instead of panicking later.
/// `shot` is advertised as read-only, so the host's CLI-only `path` option (write the PNG to
/// disk) is removed and the image is always returned inline.
fn prepare_args(name: &str, args: Option<&Value>) -> Result<Value, String> {
    let mut obj = match args {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(o)) => o.clone(),
        Some(_) => return Err("`arguments` must be a JSON object".into()),
    };
    if name == "shot" {
        obj.remove("path");
        obj.insert("inline".into(), json!(true));
    }
    Ok(Value::Object(obj))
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
                "instructions": "Drive native apps with text: call tree to see elements, act on [id]s with invoke/set_value/toggle/click, pass then_tree to an action to get the resulting tree with it, or re-run tree, to verify. Use probe_metrics/proc for performance numbers and shot only for visual checks.",
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": listed(hub::configured()) })),
            "tools/call" => {
                let name = msg["params"]["name"].as_str().unwrap_or_default().to_string();
                let mut args = match prepare_args(&name, msg["params"].get("arguments")) {
                    Ok(a) => a,
                    Err(e) => {
                        let reply = json!({ "content": [{ "type": "text", "text": format!("error: {e}") }], "isError": true });
                        writeln!(out, "{}", json!({ "jsonrpc": "2.0", "id": id, "result": reply }))?;
                        out.flush()?;
                        continue;
                    }
                };
                if name.starts_with("hub_") {
                    let (text, failed) = hub::tool(&name, &args).map_or_else(|e| (format!("error: {e:#}"), true), |t| (t, false));
                    let reply = json!({ "content": [{ "type": "text", "text": text }], "isError": failed });
                    writeln!(out, "{}", json!({ "jsonrpc": "2.0", "id": id, "result": reply }))?;
                    out.flush()?;
                    continue;
                }
                let host_method = name.clone();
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

    #[test]
    fn hub_tools_are_listed_only_with_a_hub() {
        assert_eq!(super::listed(true).len(), super::listed(false).len() + 4);
    }

    #[test]
    fn shot_drops_path_and_forces_inline() {
        use serde_json::{Value, json};
        let args = json!({ "window": "Notepad", "path": "/tmp/x.png" });
        assert_eq!(super::prepare_args("shot", Some(&args)), Ok(json!({ "window": "Notepad", "inline": true })));
        assert_eq!(super::prepare_args("shot", None), Ok(json!({ "inline": true })));
        assert_eq!(super::prepare_args("shot", Some(&Value::Null)), Ok(json!({ "inline": true })));

        let other = json!({ "pid": 1, "path": "kept" });
        assert_eq!(super::prepare_args("proc", Some(&other)), Ok(other.clone()));
    }

    #[test]
    fn non_object_arguments_are_rejected_not_panicking() {
        use serde_json::json;
        for bad in [json!("x"), json!(1), json!(true), json!([1, 2])] {
            for name in ["shot", "click", "proc"] {
                assert!(super::prepare_args(name, Some(&bad)).is_err(), "{name} accepted {bad}");
            }
        }
    }

    #[test]
    fn every_tool_declares_all_four_annotation_hints() {
        const HINTS: [&str; 4] = ["readOnlyHint", "destructiveHint", "idempotentHint", "openWorldHint"];
        let t = super::tools();
        assert_eq!(t.len(), 26, "tool added or removed: classify its annotations");
        for tool in &t {
            let name = tool["name"].as_str().unwrap();
            let ann = tool["annotations"].as_object().unwrap_or_else(|| panic!("{name}: no annotations"));
            for h in HINTS {
                assert!(ann.get(h).is_some_and(|v| v.is_boolean()), "{name}: `{h}` missing or not a boolean");
            }
            if ann["readOnlyHint"] == true {
                assert_eq!(ann["destructiveHint"], false, "{name}: read-only tool marked destructive");
            }
        }
    }

    #[test]
    fn annotation_classes_match_handlers() {
        let t = super::tools();
        let hint = |name: &str, h: &str| -> bool {
            let tool = t.iter().find(|x| x["name"] == name).unwrap_or_else(|| panic!("no tool {name}"));
            tool["annotations"][h].as_bool().unwrap()
        };
        let mut read_only: Vec<_> =
            t.iter().filter(|x| x["annotations"]["readOnlyHint"] == true).map(|x| x["name"].as_str().unwrap()).collect();
        read_only.sort_unstable();
        assert_eq!(
            read_only,
            ["gpu", "hub_job", "hub_logs", "hub_status", "probe_metrics", "probe_state", "probe_tree", "proc", "shot", "tree", "wait", "windows"]
        );
        for name in ["invoke", "set_value", "toggle", "select", "focus", "click", "type", "key", "launch", "kill", "probe_action"] {
            assert!(hint(name, "destructiveHint"), "{name} should be destructive");
            assert!(!hint(name, "idempotentHint"), "{name} should not be idempotent");
        }
        for name in ["expand", "scroll_into_view"] {
            assert!(!hint(name, "readOnlyHint") && !hint(name, "destructiveHint") && hint(name, "idempotentHint"));
        }
        assert!(!hint("hub_build", "readOnlyHint") && !hint("hub_build", "destructiveHint") && !hint("hub_build", "idempotentHint"));
        assert!(hint("launch", "openWorldHint"));
        assert!(!hint("kill", "openWorldHint"));
    }
}
