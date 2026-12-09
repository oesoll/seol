//! `agy-tui attach`, plus one-shot CLI helpers (`tail`, `screen`, `status`).

use crate::app::default_send_now;
use crate::peer;
use crate::proto::{
    self, frame, json_frame, size_payload, Action, Event, ResizeV, SessionState, SyncHello, SyncSnapshot, PROTO_VERSION,
    T_ACTION, T_EVENT, T_EXIT, T_RESIZE_V, T_SCREEN, T_SCREEN_R, T_STATUS, T_STATUS_R, T_SYNC, T_SYNC_HELLO, T_TAIL, T_TAIL_R,
};
use crate::term::Term;
use crate::theme;
use crate::ui::{self, UiCommand, UiState};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::{Duration, Instant};

const ATTACH_USAGE: &str = "usage: agy-tui attach --sock SOCK [--name NAME] [--sm-session PATH] [--passive] [--no-screen] [--rejoin N]

Attach a terminal UI client to a running `agy-tui serve` session.";

struct AttachOpts {
    sock: Option<PathBuf>,
    name: Option<String>,
    sm_session: Option<PathBuf>,
    passive: bool,
    no_screen: bool,
    rejoin: u32,
}

fn parse_attach(args: &[String]) -> Result<AttachOpts, Result<(), String>> {
    let mut o = AttachOpts { sock: None, name: None, sm_session: None, passive: false, no_screen: false, rejoin: 0 };
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let need = |name: &str| -> Result<String, Result<(), String>> {
            args.get(i + 1).cloned().ok_or_else(|| Err(format!("{name} requires a value")))
        };
        match a.as_str() {
            "-h" | "--help" => return Err(Ok(())),
            "--sock" => {
                o.sock = Some(PathBuf::from(need("--sock")?));
                i += 2;
            }
            "--name" => {
                o.name = Some(need("--name")?);
                i += 2;
            }
            "--sm-session" => {
                o.sm_session = Some(PathBuf::from(need("--sm-session")?));
                i += 2;
            }
            "--passive" => {
                o.passive = true;
                i += 1;
            }
            "--no-screen" => {
                o.no_screen = true;
                i += 1;
            }
            "--rejoin" => {
                let v = need("--rejoin")?;
                o.rejoin = v.parse().map_err(|_| Err(format!("invalid --rejoin: {v}")))?;
                i += 2;
            }
            other if other.starts_with("--sock=") => {
                o.sock = Some(PathBuf::from(&other["--sock=".len()..]));
                i += 1;
            }
            other if other.starts_with("--name=") => {
                o.name = Some(other["--name=".len()..].to_string());
                i += 1;
            }
            other if other.starts_with("--sm-session=") => {
                o.sm_session = Some(PathBuf::from(&other["--sm-session=".len()..]));
                i += 1;
            }
            other if other.starts_with("--rejoin=") => {
                let v = &other["--rejoin=".len()..];
                o.rejoin = v.parse().map_err(|_| Err(format!("invalid --rejoin: {v}")))?;
                i += 1;
            }
            other => return Err(Err(format!("unrecognized argument: {other}"))),
        }
    }
    Ok(o)
}

enum AttachEv {
    Sync(SyncSnapshot),
    Event(Event),
    Exit(i32),
    Eof,
    Term(crossterm::event::Event),
    Tick,
    Detach,
}

enum Disconnect {
    Exit(i32),
    Eof,
}

fn resolve_sm_session(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Some(p) = std::env::var_os("SM_SESSION_BIN").filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    let beside = peer::bin_dir().join("sm-session");
    if beside.is_file() {
        return beside;
    }
    PathBuf::from("sm-session")
}

fn exec_sm_attach(o: &AttachOpts, rejoin: Option<u32>) -> i32 {
    let Some(name) = &o.name else { return 1 };
    let exe = resolve_sm_session(o.sm_session.as_deref());
    let mut cmd = Command::new(&exe);
    cmd.arg("attach").arg(name);
    if o.no_screen {
        cmd.arg("--no-screen");
    }
    if o.passive {
        cmd.arg("--passive");
    }
    if let Some(n) = rejoin {
        cmd.arg("--rejoin").arg(n.to_string());
    }
    let err = cmd.exec();
    eprintln!("agy-tui attach: exec {}: {err}", exe.display());
    1
}

