//! Local transport: a per-user named pipe (Windows) or Unix socket, plus a token file.
//!
//! Nothing listens on the network. The token keeps other local users (who may be able to
//! open the pipe for reading) from sending commands.

use crate::proto::{Request, Response};
use anyhow::{Context, Result, bail};
use interprocess::local_socket::{GenericNamespaced, Name, Stream, ToNsName, prelude::*};
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;

#[cfg(windows)]
const START_HINT: &str = "cannot reach the playdesk host (start it in the desktop session: `playdesk install`, or `playdesk host` for this time only)";
#[cfg(not(windows))]
const START_HINT: &str = "cannot reach the playdesk host (start it in a terminal of the desktop session and leave it running: `playdesk host`)";

pub fn user_name() -> String {
    std::env::var("USERNAME").or_else(|_| std::env::var("USER")).unwrap_or_else(|_| "user".into())
}

pub fn pipe_name() -> Result<Name<'static>> {
    let n = format!("playdesk-{}", user_name().to_lowercase());
    Ok(n.to_ns_name::<GenericNamespaced>()?.into_owned())
}

fn state_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("XDG_RUNTIME_DIR"))
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("playdesk")
}

pub fn token_path() -> PathBuf {
    state_dir().join("token")
}

/// Create a fresh token for a starting host.
pub fn new_token() -> Result<String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| anyhow::anyhow!("random: {e}"))?;
    let t: String = b.iter().map(|x| format!("{x:02x}")).collect();
    let p = token_path();
    std::fs::create_dir_all(p.parent().unwrap())?;
    std::fs::write(&p, &t).with_context(|| format!("write {}", p.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(t)
}

pub fn read_token() -> Result<String> {
    let p = token_path();
    Ok(std::fs::read_to_string(&p).with_context(|| format!("no host token at {} (is `playdesk host` running?)", p.display()))?.trim().to_string())
}

/// A connection from a client to the host.
pub struct Client {
    reader: BufReader<Stream>,
    next_id: u64,
}

impl Client {
    pub fn connect() -> Result<Client> {
        let s = Stream::connect(pipe_name()?).context(START_HINT)?;
        let mut c = Client { reader: BufReader::new(s), next_id: 1 };
        c.call("hello", serde_json::json!({ "token": read_token()? }))?;
        Ok(c)
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let req = Request { id, method: method.to_string(), params };
        let mut line = serde_json::to_string(&req)?;
        line.push('\n');
        self.reader.get_mut().write_all(line.as_bytes())?;
        let mut buf = String::new();
        if self.reader.read_line(&mut buf)? == 0 {
            bail!("host closed the connection");
        }
        let resp: Response = serde_json::from_str(&buf)?;
        match (resp.result, resp.error) {
            (_, Some(e)) => bail!("{e}"),
            (Some(r), None) => Ok(r),
            (None, None) => Ok(Value::Null),
        }
    }

    /// Raw line passthrough (for `bridge`).
    pub fn into_stream(self) -> BufReader<Stream> {
        self.reader
    }
}
