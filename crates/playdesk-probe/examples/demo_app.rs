//! Minimal example showing how a GPUI or native Rust app embeds `playdesk-probe`
//! so an AI agent can read real frame timing, semantic nodes, and trigger named actions.
//!
//! Run in one terminal:
//!   cargo run -p playdesk-probe --example demo_app
//!
//! Query from another terminal:
//!   playdesk metrics --app demo
//!   playdesk app --app demo tree
//!   playdesk app --app demo action --name navigate --args '{"route":"/settings"}'

use serde_json::json;
use playdesk_probe::{Probe, ProbeNode};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn main() -> anyhow::Result<()> {
    let probe = Probe::start("demo")?;
    let route = Arc::new(Mutex::new("/inbox".to_string()));

    probe.set_state("route", json!("/inbox"));
    probe.set_nodes(vec![
        ProbeNode {
            id: "nav-inbox".into(),
            role: "tab".into(),
            name: "Inbox".into(),
            value: None,
            rect: [0, 0, 120, 40],
            actions: vec!["invoke".into()],
        },
        ProbeNode {
            id: "btn-compose".into(),
            role: "button".into(),
            name: "Compose".into(),
            value: None,
            rect: [140, 8, 96, 32],
            actions: vec!["invoke".into()],
        },
    ]);

    let r_clone = route.clone();
    let p_clone = probe.clone();
    probe.register_action("navigate", move |args| {
        let next = args
            .get("route")
            .and_then(|v| v.as_str())
            .unwrap_or("/inbox")
            .to_string();
        *r_clone.lock().unwrap() = next.clone();
        p_clone.set_state("route", json!(next));
        Ok(json!({ "ok": true, "route": next }))
    });

    println!("playdesk-probe listening on {}", probe.endpoint());
    println!("Try: playdesk metrics --app demo");

    // Simulate a 60 FPS render loop (10 seconds)
    for i in 0..600 {
        let frame_ms = if i % 40 == 0 { 19 } else { 5 };
        probe.record_frame(Duration::from_millis(frame_ms));
        if i % 20 == 0 {
            probe.record_input_latency(Duration::from_millis(8));
        }
        std::thread::sleep(Duration::from_millis(16));
    }
    Ok(())
}
