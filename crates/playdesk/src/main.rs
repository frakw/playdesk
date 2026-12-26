//! playdesk: let an AI agent drive and measure desktop & Android apps over SSH, with text instead of screenshots.

mod host;
mod hub;
mod mcp;
mod pipe;
mod proto;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

#[derive(Parser)]
#[command(version, about = "Drive and measure native apps over SSH, with text instead of screenshots")]
struct Cli {
    /// Print raw JSON instead of compact text
    #[arg(long, global = true)]
    json: bool,
    /// Drive a remote machine over SSH (runs `ssh HOST <remote-bin> bridge`)
    #[arg(long, global = true)]
    ssh: Option<String>,
    /// playdesk binary path on the remote SSH machine
    #[arg(long, global = true, default_value = "playdesk")]
    remote_bin: String,
    /// Drive an Android device or emulator directly via `adb` (optional device serial)
    #[arg(long, global = true)]
    adb: bool,
    /// Specific Android `adb -s <SERIAL>` device serial (implies `--adb`)
    #[arg(long, global = true)]
    adb_serial: Option<String>,
    /// Explicit UI tree generation from a previous `tree`/`wait` call to guard against stale IDs
    #[arg(long, global = true)]
    tree_gen: Option<u64>,
    /// After an action, wait for the window to settle and print its new tree, and whether it changed
    #[arg(long, global = true)]
    then_tree: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the host (inside the interactive desktop session, or with --adb for Android)
    Host,
    /// Windows only: start the host in the desktop session now and at every logon (a scheduled
    /// task). On macOS and Linux run `playdesk host` in a terminal of the desktop session
    Install,
    /// Connect stdin/stdout to the host (what an agent runs through `ssh <machine> playdesk bridge`)
    Bridge,
    /// Model Context Protocol server on stdio (for AI agents); supports --ssh or --adb
    Mcp {
        /// SSH destination whose desktop to drive (overrides global --ssh)
        #[arg(long)]
        ssh: Option<String>,
        /// playdesk command on the remote machine
        #[arg(long)]
        remote_bin: Option<String>,
    },
    /// List top-level windows
    Windows,
    /// Accessibility tree of a window
    Tree {
        /// Part of the window title
        #[arg(short, long)]
        window: Option<String>,
        /// Process that owns the window
        #[arg(long)]
        pid: Option<u32>,
        /// How many levels below the window to read
        #[arg(long, default_value_t = 14)]
        depth: u32,
        /// How many elements to read
        #[arg(long, default_value_t = 400)]
        max: u32,
        /// Include elements that are scrolled out of view or otherwise off-screen
        #[arg(long)]
        all: bool,
        /// Print long names and values in full instead of their first 500 characters
        #[arg(long)]
        full_text: bool,
    },
    /// Wait until an element whose name or value contains TEXT appears
    Wait {
        text: String,
        /// Part of the window title
        #[arg(short, long)]
        window: Option<String>,
        /// Process that owns the window
        #[arg(long)]
        pid: Option<u32>,
        /// Give up after this long
        #[arg(long, alias = "timeout", default_value_t = 10_000)]
        timeout_ms: u64,
    },
    /// Activate an element (accessibility Invoke: buttons, links, menu items)
    Invoke { id: u32 },
    /// Replace the text of an edit field, and check that it reads back. To choose from a pop-up
    /// list, `invoke` the list and then the item
    Set { id: u32, value: String },
    /// Switch a checkbox or switch, and print its new state
    Toggle { id: u32 },
    /// Open a combo box, tree item or menu
    Expand {
        id: u32,
        /// Close it instead
        #[arg(long)]
        collapse: bool,
    },
    /// Select a list item or tab
    Select { id: u32 },
    /// Bring the element's window forward and give the element the keyboard focus
    Focus { id: u32 },
    /// Scroll until the element shows
    ScrollIntoView { id: u32 },
    /// Click with the mouse (element center, or --x/--y screen coordinates)
    Click {
        id: Option<u32>,
        /// Screen position, if no ID is given
        #[arg(long)]
        x: Option<i32>,
        /// Screen position, if no ID is given
        #[arg(long)]
        y: Option<i32>,
        /// left, right or middle
        #[arg(long, default_value = "left")]
        button: String,
    },
    /// Type text into the focused element (or focus ID first)
    Type {
        text: String,
        /// Element to focus first
        #[arg(long)]
        id: Option<u32>,
        /// Bring the window with this in its title forward first; without it, the text goes to
        /// whatever has the focus
        #[arg(short, long)]
        window: Option<String>,
        /// Bring this process's window forward first
        #[arg(long)]
        pid: Option<u32>,
    },
    /// Press keys, e.g. "ctrl+l", "enter", "alt+f4", "back"
    Key {
        keys: String,
        /// Bring the window with this in its title forward first; without it, the keys go to
        /// whatever has the focus
        #[arg(short, long)]
        window: Option<String>,
        /// Bring this process's window forward first
        #[arg(long)]
        pid: Option<u32>,
    },
    /// Save a PNG of a window or element (on the host machine)
    Shot {
        /// Part of the window title
        #[arg(short, long)]
        window: Option<String>,
        /// Process that owns the window
        #[arg(long)]
        pid: Option<u32>,
        /// Only this element
        #[arg(long)]
        id: Option<u32>,
        /// File to write
        #[arg(short, long)]
        out: Option<String>,
    },
    /// Start a program in the desktop session (or Android package with --adb)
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
        /// How long to measure
        #[arg(long, default_value_t = 1000)]
        sample_ms: u64,
    },
    /// Graphics adapters
    Gpu,
    /// Query live frame timing & input-to-frame metrics from an in-app `playdesk-probe`
    Metrics {
        /// Application name passed to `playdesk_probe::Probe::start(app)`
        #[arg(long)]
        app: String,
    },
    /// Interact with an in-app `playdesk-probe` (tree, state, actions, action)
    App {
        /// Application name passed to `playdesk_probe::Probe::start(app)`
        #[arg(long)]
        app: String,
        /// Operation: tree | state | actions | action
        #[arg(default_value = "tree")]
        op: String,
        /// Action name when op = "action"
        #[arg(long)]
        name: Option<String>,
        /// Optional JSON arguments when op = "action"
        #[arg(long)]
        args: Option<String>,
    },
    /// Build the app on every platform through a `playdesk-hub`, and read its logs. Needs
    /// PLAYDESK_HUB_TOKEN, and PLAYDESK_HUB_URL unless the hub is at http://127.0.0.1:8080
    Hub {
        #[command(subcommand)]
        cmd: HubCmd,
    },
}

