//! The terminal: alternate screen, raw keys, and drawing by changed rows only.

use crate::theme::{self, Rgb};
use crate::ui::Frame;
use crossterm::event::{KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags};
use std::io::{Stdout, Write};

pub struct Term {
    out: Stdout,
    prev: Vec<String>,
    kitty: bool,
}

const ENTER: &str = "\x1b[?1049h\x1b[?2004h\x1b[?1000h\x1b[?1006h\x1b[?1004h\x1b[?25l\x1b[2J";
const LEAVE: &str = "\x1b[?1004l\x1b[?1006l\x1b[?1000l\x1b[?2004l\x1b[0m\x1b[?25h\x1b[?1049l";

/// Whether the terminal answered the first background question (kept for diagnosis in the temp folder).
pub static ANSWERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Ask the terminal for its background (OSC 11). The answer comes back as input; at start it is read here, later
/// (after a focus change) the key handler picks it out of the input stream.
pub fn ask_background() {
    let mut out = std::io::stdout();
    let _ = out.write_all(b"\x1b]11;?\x07");
    let _ = out.flush();
}

/// The answer to OSC 11 within a short wait, read straight from stdin before anything else reads it.
fn read_background() -> Option<Rgb> {
    ask_background();
    let end = std::time::Instant::now() + std::time::Duration::from_millis(150);
    let mut got = Vec::new();
    while std::time::Instant::now() < end && got.len() < 128 {
        let left = end.saturating_duration_since(std::time::Instant::now()).as_millis() as i32;
        let mut fds = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut fds, 1, left.max(1)) } <= 0 {
            break;
        }
        let mut buf = [0u8; 64];
        let n = unsafe { libc::read(0, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n <= 0 {
            break;
        }
        got.extend_from_slice(&buf[..n as usize]);
        if got.contains(&0x07) || got.windows(2).any(|w| w == b"\x1b\\") {
            break;
        }
    }
    theme::parse_osc11(&String::from_utf8_lossy(&got))
}

/// Without an answer: the system appearance on a Mac (sm and Fine follow it), dark elsewhere.
pub fn guess_background() -> Rgb {
    if let Ok(v) = std::env::var("COLORFGBG") {
        if let Some(bg) = v.rsplit(';').next().and_then(|x| x.parse::<u8>().ok()) {
            return if bg == 7 || bg == 15 { Rgb(0xff, 0xff, 0xff) } else { Rgb(0x1e, 0x1e, 0x1e) };
        }
    }
    if cfg!(target_os = "macos") {
        let out = std::process::Command::new("defaults").args(["read", "-g", "AppleInterfaceStyle"]).output();
        let dark = out.map(|o| String::from_utf8_lossy(&o.stdout).trim() == "Dark").unwrap_or(true);
        return if dark { Rgb(0x1e, 0x1e, 0x1e) } else { Rgb(0xff, 0xff, 0xff) };
    }
    Rgb(0x1e, 0x1e, 0x1e)
}

/// Restore the screen however we leave, a panic included.
pub fn restore() {
    let mut out = std::io::stdout();
    let _ = crossterm::execute!(out, PopKeyboardEnhancementFlags);
    let _ = out.write_all(LEAVE.as_bytes());
    let _ = out.flush();
    let _ = crossterm::terminal::disable_raw_mode();
}

impl Term {
    pub fn enter() -> std::io::Result<Term> {
        crossterm::terminal::enable_raw_mode()?;
        let mut out = std::io::stdout();
        let bg = read_background();
        ANSWERED.store(bg.is_some(), std::sync::atomic::Ordering::Relaxed);
        theme::set_background(bg.unwrap_or_else(guess_background));
        let kitty = crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
        out.write_all(ENTER.as_bytes())?;
        if kitty {
            crossterm::execute!(out, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES))?;
        }
        out.flush()?;
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore();
            prev(info);
        }));
        Ok(Term { out, prev: Vec::new(), kitty })
    }

    pub fn leave(&mut self) {
        if self.kitty {
            let _ = crossterm::execute!(self.out, PopKeyboardEnhancementFlags);
        }
        let _ = self.out.write_all(LEAVE.as_bytes());
        let _ = self.out.flush();
        let _ = crossterm::terminal::disable_raw_mode();
    }

    pub fn size(&self) -> (usize, usize) {
        let (w, h) = match crossterm::terminal::size() {
            Ok((w, h)) if w > 0 && h > 0 => (w, h),
            _ => (80, 24),
        };
        (w.max(20) as usize, h.max(6) as usize)
    }

    /// Forget what is on screen so the next draw repaints every row.
    pub fn invalidate(&mut self) {
        self.prev.clear();
        let _ = self.out.write_all(b"\x1b[2J");
    }

    pub fn draw(&mut self, f: &Frame) -> std::io::Result<()> {
        let mut buf = String::with_capacity(4096);
        // Synchronized output: the terminal shows the frame whole.
        buf.push_str("\x1b[?2026h\x1b[?25l");
        if self.prev.len() != f.rows.len() {
            self.prev.clear();
            buf.push_str("\x1b[2J");
        }
        for (i, row) in f.rows.iter().enumerate() {
            if self.prev.get(i) == Some(row) {
                continue;
            }
            // Clear first, then write: a row that fills the last column must not be cut by a trailing erase.
            buf.push_str(&format!("\x1b[{};1H\x1b[0m\x1b[2K{}\x1b[0m", i + 1, row));
        }
        if let Some((r, c)) = f.caret {
            // A visible caret is where the IME draws its preedit (Korean composes there).
            buf.push_str(&format!("\x1b[{};{}H\x1b[?25h", r + 1, c + 1));
        }
        buf.push_str("\x1b[?2026l");
        self.out.write_all(buf.as_bytes())?;
        self.out.flush()?;
        self.prev = f.rows.clone();
        Ok(())
    }
}