pub fn run_attach(args: &[String]) -> i32 {
    let o = match parse_attach(args) {
        Ok(o) => o,
        Err(Ok(())) => {
            println!("{ATTACH_USAGE}");
            return 0;
        }
        Err(Err(m)) => {
            eprintln!("{ATTACH_USAGE}\nagy-tui attach: error: {m}");
            return 2;
        }
    };
    let Some(sock) = o.sock.clone() else {
        eprintln!("{ATTACH_USAGE}\nagy-tui attach: error: --sock is required");
        return 2;
    };
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        eprintln!("agy-tui attach: needs a terminal");
        return 1;
    }
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }

    let mut stream = match UnixStream::connect(&sock) {
        Ok(s) => s,
        Err(e) => {
            if o.name.is_some() {
                if o.rejoin == 0 {
                    eprintln!("agy-tui attach: {}: {e}", sock.display());
                }
                return exec_sm_attach(&o, Some(o.rejoin.saturating_add(1)));
            }
            eprintln!("agy-tui attach: {}: {e}", sock.display());
            return 1;
        }
    };
    let mut reader_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("agy-tui attach: clone socket: {e}");
            return 1;
        }
    };

    let mut term = match Term::enter() {
        Ok(t) => t,
        Err(e) => {
            crate::term::restore();
            eprintln!("agy-tui attach: terminal: {e}");
            return 1;
        }
    };
    let (cols, rows) = term.size();
    let bg = theme::background();
    let hello = SyncHello {
        proto: PROTO_VERSION,
        cols: cols as u16,
        rows: rows as u16,
        passive: o.passive,
        bg: Some([bg.0, bg.1, bg.2]),
    };
    if stream.write_all(&json_frame(T_SYNC_HELLO, &hello)).is_err() {
        term.leave();
        if o.name.is_some() {
            return exec_sm_attach(&o, Some(o.rejoin.saturating_add(1)));
        }
        return 1;
    }
    let began = Instant::now();

    let (tx, rx) = channel::<AttachEv>();
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut tmp = vec![0u8; 64 * 1024];
            loop {
                match reader_stream.read(&mut tmp) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                }
                loop {
                    match proto::take_frame(&mut buf) {
                        Ok(Some((t, p))) => match t {
                            T_SYNC => {
                                if let Ok(s) = serde_json::from_slice::<SyncSnapshot>(&p) {
                                    if tx.send(AttachEv::Sync(s)).is_err() {
                                        return;
                                    }
                                }
                            }
                            T_EVENT => {
                                if let Ok(ev) = serde_json::from_slice::<Event>(&p) {
                                    if tx.send(AttachEv::Event(ev)).is_err() {
                                        return;
                                    }
                                }
                            }
                            T_EXIT => {
                                let code = if p.len() >= 4 { i32::from_be_bytes([p[0], p[1], p[2], p[3]]) } else { 0 };
                                let _ = tx.send(AttachEv::Exit(code));
                                return;
                            }
                            _ => {}
                        },
                        Ok(None) => break,
                        Err(()) => {
                            let _ = tx.send(AttachEv::Eof);
                            return;
                        }
                    }
                }
            }
            let _ = tx.send(AttachEv::Eof);
        });
    }
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            while let Ok(ev) = crossterm::event::read() {
                if tx.send(AttachEv::Term(ev)).is_err() {
                    break;
                }
            }
        });
    }
    {
        let tx = tx.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(100));
            if tx.send(AttachEv::Tick).is_err() {
                break;
            }
        });
    }
    if let Ok(mut sigs) = signal_hook::iterator::Signals::new([libc::SIGTERM, libc::SIGHUP]) {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for _ in sigs.forever() {
                let _ = tx.send(AttachEv::Detach);
                break;
            }
        });
    }
    drop(tx);

    let mut state = SessionState::new(o.name.clone(), None, String::new());
    let mut ui = UiState::new(default_send_now());
    ui.sync_from(&state);

    const FRAME: Duration = Duration::from_millis(16);
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    let mut disconnect = Disconnect::Eof;
    let mut detached = false;
    let mut restart_after_exit = false;
    let mut leave_mismatch = false;

    loop {
        let wait = if ui.dirty { FRAME.saturating_sub(last_draw.elapsed()) } else { Duration::from_millis(500) };
        let first = match rx.recv_timeout(wait) {
            Ok(ev) => Some(ev),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let mut stop = false;
        let mut next = first;
        while let Some(ev) = next {
            match ev {
                AttachEv::Sync(snap) => {
                    state = snap.state;
                    ui.sync_from(&state);
                }
                AttachEv::Event(ev) => {
                    let out = state.apply_event(&ev);
                    ui.apply_outcome(&state, out);
                }
                AttachEv::Exit(code) => {
                    disconnect = Disconnect::Exit(code);
                    stop = true;
                }
                AttachEv::Eof => {
                    disconnect = Disconnect::Eof;
                    stop = true;
                }
                AttachEv::Detach => {
                    detached = true;
                    stop = true;
                }
                AttachEv::Tick => ui.tick(&state),
                AttachEv::Term(te) => match ui.on_term(te, &state) {
                    UiCommand::None => {}
                    UiCommand::Action(a) => {
                        if stream.write_all(&json_frame(T_ACTION, &a)).is_err() {
                            disconnect = Disconnect::Eof;
                            stop = true;
                        }
                    }
                    UiCommand::Quit => {
                        ui.set_flash("leaving…", 5);
                        if stream.write_all(&json_frame(T_ACTION, &Action::Exit)).is_err() {
                            disconnect = Disconnect::Eof;
                            stop = true;
                        }
                    }
                    UiCommand::RestartMismatch => {
                        restart_after_exit = true;
                        ui.set_flash("restarting session…", 5);
                        if stream.write_all(&json_frame(T_ACTION, &Action::Exit)).is_err() {
                            disconnect = Disconnect::Eof;
                            stop = true;
                        }
                    }
                    UiCommand::LeaveMismatch => {
                        leave_mismatch = true;
                        stop = true;
                    }
                    UiCommand::ThemeChanged(rgb) => {
                        if !o.passive {
                            let (w, h) = term.size();
                            let rv = ResizeV { cols: w as u16, rows: h as u16, bg: Some([rgb.0, rgb.1, rgb.2]) };
                            let _ = stream.write_all(&json_frame(T_RESIZE_V, &rv));
                        }
                    }
                    UiCommand::Resized(w, h) => {
                        if !o.passive {
                            let bg = theme::background();
                            let rv = ResizeV { cols: w, rows: h, bg: Some([bg.0, bg.1, bg.2]) };
                            let _ = stream.write_all(&json_frame(T_RESIZE_V, &rv));
                        }
                    }
                },
            }
            if stop {
                break;
            }
            next = rx.try_recv().ok();
        }
        if stop {
            break;
        }
        if ui.dirty && last_draw.elapsed() >= FRAME {
            if ui.redraw_all {
                term.invalidate();
                ui.redraw_all = false;
            }
            let (w, h) = term.size();
            let f = ui::frame(&state, &mut ui, w, h);
            if term.draw(&f).is_err() {
                detached = true;
                break;
            }
            ui.dirty = false;
            last_draw = Instant::now();
        }
    }

    term.leave();
    if detached {
        return 0;
    }
    if leave_mismatch {
        return 1;
    }
    if restart_after_exit {
        if o.name.is_some() {
            // Re-exec WITHOUT --rejoin so sm-session runs first-pass resume (v3 #9).
            return exec_sm_attach(&o, None);
        }
        return 0;
    }
    if o.name.is_some() {
        let next_rejoin = match disconnect {
            Disconnect::Exit(0) => 0,
            _ if began.elapsed() >= Duration::from_secs(1) => 0,
            _ => o.rejoin.saturating_add(1),
        };
        return exec_sm_attach(&o, Some(next_rejoin));
    }
    match disconnect {
        Disconnect::Exit(code) => code,
        Disconnect::Eof => 1,
    }
}