#[derive(Subcommand)]
enum HubCmd {
    /// List what the hub can build, how the last builds ended, and which machines are connected
    Status,
    /// Build, wait for the end, and print the output of builds that failed. Exits with an error
    /// if any did
    Build {
        /// Target to build; without one, everything whose machine is connected
        target: Option<String>,
        /// Stop waiting after this long; the build goes on
        #[arg(long, default_value_t = 1800)]
        wait_secs: u64,
    },
    /// Print how a build is doing and the end of its output
    Job {
        job: String,
        /// How many lines of output
        #[arg(long, default_value_t = 60)]
        tail: usize,
        /// Wait up to this long for the build to end
        #[arg(long, default_value_t = 0)]
        wait_secs: u64,
    },
    /// Print logs and crashes that installed apps sent with `playdesk-probe`
    Logs {
        /// Part of the device name
        #[arg(long)]
        device: Option<String>,
        /// `warn` for warnings and errors, `error` for errors and crashes
        #[arg(long)]
        level: Option<String>,
        /// How many entries
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let adb_opt: Option<Option<String>> = if cli.adb || cli.adb_serial.is_some() {
        Some(cli.adb_serial.clone())
    } else {
        None
    };

    let (method, params) = match cli.cmd {
        Cmd::Host => return host::run(adb_opt),
        Cmd::Install => return install(),
        Cmd::Bridge => return bridge(),
        Cmd::Mcp { ssh, remote_bin } => {
            let eff_ssh = ssh.or(cli.ssh);
            let eff_bin = remote_bin.unwrap_or(cli.remote_bin);
            return mcp::run(eff_ssh, eff_bin, adb_opt);
        }
        Cmd::Hub { cmd } => return run_hub(cmd, cli.json),
        Cmd::Windows => ("windows", json!({})),
        Cmd::Tree { window, pid, depth, max, all, full_text } => ("tree", json!({ "window": window, "pid": pid, "depth": depth, "max": max, "all": all, "full_text": full_text })),
        Cmd::Wait { text, window, pid, timeout_ms } => ("wait", json!({ "text": text, "window": window, "pid": pid, "timeout_ms": timeout_ms })),
        Cmd::Invoke { id } => ("invoke", json!({ "id": id })),
        Cmd::Set { id, value } => ("set_value", json!({ "id": id, "value": value })),
        Cmd::Toggle { id } => ("toggle", json!({ "id": id })),
        Cmd::Expand { id, collapse } => ("expand", json!({ "id": id, "collapse": collapse })),
        Cmd::Select { id } => ("select", json!({ "id": id })),
        Cmd::Focus { id } => ("focus", json!({ "id": id })),
        Cmd::ScrollIntoView { id } => ("scroll_into_view", json!({ "id": id })),
        Cmd::Click { id, x, y, button } => ("click", json!({ "id": id, "x": x, "y": y, "button": button })),
        Cmd::Type { text, id, window, pid } => ("type", json!({ "text": text, "id": id, "window": window, "pid": pid })),
        Cmd::Key { keys, window, pid } => ("key", json!({ "keys": keys, "window": window, "pid": pid })),
        Cmd::Shot { window, pid, id, out } => {
            // The host writes the file, from its own working directory. On this machine make the
            // path absolute so `-o shot.png` lands where the command was run; over SSH it stays
            // as given, because it names a file on the other machine.
            let out = match out {
                Some(o) if cli.ssh.is_none() => Some(std::path::absolute(&o).map_or(o, |abs| abs.to_string_lossy().into_owned())),
                o => o,
            };
            ("shot", json!({ "window": window, "pid": pid, "id": id, "path": out }))
        }
        Cmd::Launch { cmd, args } => ("launch", json!({ "cmd": cmd, "args": args })),
        Cmd::Kill { pid } => ("kill", json!({ "pid": pid })),
        Cmd::Proc { pid, sample_ms } => ("proc", json!({ "pid": pid, "sample_ms": sample_ms })),
        Cmd::Gpu => ("gpu", json!({})),
        Cmd::Metrics { app } => ("probe_metrics", json!({ "app": app })),
        Cmd::App { app, op, name, args } => {
            let parsed_args = match args {
                Some(raw) => serde_json::from_str::<Value>(&raw).context("parse --args JSON")?,
                None => Value::Null,
            };
            let m = match op.as_str() {
                "tree" | "nodes" => "probe_tree",
                "state" => "probe_state",
                "actions" => "probe_actions",
                "action" | "invoke" => "probe_action",
                other => bail!("unknown app op `{other}` (expected: tree, state, actions, action)"),
            };
            (m, json!({ "app": app, "name": name, "args": parsed_args }))
        }
    };

    let mut params = strip_nulls(params);
    let target_key = cli_target_key(cli.ssh.as_deref(), adb_opt.as_ref());
    if method_uses_element_id(method, &params)
        && let Some(tgen) = cli.tree_gen.or_else(|| load_cli_tree_gen(&target_key))
        && let Some(obj) = params.as_object_mut()
    {
        obj.entry("tree_gen".to_string()).or_insert(json!(tgen));
    }

    if cli.then_tree {
        if !host::is_action(method) {
            bail!("--then-tree goes with an action, such as `invoke` or `key`");
        }
        params["then_tree"] = json!(true);
    }

    let v = if let Some(serial) = adb_opt {
        let mut android = host::android::Android::new(serial);
        host::dispatch_action(&mut android, method, params)?
    } else if let Some(ssh_host) = cli.ssh.as_deref() {
        call_over_ssh(ssh_host, &cli.remote_bin, method, params)?
    } else if method.starts_with("probe_") {
        let app = params.get("app").and_then(Value::as_str).context("missing --app")?.to_string();
        playdesk_probe::query_probe(&app, method.trim_start_matches("probe_"), params)?
    } else {
        let mut c = pipe::Client::connect()?;
        c.call(method, params)?
    };

    if let Some(tgen) = v.get("tree_gen").and_then(Value::as_u64)
    {
        save_cli_tree_gen(&target_key, tgen);
    }

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        print!("{}", render(method, &v));
    }
    Ok(())
}

