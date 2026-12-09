//! `agy-tui serve`: headless holder + ACP session daemon for native sm sessions.

use crate::acp::Acp;
use crate::app::{Engine, Options};
use crate::peer;
use crate::proto::{
    self, frame, json_frame, read_size, sha256_hex32, Action, Event, ResizeV, SyncHello, SyncSnapshot, PROTO_VERSION, T_ACTION,
    T_EVENT, T_EXIT, T_HELLO, T_INPUT, T_OUTPUT, T_RESIZE, T_RESIZE_V, T_SCREEN, T_SCREEN_R, T_STATUS, T_STATUS_R, T_SYNC,
    T_SYNC_HELLO, T_TAIL, T_TAIL_R,
};
use crate::term;
use crate::theme::Rgb;
use crate::ui;
use crate::Ev;
use serde_json::json;
use std::collections::VecDeque;
use std::ffi::CString;
use std::io::{self, Read, Write};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_CLIENT_BACKLOG: usize = 8 << 20;
const MIN_SCREEN_COLS: u16 = 40;
const MIN_SCREEN_ROWS: u16 = 10;
const DEFAULT_COLS: u16 = 120;
const DEFAULT_ROWS: u16 = 40;

fn usable_size(cols: u16, rows: u16) -> Option<(u16, u16)> {
    (cols >= MIN_SCREEN_COLS && rows >= MIN_SCREEN_ROWS).then_some((cols, rows))
}

const USAGE: &str = "usage: agy-tui serve --sock SOCK [--cwd DIR] [--env K=V]... [--cols C] [--rows R] [--] [agy-tui args]
       agy-tui serve --check

Run one Antigravity ACP session as a detached holder without a PTY.";

struct ServeOpts {
    check: bool,
    sock: Option<PathBuf>,
    cwd: Option<PathBuf>,
    cols: u16,
    rows: u16,
    env: Vec<(String, String)>,
    agy_args: Vec<String>,
}

fn parse_serve(args: &[String]) -> Result<ServeOpts, Result<(), String>> {
    let mut o = ServeOpts { check: false, sock: None, cwd: None, cols: 120, rows: 40, env: Vec::new(), agy_args: Vec::new() };
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let need = |name: &str| -> Result<String, Result<(), String>> {
            args.get(i + 1).cloned().ok_or_else(|| Err(format!("{name} requires a value")))
        };
        match a.as_str() {
            "-h" | "--help" => return Err(Ok(())),
            "--check" => {
                o.check = true;
                i += 1;
            }
            "--sock" => {
                o.sock = Some(PathBuf::from(need("--sock")?));
                i += 2;
            }
            "--cwd" => {
                o.cwd = Some(PathBuf::from(need("--cwd")?));
                i += 2;
            }
            "--cols" => {
                let v = need("--cols")?;
                o.cols = v.parse().map_err(|_| Err(format!("invalid --cols: {v}")))?;
                i += 2;
            }
            "--rows" => {
                let v = need("--rows")?;
                o.rows = v.parse().map_err(|_| Err(format!("invalid --rows: {v}")))?;
                i += 2;
            }
            "--env" => {
                let kv = need("--env")?;
                let (k, v) = kv.split_once('=').ok_or_else(|| Err(format!("--env expects K=V, got {kv}")))?;
                o.env.push((k.to_string(), v.to_string()));
                i += 2;
            }
            "--" => {
                o.agy_args = args[i + 1..].to_vec();
                break;
            }
            other if other.starts_with("--sock=") => {
                o.sock = Some(PathBuf::from(&other["--sock=".len()..]));
                i += 1;
            }
            other if other.starts_with("--cwd=") => {
                o.cwd = Some(PathBuf::from(&other["--cwd=".len()..]));
                i += 1;
            }
            other if other.starts_with("--env=") => {
                let kv = &other["--env=".len()..];
                let (k, v) = kv.split_once('=').ok_or_else(|| Err(format!("--env expects K=V, got {kv}")))?;
                o.env.push((k.to_string(), v.to_string()));
                i += 1;
            }
            _ => {
                o.agy_args = args[i..].to_vec();
                break;
            }
        }
    }
    Ok(o)
}

