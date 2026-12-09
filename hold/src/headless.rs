use super::*;
use std::time::Instant;

const READABLE: libc::c_short = libc::POLLIN | libc::POLLERR | libc::POLLHUP;

pub(super) fn hold(
    o: Opts,
    sock: PathBuf,
    cwd: PathBuf,
    listener: UnixListener,
    mut output: RawFd,
    sig_r: RawFd,
    child: libc::pid_t,
    started: f64,
) -> ! {
    let mut clients: Vec<Client> = Vec::new();
    let mut ring = VecDeque::new();
    let mut last_seen = 0.0;
    let mut size = (o.cols, o.rows);
    let mut buffer = [0; 64 * 1024];

    loop {
        let mut st = 0;
        if unsafe { libc::waitpid(child, &mut st, libc::WNOHANG) } == child {
            let code = if libc::WIFEXITED(st) {
                libc::WEXITSTATUS(st)
            } else {
                128 + libc::WTERMSIG(st)
            };
            finish(&sock, clients, child, code);
        }

        let mut fds = vec![
            libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sig_r,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: output,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        fds.extend(clients.iter().map(|c| libc::pollfd {
            fd: c.stream.as_raw_fd(),
            events: libc::POLLIN | if c.out.is_empty() { 0 } else { libc::POLLOUT },
            revents: 0,
        }));
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) } < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            std::process::exit(1);
        }
        if fds[1].revents != 0 {
            drain_fd(sig_r);
        }
        if output >= 0 && fds[2].revents & READABLE != 0 {
            let n = unsafe { libc::read(output, buffer.as_mut_ptr().cast(), buffer.len()) };
            if n > 0 {
                keep_ring(&mut ring, &buffer[..n as usize], o.ring);
            } else if n == 0 {
                unsafe {
                    libc::close(output);
                }
                output = -1;
            }
        }
        let mut viewers = clients.iter().filter(|c| c.attached).count();
        let mut active = clients.iter().filter(|c| c.size.is_some()).count();
        if active > 0 {
            last_seen = now_secs();
        }
        let mut events = fds[3..].iter().map(|fd| fd.revents);
        clients.retain_mut(|c| {
            let events = events.next().unwrap();
            if events & READABLE != 0 {
                match c.stream.read(&mut buffer) {
                    Ok(0) => return false,
                    Ok(n) => c.inbuf.extend_from_slice(&buffer[..n]),
                    Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                    Err(_) => return false,
                }
                if c.inbuf.len() > MAX_CLIENT_BACKLOG { return false; }
                while let Some((ty, payload)) = take_frame(&mut c.inbuf) {
                    match ty {
                        T_HELLO if !c.attached => {
                            c.attached = true;
                            c.size = read_size(&payload);
                            viewers += 1;
                            if let Some(dimensions) = c.size {
                                size = dimensions;
                                active += 1;
                                last_seen = now_secs();
                            }
                        }
                        T_STATUS => {
                            let status = format!(
                                "{{\"holder\":{},\"child\":{child},\"cols\":{},\"rows\":{},\"viewers\":{viewers},\"active\":{active},\"seen\":{last_seen:.3},\"ring\":{},\"started\":{started:.3},\"cwd\":{},\"pty\":false}}",
                                std::process::id(), size.0, size.1, ring.len(), json_str(&cwd.to_string_lossy()),
                            );
                            c.out.extend(frame(T_STATUS_R, status.as_bytes()));
                        }
                        T_TAIL => {
                            let bytes = ring.make_contiguous();
                            c.out.extend(frame(T_TAIL_R, bytes));
                        }
                        T_SCREEN => c.out.extend(frame(T_SCREEN_R, &[])),
                        T_LEND => c.out.extend(frame(T_LENT, b"busy")),
                        T_QUIT if c.attached && payload.is_empty() => unsafe {
                            // The connection belongs to this holder generation, so there is no PID read/reuse race.
                            libc::kill(child, libc::SIGTERM);
                        },
                        _ => {}
                    }
                    if c.out.len() > MAX_CLIENT_BACKLOG { return false; }
                }
            }
            flush_out(&mut c.stream, &mut c.out)
        });
        if fds[0].revents != 0 {
            while let Ok((stream, _)) = listener.accept() {
                if stream.set_nonblocking(true).is_err() {
                    continue;
                }
                set_cloexec(stream.as_raw_fd());
                clients.push(Client {
                    id: 0,
                    stream,
                    inbuf: Vec::new(),
                    out: VecDeque::new(),
                    attached: false,
                    size: None,
                    role: Role::Viewer,
                });
            }
        }
    }
}

fn finish(sock: &Path, clients: Vec<Client>, child: libc::pid_t, code: i32) -> ! {
    // The child was its process-group leader. An app-server left in that
    // group must not survive a host that was killed before it could clean up.
    if unsafe { libc::killpg(child, libc::SIGTERM) } == 0 {
        let until = Instant::now() + Duration::from_millis(500);
        while unsafe { libc::killpg(child, 0) } == 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        unsafe {
            libc::killpg(child, libc::SIGKILL);
        }
    }
    let _ = std::fs::write(sock.with_extension("exit"), format!("{code}\n"));
    let _ = std::fs::remove_file(sock);
    let _ = std::fs::remove_file(sock.with_extension("json"));
    for mut client in clients {
        client.out.extend(frame(T_EXIT, &code.to_be_bytes()));
        let _ = flush_out(&mut client.stream, &mut client.out);
    }
    std::process::exit(0);
}