fn run_hub(cmd: HubCmd, as_json: bool) -> Result<()> {
    let hub = hub::Hub::from_env()?;
    let secs = std::time::Duration::from_secs;
    let (v, text) = match cmd {
        HubCmd::Status => {
            let v = hub.status()?;
            let text = hub::status_text(&v);
            (v, text)
        }
        HubCmd::Build { target, wait_secs } => {
            let v = hub.build(target.as_deref(), secs(wait_secs))?;
            let text = hub::jobs_text(&v);
            (v, text)
        }
        HubCmd::Job { job, tail, wait_secs } => {
            let v = hub.job(&job, secs(wait_secs), tail)?;
            let text = hub::jobs_text(&v);
            (v, text)
        }
        HubCmd::Logs { device, level, limit } => {
            let text = hub.logs(device.as_deref(), level.as_deref(), limit)?;
            (json!({ "text": text }), hub::logs_text(text))
        }
    };
    if as_json {
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        print!("{text}");
    }
    // So that a script stops at a build that failed, or that it stopped waiting for
    if v["ok"] == false {
        std::process::exit(1);
    }
    Ok(())
}

fn call_over_ssh(host: &str, remote_bin: &str, method: &str, params: Value) -> Result<Value> {
    let mut child = Command::new("ssh")
        .args(["-T", host, remote_bin, "bridge"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("start ssh to {host}"))?;
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, "{}", json!({ "id": 1, "method": method, "params": params }))?;
        stdin.flush()?;
    }
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    let n = stdout.read_line(&mut line)?;
    let _ = child.wait();
    if n == 0 {
        bail!("ssh bridge closed (is `playdesk host` running on {host}?)");
    }
    let r: proto::Response = serde_json::from_str(&line)?;
    match (r.result, r.error) {
        (_, Some(e)) => bail!("{e}"),
        (r, None) => Ok(r.unwrap_or(Value::Null)),
    }
}

