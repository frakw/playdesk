//! `playdesk hub …` and the MCP `hub_*` tools: have a `playdesk-hub` build the app on every
//! platform, and read back the build output and the logs that installed apps sent it.

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

const DEFAULT_URL: &str = "http://127.0.0.1:8080";

pub struct Hub {
    host_port: String,
    base: String,
    token: String,
}

/// Whether this machine was told about a hub. Without one, the MCP server leaves its tools out.
pub fn configured() -> bool {
    ["PLAYDESK_HUB_URL", "PLAYDESK_HUB_TOKEN"].iter().any(|k| std::env::var_os(k).is_some())
}

impl Hub {
    pub fn from_env() -> Result<Hub> {
        let url = std::env::var("PLAYDESK_HUB_URL").unwrap_or_else(|_| DEFAULT_URL.into());
        let token = std::env::var("PLAYDESK_HUB_TOKEN")
            .context("set PLAYDESK_HUB_TOKEN to the token in the hub's data directory (`token.txt`), and PLAYDESK_HUB_URL if the hub is not at http://127.0.0.1:8080")?;
        Hub::new(&url, &token)
    }

    fn new(url: &str, token: &str) -> Result<Hub> {
        let rest = url
            .trim()
            .strip_prefix("http://")
            .with_context(|| format!("PLAYDESK_HUB_URL must start with http:// (got `{url}`); reach a hub on another network through a VPN or an SSH tunnel"))?;
        let (host, base) = rest.split_once('/').map_or((rest, String::new()), |(h, p)| (h, format!("/{}", p.trim_end_matches('/'))));
        let base = if base == "/" { String::new() } else { base };
        let has_port = host.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok());
        let host_port = if has_port { host.to_string() } else { format!("{host}:80") };
        let token = token.trim().to_string();
        ensure!(!token.is_empty() && token.chars().all(|c| c.is_ascii_graphic()), "PLAYDESK_HUB_TOKEN is empty or not a token");
        ensure!(!host.is_empty() && rest.chars().all(|c| c.is_ascii_graphic()), "PLAYDESK_HUB_URL `{url}` is not an address");
        Ok(Hub { host_port, base, token })
    }

    fn request(&self, method: &str, path: &str, body: Option<Value>) -> Result<String> {
        let no_hub = || format!("no answer from the hub at {} (is `playdesk-hub` running? its address goes in PLAYDESK_HUB_URL)", self.host_port);
        let addr = self.host_port.to_socket_addrs().with_context(no_hub)?.next().with_context(no_hub)?;
        let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).with_context(no_hub)?;
        s.set_read_timeout(Some(Duration::from_secs(20)))?;
        s.set_write_timeout(Some(Duration::from_secs(20)))?;
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        // HTTP/1.0: the reply is not chunked, and ends when the connection does
        write!(
            s,
            "{method} {}{path} HTTP/1.0\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            self.base,
            self.host_port,
            self.token,
            body.len()
        )
        .with_context(no_hub)?;
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).with_context(no_hub)?;
        let (status, text) = parse_reply(&raw).with_context(no_hub)?;
        match status {
            200..=299 => Ok(text),
            401 => bail!("the hub at {} refused PLAYDESK_HUB_TOKEN; copy it again from `token.txt` in the hub's data directory", self.host_port),
            _ => {
                let reason = serde_json::from_str::<Value>(&text).ok().and_then(|v| v["error"].as_str().map(String::from)).unwrap_or(text);
                bail!("the hub answered {status}: {}", reason.trim())
            }
        }
    }

    fn state(&self) -> Result<Value> {
        serde_json::from_str(&self.request("GET", "/api/state", None)?).context("the hub's reply is not JSON")
    }

    /// Targets with their latest build, and the machines that are connected
    pub fn status(&self) -> Result<Value> {
        let s = self.state()?;
        let targets: Vec<Value> = s["targets"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| {
                let id = t["id"].as_str().unwrap_or_default();
                let last = &s["latest_by_target"][id];
                json!({
                    "target": id, "label": t["label"], "ready": is_ready(&s, t), "runner": t["runner"],
                    "last": if last.is_null() { Value::Null } else { json!({ "job": last["job_id"], "status": last["status"], "commit": last["commit"], "summary": last["summary"], "duration_secs": last["duration_secs"] }) },
                })
            })
            .collect();
        let workers: Vec<Value> = s["workers"].as_array().into_iter().flatten().map(|w| json!({ "name": w["name"], "os": w["os"], "online": w["online"], "status": w["status"] })).collect();
        Ok(json!({ "project": s["project_name"], "commit": s["local"]["git_commit"], "targets": targets, "workers": workers }))
    }

    /// Build `target`, or everything whose machine is connected, and wait up to `wait` for the end
    pub fn build(&self, target: Option<&str>, wait: Duration) -> Result<Value> {
        let ids: Vec<String> = match target {
            None => {
                let r: Value = serde_json::from_str(&self.request("POST", "/api/matrix/run", Some(json!({})))?)?;
                r["queued"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect()
            }
            Some(t) => {
                let s = self.state()?;
                let all = || s["targets"].as_array().into_iter().flatten();
                let spec = all().find(|x| x["id"] == t).with_context(|| {
                    format!("the hub has no target `{t}`; it has: {}", all().filter_map(|x| x["id"].as_str()).collect::<Vec<_>>().join(", "))
                })?;
                // The hub would accept it and leave it waiting for ever
                ensure!(is_ready(&s, spec), "`{t}` needs a {} machine, and none is connected to the hub", spec["runner"].as_str().unwrap_or("matching"));
                let job: Value = serde_json::from_str(&self.request("POST", "/api/jobs", Some(json!({ "target": t })))?)?;
                vec![job["id"].as_str().context("the hub did not name the job")?.to_string()]
            }
        };
        ensure!(!ids.is_empty(), "the hub has nothing it can build now; `playdesk hub status` lists its targets");
        self.jobs(&ids, wait, None)
    }

    /// The state of one build and the end of its output
    pub fn job(&self, id: &str, wait: Duration, tail: usize) -> Result<Value> {
        self.jobs(&[id.to_string()], wait, Some(tail))
    }

    /// Without `tail`, only builds that did not succeed come with output
    fn jobs(&self, ids: &[String], wait: Duration, tail: Option<usize>) -> Result<Value> {
        let end = Instant::now() + wait;
        let found = loop {
            let s = self.state()?;
            let found = ids
                .iter()
                .map(|id| s["jobs"].as_array().into_iter().flatten().find(|j| j["id"] == id.as_str()).cloned().with_context(|| format!("the hub has no recent build `{id}`")))
                .collect::<Result<Vec<Value>>>()?;
            if found.iter().all(is_over) || Instant::now() >= end {
                break found;
            }
            std::thread::sleep(Duration::from_secs(1).min(end.saturating_duration_since(Instant::now())));
        };
        let jobs = found
            .iter()
            .map(|j| {
                let mut out = json!({
                    "job": j["id"], "target": j["target"], "status": j["status"], "commit": j["commit"], "summary": j["summary"],
                    "duration_secs": j["duration_secs"], "exit_code": j["exit_code"], "metrics": j["metrics"],
                    "files": j["artifacts"].as_array().into_iter().flatten().chain(j["screenshots"].as_array().into_iter().flatten()).map(|a| a["name"].clone()).collect::<Vec<_>>(),
                });
                let lines = tail.unwrap_or(if j["status"] == "failed" { 60 } else { 0 });
                if lines > 0 {
                    let log = self.request("GET", &format!("/api/jobs/{}/log", encode(j["id"].as_str().unwrap_or_default())), None)?;
                    let all: Vec<&str> = log.lines().collect();
                    out["log_lines"] = json!(all.len());
                    out["log"] = json!(all[all.len().saturating_sub(lines)..]);
                }
                Ok(out)
            })
            .collect::<Result<Vec<Value>>>()?;
        Ok(json!({ "ok": found.iter().all(|j| j["status"] == "success"), "over": found.iter().all(is_over), "jobs": jobs }))
    }

    /// What installed apps sent through `playdesk-probe`, oldest first
    pub fn logs(&self, device: Option<&str>, level: Option<&str>, limit: usize) -> Result<String> {
        let mut path = format!("/api/client/logs?format=text&limit={limit}");
        for (k, v) in [("device", device), ("level", level)] {
            if let Some(v) = v {
                let _ = write!(path, "&{k}={}", encode(v));
            }
        }
        self.request("GET", &path, None)
    }
}

