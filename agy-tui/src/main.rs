//! agy-tui: a full-screen client for one Antigravity conversation over ACP, joined to peer like `peer run agy`.
//!
//! Subcommands for native sm sessions (no held PTY):
//!   agy-tui serve --sock SOCK [--cwd DIR] [--env K=V]... [--] [agy-tui args]
//!   agy-tui attach --sock SOCK [--name NAME] [--sm-session PATH] [--passive] [--no-screen] [--rejoin N]
//!   agy-tui tail|screen|status --sock SOCK ...

mod acp;
mod app;
mod attach;
mod input;
mod items;
mod markdown;
mod peer;
mod proto;
mod serve;
mod term;
mod text;
mod theme;
mod ui;

use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::{Duration, Instant};

pub enum Ev {
    Acp(serde_json::Value),
    AcpClosed,
    AcpFailed(String),
    Peer(peer::Delivery),
    Term(crossterm::event::Event),
    Tick,
    Signal,
}

const USAGE: &str = "usage: agy-tui [-r UUID] [--sandbox] [--dangerously-skip-permissions] [-m MODEL] [prompt ...]
       agy-tui serve --sock SOCK [--cwd DIR] [--env K=V]... [--] [agy-tui args]
       agy-tui attach --sock SOCK [--name NAME] [--sm-session PATH] [--passive] [--no-screen] [--rejoin N]

A full-screen client for one agy conversation. With PEER_NAME set it joins peer under that name.

  -r, --resume, --conversation UUID   load this agy conversation instead of creating one
  --sandbox                           enable the official ACP sandbox flag
  --dangerously-skip-permissions      let agy approve its own file writes and commands
  -m, --model ID                      model ID from `agy models`
  prompt                              first message, sent once the session is ready";

pub struct Args {
    pub resume: Option<String>,
    pub sandbox: bool,
    pub skip: bool,
    pub model: Option<String>,
    pub prompt: Vec<String>,
}

pub enum Parse {
    Help,
    Bad(String),
}

/// The same arguments as `peer run agy` (argparse: long options take "=VALUE" too).
pub fn parse_agy_args(raw: Vec<String>) -> Result<Args, Parse> {
    let mut a = Args { resume: None, sandbox: false, skip: false, model: None, prompt: Vec::new() };
    let mut it = raw.into_iter();
    let mut rest = false;
    while let Some(arg) = it.next() {
        if rest || !arg.starts_with('-') || arg == "-" {
            a.prompt.push(arg);
            continue;
        }
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        let mut value = |name: &str| -> Result<String, Parse> {
            if let Some(v) = inline.clone() {
                return Ok(v);
            }
            it.next().ok_or_else(|| Parse::Bad(format!("argument {name}: expected one argument")))
        };
        match flag.as_str() {
            "--" => rest = true,
            "-h" | "--help" => return Err(Parse::Help),
            "-r" | "--resume" | "--conversation" => a.resume = Some(value("-r/--resume/--conversation")?),
            "-m" | "--model" => a.model = Some(value("-m/--model")?),
            "--sandbox" => a.sandbox = true,
            "--dangerously-skip-permissions" => a.skip = true,
            f if f.starts_with("-r") && f.len() > 2 && !f.starts_with("--") => a.resume = Some(f[2..].to_string()),
            f if f.starts_with("-m") && f.len() > 2 && !f.starts_with("--") => a.model = Some(f[2..].to_string()),
            _ => return Err(Parse::Bad(format!("unrecognized arguments: {arg}"))),
        }
    }
    Ok(a)
}

pub fn conversation(v: &str) -> Option<String> {
    let s = v.to_lowercase();
    let parts: Vec<&str> = s.split('-').collect();
    let ok = parts.len() == 5
        && [8, 4, 4, 4, 12]
            .iter()
            .zip(&parts)
            .all(|(n, p)| p.len() == *n && p.chars().all(|c| c.is_ascii_hexdigit()));
    ok.then_some(s)
}