fn method_uses_element_id(method: &str, params: &Value) -> bool {
    match method {
        "invoke" | "toggle" | "select" | "focus" | "set_value" | "expand" | "scroll_into_view" => true,
        "click" | "shot" | "type" => params.get("id").is_some(),
        _ => false,
    }
}

fn cli_target_key(ssh: Option<&str>, adb: Option<&Option<String>>) -> String {
    let raw = if let Some(s) = adb {
        format!("adb-{}", s.as_deref().unwrap_or("default"))
    } else if let Some(h) = ssh {
        format!("ssh-{h}")
    } else {
        format!("local-{}", pipe::user_name())
    };
    raw.chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '_' })
        .collect()
}

fn cli_tree_gen_path(key: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("playdesk-treegen-{key}.txt"))
}

fn load_cli_tree_gen(key: &str) -> Option<u64> {
    std::fs::read_to_string(cli_tree_gen_path(key)).ok()?.trim().parse().ok()
}

fn save_cli_tree_gen(key: &str, tgen: u64) {
    let p = cli_tree_gen_path(key);
    let tmp = p.with_extension("txt.tmp");
    if std::fs::write(&tmp, format!("{tgen}\n")).is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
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
        "tree" | "windows" => proto::format_reply(v),
        "probe_metrics" => {
            let mut s = format!(
                "frames: {} in {}s  fps {}  p50 {}ms  p95 {}ms  p99 {}ms  dropped {}\n",
                v["sample_count"], v["window_secs"], v["fps"], v["p50_ms"], v["p95_ms"], v["p99_ms"], v["dropped"]
            );
            if v["input_samples"].as_u64().unwrap_or(0) > 0 {
                s.push_str(&format!(
                    "input->frame: p50 {}ms  p95 {}ms  ({} samples)\n",
                    v["input_p50_ms"], v["input_p95_ms"], v["input_samples"]
                ));
            }
            s
        }
        "proc" => {
            // Not every platform can measure everything; leave out what is missing
            let mut parts = Vec::new();
            for (key, label, unit) in [("cpu_percent", "cpu", "%"), ("working_set_mb", "working set", " MB"), ("private_mb", "private", " MB")] {
                if !v[key].is_null() {
                    parts.push(format!("{label} {}{unit}", v[key]));
                }
            }
            let processes = v["processes"].as_array().map_or(0, |a| a.len());
            let mut s = format!("{}  ({processes} process{})", parts.join("  "), if processes == 1 { "" } else { "es" });
            if !v["gpu_dedicated_mb"].is_null() || !v["gpu_shared_mb"].is_null() {
                s.push_str(&format!("\ngpu dedicated {} MB  shared {} MB", v["gpu_dedicated_mb"], v["gpu_shared_mb"]));
            }
            if let Some(m) = v["gpu_engines_percent"].as_object() {
                for (k, x) in m {
                    s.push_str(&format!("  {k} {x}%"));
                }
            }
            s.push('\n');
            s
        }
        _ => {
            let mut s = proto::format_result(v);
            if !s.ends_with('\n') {
                s.push('\n');
            }
            s
        }
    }
}