// ---------- one-shot helpers (tail / screen / status) ----------

fn oneshot(sock: &Path, req_type: u8, payload: &[u8], expect_type: u8) -> Result<Vec<u8>, String> {
    let mut stream = UnixStream::connect(sock).map_err(|e| format!("{}: {e}", sock.display()))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    stream.write_all(&frame(req_type, payload)).map_err(|e| format!("write: {e}"))?;
    let mut buf = Vec::new();
    let mut tmp = vec![0u8; 64 * 1024];
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => return Err("holder closed connection without reply".into()),
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(e) => return Err(format!("read: {e}")),
        }
        loop {
            match proto::take_frame(&mut buf) {
                Ok(Some((t, p))) if t == expect_type => return Ok(p),
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(()) => return Err("oversized response frame".into()),
            }
        }
    }
}

pub fn run_tail(args: &[String]) -> i32 {
    let mut sock: Option<PathBuf> = None;
    let mut lines: u32 = 40;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("usage: agy-tui tail --sock SOCK [--lines N]");
                return 0;
            }
            "--sock" if i + 1 < args.len() => {
                sock = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--lines" if i + 1 < args.len() => {
                lines = match args[i + 1].parse() {
                    Ok(n) => n,
                    Err(_) => {
                        eprintln!("agy-tui tail: invalid --lines");
                        return 2;
                    }
                };
                i += 2;
            }
            other => {
                eprintln!("agy-tui tail: unrecognized argument: {other}");
                return 2;
            }
        }
    }
    let Some(sock) = sock else {
        eprintln!("usage: agy-tui tail --sock SOCK [--lines N]");
        return 2;
    };
    match oneshot(&sock, T_TAIL, &lines.to_be_bytes(), T_TAIL_R) {
        Ok(p) => {
            let _ = io::stdout().write_all(&p);
            0
        }
        Err(e) => {
            eprintln!("agy-tui tail: {e}");
            1
        }
    }
}

