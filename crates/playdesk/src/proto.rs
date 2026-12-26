//! Wire protocol between the CLI / bridge and the host: one JSON object per line.
//!
//! Request:  {"id": 1, "method": "tree", "params": {...}}
//! Response: {"id": 1, "result": ...}  or  {"id": 1, "error": "message"}
//!
//! The first request on a connection must be `hello` with the per-user token.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Response {
    pub fn ok(id: u64, result: Value) -> Self {
        Response { id, result: Some(result), error: None }
    }
    pub fn err(id: u64, error: impl ToString) -> Self {
        Response { id, result: None, error: Some(error.to_string()) }
    }
}

/// One node of an accessibility tree, as sent to clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Node {
    /// Never reused while the host runs; usable until several newer trees have been read.
    pub id: u32,
    pub depth: u16,
    pub role: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub automation_id: String,
    /// x, y, width, height in screen pixels
    pub rect: [i32; 4],
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub states: Vec<String>,
    /// Semantic actions this node supports (invoke, set_value, toggle, expand, select, scroll, focus)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

/// Compact one-line-per-node rendering used by the CLI and MCP tools.
pub fn format_tree(nodes: &[Node]) -> String {
    let mut out = String::new();
    // A list of windows: say which process each belongs to, for `--pid`, `proc` and `kill`
    let windows = nodes.iter().all(|n| n.depth == 0);
    for n in nodes {
        let indent = "  ".repeat(n.depth as usize);
        out.push_str(&format!("[{}] {indent}{}", n.id, n.role));
        if !n.name.is_empty() {
            out.push_str(&format!(" {:?}", n.name));
        }
        if let Some(v) = &n.value {
            out.push_str(&format!(" value={v:?}"));
        }
        if n.depth == 0 || n.role == "window" {
            out.push_str(&format!(" {}x{}", n.rect[2], n.rect[3]));
        }
        if let Some(pid) = n.pid.filter(|_| windows) {
            out.push_str(&format!(" pid={pid}"));
        }
        for s in &n.states {
            out.push(' ');
            out.push_str(s);
        }
        if !n.automation_id.is_empty() {
            out.push_str(&format!(" #{}", n.automation_id));
        }
        out.push('\n');
    }
    out
}

/// A `tree` or `windows` reply as text: the elements, then notes on what is missing from them
pub fn format_reply(v: &Value) -> String {
    let nodes: Vec<Node> = serde_json::from_value(v["nodes"].clone()).unwrap_or_default();
    let mut s = format_tree(&nodes);
    if v["truncated"] == true {
        s.push_str("… (truncated; raise max or depth to see more)\n");
    }
    if let Some(n) = v["hidden"].as_u64().filter(|n| *n > 0) {
        s.push_str(&format!("… ({n} not in view left out, with their contents; pass all to include them)\n"));
    }
    if let Some(note) = v["note"].as_str() {
        s.push_str(&format!("note: {note}\n"));
    }
    if let Some(tgen) = v["tree_gen"].as_u64() {
        s.push_str(&format!("# tree_gen={tgen}\n"));
    }
    s
}

/// Any other reply as text. One that came with a tree (`then_tree`) shows that below it.
pub fn format_result(v: &Value) -> String {
    let mut head = v.clone();
    let tree = head.as_object_mut().and_then(|o| {
        let nodes = o.remove("nodes")?;
        Some(serde_json::json!({ "nodes": nodes, "truncated": o.remove("truncated"), "hidden": o.remove("hidden"), "tree_gen": o.remove("tree_gen") }))
    });
    let head = serde_json::to_string(&head).unwrap_or_default();
    match tree {
        Some(tree) => format!("{head}\n{}", format_reply(&tree)),
        None => head,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_with_a_tree_shows_both() {
        let v = serde_json::json!({ "ok": "invoked #2", "changed": true, "hidden": 3, "truncated": false, "tree_gen": 9,
            "nodes": [{ "id": 5, "depth": 0, "role": "window", "name": "Demo", "rect": [0, 0, 8, 6] }] });
        assert_eq!(
            format_result(&v),
            "{\"changed\":true,\"ok\":\"invoked #2\"}\n[5] window \"Demo\" 8x6\n… (3 not in view left out, with their contents; pass all to include them)\n# tree_gen=9\n"
        );
        assert_eq!(format_result(&serde_json::json!({ "ok": "typed" })), "{\"ok\":\"typed\"}");
    }

    #[test]
    fn tree_format() {
        let nodes = vec![
            Node { id: 1, depth: 0, role: "window".into(), name: "Demo".into(), value: None, automation_id: String::new(), rect: [0, 0, 800, 600], states: vec![], actions: vec![], pid: Some(7) },
            Node { id: 2, depth: 1, role: "button".into(), name: "Compose".into(), value: None, automation_id: "compose".into(), rect: [10, 10, 80, 30], states: vec!["disabled".into()], actions: vec!["invoke".into()], pid: None },
            Node { id: 3, depth: 1, role: "edit".into(), name: "Search".into(), value: Some(String::new()), automation_id: String::new(), rect: [0, 0, 1, 1], states: vec![], actions: vec![], pid: None },
        ];
        assert_eq!(
            format_tree(&nodes),
            "[1] window \"Demo\" 800x600\n[2]   button \"Compose\" disabled #compose\n[3]   edit \"Search\" value=\"\"\n"
        );
    }
}