/// /tmp/peer-agy-XXXXXX, mode 0700: macOS limits a socket path to 104 bytes, and peer checks the mode.
fn temp_dir() -> std::io::Result<PathBuf> {
    let mut tmpl = b"/tmp/peer-agy-XXXXXX\0".to_vec();
    let p = unsafe { libc::mkdtemp(tmpl.as_mut_ptr() as *mut libc::c_char) };
    if p.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    tmpl.pop();
    Ok(PathBuf::from(String::from_utf8_lossy(&tmpl).to_string()))
}

fn main() {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let code = match raw.first().map(|s| s.as_str()) {
        Some("serve") => serve::run(&raw[1..]),
        Some("attach") => attach::run_attach(&raw[1..]),
        Some("tail") => attach::run_tail(&raw[1..]),
        Some("screen") => attach::run_screen(&raw[1..]),
        Some("status") => attach::run_status(&raw[1..]),
        _ => run_standalone(raw),
    };
    std::process::exit(code);
}

fn run_standalone(raw: Vec<String>) -> i32 {
    let args = match parse_agy_args(raw) {
        Ok(a) => a,
        Err(Parse::Help) => {
            println!("{USAGE}");
            return 0;
        }
        Err(Parse::Bad(m)) => {
            eprintln!("{USAGE}\npeer run agy: error: {m}");
            return 2;
        }
    };
    let fail = |m: String| {
        eprintln!("peer: agy: {m}");
        1
    };
    let resume = match &args.resume {
        Some(r) => match conversation(r) {
            Some(s) => Some(s),
            None => return fail("expected an agy conversation UUID".into()),
        },
        None => None,
    };
    let name = match std::env::var("PEER_NAME") {
        Ok(n) if !n.is_empty() => {
            if !peer::valid_name(&n) {
                return fail("use a name of 1–64 letters, digits, dots, hyphens or underscores".into());
            }
            Some(n)
        }
        _ => None,
    };
    // peer_agy.py holds the load lock for a resumed conversation and hands its descriptor over across exec. It stays
    // ours alone: a child holding it would outlive us and refuse the next resume.
    let locked = std::env::var("PEER_AGY_LOCK_FD")
        .ok()
        .and_then(|v| v.parse::<i32>().ok())
        .filter(|fd| unsafe { libc::fcntl(*fd, libc::F_SETFD, libc::FD_CLOEXEC) } == 0)
        .is_some();
    if resume.is_some() && name.is_some() && !locked {
        return fail("resume a peer conversation through `peer run agy -r`, which holds its lock".into());
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return fail("agy-tui needs a terminal".into());
    }
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => return fail(format!("working directory: {e}")),
    };
    let mut cmd = match peer::launcher("agy") {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    cmd.push("acp".into());
    if args.sandbox {
        cmd.push("--sandbox".into());
    }
    if args.skip {
        cmd.push("--dangerously-skip-permissions".into());
    }
    let temp = match temp_dir() {
        Ok(t) => t,
        Err(e) => return fail(format!("temp dir: {e}")),
    };
    let bin = peer::bin_dir();
    let home = std::env::var("HOME").unwrap_or_default();
    let path = format!("{}:{}:{home}/.local/bin", bin.display(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()));
    let env = vec![
        ("PEER_STATE".to_string(), peer::root().display().to_string()),
        ("PEER_CONFIG".to_string(), peer::config().display().to_string()),
        ("PEER_BIN".to_string(), bin.display().to_string()),
        ("PEER_LAUNCHED".to_string(), "1".to_string()),
        ("PATH".to_string(), path),
    ];
    let (tx, rx) = channel::<Ev>();
    let stderr_path = temp.join("agy.stderr");
    let acp = match acp::Acp::spawn(&cmd, &env, &["PEER_SELF", "PEER_AGY_LOCK_FD"], &cwd, &stderr_path, tx.clone()) {
        Ok(a) => a,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&temp);
            return fail(format!("could not start {}: {e}", cmd[0]));
        }
    };
    let opts = app::Options {
        name,
        resume,
        model: args.model.filter(|m| !m.is_empty()),
        prompt: args.prompt.join(" "),
        cwd,
        peer_socket: temp.join("input"),
        stderr_path,
    };
    let mut app = app::App::new(acp, opts, tx.clone());
    let mut term = match term::Term::enter() {
        Ok(t) => t,
        Err(e) => {
            term::restore();
            app.shutdown();
            let _ = std::fs::remove_dir_all(&temp);
            return fail(format!("terminal: {e}"));
        }
    };
    let _ = std::fs::write(
        temp.join("term.txt"),
        format!("background {:?} answered {}\n", theme::background(), term::ANSWERED.load(std::sync::atomic::Ordering::Relaxed)),
    );
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            while let Ok(ev) = crossterm::event::read() {
                if tx.send(Ev::Term(ev)).is_err() {
                    break;
                }
            }
        });
    }
    {
        let tx = tx.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(100));
            if tx.send(Ev::Tick).is_err() {
                break;
            }
        });
    }
    if let Ok(mut sigs) = signal_hook::iterator::Signals::new([libc::SIGTERM, libc::SIGHUP, libc::SIGINT]) {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for _ in sigs.forever() {
                if tx.send(Ev::Signal).is_err() {
                    break;
                }
            }
        });
    }
    drop(tx);
    app.start();
    const FRAME: Duration = Duration::from_millis(16);
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    loop {
        let wait = if app.ui.dirty { FRAME.saturating_sub(last_draw.elapsed()) } else { Duration::from_millis(500) };
        match rx.recv_timeout(wait) {
            Ok(ev) => match ev {
                Ev::Acp(v) => app.on_acp(v),
                Ev::AcpClosed => app.on_closed(None),
                Ev::AcpFailed(m) => app.on_closed(Some(m)),
                Ev::Peer(d) => app.on_peer(d),
                Ev::Term(e) => app.on_term(e),
                Ev::Tick => app.tick(),
                Ev::Signal => app.engine.quit = true,
            },
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if app.engine.quit {
            break;
        }
        if app.ui.dirty && last_draw.elapsed() >= FRAME {
            if app.ui.redraw_all {
                term.invalidate();
                app.ui.redraw_all = false;
            }
            let (w, h) = term.size();
            let f = ui::frame(&app.engine.state, &mut app.ui, w, h);
            if term.draw(&f).is_err() {
                break;
            }
            app.ui.dirty = false;
            last_draw = Instant::now();
        }
    }
    term.leave();
    app.shutdown();
    let _ = std::fs::remove_dir_all(&temp);
    match app.engine.fatal.take() {
        Some(e) => fail(e),
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(a: &[&str]) -> Args {
        match parse_agy_args(a.iter().map(|s| s.to_string()).collect()) {
            Ok(x) => x,
            Err(_) => panic!("parse failed"),
        }
    }

    #[test]
    fn args_like_peer_run_agy() {
        let a = p(&["-m", "gemini-4-neon-low", "--dangerously-skip-permissions", "hello", "there"]);
        assert_eq!(a.model.as_deref(), Some("gemini-4-neon-low"));
        assert!(a.skip);
        assert_eq!(a.prompt, vec!["hello", "there"]);
        let b = p(&["--resume=ABC", "--model=x"]);
        assert_eq!(b.resume.as_deref(), Some("ABC"));
        assert_eq!(b.model.as_deref(), Some("x"));
        assert!(matches!(parse_agy_args(vec!["--nope".into()]), Err(Parse::Bad(_))));
        assert_eq!(
            conversation("4B102BA2-29b9-4335-b2a5-8b67a9eb61bb").as_deref(),
            Some("4b102ba2-29b9-4335-b2a5-8b67a9eb61bb")
        );
        assert!(conversation("nope").is_none());
    }
}