fn set_nonblock(fd: RawFd) {
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
    }
}

fn set_cloexec(fd: RawFd) {
    unsafe {
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
    }
}

fn chmod_path(path: &Path, mode: libc::mode_t) {
    if let Ok(c) = CString::new(path.as_os_str().as_encoded_bytes()) {
        unsafe {
            libc::chmod(c.as_ptr(), mode);
        }
    }
}

fn now_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

static mut SIG_PIPE_W: RawFd = -1;
extern "C" fn on_signal(_: libc::c_int) {
    unsafe {
        if SIG_PIPE_W >= 0 {
            let b = 1u8;
            libc::write(SIG_PIPE_W, &b as *const u8 as *const _, 1);
        }
    }
}

fn signal_pipe(signals: &[libc::c_int]) -> RawFd {
    let mut fds = [0; 2];
    unsafe {
        libc::pipe(fds.as_mut_ptr());
        set_nonblock(fds[0]);
        set_nonblock(fds[1]);
        set_cloexec(fds[0]);
        set_cloexec(fds[1]);
        SIG_PIPE_W = fds[1];
        for &s in signals {
            libc::signal(s, on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t);
        }
    }
    fds[0]
}

fn drain_fd(fd: RawFd) {
    let mut b = [0u8; 64];
    while unsafe { libc::read(fd, b.as_mut_ptr() as *mut _, b.len()) } > 0 {}
}