fn is_over(job: &Value) -> bool {
    !matches!(job["status"].as_str(), Some("queued" | "running"))
}

fn is_ready(state: &Value, target: &Value) -> bool {
    target["runner"] == "local" || state["workers"].as_array().into_iter().flatten().any(|w| w["online"] == true && w["os"] == target["runner"])
}

fn parse_reply(raw: &[u8]) -> Option<(u16, String)> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..split]).ok()?;
    let status = head.split_whitespace().nth(1)?.parse().ok()?;
    Some((status, String::from_utf8_lossy(&raw[split + 4..]).into_owned()))
}

/// Percent-encode a query value or path segment
fn encode(s: &str) -> String {
    s.bytes().fold(String::new(), |mut out, b| {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
        out
    })
}

fn secs(v: &Value) -> String {
    v.as_f64().map_or(String::new(), |s| format!(" in {s:.0}s"))
}

pub fn status_text(v: &Value) -> String {
    let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
    // Empty for a project that is not a git checkout
    let at = |v: &Value| v.as_str().filter(|c| !c.is_empty() && *c != "unknown").map_or(String::new(), |c| format!(" at {c}"));
    let mut out = format!("{}{}\n", s(&v["project"]), at(&v["commit"]));
    for t in v["targets"].as_array().into_iter().flatten() {
        let last = &t["last"];
        let _ = write!(out, "{}: ", s(&t["target"]));
        match last["status"].as_str() {
            None => out.push_str("not built yet"),
            Some(st) => {
                let _ = write!(out, "{st}{}{} ({})", secs(&last["duration_secs"]), at(&last["commit"]), s(&last["job"]));
            }
        }
        if t["ready"] != true {
            let _ = write!(out, "; cannot build now, no {} machine is connected", s(&t["runner"]));
        }
        out.push('\n');
    }
    for w in v["workers"].as_array().into_iter().flatten() {
        let _ = writeln!(out, "machine \"{}\" ({}): {}", s(&w["name"]), s(&w["os"]), if w["online"] == true { s(&w["status"]) } else { "offline".into() });
    }
    out
}

