//! sshdesk: let an AI agent drive and measure desktop apps over SSH, with text instead of screenshots.

mod host;
mod mcp;
mod pipe;
mod proto;

use anyhow::Result;
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use std::io::{BufRead, Write};

#[derive(Parser)]
#[command(version, about = "Drive and measure desktop apps over SSH, with text instead of screenshots")]
struct Cli {
    /// Print raw JSON instead of compact text
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the host (inside the interactive desktop session)
    Host,
    /// Start the host in the desktop session now and at every logon (Windows: a scheduled task)
    Install,
    /// Connect stdin/stdout to the host (what an agent runs through `ssh <machine> sshdesk bridge`)
    Bridge,
    /// Model Context Protocol server on stdio (for AI agents); with --ssh, drives that machine
    Mcp {
        /// SSH destination whose desktop to drive (default: this machine)
        #[arg(long)]
        ssh: Option<String>,
        /// sshdesk command on the remote machine
        #[arg(long, default_value = "sshdesk")]
        remote_bin: String,
    },
    /// List top-level windows
    Windows,
    /// Accessibility tree of a window
    Tree {
        /// Part of the window title
        #[arg(short, long)]
        window: Option<String>,
        #[arg(long)]
        pid: Option<u32>,
        #[arg(long, default_value_t = 14)]
        depth: u32,
        #[arg(long, default_value_t = 400)]
        max: u32,
        /// Include off-screen elements
        #[arg(long)]
        all: bool,
    },
    /// Wait until an element whose name or value contains TEXT appears
    Wait {
        text: String,
        #[arg(short, long)]
        window: Option<String>,
        #[arg(long)]
        pid: Option<u32>,
        #[arg(long, default_value_t = 10_000)]
        timeout_ms: u64,
    },
    /// Activate an element (accessibility Invoke: buttons, links, menu items)
    Invoke { id: u32 },
    /// Set the text of an edit field
    Set { id: u32, value: String },
    Toggle { id: u32 },
    Expand {
        id: u32,
        #[arg(long)]
        collapse: bool,
    },
    Select { id: u32 },
    Focus { id: u32 },
    ScrollIntoView { id: u32 },
    /// Click with the mouse (element center, or --x/--y screen coordinates)
    Click {
        id: Option<u32>,
        #[arg(long)]
        x: Option<i32>,
        #[arg(long)]
        y: Option<i32>,
        #[arg(long, default_value = "left")]
        button: String,
    },
    /// Type text into the focused element (or focus ID first)
    Type {
        text: String,
        #[arg(long)]
        id: Option<u32>,
    },
    /// Press keys, e.g. "ctrl+l", "enter", "alt+f4"
    Key { keys: String },
    /// Save a PNG of a window or element (on the host machine)
    Shot {
        #[arg(short, long)]
        window: Option<String>,
        #[arg(long)]
        pid: Option<u32>,
        #[arg(long)]
        id: Option<u32>,
        #[arg(short, long)]
        out: Option<String>,
    },
    /// Start a program in the desktop session
    Launch {
        cmd: String,
        /// Arguments for the program (may start with `-`)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// End a process and its children
    Kill { pid: u32 },
    /// CPU, memory and GPU use of a process and its children
    Proc {
        pid: u32,
        #[arg(long, default_value_t = 1000)]
        sample_ms: u64,
    },
    /// Graphics adapters
    Gpu,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let (method, params) = match cli.cmd {
        Cmd::Host => return host::run(),
        Cmd::Install => return install(),
        Cmd::Bridge => return bridge(),
        Cmd::Mcp { ssh, remote_bin } => return mcp::run(ssh, remote_bin),
        Cmd::Windows => ("windows", json!({})),
        Cmd::Tree { window, pid, depth, max, all } => ("tree", json!({ "window": window, "pid": pid, "depth": depth, "max": max, "all": all })),
        Cmd::Wait { text, window, pid, timeout_ms } => ("wait", json!({ "text": text, "window": window, "pid": pid, "timeout_ms": timeout_ms })),
        Cmd::Invoke { id } => ("invoke", json!({ "id": id })),
        Cmd::Set { id, value } => ("set_value", json!({ "id": id, "value": value })),
        Cmd::Toggle { id } => ("toggle", json!({ "id": id })),
        Cmd::Expand { id, collapse } => ("expand", json!({ "id": id, "collapse": collapse })),
        Cmd::Select { id } => ("select", json!({ "id": id })),
        Cmd::Focus { id } => ("focus", json!({ "id": id })),
        Cmd::ScrollIntoView { id } => ("scroll_into_view", json!({ "id": id })),
        Cmd::Click { id, x, y, button } => ("click", json!({ "id": id, "x": x, "y": y, "button": button })),
        Cmd::Type { text, id } => ("type", json!({ "text": text, "id": id })),
        Cmd::Key { keys } => ("key", json!({ "keys": keys })),
        Cmd::Shot { window, pid, id, out } => ("shot", json!({ "window": window, "pid": pid, "id": id, "path": out })),
        Cmd::Launch { cmd, args } => ("launch", json!({ "cmd": cmd, "args": args })),
        Cmd::Kill { pid } => ("kill", json!({ "pid": pid })),
        Cmd::Proc { pid, sample_ms } => ("proc", json!({ "pid": pid, "sample_ms": sample_ms })),
        Cmd::Gpu => ("gpu", json!({})),
    };
    let params = strip_nulls(params);
    let mut c = pipe::Client::connect()?;
    let v = c.call(method, params)?;
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        print!("{}", render(method, &v));
    }
    Ok(())
}