pub fn run_screen(args: &[String]) -> i32 {
    let mut sock: Option<PathBuf> = None;
    let (mut cols, mut rows): (u16, u16) = (0, 0);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("usage: agy-tui screen --sock SOCK [--cols C --rows R]");
                return 0;
            }
            "--sock" if i + 1 < args.len() => {
                sock = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--cols" if i + 1 < args.len() => {
                cols = match args[i + 1].parse() {
                    Ok(n) => n,
                    Err(_) => {
                        eprintln!("agy-tui screen: invalid --cols");
                        return 2;
                    }
                };
                i += 2;
            }
            "--rows" if i + 1 < args.len() => {
                rows = match args[i + 1].parse() {
                    Ok(n) => n,
                    Err(_) => {
                        eprintln!("agy-tui screen: invalid --rows");
                        return 2;
                    }
                };
                i += 2;
            }
            other => {
                eprintln!("agy-tui screen: unrecognized argument: {other}");
                return 2;
            }
        }
    }
    let Some(sock) = sock else {
        eprintln!("usage: agy-tui screen --sock SOCK [--cols C --rows R]");
        return 2;
    };
    match oneshot(&sock, T_SCREEN, &size_payload(cols, rows), T_SCREEN_R) {
        Ok(p) => {
            let _ = io::stdout().write_all(&p);
            0
        }
        Err(e) => {
            eprintln!("agy-tui screen: {e}");
            1
        }
    }
}

pub fn run_status(args: &[String]) -> i32 {
    let mut sock: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("usage: agy-tui status --sock SOCK");
                return 0;
            }
            "--sock" if i + 1 < args.len() => {
                sock = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            other => {
                eprintln!("agy-tui status: unrecognized argument: {other}");
                return 2;
            }
        }
    }
    let Some(sock) = sock else {
        eprintln!("usage: agy-tui status --sock SOCK");
        return 2;
    };
    match oneshot(&sock, T_STATUS, &[], T_STATUS_R) {
        Ok(p) => {
            println!("{}", String::from_utf8_lossy(&p));
            0
        }
        Err(e) => {
            eprintln!("agy-tui status: {e}");
            1
        }
    }
}
