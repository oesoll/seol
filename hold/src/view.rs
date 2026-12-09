use super::*;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command};
use std::time::Instant;

pub(super) fn run(rest: &[String]) {
    let o = parse(rest);
    let (Some(sock), Some(sm_session), Some(name), Some(n)) =
        (o.sock, o.sm_session, o.name, o.rejoin)
    else {
        usage()
    };
    let Some(tui) = o.command.first() else {
        usage()
    };
    let mut again = vec![sm_session, "attach".into(), name];
    if o.passive {
        again.push("--passive".into());
    }
    if o.no_screen {
        again.push("--no-screen".into());
    }

    let sig_r = signal_pipe(&[libc::SIGCHLD, libc::SIGHUP, libc::SIGTERM]);
    let began = Instant::now();
    let Ok(mut stream) = UnixStream::connect(&sock) else {
        if detached(sig_r) {
            return;
        }
        rejoin(&again, n.saturating_add(1));
    };
    set_cloexec(stream.as_raw_fd());
    let (cols, rows) = if o.passive {
        (0, 0)
    } else {
        get_winsize(1)
            .or_else(|| get_winsize(0))
            .unwrap_or((o.cols, o.rows))
    };
    if detached(sig_r) {
        return;
    }
    if stream
        .write_all(&frame(T_HELLO, &size_payload(cols, rows)))
        .is_err()
        || stream.set_nonblocking(true).is_err()
    {
        rejoin(&again, n.saturating_add(1));
    }
    let mut command = Command::new(tui);
    command
        .args(&o.command[1..])
        .envs(o.env)
        .env("PEER_LAUNCHED", "1");
    if let Some(cwd) = o.cwd {
        command.current_dir(cwd);
    }
    let saved = terminal_settings();
    let foreground = unsafe { libc::tcgetpgrp(0) };
    let owns_terminal = foreground > 0 && foreground == unsafe { libc::getpgrp() };
    // Give the TUI's group the foreground terminal so resize and keys reach
    // it directly. The group also covers a TUI started through npm's wrapper.
    command.process_group(0);
    if owns_terminal {
        unsafe {
            command.pre_exec(|| foreground_group(libc::getpid()));
        }
    }
    let end = match command.spawn() {
        Ok(mut child) => {
            let end = view_loop(&mut stream, sig_r, &mut child, foreground > 0);
            terminate(&mut child);
            end
        }
        Err(error) => {
            if n == 0 {
                eprintln!("peer-hold: start {tui}: {error}");
            }
            End::Lost
        }
    };
    if owns_terminal {
        let _ = foreground_group(foreground);
    }
    let detached = end == End::Detached || detached(sig_r) || (foreground > 0 && terminal_gone());
    restore_terminal(saved, !detached);
    if detached {
        return;
    }
    let failed = end != End::Exit(0) && began.elapsed() < Duration::from_secs(1);
    drop(stream);
    rejoin(&again, if failed { n.saturating_add(1) } else { 0 });
}

fn detached(sig_r: RawFd) -> bool {
    let mut buf = [0u8; 64];
    let mut hangup = false;
    loop {
        let n = unsafe { libc::read(sig_r, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            return hangup;
        }
        hangup |= buf[..n as usize]
            .iter()
            .any(|&s| s == libc::SIGHUP as u8 || s == libc::SIGTERM as u8);
    }
}

fn view_loop(stream: &mut UnixStream, sig_r: RawFd, child: &mut Child, terminal: bool) -> End {
    let mut buf = Vec::new();
    let mut quit_at = None;
    let mut quit_sent = false;
    loop {
        let mut fds = [
            libc::pollfd {
                fd: sig_r,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            // The foreground TUI gets terminal input directly. Only observe hangup on this fd.
            libc::pollfd {
                fd: if terminal { 0 } else { -1 },
                events: 0,
                revents: 0,
            },
        ];
        let wait = if quit_at.is_some() && !quit_sent {
            20
        } else {
            100
        };
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, wait) } < 0
            && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
        {
            return End::Lost;
        }
        if detached(sig_r) || fds[2].revents != 0 {
            return End::Detached;
        }
        if fds[1].revents != 0 {
            let mut chunk = [0u8; 1024];
            match stream.read(&mut chunk) {
                Ok(0) => return End::Lost,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => return End::Lost,
            }
            while let Some((ty, payload)) = take_frame(&mut buf) {
                if ty == T_EXIT {
                    return End::Exit(payload.try_into().map(i32::from_be_bytes).unwrap_or(1));
                }
            }
        }
        if quit_at.is_none() {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => quit_at = Some(Instant::now()),
                // Fine can send SIGHUP to the foreground group alone.
                Ok(Some(status))
                    if status.signal() == Some(libc::SIGHUP)
                        || status.code() == Some(128 + libc::SIGHUP) =>
                {
                    return End::Detached
                }
                Ok(Some(_)) | Err(_) => return End::Lost,
                Ok(None) => {}
            }
        }
        if !quit_sent && quit_at.is_some_and(|at| at.elapsed() >= Duration::from_millis(200)) {
            // A holder stop and a clean TUI exit can arrive together. Give the holder's EXIT/EOF priority.
            if detached(sig_r) {
                return End::Detached;
            }
            if stream.write_all(&frame(T_QUIT, &[])).is_err() {
                return End::Lost;
            }
            quit_sent = true;
        }
    }
}

fn terminate(child: &mut Child) {
    let group = child.id() as libc::pid_t;
    if unsafe { libc::killpg(group, libc::SIGHUP) } != 0 {
        let _ = child.wait();
        return;
    }
    let until = Instant::now() + Duration::from_secs(1);
    while Instant::now() < until {
        if let Ok(Some(_)) = child.try_wait() {
            if unsafe { libc::killpg(group, 0) } != 0 {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    unsafe {
        libc::killpg(group, libc::SIGKILL);
    }
    let _ = child.wait();
}

fn foreground_group(group: libc::pid_t) -> io::Result<()> {
    unsafe {
        let saved = libc::signal(libc::SIGTTOU, libc::SIG_IGN);
        let result = if libc::tcsetpgrp(0, group) == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        };
        libc::signal(libc::SIGTTOU, saved);
        result
    }
}

fn terminal_settings() -> Option<libc::termios> {
    let mut saved = unsafe { std::mem::zeroed() };
    (unsafe { libc::tcgetattr(0, &mut saved) } == 0).then_some(saved)
}

fn terminal_gone() -> bool {
    unsafe { libc::isatty(0) == 0 || libc::tcgetpgrp(0) < 0 }
}

fn restore_terminal(saved: Option<libc::termios>, display: bool) {
    if let Some(saved) = saved {
        unsafe {
            libc::tcsetattr(0, libc::TCSANOW, &saved);
        }
        if display {
            let reset = b"\x1b[?1000;1002;1003;1004;1005;1006;1015;1016l\x1b[?2004l\x1b[?1049l\x1b[0m\x1b[?25h\x1b[?2026l";
            // A closed or undrained PTY can otherwise block the shim before rejoin.
            unsafe {
                let flags = libc::fcntl(1, libc::F_GETFL);
                if flags >= 0 && libc::fcntl(1, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0 {
                    libc::write(1, reset.as_ptr().cast(), reset.len());
                    libc::fcntl(1, libc::F_SETFL, flags);
                }
            }
        }
    }
}
