//! The peer side, as peer_agy.py does it: register this conversation with `peer adapter`, and take one framed
//! message per connection on a private Unix socket.

use crate::Ev;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

/// A legal body can grow sixfold under JSON escaping, plus its envelope.
const SOCKET_LIMIT: usize = 512 * 1024;
pub const INVALID: &str = "invalid agy delivery (expected one framed message for this conversation)";

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

/// Mailboxes, receipts and session records (peer_core.root).
pub fn root() -> PathBuf {
    if let Some(s) = std::env::var_os("PEER_STATE").filter(|s| !s.is_empty()) {
        return absolute(PathBuf::from(s));
    }
    let base = std::env::var_os("XDG_STATE_HOME").filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(|| home().join(".local/state"));
    absolute(base.join("peer"))
}

/// hostname and hosts.json (peer_core.config).
pub fn config() -> PathBuf {
    if let Some(s) = std::env::var_os("PEER_CONFIG").filter(|s| !s.is_empty()) {
        return absolute(PathBuf::from(s));
    }
    let base = std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(|| home().join(".config"));
    absolute(base.join("peer"))
}

fn absolute(p: PathBuf) -> PathBuf {
    if p.is_absolute() {
        p
    } else {
        std::env::current_dir().map(|d| d.join(&p)).unwrap_or(p)
    }
}

/// The command that starts an engine, from launch.json (peer_core.launcher).
pub fn launcher(kind: &str) -> Result<Vec<String>, String> {
    let file = config().join("launch.json");
    let Ok(raw) = std::fs::read_to_string(&file) else { return Ok(vec![kind.to_string()]) };
    let v: Value = serde_json::from_str(&raw).map_err(|e| format!("launch.json: {e}"))?;
    match v.get(kind) {
        None | Some(Value::Null) => Ok(vec![kind.to_string()]),
        Some(Value::Array(a)) if !a.is_empty() && a.iter().all(|x| x.is_string()) => Ok(a.iter().map(|x| x.as_str().unwrap().to_string()).collect()),
        _ => Err(format!("launch.json: \"{kind}\" must be a nonempty list of arguments")),
    }
}

/// The directory peer runs from: PEER_BIN, else next to this binary, else wherever `peer` is on PATH.
pub fn bin_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("PEER_BIN").filter(|s| !s.is_empty()) {
        return PathBuf::from(d);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if dir.join("peer").is_file() {
                return dir.to_path_buf();
            }
        }
    }
    for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        if dir.join("peer").is_file() {
            return dir;
        }
    }
    home().join(".smux/bin")
}

pub fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let ok_first = chars.next().map_or(false, |c| c.is_alphanumeric() || c == '_');
    ok_first && name.chars().count() <= 64 && name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.' || c == '-')
}

pub struct Endpoint {
    pub name: String,
    pub sid: String,
    pub socket: PathBuf,
    pub bin: PathBuf,
}

impl Endpoint {
    /// `peer adapter EVENT`: the CLI checks that the endpoint owner (this process) is the caller's ancestor.
    /// `reason` goes with "failed": peer tells whoever's message that turn was handling.
    pub fn register(&self, event: &str, reason: Option<&str>) -> Result<Value, String> {
        let mut child = Command::new(self.bin.join("peer"))
            .args(["adapter", event, "--json", "--kind", "agy", "--session", &self.sid, "--name", &self.name])
            .args(reason.map(|r| vec!["--reason", r]).unwrap_or_default())
            .args(["--pid", &std::process::id().to_string(), "--socket"])
            .arg(&self.socket)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("peer adapter {event}: {e}"))?;
        let end = Instant::now() + Duration::from_secs(3);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(10)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("peer adapter {event} timed out"));
                }
            }
        }
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            let err = crate::text::sanitize(String::from_utf8_lossy(&out.stderr).trim());
            return Err(if err.is_empty() { format!("peer adapter {event} failed") } else { err });
        }
        Ok(serde_json::from_slice(&out.stdout).unwrap_or(Value::Null))
    }
}

/// Registrations after the first run off the UI thread, in order.
pub fn adapter_worker(ep: Endpoint) -> (Sender<(&'static str, Option<String>)>, Receiver<String>) {
    let (tx, rx) = channel::<(&'static str, Option<String>)>();
    let (etx, erx) = channel::<String>();
    std::thread::spawn(move || {
        for (event, reason) in rx {
            if let Err(e) = ep.register(event, reason.as_deref()) {
                let _ = etx.send(e);
            }
        }
    });
    (tx, erx)
}

pub struct Delivery {
    pub id: String,
    pub session: String,
    pub text: String,
    /// Ok with how agy took it ("start": a new turn, "steer": joined the running turn) once the prompt is written;
    /// an error when it was refused. Dropped without a reply when the outcome is unknown, so peer records it as
    /// uncertain instead of retrying.
    pub reply: Sender<Result<&'static str, String>>,
}

pub fn listen(path: &Path, tx: Sender<Ev>) -> std::io::Result<()> {
    let listener = UnixListener::bind(path)?;
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let tx = tx.clone();
            std::thread::spawn(move || serve(stream, tx));
        }
    });
    Ok(())
}

fn serve(mut stream: UnixStream, tx: Sender<Ev>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut line = Vec::new();
    let read = BufReader::new((&stream).take(SOCKET_LIMIT as u64 + 1)).read_until(b'\n', &mut line);
    let frame = match read {
        Ok(_) if line.ends_with(b"\n") && line.len() <= SOCKET_LIMIT => serde_json::from_slice::<Value>(&line).ok(),
        _ => None,
    };
    let reply = |stream: &mut UnixStream, r: Result<&'static str, String>| {
        let v = match r {
            Ok(mode) => json!({"ok": true, "mode": mode}),
            Err(e) => json!({"ok": false, "error": e}),
        };
        let _ = stream.write_all(format!("{v}\n").as_bytes());
    };
    let Some(frame) = frame else { return reply(&mut stream, Err(INVALID.into())) };
    let field = |k: &str| frame.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let (rtx, rrx) = channel();
    let d = Delivery { id: field("id"), session: field("session"), text: field("text"), reply: rtx };
    if tx.send(Ev::Peer(d)).is_err() {
        return;
    }
    if let Ok(r) = rrx.recv_timeout(Duration::from_secs(5)) {
        reply(&mut stream, r);
    }
}
