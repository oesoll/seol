//! End-to-end integration tests for `agy-tui serve` + socket protocol + helper CLIs
//! using a disposable fake `agy acp` script via `PEER_CONFIG/launch.json`.

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_agy-tui");

const T_HELLO: u8 = 1;
const T_STATUS: u8 = 4;
const T_TAIL: u8 = 5;
const T_SCREEN: u8 = 6;
const T_OUTPUT: u8 = 10;
const T_EXIT: u8 = 11;
const T_STATUS_R: u8 = 12;
const T_TAIL_R: u8 = 13;
const T_SCREEN_R: u8 = 14;
const T_SYNC_HELLO: u8 = 20;
const T_SYNC: u8 = 21;
const T_EVENT: u8 = 22;
const T_ACTION: u8 = 23;
const T_RESIZE_V: u8 = 24;

fn frame(t: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + payload.len());
    v.push(t);
    v.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    v.extend_from_slice(payload);
    v
}

fn read_frame(stream: &mut UnixStream) -> (u8, Vec<u8>) {
    let mut hdr = [0u8; 5];
    stream.read_exact(&mut hdr).expect("read frame header");
    let t = hdr[0];
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).expect("read frame payload");
    (t, payload)
}

fn oneshot(sock: &Path, t: u8, payload: &[u8]) -> (u8, Vec<u8>) {
    let mut s = UnixStream::connect(sock).expect("connect sock");
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(&frame(t, payload)).unwrap();
    read_frame(&mut s)
}