fn strip_nulls(mut v: Value) -> Value {
    if let Value::Object(m) = &mut v {
        m.retain(|_, x| !x.is_null());
    }
    v
}

/// Compact text for people and agents
fn render(method: &str, v: &Value) -> String {
    match method {
        "tree" | "windows" => {
            let nodes: Vec<proto::Node> = serde_json::from_value(v["nodes"].clone()).unwrap_or_default();
            let mut s = proto::format_tree(&nodes);
            if v["truncated"].as_bool() == Some(true) {
                s.push_str("… (truncated; use --max or --depth)\n");
            }
            s
        }
        "proc" => {
            let mut s = format!(
                "cpu {}%  working set {} MB  private {} MB  ({} processes)\ngpu dedicated {} MB  shared {} MB",
                v["cpu_percent"], v["working_set_mb"], v["private_mb"], v["processes"].as_array().map_or(0, |a| a.len()), v["gpu_dedicated_mb"], v["gpu_shared_mb"]
            );
            if let Some(m) = v["gpu_engines_percent"].as_object() {
                for (k, x) in m {
                    s.push_str(&format!("  {k} {x}%"));
                }
            }
            s.push('\n');
            s
        }
        _ => format!("{}\n", serde_json::to_string(v).unwrap_or_default()),
    }
}

/// Pass lines between stdin/stdout and the host. Says hello with the local token itself,
/// so the remote side never needs to know it.
fn bridge() -> Result<()> {
    let c = pipe::Client::connect()?;
    // &Stream implements Read and Write, so one handle can be shared by both directions
    let stream = std::sync::Arc::new(c.into_stream().into_inner());
    let recv = stream.clone();
    let to_stdout = std::thread::spawn(move || -> Result<()> {
        let mut r = std::io::BufReader::new(&*recv);
        let mut out = std::io::stdout();
        let mut line = String::new();
        while r.read_line(&mut line)? > 0 {
            out.write_all(line.as_bytes())?;
            out.flush()?;
            line.clear();
        }
        Ok(())
    });
    for line in std::io::stdin().lock().lines() {
        let mut l = line?;
        l.push('\n');
        (&*stream).write_all(l.as_bytes())?;
    }
    let _ = to_stdout.join();
    Ok(())
}

fn install() -> Result<()> {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe()?;
        let task = format!("sshdesk-{}", pipe::user_name());
        let tr = format!("\"{}\" host", exe.display());
        let st = std::process::Command::new("schtasks")
            .args(["/Create", "/F", "/TN", &task, "/SC", "ONLOGON", "/IT", "/RL", "LIMITED", "/TR", &tr])
            .status()
            .map_err(|e| anyhow::anyhow!("schtasks: {e}"))?;
        anyhow::ensure!(st.success(), "creating the scheduled task failed");
        let st = std::process::Command::new("schtasks").args(["/Run", "/TN", &task]).status()?;
        anyhow::ensure!(st.success(), "starting the scheduled task failed (is the user logged on?)");
        println!("host task `{task}` created and started; it runs in your desktop session at every logon");
        Ok(())
    }
    #[cfg(not(windows))]
    {
        anyhow::bail!("on Linux, start `sshdesk host` from your desktop session (e.g. a systemd --user unit or autostart entry)")
    }
}