/// Pass lines between stdin/stdout and the host. Says hello with the local token itself,
/// so the remote side never needs to know it.
///
/// Tracks in-flight request count so once stdin reaches EOF (e.g., single-shot `playdesk --ssh`),
/// the bridge waits for all in-flight responses to flush to stdout and then exits cleanly without
/// hanging waiting for the host socket to close.
fn bridge() -> Result<()> {
    let c = pipe::Client::connect()?;
    let stream = std::sync::Arc::new(c.into_stream().into_inner());
    let recv = stream.clone();
    let sync_state = std::sync::Arc::new((std::sync::Mutex::new((0usize, false)), std::sync::Condvar::new()));
    let sync_r = sync_state.clone();
    let to_stdout = std::thread::spawn(move || -> Result<()> {
        let mut r = std::io::BufReader::new(&*recv);
        let mut out = std::io::stdout();
        let mut line = String::new();
        while r.read_line(&mut line)? > 0 {
            out.write_all(line.as_bytes())?;
            out.flush()?;
            line.clear();
            let (lock, cv) = &*sync_r;
            let mut st = lock.lock().unwrap();
            st.0 = st.0.saturating_sub(1);
            let done = st.1 && st.0 == 0;
            cv.notify_all();
            if done {
                break;
            }
        }
        Ok(())
    });
    for line in std::io::stdin().lock().lines() {
        let mut l = line?;
        if l.trim().is_empty() {
            continue;
        }
        {
            let (lock, _) = &*sync_state;
            let mut st = lock.lock().unwrap();
            st.0 += 1;
        }
        l.push('\n');
        (&*stream).write_all(l.as_bytes())?;
    }
    let (lock, cv) = &*sync_state;
    let mut st = lock.lock().unwrap();
    st.1 = true;
    while st.0 > 0 {
        let (guard, timeout) = cv.wait_timeout(st, std::time::Duration::from_secs(30)).unwrap();
        st = guard;
        if timeout.timed_out() {
            break;
        }
    }
    let pending_left = st.0;
    drop(st);
    let _ = std::io::stdout().flush();
    // Exit cleanly without blocking on the host's idle read_line() (and never hang past the 30s
    // timeout if the host stops responding).
    if pending_left == 0 {
        std::process::exit(0);
    }
    drop(to_stdout);
    std::process::exit(1);
}

fn install() -> Result<()> {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe()?;
        let task = format!("playdesk-{}", pipe::user_name());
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
        anyhow::bail!("`install` is for Windows. On macOS and Linux run `playdesk host` in a terminal of your desktop session and leave it running")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_leaves_out_what_the_platform_cannot_measure() {
        let v = json!({ "cpu_percent": 1.5, "working_set_mb": 80.0, "private_mb": null, "processes": [{}], "gpu_dedicated_mb": null, "gpu_shared_mb": null, "gpu_engines_percent": {} });
        assert_eq!(render("proc", &v), "cpu 1.5%  working set 80.0 MB  (1 process)\n");
    }

    #[test]
    fn every_command_and_option_has_a_help_text() {
        use clap::CommandFactory;
        let cli = Cli::command();
        for cmd in cli.get_subcommands().flat_map(|c| std::iter::once(c).chain(c.get_subcommands())) {
            assert!(cmd.get_about().is_some(), "{}", cmd.get_name());
            for arg in cmd.get_arguments().filter(|a| !a.is_positional()) {
                assert!(arg.get_help().is_some(), "{} --{}", cmd.get_name(), arg.get_id());
            }
        }
    }
}
