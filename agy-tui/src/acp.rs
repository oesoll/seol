//! The `agy acp` child: JSON-RPC 2.0, one JSON object per line on stdin and stdout.

use crate::Ev;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

/// A frame larger than this ends the session, as in peer_agy_acp.py.
const FRAME_LIMIT: usize = 4 * 1024 * 1024;

pub struct Acp {
    child: Child,
    stdin: ChildStdin,
    next: u64,
}

impl Acp {
    pub fn spawn(cmd: &[String], env: &[(String, String)], unset: &[&str], cwd: &Path, stderr: &Path, tx: Sender<Ev>) -> std::io::Result<Acp> {
        let mut c = Command::new(&cmd[0]);
        c.args(&cmd[1..]).current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped());
        c.stderr(std::fs::File::create(stderr).map(Stdio::from).unwrap_or_else(|_| Stdio::null()));
        for k in unset {
            c.env_remove(k);
        }
        for (k, v) in env {
            c.env(k, v);
        }
        let mut child = c.spawn()?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        std::thread::spawn(move || {
            let mut reader = BufReader::with_capacity(256 * 1024, stdout);
            let mut line = Vec::new();
            loop {
                line.clear();
                match (&mut reader).take(FRAME_LIMIT as u64 + 1).read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) if line.len() > FRAME_LIMIT => {
                        let _ = tx.send(Ev::AcpFailed("oversized ACP frame".into()));
                        return;
                    }
                    Ok(_) => {
                        if let Ok(v) = serde_json::from_slice::<Value>(&line) {
                            if tx.send(Ev::Acp(v)).is_err() {
                                return;
                            }
                        }
                    }
                }
            }
            let _ = tx.send(Ev::AcpClosed);
        });
        Ok(Acp { child, stdin, next: 0 })
    }

    fn send(&mut self, mut msg: Value) -> std::io::Result<()> {
        msg["jsonrpc"] = json!("2.0");
        let mut raw = serde_json::to_vec(&msg)?;
        raw.push(b'\n');
        self.stdin.write_all(&raw)?;
        self.stdin.flush()
    }

    /// Send a request and return its id once it is written and flushed.
    pub fn request(&mut self, method: &str, params: Value) -> std::io::Result<u64> {
        self.next += 1;
        let id = self.next;
        self.send(json!({"id": id, "method": method, "params": params}))?;
        Ok(id)
    }

    pub fn notify(&mut self, method: &str, params: Value) -> std::io::Result<()> {
        self.send(json!({"method": method, "params": params}))
    }

    pub fn respond(&mut self, id: Value, result: Value) -> std::io::Result<()> {
        self.send(json!({"id": id, "result": result}))
    }

    pub fn respond_error(&mut self, id: Value, code: i64, message: &str) -> std::io::Result<()> {
        self.send(json!({"id": id, "error": {"code": code, "message": message}}))
    }

    pub fn exit_code(&mut self) -> Option<i32> {
        self.child.try_wait().ok().flatten().map(|s| s.code().unwrap_or(-1))
    }

    pub fn terminate(&mut self) {
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGTERM);
        }
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The result of a response, or its error as text (sign-in gets its own words, as in peer_agy_acp.py).
pub fn result(msg: &Value) -> Result<&Value, String> {
    if let Some(r) = msg.get("result") {
        return Ok(r);
    }
    let err = msg.get("error").cloned().unwrap_or(Value::Null);
    if err.get("code").and_then(|c| c.as_i64()) == Some(-32000) {
        return Err("agy requires sign-in; sign in with the stock CLI before starting this session".into());
    }
    Err(crate::text::sanitize(err.get("message").and_then(|m| m.as_str()).unwrap_or("missing ACP result")))
}