fn flush_out(stream: &mut UnixStream, out: &mut VecDeque<u8>) -> bool {
    while !out.is_empty() {
        let (a, _) = out.as_slices();
        match stream.write(a) {
            Ok(0) => return true,
            Ok(n) => {
                out.drain(..n);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return true,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    true
}

fn effective_env<'a>(overrides: &'a [(String, String)], key: &str) -> Option<String> {
    if let Some((_, v)) = overrides.iter().rev().find(|(k, _)| k == key) {
        return Some(v.clone());
    }
    std::env::var(key).ok()
}

fn peer_root_with_env(overrides: &[(String, String)]) -> PathBuf {
    if let Some(s) = effective_env(overrides, "PEER_STATE").filter(|s| !s.is_empty()) {
        let p = PathBuf::from(s);
        return if p.is_absolute() { p } else { std::env::current_dir().map(|d| d.join(&p)).unwrap_or(p) };
    }
    peer::root()
}

fn peer_bin_with_env(overrides: &[(String, String)]) -> PathBuf {
    if let Some(s) = effective_env(overrides, "PEER_BIN").filter(|s| !s.is_empty()) {
        return PathBuf::from(s);
    }
    peer::bin_dir()
}

/// Check `peer_core.alive(row)` through peer's Python so liveness semantics (OS process start time) never drift.
fn peer_session_alive(peer_bin: &Path, session_file: &Path) -> bool {
    if !session_file.is_file() {
        return false;
    }
    let script = "import sys; sys.path.insert(0, sys.argv[1]); import peer_core; row = peer_core.read(sys.argv[2]); sys.exit(0 if row and peer_core.alive(row) else 1)";
    let py = std::env::var("PYTHON3").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "python3".into());
    Command::new(py)
        .args(["-c", script])
        .arg(peer_bin)
        .arg(session_file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Take `peer_agy.py`'s resume lock (`<peer root>/agy-load/<sha256(sid)[:32]>.lock`) with `O_CLOEXEC`,
/// then refuse if `<peer root>/sessions/<sha256("agy:"+sid)[:32]>.json` is alive.
fn claim_resume_lock(sid: &str, peer_root: &Path, peer_bin: &Path) -> Result<RawFd, String> {
    let dir = peer_root.join("agy-load");
    std::fs::create_dir_all(&dir).map_err(|e| format!("agy-load dir: {e}"))?;
    chmod_path(&dir, 0o700);
    let lock_path = dir.join(format!("{}.lock", sha256_hex32(sid)));
    let c_path = CString::new(lock_path.as_os_str().as_encoded_bytes()).map_err(|_| "NUL in lock path".to_string())?;
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND | libc::O_CLOEXEC, 0o600) };
    if fd < 0 {
        return Err(format!("resume lock {}: {}", lock_path.display(), io::Error::last_os_error()));
    }
    let deadline = Instant::now() + Duration::from_millis(20);
    loop {
        if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock {
            if Instant::now() >= deadline {
                unsafe { libc::close(fd) };
                return Err("peer state busy; try again".into());
            }
            std::thread::sleep(Duration::from_millis(2));
        } else {
            unsafe { libc::close(fd) };
            return Err(format!("resume lock flock: {err}"));
        }
    }
    let sess_file = peer_root.join("sessions").join(format!("{}.json", sha256_hex32(&format!("agy:{sid}"))));
    if peer_session_alive(peer_bin, &sess_file) {
        unsafe { libc::close(fd) };
        return Err("this agy conversation already has a live peer owner".into());
    }
    Ok(fd)
}

fn lock_holder_socket(sock: &Path) -> Result<RawFd, String> {
    if let Some(dir) = sock.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create socket dir: {e}"))?;
    }
    let lock_path = sock.with_extension("lock");
    let c_lock = CString::new(lock_path.as_os_str().as_encoded_bytes()).map_err(|_| "NUL in socket path".to_string())?;
    let lock_fd = unsafe { libc::open(c_lock.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC, 0o600) };
    if lock_fd < 0 {
        return Err(format!("lock {}: {}", lock_path.display(), io::Error::last_os_error()));
    }
    if unsafe { libc::flock(lock_fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        unsafe { libc::close(lock_fd) };
        return Err(format!("{} is already held by a live holder", sock.display()));
    }
    if UnixStream::connect(sock).is_ok() {
        unsafe { libc::close(lock_fd) };
        return Err(format!("{} is already held by a live holder", sock.display()));
    }
    Ok(lock_fd)
}

pub fn run(args: &[String]) -> i32 {
    let fail = |m: String| {
        eprintln!("agy-tui serve: {m}");
        1
    };
    let o = match parse_serve(args) {
        Ok(o) => o,
        Err(Ok(())) => {
            println!("{USAGE}");
            return 0;
        }
        Err(Err(m)) => {
            eprintln!("{USAGE}\nagy-tui serve: error: {m}");
            return 2;
        }
    };
    if o.check {
        println!("{{\"proto\":{PROTO_VERSION}}}");
        return 0;
    }
    let Some(sock) = o.sock.clone() else {
        eprintln!("{USAGE}\nagy-tui serve: error: --sock is required");
        return 2;
    };
    let agy_args = match crate::parse_agy_args(o.agy_args.clone()) {
        Ok(a) => a,
        Err(crate::Parse::Help) => {
            println!("{USAGE}");
            return 0;
        }
        Err(crate::Parse::Bad(m)) => {
            eprintln!("{USAGE}\nagy-tui serve: error: {m}");
            return 2;
        }
    };
    let resume = match &agy_args.resume {
        Some(r) => match crate::conversation(r) {
            Some(s) => Some(s),
            None => return fail("expected an agy conversation UUID".into()),
        },
        None => None,
    };
    let peer_name = match effective_env(&o.env, "PEER_NAME") {
        Some(n) if !n.is_empty() => {
            if !peer::valid_name(&n) {
                return fail("use a name of 1–64 letters, digits, dots, hyphens or underscores".into());
            }
            Some(n)
        }
        _ => None,
    };
    let cwd = o.cwd.clone().unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")));
    if !cwd.is_dir() {
        return fail(format!("working directory does not exist: {}", cwd.display()));
    }

    let sock_lock_fd = match lock_holder_socket(&sock) {
        Ok(fd) => fd,
        Err(e) => return fail(e),
    };
    let resume_lock_fd = if let (Some(sid), Some(_)) = (&resume, &peer_name) {
        let pr = peer_root_with_env(&o.env);
        let pb = peer_bin_with_env(&o.env);
        match claim_resume_lock(sid, &pr, &pb) {
            Ok(fd) => Some(fd),
            Err(e) => {
                unsafe { libc::close(sock_lock_fd) };
                return fail(e);
            }
        }
    } else {
        None
    };

    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_file(sock.with_extension("exit"));
    let listener = match UnixListener::bind(&sock) {
        Ok(l) => l,
        Err(e) => {
            unsafe {
                libc::close(sock_lock_fd);
                if let Some(fd) = resume_lock_fd {
                    libc::close(fd);
                }
            }
            return fail(format!("bind {}: {e}", sock.display()));
        }
    };
    chmod_path(&sock, 0o600);
    set_cloexec(listener.as_raw_fd());

    let mut ready = [0; 2];
    unsafe {
        libc::pipe(ready.as_mut_ptr());
        set_cloexec(ready[0]);
        set_cloexec(ready[1]);
    }
    let full_cmd: Vec<String> = std::env::args().collect();

    match unsafe { libc::fork() } {
        -1 => {
            unsafe {
                libc::close(ready[0]);
                libc::close(ready[1]);
                libc::close(sock_lock_fd);
                if let Some(fd) = resume_lock_fd {
                    libc::close(fd);
                }
            }
            fail("fork failed".into())
        }
        0 => {
            unsafe {
                libc::close(ready[0]);
                libc::setsid();
                let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
                if null >= 0 {
                    libc::dup2(null, 0);
                    libc::dup2(null, 1);
                    libc::dup2(null, 2);
                    if null > 2 {
                        libc::close(null);
                    }
                }
                libc::signal(libc::SIGPIPE, libc::SIG_IGN);
            }
            daemon(o, agy_args, resume, peer_name, sock, cwd, full_cmd, listener, ready[1], sock_lock_fd, resume_lock_fd);
        }
        _ => {
            unsafe {
                libc::close(ready[1]);
                libc::close(sock_lock_fd);
                if let Some(fd) = resume_lock_fd {
                    libc::close(fd);
                }
            }
            drop(listener);
            let mut buf = [0u8; 256];
            let n = unsafe { libc::read(ready[0], buf.as_mut_ptr() as *mut _, buf.len()) };
            unsafe { libc::close(ready[0]) };
            if n <= 0 {
                return fail("daemon did not start".into());
            }
            let text = String::from_utf8_lossy(&buf[..n as usize]).trim().to_string();
            if let Some(err) = text.strip_prefix("ERR ") {
                return fail(err.to_string());
            }
            let pid: u32 = match text.parse() {
                Ok(p) if p > 0 => p,
                _ => return fail(format!("invalid daemon reply: {text}")),
            };
            println!("{}", json!({"holder": pid, "child": pid, "sock": sock.to_string_lossy()}));
            0
        }
    }
}

struct Client {
    stream: UnixStream,
    inbuf: Vec<u8>,
    out: VecDeque<u8>,
    attached: bool,
    passive: bool,
    mismatched: bool,
    cols: u16,
    rows: u16,
    close_after_flush: bool,
}

fn daemon(
    o: ServeOpts,
    agy_args: crate::Args,
    resume: Option<String>,
    peer_name: Option<String>,
    sock: PathBuf,
    cwd: PathBuf,
    full_cmd: Vec<String>,
    listener: UnixListener,
    ready_w: RawFd,
    _sock_lock_fd: RawFd,
    _resume_lock_fd: Option<RawFd>,
) -> ! {
    // Strip inherited frontend/identity vars just like peer-hold, then apply --env.
    for k in ["TMUX", "TMUX_PANE", "FINE_TAB_ID", "SM_PANE_ID", "PEER_SELF", "PEER_AGY_LOCK_FD"] {
        std::env::remove_var(k);
    }
    for (k, v) in &o.env {
        std::env::set_var(k, v);
    }
    std::env::set_var("PEER_HOLD_SOCK", &sock);
    std::env::set_var("PEER_LAUNCHED", "1");

    let bin = peer::bin_dir();
    if std::env::var_os("PEER_BIN").map_or(true, |v| v.is_empty()) {
        std::env::set_var("PEER_BIN", &bin);
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let cur_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    let mut path_parts: Vec<String> = cur_path.split(':').filter(|s| !s.is_empty()).map(|s| s.to_string()).collect();
    for extra in [bin.display().to_string(), format!("{home}/.local/bin")] {
        if !extra.is_empty() && !path_parts.iter().any(|p| p == &extra) {
            path_parts.push(extra);
        }
    }
    let merged_path = path_parts.join(":");
    std::env::set_var("PATH", &merged_path);
    let _ = std::env::set_current_dir(&cwd);

    let pid = std::process::id();
    let started = now_secs();
    let meta = json!({
        "holder": pid,
        "child": pid,
        "sock": sock.to_string_lossy(),
        "cwd": cwd.to_string_lossy(),
        "cmd": full_cmd,
        "env": o.env.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>(),
        "started": started,
        "driver": "agy",
        "proto": PROTO_VERSION,
        "version": env!("CARGO_PKG_VERSION"),
    });
    let json_path = sock.with_extension("json");
    if let Err(e) = std::fs::write(&json_path, format!("{meta}\n")) {
        let msg = format!("ERR write {}: {e}", json_path.display());
        unsafe {
            libc::write(ready_w, msg.as_ptr() as *const _, msg.len());
            libc::close(ready_w);
        }
        let _ = std::fs::remove_file(&sock);
        std::process::exit(1);
    }
    chmod_path(&json_path, 0o600);

    // Signal ready BEFORE initialize/session/load/peer registration (v3 #1).
    let pid_msg = pid.to_string();
    unsafe {
        libc::write(ready_w, pid_msg.as_ptr() as *const _, pid_msg.len());
        libc::close(ready_w);
    }

    let sig_r = signal_pipe(&[libc::SIGTERM, libc::SIGHUP]);
    let _ = listener.set_nonblocking(true);

    // Private 0700 directory beside SOCK for peer adapter socket & agy.stderr (v3 #3, avoids /tmp 12h sweepers).
    let stem_dir = sock.with_extension("d");
    let _ = std::fs::create_dir_all(&stem_dir);
    chmod_path(&stem_dir, 0o700);
    let peer_socket = stem_dir.join("input");
    let _ = std::fs::remove_file(&peer_socket);
    let stderr_path = stem_dir.join("agy.stderr");

    // Wake-pipe bridge so mpsc events from ACP reader / peer socket wake poll() immediately.
    let mut wake_fds = [0; 2];
    unsafe {
        libc::pipe(wake_fds.as_mut_ptr());
        set_nonblock(wake_fds[0]);
        set_nonblock(wake_fds[1]);
        set_cloexec(wake_fds[0]);
        set_cloexec(wake_fds[1]);
    }
    let wake_r = wake_fds[0];
    let wake_w = wake_fds[1];
    let ev_queue: Arc<Mutex<VecDeque<Ev>>> = Arc::new(Mutex::new(VecDeque::new()));
    let (tx, rx) = channel::<Ev>();
    {
        let q = Arc::clone(&ev_queue);
        std::thread::spawn(move || {
            while let Ok(ev) = rx.recv() {
                if let Ok(mut guard) = q.lock() {
                    guard.push_back(ev);
                }
                let b = 1u8;
                unsafe {
                    libc::write(wake_w, &b as *const u8 as *const _, 1);
                }
            }
            unsafe {
                libc::close(wake_w);
            }
        });
    }

    let mut cmd = match peer::launcher("agy") {
        Ok(c) => c,
        Err(e) => {
            cleanup_on_boot_fail(&sock, &json_path, &stem_dir, &e);
        }
    };
    cmd.push("acp".into());
    if agy_args.sandbox {
        cmd.push("--sandbox".into());
    }
    if agy_args.skip {
        cmd.push("--dangerously-skip-permissions".into());
    }
    let child_env = vec![
        ("PEER_STATE".to_string(), peer::root().display().to_string()),
        ("PEER_CONFIG".to_string(), peer::config().display().to_string()),
        ("PEER_BIN".to_string(), bin.display().to_string()),
        ("PEER_LAUNCHED".to_string(), "1".to_string()),
        ("PEER_HOLD_SOCK".to_string(), sock.to_string_lossy().to_string()),
        ("PATH".to_string(), merged_path),
    ];
    let acp = match Acp::spawn(&cmd, &child_env, &["PEER_SELF", "PEER_AGY_LOCK_FD"], &cwd, &stderr_path, tx.clone()) {
        Ok(a) => a,
        Err(e) => {
            cleanup_on_boot_fail(&sock, &json_path, &stem_dir, &format!("could not start {}: {e}", cmd[0]));
        }
    };

    let opts = Options {
        name: peer_name,
        resume,
        model: agy_args.model.filter(|m| !m.is_empty()),
        prompt: agy_args.prompt.join(" "),
        cwd: cwd.clone(),
        peer_socket,
        stderr_path,
    };
    let mut engine = Engine::new(acp, opts, tx);
    engine.start();

    let mut clients: Vec<Client> = Vec::new();
    let (mut last_cols, mut last_rows) = usable_size(o.cols, o.rows).unwrap_or((DEFAULT_COLS, DEFAULT_ROWS));
    let mut last_bg: Rgb = term::guess_background();
    let mut last_seen: f64 = 0.0;
    let mut exit_code: Option<i32> = None;

    loop {
        if let Some(code) = exit_code {
            engine.shutdown();
            let snap = engine.snapshot();
            let saved = ui::render_phsc_screen(&snap, last_cols, last_rows, last_bg);
            let _ = std::fs::write(sock.with_extension("screen"), saved);
            let _ = std::fs::write(sock.with_extension("exit"), format!("{code}\n"));
            let _ = std::fs::remove_file(&sock);
            let _ = std::fs::remove_file(&json_path);
            let _ = std::fs::remove_dir_all(&stem_dir);
            for c in clients.iter_mut() {
                if c.attached || c.mismatched {
                    c.out.extend(frame(T_EXIT, &code.to_be_bytes()));
                }
                let _ = c.stream.set_nonblocking(false);
                let _ = c.stream.set_write_timeout(Some(Duration::from_secs(2)));
                let (a, b) = c.out.as_slices();
                let _ = c.stream.write_all(a);
                let _ = c.stream.write_all(b);
            }
            std::process::exit(0);
        }

        let mut pfds = Vec::with_capacity(3 + clients.len());
        pfds.push(libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        pfds.push(libc::pollfd { fd: wake_r, events: libc::POLLIN, revents: 0 });
        pfds.push(libc::pollfd { fd: sig_r, events: libc::POLLIN, revents: 0 });
        for c in &clients {
            let ev = libc::POLLIN | if c.out.is_empty() { 0 } else { libc::POLLOUT };
            pfds.push(libc::pollfd { fd: c.stream.as_raw_fd(), events: ev, revents: 0 });
        }

        let r = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as _, 250) };
        if r < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            exit_code = Some(1);
            continue;
        }
        let woke = r == 0;

        if pfds[2].revents & libc::POLLIN != 0 {
            drain_fd(sig_r);
            exit_code = Some(0);
            continue;
        }

        // Accept new client/control connections.
        if woke || pfds[0].revents & libc::POLLIN != 0 {
            while let Ok((s, _)) = listener.accept() {
                let _ = s.set_nonblocking(true);
                set_cloexec(s.as_raw_fd());
                clients.push(Client {
                    stream: s,
                    inbuf: Vec::new(),
                    out: VecDeque::new(),
                    attached: false,
                    passive: false,
                    mismatched: false,
                    cols: last_cols,
                    rows: last_rows,
                    close_after_flush: false,
                });
            }
        }

        // Drain ACP & peer events.
        if woke || pfds[1].revents & libc::POLLIN != 0 {
            drain_fd(wake_r);
            let mut batch = Vec::new();
            if let Ok(mut guard) = ev_queue.lock() {
                while let Some(ev) = guard.pop_front() {
                    batch.push(ev);
                }
            }
            for ev in batch {
                match ev {
                    Ev::Acp(v) => engine.on_acp(v),
                    Ev::AcpClosed => {
                        let c = engine.acp.exit_code().unwrap_or(1);
                        engine.on_closed(None);
                        broadcast_events(&mut engine, &mut clients);
                        exit_code = Some(c);
                        break;
                    }
                    Ev::AcpFailed(m) => {
                        engine.on_closed(Some(m));
                        broadcast_events(&mut engine, &mut clients);
                        exit_code = Some(1);
                        break;
                    }
                    Ev::Peer(d) => engine.on_peer(d),
                    Ev::Term(_) | Ev::Tick | Ev::Signal => {}
                }
            }
            if exit_code.is_some() {
                continue;
            }
            engine.tick();
            broadcast_events(&mut engine, &mut clients);
            if engine.quit {
                exit_code = Some(if engine.fatal.is_some() { 1 } else { 0 });
                continue;
            }
        } else if woke {
            engine.tick();
            broadcast_events(&mut engine, &mut clients);
            if engine.quit {
                exit_code = Some(if engine.fatal.is_some() { 1 } else { 0 });
                continue;
            }
        }

        let viewers = clients.iter().filter(|c| c.attached).count();
        let active = clients.iter().filter(|c| c.attached && !c.passive).count();
        if active > 0 {
            last_seen = now_secs();
        }

        // Process client reads & writes.
        let mut dead = vec![false; clients.len()];
        let mut requested_exit = false;
        let mut pending_actions: Vec<Action> = Vec::new();
        for (i, c) in clients.iter_mut().enumerate() {
            let rev = pfds.get(3 + i).map_or(0, |p| p.revents);
            if woke || rev & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                let mut tmp = [0u8; 16 * 1024];
                match c.stream.read(&mut tmp) {
                    Ok(0) => {
                        dead[i] = true;
                        continue;
                    }
                    Ok(n) => c.inbuf.extend_from_slice(&tmp[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => {
                        dead[i] = true;
                        continue;
                    }
                }
                loop {
                    match proto::take_frame(&mut c.inbuf) {
                        Ok(Some((t, p))) => match t {
                            T_HELLO | T_RESIZE => {
                                c.out.extend(frame(
                                    T_OUTPUT,
                                    b"this session now opens with agy-tui attach; reopen the pane\r\n",
                                ));
                                c.out.extend(frame(T_EXIT, &1i32.to_be_bytes()));
                                c.close_after_flush = true;
                            }
                            T_INPUT => {}
                            T_STATUS => {
                                let st = json!({
                                    "holder": pid,
                                    "child": pid,
                                    "cols": last_cols,
                                    "rows": last_rows,
                                    "viewers": viewers,
                                    "active": active,
                                    "seen": last_seen,
                                    "ring": 0,
                                    "started": started,
                                    "cwd": cwd.to_string_lossy(),
                                    "driver": "agy",
                                    "proto": PROTO_VERSION,
                                    "conversation": engine.state.sid,
                                    "turn": engine.state.turn_status_str(),
                                    "model": engine.state.model_id,
                                });
                                c.out.extend(json_frame(T_STATUS_R, &st));
                            }
                            T_TAIL => {
                                let n = if p.len() >= 4 {
                                    u32::from_be_bytes([p[0], p[1], p[2], p[3]]) as usize
                                } else {
                                    40
                                };
                                let text = proto::format_tail(&engine.snapshot(), n);
                                c.out.extend(frame(T_TAIL_R, text.as_bytes()));
                            }
                            T_SCREEN => {
                                let (cols, rows) = read_size(&p).unwrap_or((last_cols, last_rows));
                                let ansi = ui::render_static_screen(&engine.snapshot(), cols, rows, last_bg);
                                c.out.extend(frame(T_SCREEN_R, &ansi));
                            }
                            T_SYNC_HELLO => {
                                if let Ok(h) = serde_json::from_slice::<SyncHello>(&p) {
                                    if h.proto != PROTO_VERSION {
                                        c.mismatched = true;
                                        c.out.extend(json_frame(T_EVENT, &Event::ProtoMismatch { server: PROTO_VERSION }));
                                    } else {
                                        c.attached = true;
                                        c.passive = h.passive;
                                        c.cols = h.cols;
                                        c.rows = h.rows;
                                        if !h.passive {
                                            if let Some((cols, rows)) = usable_size(h.cols, h.rows) {
                                                last_cols = cols;
                                                last_rows = rows;
                                            }
                                            if let Some([r, g, b]) = h.bg {
                                                last_bg = Rgb(r, g, b);
                                            }
                                            last_seen = now_secs();
                                        }
                                        let sync = SyncSnapshot { proto: PROTO_VERSION, state: engine.snapshot() };
                                        c.out.extend(json_frame(T_SYNC, &sync));
                                    }
                                }
                            }
                            T_RESIZE_V => {
                                if let Ok(rv) = serde_json::from_slice::<ResizeV>(&p) {
                                    if rv.cols > 0 && rv.rows > 0 {
                                        c.cols = rv.cols;
                                        c.rows = rv.rows;
                                    }
                                    if !c.passive {
                                        if let Some((cols, rows)) = usable_size(rv.cols, rv.rows) {
                                            last_cols = cols;
                                            last_rows = rows;
                                        }
                                        if let Some([r, g, b]) = rv.bg {
                                            last_bg = Rgb(r, g, b);
                                        }
                                    }
                                } else if let Some((cols, rows)) = read_size(&p) {
                                    c.cols = cols;
                                    c.rows = rows;
                                    if !c.passive {
                                        if let Some((cols, rows)) = usable_size(cols, rows) {
                                            last_cols = cols;
                                            last_rows = rows;
                                        }
                                    }
                                }
                            }
                            T_ACTION => {
                                if let Ok(action) = serde_json::from_slice::<Action>(&p) {
                                    if matches!(action, Action::Exit) {
                                        if c.attached || c.mismatched {
                                            requested_exit = true;
                                        }
                                    } else if c.attached {
                                        pending_actions.push(action);
                                    }
                                }
                            }
                            _ => {}
                        },
                        Ok(None) => break,
                        Err(()) => {
                            dead[i] = true;
                            break;
                        }
                    }
                }
            }
            if !dead[i] && !c.out.is_empty() {
                if !flush_out(&mut c.stream, &mut c.out) || c.out.len() > MAX_CLIENT_BACKLOG {
                    dead[i] = true;
                }
            }
            if c.close_after_flush && c.out.is_empty() {
                dead[i] = true;
            }
        }

        let mut idx = 0;
        clients.retain(|_| {
            let keep = !dead[idx];
            idx += 1;
            keep
        });

        for action in pending_actions {
            engine.on_action(action);
        }
        broadcast_events(&mut engine, &mut clients);

        if requested_exit || engine.quit {
            exit_code = Some(if engine.fatal.is_some() { 1 } else { 0 });
        }
    }
}

fn broadcast_events(engine: &mut Engine, clients: &mut [Client]) {
    let events = engine.take_events();
    if events.is_empty() {
        return;
    }
    let frames: Vec<Vec<u8>> = events.iter().map(|ev| json_frame(T_EVENT, ev)).collect();
    for c in clients.iter_mut().filter(|c| c.attached) {
        for f in &frames {
            c.out.extend(f.iter().copied());
        }
        let _ = flush_out(&mut c.stream, &mut c.out);
    }
}

fn cleanup_on_boot_fail(sock: &Path, json_path: &Path, stem_dir: &Path, msg: &str) -> ! {
    let mut state = proto::SessionState::new(None, None, String::new());
    state.items.push(crate::items::Item::Note { kind: crate::items::Notice::Error, text: msg.to_string() });
    let saved = ui::render_phsc_screen(&state, 120, 40, term::guess_background());
    let _ = std::fs::write(sock.with_extension("screen"), saved);
    let _ = std::fs::write(sock.with_extension("exit"), "1\n");
    let _ = std::fs::remove_file(sock);
    let _ = std::fs::remove_file(json_path);
    let _ = std::fs::remove_dir_all(stem_dir);
    std::process::exit(1);
}