struct TempDir(PathBuf);
impl TempDir {
    fn new(prefix: &str) -> TempDir {
        let mut tmpl = format!("/tmp/{prefix}-XXXXXX\0").into_bytes();
        let p = unsafe { libc::mkdtemp(tmpl.as_mut_ptr() as *mut libc::c_char) };
        assert!(!p.is_null(), "mkdtemp failed");
        tmpl.pop();
        TempDir(PathBuf::from(String::from_utf8(tmpl).unwrap()))
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Write a tiny fake `agy` script speaking ACP v1 over stdio.
fn write_fake_agy(dir: &Path) -> PathBuf {
    let script = dir.join("fake-agy.py");
    let body = r#"#!/usr/bin/env python3
import json, sys

SID = "4b102ba2-29b9-4335-b2a5-8b67a9eb61bb"

def send(obj):
    obj["jsonrpc"] = "2.0"
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if method == "initialize":
        send({"id": mid, "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}})
    elif method == "session/new":
        send({"id": mid, "result": {
            "sessionId": SID,
            "models": {"currentModelId": "m-default", "availableModels": [
                {"modelId": "m-default", "name": "Default Model"},
                {"modelId": "m-fast", "name": "Fast Model"},
            ]},
            "modes": {"currentModeId": "default", "availableModes": [
                {"id": "default", "name": "Default", "description": "Standard"},
                {"id": "plan", "name": "Plan", "description": "Plan only"},
            ]},
        }})
    elif method == "session/set_model":
        send({"id": mid, "result": {}})
    elif method == "session/prompt":
        text = params["prompt"][0]["text"]
        if text == "ask-perm":
            send({"id": 700, "method": "session/request_permission", "params": {
                "toolCall": {"name": "run_command", "kind": "execute", "rawInput": {"CommandLine": "echo hi"}},
                "options": [
                    {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
                ],
            }})
            # wait for client's permission response
            for resp_line in sys.stdin:
                resp = json.loads(resp_line)
                if resp.get("id") == 700:
                    outcome = resp.get("result", {}).get("outcome", {}).get("optionId", "cancelled")
                    send({"method": "session/update", "params": {"sessionId": SID, "update": {
                        "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": f"perm:{outcome}"}
                    }}})
                    send({"id": mid, "result": {"stopReason": "end_turn"}})
                    break
        else:
            send({"method": "session/update", "params": {"sessionId": SID, "update": {
                "sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "thinking..."}
            }}})
            send({"method": "session/update", "params": {"sessionId": SID, "update": {
                "sessionUpdate": "tool_call", "toolCallId": "tc1", "name": "run_command", "kind": "execute",
                "status": "in_progress", "rawInput": {"CommandLine": "ls -la"}
            }}})
            send({"method": "session/update", "params": {"sessionId": SID, "update": {
                "sessionUpdate": "tool_call_update", "toolCallId": "tc1", "status": "completed",
                "rawOutput": {"output": "ok\n", "exit_code": 0}
            }}})
            send({"method": "session/update", "params": {"sessionId": SID, "update": {
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "echo: "}
            }}})
            send({"method": "session/update", "params": {"sessionId": SID, "update": {
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}
            }}})
            send({"id": mid, "result": {"stopReason": "end_turn"}})
"#;
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn setup_env(dir: &Path) -> (PathBuf, PathBuf) {
    let fake = write_fake_agy(dir);
    let cfg = dir.join("cfg");
    let state = dir.join("state");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(cfg.join("launch.json"), json!({"agy": ["python3", fake.to_string_lossy()]}).to_string()).unwrap();
    (cfg, state)
}

fn wait_ready_status(sock: &Path) -> Value {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let (t, p) = oneshot(sock, T_STATUS, &[]);
        assert_eq!(t, T_STATUS_R);
        let v: Value = serde_json::from_slice(&p).unwrap();
        if v["conversation"].is_string() {
            return v;
        }
        assert!(Instant::now() < end, "timed out waiting for fake agy ready: {v}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn serve_check_returns_proto_1() {
    let out = Command::new(BIN).args(["serve", "--check"]).output().unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["proto"], 1);
}

#[test]
fn serve_end_to_end_protocol_and_lifecycle() {
    let td = TempDir::new("agy-serve-test");
    let (cfg, state) = setup_env(td.path());
    let sock = td.path().join("s.sock");

    let start = Command::new(BIN)
        .args([
            "serve",
            "--sock",
            sock.to_str().unwrap(),
            "--cwd",
            td.path().to_str().unwrap(),
            "--env",
            &format!("PEER_CONFIG={}", cfg.display()),
            "--env",
            &format!("PEER_STATE={}", state.display()),
            "--",
            "--dangerously-skip-permissions",
        ])
        .output()
        .unwrap();
    assert!(start.status.success(), "serve failed: {}", String::from_utf8_lossy(&start.stderr));
    let info: Value = serde_json::from_slice(&start.stdout).unwrap();
    assert_eq!(info["holder"], info["child"]);
    assert!(info["holder"].as_u64().unwrap() > 0);
    assert_eq!(info["sock"], sock.to_str().unwrap());

    // SOCK.json exists with mode 0600, driver=agy, proto=1, env list.
    let meta_path = sock.with_extension("json");
    let meta: Value = serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
    assert_eq!(meta["driver"], "agy");
    assert_eq!(meta["proto"], 1);
    assert!(meta["env"].is_array());
    let sock_mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
    assert_eq!(sock_mode, 0o600);

    // Wait for fake ACP session/new to finish.
    let st = wait_ready_status(&sock);
    assert_eq!(st["driver"], "agy");
    assert_eq!(st["proto"], 1);
    assert_eq!(st["viewers"], 0);
    assert_eq!(st["active"], 0);
    assert_eq!(st["turn"], "idle");
    assert_eq!(st["model"], "m-default");
    assert_eq!(st["conversation"], "4b102ba2-29b9-4335-b2a5-8b67a9eb61bb");

    // Legacy peer-hold HELLO gets OUTPUT warning + EXIT(1).
    {
        let mut legacy = UnixStream::connect(&sock).unwrap();
        legacy.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        legacy.write_all(&frame(T_HELLO, &[0, 80, 0, 24])).unwrap();
        let (t1, p1) = read_frame(&mut legacy);
        assert_eq!(t1, T_OUTPUT);
        assert!(String::from_utf8_lossy(&p1).contains("agy-tui attach"));
        let (t2, p2) = read_frame(&mut legacy);
        assert_eq!(t2, T_EXIT);
        assert_eq!(i32::from_be_bytes([p2[0], p2[1], p2[2], p2[3]]), 1);
    }

    // Proto mismatch gets Event::ProtoMismatch.
    {
        let mut mm = UnixStream::connect(&sock).unwrap();
        mm.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let h = serde_json::to_vec(&json!({"proto": 99, "cols": 80, "rows": 24, "passive": false})).unwrap();
        mm.write_all(&frame(T_SYNC_HELLO, &h)).unwrap();
        let (t, p) = read_frame(&mut mm);
        assert_eq!(t, T_EVENT);
        let ev: Value = serde_json::from_slice(&p).unwrap();
        assert_eq!(ev["type"], "proto_mismatch");
        assert_eq!(ev["server"], 1);
    }

    // Attach active client c1 (100x30) and passive client c2 (80x24).
    let mut c1 = UnixStream::connect(&sock).unwrap();
    c1.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    c1.write_all(&frame(T_SYNC_HELLO, &serde_json::to_vec(&json!({"proto": 1, "cols": 100, "rows": 30, "passive": false, "bg": [255, 255, 255]})).unwrap())).unwrap();
    let (t, p) = read_frame(&mut c1);
    assert_eq!(t, T_SYNC);
    let sync1: Value = serde_json::from_slice(&p).unwrap();
    assert_eq!(sync1["proto"], 1);
    assert_eq!(sync1["state"]["phase"], "ready");

    let mut c2 = UnixStream::connect(&sock).unwrap();
    c2.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    c2.write_all(&frame(T_SYNC_HELLO, &serde_json::to_vec(&json!({"proto": 1, "cols": 80, "rows": 24, "passive": true})).unwrap())).unwrap();
    let (t, _) = read_frame(&mut c2);
    assert_eq!(t, T_SYNC);

    // Status reflects 2 viewers, 1 active, active size 100x30, seen > 0.
    let (_, p) = oneshot(&sock, T_STATUS, &[]);
    let st: Value = serde_json::from_slice(&p).unwrap();
    assert_eq!(st["viewers"], 2);
    assert_eq!(st["active"], 1);
    assert_eq!(st["cols"], 100);
    assert_eq!(st["rows"], 30);
    assert!(st["seen"].as_f64().unwrap() > 0.0);

    // Client 1 sends a prompt; both clients receive events until turn_end.
    c1.write_all(&frame(T_ACTION, &serde_json::to_vec(&json!({"type": "prompt", "text": "hello native", "steer": true})).unwrap())).unwrap();
    let mut c1_events = Vec::new();
    let mut c2_events = Vec::new();
    loop {
        let (t, p) = read_frame(&mut c1);
        assert_eq!(t, T_EVENT);
        let ev: Value = serde_json::from_slice(&p).unwrap();
        let done = ev["type"] == "turn_end";
        c1_events.push(ev);
        if done {
            break;
        }
    }
    loop {
        let (t, p) = read_frame(&mut c2);
        assert_eq!(t, T_EVENT);
        let ev: Value = serde_json::from_slice(&p).unwrap();
        let done = ev["type"] == "turn_end";
        c2_events.push(ev);
        if done {
            break;
        }
    }
    assert_eq!(c1_events, c2_events);
    assert!(c1_events.iter().any(|e| e["type"] == "item_append"), "expected delta item_append event: {c1_events:?}");

    // Client 3 attaches fresh and its SYNC snapshot has the full reply & tool call.
    let mut c3 = UnixStream::connect(&sock).unwrap();
    c3.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    c3.write_all(&frame(T_SYNC_HELLO, &serde_json::to_vec(&json!({"proto": 1, "cols": 90, "rows": 25, "passive": false})).unwrap())).unwrap();
    let (t, p) = read_frame(&mut c3);
    assert_eq!(t, T_SYNC);
    let sync3: Value = serde_json::from_slice(&p).unwrap();
    let items = sync3["state"]["items"].as_array().unwrap();
    assert!(items.iter().any(|i| i["type"] == "user" && i["text"] == "hello native"));
    assert!(items.iter().any(|i| i["type"] == "assistant" && i["text"] == "echo: hello native"));
    assert!(items.iter().any(|i| i["type"] == "tool" && i["verb"] == "run" && i["status"] == "done"));
    drop(c3);

    // RESIZE_V updates active cols/rows, while tiny (<40x10) viewer sizes are ignored for SCREEN/.screen defaults.
    c1.write_all(&frame(T_RESIZE_V, &serde_json::to_vec(&json!({"cols": 110, "rows": 35})).unwrap())).unwrap();
    c1.write_all(&frame(T_RESIZE_V, &serde_json::to_vec(&json!({"cols": 20, "rows": 6})).unwrap())).unwrap();
    c1.write_all(&frame(T_RESIZE_V, &serde_json::to_vec(&json!({"cols": 0, "rows": 0})).unwrap())).unwrap();
    // TAIL returns plain text ending in \n without thoughts or banner.
    let (t, p) = oneshot(&sock, T_TAIL, &20u32.to_be_bytes());
    assert_eq!(t, T_TAIL_R);
    let tail = String::from_utf8(p).unwrap();
    assert!(tail.ends_with('\n'));
    assert!(tail.contains("› hello native"));
    assert!(tail.contains("● echo: hello native"));
    assert!(tail.contains("● run | ls -la"));
    assert!(!tail.contains("thinking..."));

    // SCREEN returns ANSI frame with \r\n rows inside synchronized output.
    let (t, p) = oneshot(&sock, T_SCREEN, &[0, 0, 0, 0]);
    assert_eq!(t, T_SCREEN_R);
    let screen = String::from_utf8(p).unwrap();
    assert!(screen.starts_with("\x1b[?2026h\x1b[H\x1b[2J"));
    assert!(screen.ends_with("\x1b[?25l\x1b[?2026l"));
    assert!(screen.contains("\r\n"), "screen rows must be separated by CRLF for screen_lines()");
    assert!(screen.contains("hello native"));

    // Permission flow: ask-perm -> blocked -> client 1 answers -> resolved on both -> turn ends.
    c1.write_all(&frame(T_ACTION, &serde_json::to_vec(&json!({"type": "prompt", "text": "ask-perm", "steer": true})).unwrap())).unwrap();
    let perm_id = loop {
        let (t, p) = read_frame(&mut c1);
        assert_eq!(t, T_EVENT);
        let ev: Value = serde_json::from_slice(&p).unwrap();
        if ev["type"] == "permission_open" {
            break ev["permission"]["id"].clone();
        }
    };
    let (_, p) = oneshot(&sock, T_STATUS, &[]);
    let st: Value = serde_json::from_slice(&p).unwrap();
    assert_eq!(st["turn"], "blocked");

    c1.write_all(&frame(T_ACTION, &serde_json::to_vec(&json!({"type": "answer_permission", "id": perm_id, "option_id": "allow_once"})).unwrap())).unwrap();
    let mut saw_resolved = false;
    loop {
        let (t, p) = read_frame(&mut c2);
        assert_eq!(t, T_EVENT);
        let ev: Value = serde_json::from_slice(&p).unwrap();
        if ev["type"] == "permission_resolved" {
            saw_resolved = true;
        }
        if ev["type"] == "turn_end" {
            break;
        }
    }
    assert!(saw_resolved);

    // Helper CLIs: status, tail, screen.
    let cli_tail = Command::new(BIN).args(["tail", "--sock", sock.to_str().unwrap(), "--lines", "3"]).output().unwrap();
    assert!(cli_tail.status.success());
    assert!(String::from_utf8_lossy(&cli_tail.stdout).contains("perm:allow_once"));

    // Action::Exit cleanly shuts down serve, sends T_EXIT(0), writes PHSC .screen + .exit, cleans up SOCK & .d.
    c1.write_all(&frame(T_ACTION, &serde_json::to_vec(&json!({"type": "exit"})).unwrap())).unwrap();
    let (t, p) = read_frame(&mut c2);
    assert_eq!(t, T_EXIT);
    assert_eq!(i32::from_be_bytes([p[0], p[1], p[2], p[3]]), 0);

    // Wait briefly for daemon exit cleanup.
    let end = Instant::now() + Duration::from_secs(3);
    while sock.exists() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!sock.exists());
    assert!(!meta_path.exists());
    assert!(!sock.with_extension("d").exists());
    assert_eq!(std::fs::read_to_string(sock.with_extension("exit")).unwrap().trim(), "0");
    let saved_screen = std::fs::read(sock.with_extension("screen")).unwrap();
    assert!(saved_screen.starts_with(b"PHSC\x01"));
    assert_eq!(u16::from_be_bytes([saved_screen[5], saved_screen[6]]), 110);
    assert_eq!(u16::from_be_bytes([saved_screen[7], saved_screen[8]]), 35);

    // Verify peer-hold screen --file decodes our PHSC v1 file cleanly (when installed).
    let peer_hold = PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".smux/bin/peer-hold");
    if peer_hold.is_file() {
        let dec = Command::new(&peer_hold)
            .args(["screen", "--file", sock.with_extension("screen").to_str().unwrap()])
            .output()
            .unwrap();
        assert!(dec.status.success(), "peer-hold screen decode failed: {}", String::from_utf8_lossy(&dec.stderr));
        assert!(String::from_utf8_lossy(&dec.stdout).contains("\r\n"));
    }
}

#[test]
fn serve_sigterm_and_resume_lock() {
    let td = TempDir::new("agy-serve-sig");
    let (cfg, state) = setup_env(td.path());
    let sock = td.path().join("t.sock");
    let sid = "4b102ba2-29b9-4335-b2a5-8b67a9eb61bb";

    // Pre-hold the agy-load flock (simulating peer_agy.py holding the same conversation):
    let load_dir = state.join("agy-load");
    std::fs::create_dir_all(&load_dir).unwrap();
    // sha256("4b102ba2-29b9-4335-b2a5-8b67a9eb61bb")[:32]
    let py_key = Command::new("python3")
        .args(["-c", "import hashlib,sys; print(hashlib.sha256(sys.argv[1].encode()).hexdigest()[:32])", sid])
        .output()
        .unwrap();
    let hash = String::from_utf8(py_key.stdout).unwrap().trim().to_string();
    let lock_path = load_dir.join(format!("{hash}.lock"));
    let lock_file = std::fs::OpenOptions::new().create(true).write(true).open(&lock_path).unwrap();
    use std::os::unix::io::AsRawFd;
    assert_eq!(unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);

    let refused = Command::new(BIN)
        .args([
            "serve",
            "--sock",
            sock.to_str().unwrap(),
            "--cwd",
            td.path().to_str().unwrap(),
            "--env",
            "PEER_NAME=dup-test",
            "--env",
            &format!("PEER_CONFIG={}", cfg.display()),
            "--env",
            &format!("PEER_STATE={}", state.display()),
            "--",
            "--conversation",
            sid,
        ])
        .output()
        .unwrap();
    assert!(!refused.status.success(), "expected serve to refuse while agy-load lock is held");
    drop(lock_file);

    // Start cleanly without peer registration (no PEER_NAME), then SIGTERM like sm stop.
    let start = Command::new(BIN)
        .args([
            "serve",
            "--sock",
            sock.to_str().unwrap(),
            "--cwd",
            td.path().to_str().unwrap(),
            "--env",
            &format!("PEER_CONFIG={}", cfg.display()),
            "--env",
            &format!("PEER_STATE={}", state.display()),
            "--",
        ])
        .output()
        .unwrap();
    assert!(start.status.success());
    let info: Value = serde_json::from_slice(&start.stdout).unwrap();
    let pid = info["child"].as_i64().unwrap() as i32;
    let _ = wait_ready_status(&sock);

    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let end = Instant::now() + Duration::from_secs(5);
    while sock.exists() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!sock.exists());
    assert_eq!(std::fs::read_to_string(sock.with_extension("exit")).unwrap().trim(), "0");
    assert!(sock.with_extension("screen").is_file());
}

