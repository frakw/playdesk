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
    /// Id valid until the next `tree` call on this host.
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

#[cfg(test)]
mod tests {
    use super::*;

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