pub fn jobs_text(v: &Value) -> String {
    let mut out = String::new();
    for j in v["jobs"].as_array().into_iter().flatten() {
        let s = |k: &str| j[k].as_str().unwrap_or_default();
        let _ = writeln!(out, "{}: {}{} ({}): {}", s("target"), s("status"), secs(&j["duration_secs"]), s("job"), s("summary"));
        let files: Vec<&str> = j["files"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if !files.is_empty() {
            let _ = writeln!(out, "  files: {}", files.join(", "));
        }
        if let Some(m) = j["metrics"].as_object() {
            let shown: Vec<String> = m.iter().filter(|(k, _)| *k != "tree_snapshot").map(|(k, x)| format!("{k} {x}")).collect();
            if !shown.is_empty() {
                let _ = writeln!(out, "  measured: {}", shown.join("  "));
            }
        }
        if let Some(log) = j["log"].as_array() {
            let _ = writeln!(out, "  last {} of {} lines of output:", log.len(), j["log_lines"]);
            for l in log.iter().filter_map(Value::as_str) {
                let _ = writeln!(out, "  | {l}");
            }
        }
    }
    if v["over"] != true {
        out.push_str("not finished yet; ask for the job again to see how it ends\n");
    }
    out
}

pub fn logs_text(text: String) -> String {
    if text.trim().is_empty() { "no logs: no app has sent any that match since the hub started\n".into() } else { text }
}

/// The MCP `hub_*` tools
pub fn tool(name: &str, args: &Value) -> Result<String> {
    let hub = Hub::from_env()?;
    let wait = Duration::from_secs(args["wait_secs"].as_u64().unwrap_or(if name == "hub_build" { 45 } else { 0 }).min(600));
    Ok(match name {
        "hub_status" => status_text(&hub.status()?),
        "hub_build" => jobs_text(&hub.build(args["target"].as_str(), wait)?),
        "hub_job" => jobs_text(&hub.job(args["job"].as_str().context("missing job")?, wait, args["tail"].as_u64().unwrap_or(60) as usize)?),
        "hub_logs" => logs_text(hub.logs(args["device"].as_str(), args["level"].as_str(), args["limit"].as_u64().unwrap_or(100) as usize)?),
        other => bail!("unknown tool {other}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    /// A hub that gives these replies in order, and returns the requests it got
    fn fake_hub(replies: Vec<(u16, Value)>) -> (Hub, std::thread::JoinHandle<Vec<String>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let hub = Hub::new(&format!("http://{}/", l.local_addr().unwrap()), " tok\n").unwrap();
        let t = std::thread::spawn(move || {
            replies
                .into_iter()
                .map(|(status, body)| {
                    let (mut c, _) = l.accept().unwrap();
                    let mut r = BufReader::new(c.try_clone().unwrap());
                    let (mut first, mut len, mut auth) = (String::new(), 0, false);
                    r.read_line(&mut first).unwrap();
                    loop {
                        let mut h = String::new();
                        r.read_line(&mut h).unwrap();
                        if h.trim().is_empty() {
                            break;
                        }
                        auth |= h.trim() == "Authorization: Bearer tok";
                        if let Some(n) = h.strip_prefix("Content-Length: ") {
                            len = n.trim().parse().unwrap();
                        }
                    }
                    assert!(auth, "no token sent");
                    let mut b = vec![0; len];
                    r.read_exact(&mut b).unwrap();
                    let body = body.as_str().map_or_else(|| body.to_string(), String::from);
                    write!(c, "HTTP/1.0 {status} X\r\nContent-Type: x\r\n\r\n{body}").unwrap();
                    format!("{} {}", first.trim(), String::from_utf8(b).unwrap())
                })
                .collect()
        });
        (hub, t)
    }

    fn state(status: &str, windows_online: bool) -> Value {
        json!({
            "project_name": "App", "local": { "git_branch": "main", "git_commit": "abc" },
            "targets": [{ "id": "linux", "runner": "local" }, { "id": "windows", "runner": "windows" }],
            "workers": [{ "name": "PC", "os": "windows", "online": windows_online, "status": "idle" }],
            "latest_by_target": {},
            "jobs": [{ "id": "job-1", "target": "linux", "status": status, "summary": "s", "artifacts": [{ "name": "app.exe" }] }],
        })
    }

    #[test]
    fn a_failed_build_comes_with_the_end_of_its_output() {
        let log = (1..=100).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n");
        let (hub, t) = fake_hub(vec![(200, state("failed", true)), (201, json!({ "id": "job-1" })), (200, state("running", true)), (200, state("failed", true)), (200, json!(log))]);
        let v = hub.build(Some("linux"), Duration::from_secs(5)).unwrap();
        assert_eq!((v["ok"].clone(), v["over"].clone()), (json!(false), json!(true)));
        let text = jobs_text(&v);
        assert!(text.contains("last 60 of 100") && text.contains("| line 100") && !text.contains("| line 40\n") && text.contains("app.exe"), "{text}");
        let sent = t.join().unwrap();
        assert!(sent[1].starts_with("POST /api/jobs ") && sent[1].ends_with(r#"{"target":"linux"}"#), "{}", sent[1]);
    }

    #[test]
    fn an_unfinished_build_is_not_reported_as_a_success() {
        let (hub, t) = fake_hub(vec![(200, state("running", true)), (200, json!("compiling"))]);
        let v = hub.job("job-1", Duration::ZERO, 5).unwrap();
        assert_eq!((v["ok"].clone(), v["over"].clone()), (json!(false), json!(false)));
        assert!(jobs_text(&v).contains("not finished yet"));
        t.join().unwrap();
    }

    #[test]
    fn a_target_without_its_machine_is_refused_instead_of_queued() {
        let (hub, t) = fake_hub(vec![(200, state("success", false)), (200, state("success", false)), (200, state("success", false))]);
        let e = hub.build(Some("windows"), Duration::ZERO).unwrap_err().to_string();
        assert!(e.contains("none is connected"), "{e}");
        let e = hub.build(Some("tv"), Duration::ZERO).unwrap_err().to_string();
        assert!(e.contains("linux, windows"), "{e}");
        assert!(status_text(&hub.status().unwrap()).contains("windows: not built yet; cannot build now"));
        assert!(t.join().unwrap().iter().all(|r| r.starts_with("GET ")));
    }

    #[test]
    fn errors_name_the_cause() {
        let (hub, t) = fake_hub(vec![(401, json!({ "error": "x" })), (400, json!({ "error": "bad job id" }))]);
        assert!(hub.status().unwrap_err().to_string().contains("PLAYDESK_HUB_TOKEN"));
        assert!(hub.logs(Some("a b&c"), None, 5).unwrap_err().to_string().contains("400: bad job id"));
        assert!(t.join().unwrap()[1].contains("limit=5&device=a%20b%26c "));
        assert!(Hub::new("https://hub", "t").is_err() && Hub::new("http://hub", "a\r\nb").is_err());
        assert_eq!(Hub::new("http://hub/x/", "t").map(|h| (h.host_port, h.base)).unwrap(), ("hub:80".into(), "/x".into()));
    }
}