fn spawn_pty_drain(master: libc::c_int) -> std::sync::Arc<std::sync::Mutex<Vec<u8>>> {
    let out = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let copy = std::sync::Arc::clone(&out);
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe { libc::read(master, buf.as_mut_ptr() as *mut _, buf.len()) };
            if n <= 0 {
                break;
            }
            if let Ok(mut g) = copy.lock() {
                g.extend_from_slice(&buf[..n as usize]);
            }
        }
    });
    out
}

#[test]
fn attach_pty_detach_quit_rejoin_and_proto_mismatch() {
    let td = TempDir::new("agy-attach-pty");
    let (cfg, state) = setup_env(td.path());
    let sock = td.path().join("a.sock");
    let record_file = td.path().join("rejoin.json");
    let fake_sm = td.path().join("fake-sm-session");
    std::fs::write(
        &fake_sm,
        format!(
            "#!/usr/bin/env python3\nimport json, sys\nopen({:?}, 'w').write(json.dumps(sys.argv[1:]))\n",
            record_file.to_str().unwrap()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_sm, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Start serve.
    let start = Command::new(BIN)
        .args([
            "serve",
            "--sock",
            sock.to_str().unwrap(),
            "--cwd",
            td.path().to_str().unwrap(),
            "--env",
            &format!("PEER_CONFIG={}", cfg.display()),
            "--env",
            &format!("PEER_STATE={}", state.display()),
            "--",
        ])
        .output()
        .unwrap();
    assert!(start.status.success());
    let _ = wait_ready_status(&sock);

    // 1. SIGHUP detaches without ending serve and without calling fake-sm-session.
    {
        let mut master = -1;
        let mut slave = -1;
        let mut ws = libc::winsize { ws_row: 24, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 };
        assert_eq!(unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), &mut ws) }, 0);
        let _drain = spawn_pty_drain(master);
        use std::os::unix::io::FromRawFd;
        let slave_in = unsafe { std::fs::File::from_raw_fd(slave) };
        let slave_out = slave_in.try_clone().unwrap();
        let slave_err = slave_in.try_clone().unwrap();
        let mut child = Command::new(BIN)
            .args([
                "attach",
                "--sock",
                sock.to_str().unwrap(),
                "--name",
                "demo",
                "--sm-session",
                fake_sm.to_str().unwrap(),
                "--no-screen",
            ])
            .stdin(slave_in)
            .stdout(slave_out)
            .stderr(slave_err)
            .spawn()
            .unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let (_, p) = oneshot(&sock, T_STATUS, &[]);
            let st: Value = serde_json::from_slice(&p).unwrap();
            if st["active"] == 1 {
                break;
            }
            assert!(Instant::now() < end, "attach did not register as active viewer");
            std::thread::sleep(Duration::from_millis(25));
        }
        unsafe { libc::kill(child.id() as i32, libc::SIGHUP) };
        let st = child.wait().unwrap();
        unsafe { libc::close(master) };
        assert!(st.success());
        assert!(!record_file.exists(), "SIGHUP detach must not exec sm-session");
        let (t, _) = oneshot(&sock, T_STATUS, &[]);
        assert_eq!(t, T_STATUS_R);
    }

    // 2. Ctrl-D quits serve and re-execs fake-sm-session with --rejoin 0.
    {
        let mut master = -1;
        let mut slave = -1;
        let mut ws = libc::winsize { ws_row: 24, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 };
        assert_eq!(unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), &mut ws) }, 0);
        let _drain = spawn_pty_drain(master);
        use std::os::unix::io::FromRawFd;
        let slave_in = unsafe { std::fs::File::from_raw_fd(slave) };
        let slave_out = slave_in.try_clone().unwrap();
        let slave_err = slave_in.try_clone().unwrap();
        let mut child = Command::new(BIN)
            .args([
                "attach",
                "--sock",
                sock.to_str().unwrap(),
                "--name",
                "demo",
                "--sm-session",
                fake_sm.to_str().unwrap(),
                "--no-screen",
                "--rejoin",
                "2",
            ])
            .stdin(slave_in)
            .stdout(slave_out)
            .stderr(slave_err)
            .spawn()
            .unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let (_, p) = oneshot(&sock, T_STATUS, &[]);
            let st: Value = serde_json::from_slice(&p).unwrap();
            if st["active"] == 1 {
                break;
            }
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(25));
        }
        std::thread::sleep(Duration::from_millis(50));
        let b = [0x04u8];
        unsafe { libc::write(master, b.as_ptr() as *const _, 1) };
        let st = child.wait().unwrap();
        unsafe { libc::close(master) };
        assert!(st.success());
        let recorded: Vec<String> = serde_json::from_str(&std::fs::read_to_string(&record_file).unwrap()).unwrap();
        assert_eq!(recorded, vec!["attach", "demo", "--no-screen", "--rejoin", "0"]);
    }

    // 3. proto_mismatch restart sends exit and re-execs WITHOUT --rejoin (v3 #9).
    {
        let _ = std::fs::remove_file(&record_file);
        let mm_sock = td.path().join("mm.sock");
        let listener = std::os::unix::net::UnixListener::bind(&mm_sock).unwrap();
        let server_thread = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let (t, _) = read_frame(&mut s);
            assert_eq!(t, T_SYNC_HELLO);
            let ev = serde_json::to_vec(&json!({"type": "proto_mismatch", "server": 99})).unwrap();
            s.write_all(&frame(T_EVENT, &ev)).unwrap();
            let (t2, p2) = read_frame(&mut s);
            assert_eq!(t2, T_ACTION);
            let act: Value = serde_json::from_slice(&p2).unwrap();
            assert_eq!(act["type"], "exit");
            s.write_all(&frame(T_EXIT, &0i32.to_be_bytes())).unwrap();
        });

        let mut master = -1;
        let mut slave = -1;
        let mut ws = libc::winsize { ws_row: 24, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 };
        assert_eq!(unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), &mut ws) }, 0);
        let captured = spawn_pty_drain(master);
        use std::os::unix::io::FromRawFd;
        let slave_in = unsafe { std::fs::File::from_raw_fd(slave) };
        let slave_out = slave_in.try_clone().unwrap();
        let slave_err = slave_in.try_clone().unwrap();
        let mut child = Command::new(BIN)
            .args([
                "attach",
                "--sock",
                mm_sock.to_str().unwrap(),
                "--name",
                "demo",
                "--sm-session",
                fake_sm.to_str().unwrap(),
                "--no-screen",
                "--rejoin",
                "1",
            ])
            .stdin(slave_in)
            .stdout(slave_out)
            .stderr(slave_err)
            .spawn()
            .unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let rendered = String::from_utf8_lossy(&captured.lock().unwrap()).to_string();
            if rendered.contains("protocol mismatch") {
                break;
            }
            assert!(Instant::now() < end, "did not see protocol mismatch banner on PTY");
            std::thread::sleep(Duration::from_millis(25));
        }
        let b = [b'\r'];
        unsafe { libc::write(master, b.as_ptr() as *const _, 1) };
        let st = child.wait().unwrap();
        unsafe { libc::close(master) };
        server_thread.join().unwrap();
        assert!(st.success());
        let recorded: Vec<String> = serde_json::from_str(&std::fs::read_to_string(&record_file).unwrap()).unwrap();
        assert_eq!(recorded, vec!["attach", "demo", "--no-screen"]);
    }
}
