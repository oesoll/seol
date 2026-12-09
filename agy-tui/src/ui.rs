//! One frame: the transcript, a blank line, then the working line, the prompt surface and the footer.
//! Also holds `UiState` (local composer, scroll, overlays, cache) shared by standalone mode, `attach`, and static `SCREEN` rendering.

use crate::input::Input;
use crate::items::{Detail, Item, Notice, Status, Tool};
use crate::markdown;
use crate::proto::{Action, ApplyOutcome, Phase, SessionState, SCREEN_MAGIC};
use crate::text::{indent, line_width, plain, span, to_ansi, truncate, truncate_str, width, wrap, Line};
use crate::theme::*;
use crossterm::event::{Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};
use std::time::{Duration, Instant};

/// Prose is drawn at most this wide, margin included: about 45 Hangul syllables (hangul-reading).
const PROSE: usize = 96;
/// Where text starts on every row that has a lead mark ("› ", "● "): the input, replies and the footer line up.
const LEAD: usize = 2;

pub struct Frame {
    pub rows: Vec<String>,
    pub caret: Option<(u16, u16)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuKind {
    Slash,
    Model,
    Mode,
    Thinking,
}

pub enum Overlay {
    None,
    /// Displays `state.permissions.front()` with a client-local cursor.
    Permission { selected: usize },
    /// entries: (label, description, current); values: what choosing each entry sends.
    Menu { kind: MenuKind, title: Option<String>, entries: Vec<(String, String, bool)>, values: Vec<String>, selected: usize },
    /// Protocol mismatch with `serve`: wait for restart key or exit.
    ProtoMismatch { server: u32 },
}

struct Cached {
    width: usize,
    details: bool,
    lines: Vec<Line>,
}

/// Command emitted by `UiState::on_term` for the host (either local `Engine` or remote `serve` socket).
pub enum UiCommand {
    None,
    Action(Action),
    /// User asked to quit the session (Ctrl-D, Ctrl-C x2, /exit, /quit).
    Quit,
    /// User confirmed restarting the session after `proto_mismatch`.
    RestartMismatch,
    /// User cancelled out of `proto_mismatch` without restarting.
    LeaveMismatch,
    /// Terminal background changed via OSC 11; attach sends RESIZE_V with new bg.
    ThemeChanged(Rgb),
    /// Terminal resized; attach sends RESIZE_V.
    Resized(u16, u16),
}

pub struct UiState {
    pub input: Input,
    cache: Vec<Option<Cached>>,
    pub scroll: usize,
    pub details: bool,
    pub tick: usize,
    pub flash: Option<String>,
    flash_until: Option<Instant>,
    pub overlay: Overlay,
    pub send_now: bool,
    pub turn_started: Option<Instant>,
    last_esc: Option<Instant>,
    last_ctrl_c: Option<Instant>,
    slash_dismissed: bool,
    /// An OSC 11 answer arriving as keys (ESC ] … BEL): when it started and what came so far.
    osc: Option<(Instant, String)>,
    pub dirty: bool,
    pub redraw_all: bool,
}

impl UiState {
    pub fn new(send_now: bool) -> UiState {
        UiState {
            input: Input::default(),
            cache: Vec::new(),
            scroll: 0,
            details: false,
            tick: 0,
            flash: None,
            flash_until: None,
            overlay: Overlay::None,
            send_now,
            turn_started: None,
            last_esc: None,
            last_ctrl_c: None,
            slash_dismissed: false,
            osc: None,
            dirty: true,
            redraw_all: false,
        }
    }

    /// Synchronize local UI timers/overlays/cache right after loading a full `SessionState` snapshot.
    pub fn sync_from(&mut self, state: &SessionState) {
        self.cache.clear();
        self.cache.resize_with(state.items.len(), || None);
        self.turn_started = state.turn_elapsed_ms.map(|ms| Instant::now() - Duration::from_millis(ms));
        self.sync_permission_overlay(state);
        self.dirty = true;
    }

    pub fn apply_outcome(&mut self, state: &SessionState, out: ApplyOutcome) {
        if let Some(server) = out.proto_mismatch {
            self.overlay = Overlay::ProtoMismatch { server };
            self.dirty = true;
            return;
        }
        if out.pushed {
            self.cache.resize_with(state.items.len(), || None);
        }
        for i in out.touched {
            if let Some(c) = self.cache.get_mut(i) {
                *c = None;
            }
        }
        if let Some(ms) = out.turn_started {
            self.turn_started = Some(Instant::now() - Duration::from_millis(ms));
        }
        if out.turn_ended {
            self.turn_started = None;
        }
        if out.scroll_to_bottom {
            self.scroll = 0;
        }
        if out.permissions_changed {
            self.sync_permission_overlay(state);
        }
        if let Some((text, secs)) = out.flash {
            self.set_flash(text, secs);
        }
        self.dirty = true;
    }

    pub fn sync_permission_overlay(&mut self, state: &SessionState) {
        if matches!(self.overlay, Overlay::ProtoMismatch { .. }) {
            return;
        }
        if let Some(perm) = state.permissions.front() {
            match &mut self.overlay {
                Overlay::Permission { selected } => {
                    *selected = (*selected).min(perm.options.len().saturating_sub(1));
                }
                _ => {
                    self.overlay = Overlay::Permission { selected: 0 };
                }
            }
        } else if matches!(self.overlay, Overlay::Permission { .. }) {
            self.overlay = Overlay::None;
        }
    }

    pub fn set_flash(&mut self, text: impl Into<String>, secs: u64) {
        self.flash = Some(text.into());
        self.flash_until = Some(Instant::now() + Duration::from_secs(secs));
        self.dirty = true;
    }

    pub fn tick(&mut self, state: &SessionState) {
        self.tick += 1;
        if self.turn_started.is_some() || matches!(state.phase, Phase::Starting | Phase::Loading) {
            self.dirty = true;
        }
        if let Some(t) = self.flash_until {
            if Instant::now() >= t {
                self.flash = None;
                self.flash_until = None;
                self.dirty = true;
            }
        }
    }

    pub fn cached_lines(&mut self, i: usize, state: &SessionState, w: usize) -> Vec<Line> {
        if let Some(Some(c)) = self.cache.get(i) {
            if c.width == w && c.details == self.details {
                return c.lines.clone();
            }
        }
        let lines = item_lines(&state.items[i], state, self.details, w);
        if self.cache.len() <= i {
            self.cache.resize_with(i + 1, || None);
        }
        self.cache[i] = Some(Cached { width: w, details: self.details, lines: lines.clone() });
        lines
    }

    fn restyle(&mut self) {
        for c in self.cache.iter_mut() {
            *c = None;
        }
        self.redraw_all = true;
        self.dirty = true;
    }

    /// Take the terminal's answer to a background question out of the key stream.
    fn osc_key(&mut self, k: &KeyEvent) -> (bool, Option<Rgb>) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        if let Some((since, buf)) = &mut self.osc {
            if since.elapsed() > Duration::from_millis(800) || buf.len() > 80 {
                self.osc = None;
                return (false, None);
            }
            match k.code {
                KeyCode::Char('g') if ctrl => {}
                KeyCode::Char('\\') if alt => {}
                KeyCode::Char(c) if !ctrl && !alt => {
                    buf.push(c);
                    return (true, None);
                }
                _ => {
                    self.osc = None;
                    return (false, None);
                }
            }
            let answer = self.osc.take().map(|(_, b)| b).unwrap_or_default();
            if let Some(bg) = crate::theme::parse_osc11(&answer) {
                if bg != crate::theme::background() {
                    crate::theme::set_background(bg);
                    self.restyle();
                    return (true, Some(bg));
                }
            }
            return (true, None);
        }
        if k.code == KeyCode::Char(']') && alt {
            self.osc = Some((Instant::now(), String::new()));
            return (true, None);
        }
        (false, None)
    }

    pub fn on_term(&mut self, ev: TermEvent, state: &SessionState) -> UiCommand {
        match ev {
            TermEvent::Key(k) if k.kind != KeyEventKind::Release => {
                let (consumed, changed_bg) = self.osc_key(&k);
                if consumed {
                    return changed_bg.map(UiCommand::ThemeChanged).unwrap_or(UiCommand::None);
                }
                self.on_key(k, state)
            }
            TermEvent::FocusGained => {
                crate::term::ask_background();
                UiCommand::None
            }
            TermEvent::Paste(s) => {
                if matches!(self.overlay, Overlay::None | Overlay::Menu { kind: MenuKind::Slash, .. }) {
                    self.input.insert(&s.replace("\r\n", "\n"));
                    self.refresh_slash(state);
                }
                UiCommand::None
            }
            TermEvent::Mouse(m) => {
                match m.kind {
                    MouseEventKind::ScrollUp => {
                        self.scroll += 3;
                        self.dirty = true;
                    }
                    MouseEventKind::ScrollDown => {
                        self.scroll = self.scroll.saturating_sub(3);
                        self.dirty = true;
                    }
                    _ => {}
                }
                UiCommand::None
            }
            TermEvent::Resize(w, h) => {
                self.redraw_all = true;
                self.dirty = true;
                UiCommand::Resized(w, h)
            }
            _ => UiCommand::None,
        }
    }

    fn on_key(&mut self, k: KeyEvent, state: &SessionState) -> UiCommand {
        self.dirty = true;
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        if let Overlay::ProtoMismatch { .. } = self.overlay {
            return match k.code {
                KeyCode::Enter | KeyCode::Char('r') | KeyCode::Char('R') if !ctrl => UiCommand::RestartMismatch,
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') => UiCommand::LeaveMismatch,
                KeyCode::Char('c') | KeyCode::Char('d') if ctrl => UiCommand::LeaveMismatch,
                _ => UiCommand::None,
            };
        }
        if ctrl && k.code == KeyCode::Char('l') {
            self.redraw_all = true;
            return UiCommand::None;
        }
        if ctrl && k.code == KeyCode::Char('o') {
            self.details = !self.details;
            return UiCommand::None;
        }
        if let Overlay::Permission { selected } = &mut self.overlay {
            if let Some(perm) = state.permissions.front() {
                let n = perm.options.len();
                match k.code {
                    KeyCode::Up | KeyCode::Char('k') => *selected = selected.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') if !ctrl => *selected = (*selected + 1).min(n.saturating_sub(1)),
                    KeyCode::Enter => {
                        let opt = perm.options.get(*selected).map(|(id, _)| id.clone());
                        return UiCommand::Action(Action::AnswerPermission { id: perm.id.clone(), option_id: opt });
                    }
                    KeyCode::Char(c) if c.is_ascii_digit() && !ctrl => {
                        let d = c.to_digit(10).unwrap() as usize;
                        if d >= 1 && d <= n {
                            let opt = perm.options.get(d - 1).map(|(id, _)| id.clone());
                            return UiCommand::Action(Action::AnswerPermission { id: perm.id.clone(), option_id: opt });
                        }
                    }
                    KeyCode::Esc => {
                        let reject = perm
                            .kinds
                            .iter()
                            .position(|k| k == "reject_once")
                            .and_then(|idx| perm.options.get(idx))
                            .map(|(id, _)| id.clone());
                        return UiCommand::Action(Action::AnswerPermission { id: perm.id.clone(), option_id: reject });
                    }
                    KeyCode::Char('c') if ctrl => return UiCommand::Action(Action::Cancel),
                    _ => {}
                }
                return UiCommand::None;
            } else {
                self.overlay = Overlay::None;
            }
        }
        if let Overlay::Menu { kind, entries, values, selected, .. } = &mut self.overlay {
            let kind = *kind;
            let n = entries.len();
            match k.code {
                KeyCode::Up => {
                    *selected = if *selected == 0 { n.saturating_sub(1) } else { *selected - 1 };
                    return UiCommand::None;
                }
                KeyCode::Down => {
                    *selected = (*selected + 1) % n.max(1);
                    return UiCommand::None;
                }
                KeyCode::Tab if kind == MenuKind::Slash => {
                    if let Some(v) = values.get(*selected).cloned() {
                        self.input.set(&format!("/{v} "));
                    }
                    self.overlay = Overlay::None;
                    return UiCommand::None;
                }
                KeyCode::Enter if !shift && !alt => {
                    let v = values.get(*selected).cloned();
                    self.overlay = Overlay::None;
                    if let Some(v) = v {
                        if kind == MenuKind::Slash {
                            self.input.clear();
                            return self.submit(format!("/{v}"), self.send_now, state);
                        } else {
                            return self.choose(kind, v);
                        }
                    }
                    return UiCommand::None;
                }
                KeyCode::Esc => {
                    self.overlay = Overlay::None;
                    if kind == MenuKind::Slash {
                        self.slash_dismissed = true;
                    }
                    return UiCommand::None;
                }
                _ if kind != MenuKind::Slash => {
                    if ctrl && k.code == KeyCode::Char('c') {
                        self.overlay = Overlay::None;
                    }
                    return UiCommand::None;
                }
                _ => {}
            }
        }
        let mut cmd = UiCommand::None;
        match k.code {
            KeyCode::Enter if shift || alt => self.input.insert("\n"),
            KeyCode::Char('m') if alt && !ctrl => {
                let text = self.input.text();
                if !text.trim().is_empty() {
                    let t = self.input.take();
                    let now = !self.send_now;
                    cmd = self.submit(t, now, state);
                }
            }
            KeyCode::Char('j') if ctrl => self.input.insert("\n"),
            KeyCode::Enter => {
                let text = self.input.text();
                if text.ends_with('\\') {
                    self.input.backspace();
                    self.input.insert("\n");
                } else if !text.trim().is_empty() {
                    let t = self.input.take();
                    cmd = self.submit(t, self.send_now, state);
                }
            }
            KeyCode::Esc => {
                if self.turn_started.is_some() {
                    cmd = UiCommand::Action(Action::Cancel);
                } else if !self.input.is_empty() {
                    if self.last_esc.map_or(false, |t| t.elapsed() < Duration::from_millis(800)) {
                        self.input.clear();
                        self.last_esc = None;
                    } else {
                        self.last_esc = Some(Instant::now());
                        self.set_flash("esc again to clear", 1);
                    }
                } else if !state.queued.is_empty() {
                    cmd = UiCommand::Action(Action::ClearQueue);
                }
            }
            KeyCode::Char('c') if ctrl => {
                if !self.input.is_empty() {
                    self.input.clear();
                } else if self.turn_started.is_some() {
                    cmd = UiCommand::Action(Action::Cancel);
                } else if self.last_ctrl_c.map_or(false, |t| t.elapsed() < Duration::from_millis(1500)) {
                    cmd = UiCommand::Quit;
                } else {
                    self.last_ctrl_c = Some(Instant::now());
                    self.set_flash("ctrl+c again to leave", 2);
                }
            }
            KeyCode::Char('d') if ctrl => {
                if self.input.is_empty() {
                    cmd = UiCommand::Quit;
                } else {
                    self.input.delete();
                }
            }
            KeyCode::BackTab => {
                if state.phase == Phase::Ready && !state.modes.is_empty() {
                    let cur = state.mode_id.clone().unwrap_or_default();
                    let i = state.modes.iter().position(|(m, _, _)| *m == cur).map(|i| (i + 1) % state.modes.len()).unwrap_or(0);
                    let next = state.modes[i].0.clone();
                    cmd = UiCommand::Action(Action::SetMode { mode_id: next });
                }
            }
            KeyCode::PageUp => self.scroll += 10,
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(10),
            KeyCode::End if ctrl || self.scroll > 0 => self.scroll = 0,
            KeyCode::Home if ctrl => self.scroll = usize::MAX / 2,
            KeyCode::Up => {
                if !self.input.up() {
                    self.input.history_prev();
                }
            }
            KeyCode::Down => {
                if !self.input.down() {
                    self.input.history_next();
                }
            }
            KeyCode::Left if ctrl || alt => self.input.word_left(),
            KeyCode::Right if ctrl || alt => self.input.word_right(),
            KeyCode::Char('b') if alt => self.input.word_left(),
            KeyCode::Char('f') if alt => self.input.word_right(),
            KeyCode::Left => self.input.left(),
            KeyCode::Right => self.input.right(),
            KeyCode::Home => self.input.home(),
            KeyCode::End => self.input.end(),
            KeyCode::Char('a') if ctrl => self.input.home(),
            KeyCode::Char('e') if ctrl => self.input.end(),
            KeyCode::Char('b') if ctrl => self.input.left(),
            KeyCode::Char('f') if ctrl => self.input.right(),
            KeyCode::Backspace if ctrl || alt => self.input.delete_word(),
            KeyCode::Char('w') if ctrl => self.input.delete_word(),
            KeyCode::Char('h') if ctrl => self.input.backspace(),
            KeyCode::Backspace => self.input.backspace(),
            KeyCode::Delete => self.input.delete(),
            KeyCode::Char('u') if ctrl => self.input.kill_to_start(),
            KeyCode::Char('k') if ctrl => self.input.kill_to_end(),
            KeyCode::Tab => {}
            KeyCode::Char(c) if !ctrl => self.input.insert(&c.to_string()),
            _ => {}
        }
        self.refresh_slash(state);
        cmd
    }

    fn submit(&mut self, text: String, steer: bool, state: &SessionState) -> UiCommand {
        let t = text.trim();
        if t.is_empty() {
            return UiCommand::None;
        }
        if let Some(cmd) = t.strip_prefix('/') {
            let word = cmd.split_whitespace().next().unwrap_or("");
            match word {
                "quit" | "exit" => return UiCommand::Quit,
                "model" => {
                    self.open_menu(MenuKind::Model, state);
                    return UiCommand::None;
                }
                "mode" => {
                    self.open_menu(MenuKind::Mode, state);
                    return UiCommand::None;
                }
                "thinking" => {
                    self.open_menu(MenuKind::Thinking, state);
                    return UiCommand::None;
                }
                "details" => {
                    self.details = !self.details;
                    self.dirty = true;
                    return UiCommand::None;
                }
                _ => {}
            }
        }
        if state.phase == Phase::Closed {
            self.set_flash("agy is not running", 3);
            return UiCommand::None;
        }
        UiCommand::Action(Action::Prompt { text, steer })
    }

    fn open_menu(&mut self, kind: MenuKind, state: &SessionState) {
        let (title, entries, values, current): (&str, Vec<(String, String, bool)>, Vec<String>, usize) = match kind {
            MenuKind::Model => {
                let cur = state.model_id.clone().unwrap_or_default();
                let e = state.models.iter().map(|(id, n)| (n.clone(), id.clone(), *id == cur)).collect();
                let v = state.models.iter().map(|(id, _)| id.clone()).collect();
                ("Model", e, v, state.models.iter().position(|(id, _)| *id == cur).unwrap_or(0))
            }
            MenuKind::Mode => {
                let cur = state.mode_id.clone().unwrap_or_default();
                let e = state.modes.iter().map(|(id, n, d)| (n.clone(), d.clone(), *id == cur)).collect();
                let v = state.modes.iter().map(|(id, _, _)| id.clone()).collect();
                ("Mode", e, v, state.modes.iter().position(|(id, _, _)| *id == cur).unwrap_or(0))
            }
            MenuKind::Thinking => {
                let Some((cur, choices)) = state.thinking.clone() else {
                    return self.set_flash("this agy has no thinking levels", 3);
                };
                let e = choices.iter().map(|(v, n)| (n.clone(), String::new(), *v == cur)).collect();
                let v = choices.iter().map(|(v, _)| v.clone()).collect();
                ("Thinking", e, v, choices.iter().position(|(v, _)| *v == cur).unwrap_or(0))
            }
            MenuKind::Slash => return,
        };
        if entries.is_empty() {
            return self.set_flash(format!("no {} choices yet", title.to_lowercase()), 3);
        }
        self.input.clear();
        self.overlay = Overlay::Menu {
            kind,
            title: Some(format!("{title} · enter to choose, esc to close")),
            entries,
            values,
            selected: current,
        };
        self.dirty = true;
    }

    fn choose(&self, kind: MenuKind, value: String) -> UiCommand {
        match kind {
            MenuKind::Model => UiCommand::Action(Action::SetModel { model_id: value }),
            MenuKind::Mode => UiCommand::Action(Action::SetMode { mode_id: value }),
            MenuKind::Thinking => UiCommand::Action(Action::SetThinking { value }),
            MenuKind::Slash => UiCommand::None,
        }
    }

    fn slash_entries(&self, prefix: &str, state: &SessionState) -> Vec<(String, String)> {
        let local = [
            ("model", "choose the model"),
            ("mode", "choose how agy asks before acting"),
            ("thinking", "choose the thinking level"),
            ("details", "show tool output and thoughts (ctrl+o)"),
            ("quit", "leave agy"),
        ];
        let mut out: Vec<(String, String)> = local.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        for (n, d) in &state.commands {
            if !out.iter().any(|(m, _)| m == n) {
                out.push((n.clone(), d.lines().next().unwrap_or("").to_string()));
            }
        }
        out.into_iter().filter(|(n, _)| n.starts_with(prefix)).collect()
    }

    fn refresh_slash(&mut self, state: &SessionState) {
        let text = self.input.text();
        let word = text.strip_prefix('/').filter(|w| !w.contains(char::is_whitespace));
        let is_slash = matches!(self.overlay, Overlay::Menu { kind: MenuKind::Slash, .. });
        let other_menu = !matches!(self.overlay, Overlay::None) && !is_slash;
        if other_menu {
            return;
        }
        match word {
            Some(w) if !self.slash_dismissed => {
                let list = self.slash_entries(w, state);
                if list.is_empty() {
                    self.overlay = Overlay::None;
                } else {
                    let selected = match &self.overlay {
                        Overlay::Menu { kind: MenuKind::Slash, selected, .. } => (*selected).min(list.len() - 1),
                        _ => 0,
                    };
                    let entries = list.iter().map(|(n, d)| (format!("/{n}"), d.clone(), false)).collect();
                    let values = list.into_iter().map(|(n, _)| n).collect();
                    self.overlay = Overlay::Menu { kind: MenuKind::Slash, title: None, entries, values, selected };
                }
            }
            _ => {
                if is_slash {
                    self.overlay = Overlay::None;
                }
                if word.is_none() {
                    self.slash_dismissed = false;
                }
            }
        }
        self.dirty = true;
    }
}

fn accent() -> Style {
    Style::fg(ACCENT())
}

fn faded() -> Style {
    Style::fg(FADED())
}

/// A row laid on a surface: every span takes its background, and spaces carry it to the right edge.
fn on_surface(line: Line, w: usize, bg: Rgb) -> Line {
    let mut line = truncate(&line, w);
    for s in line.iter_mut() {
        if s.style.bg.is_none() {
            s.style.bg = Some(bg);
        }
    }
    let used = line_width(&line);
    if used < w {
        line.push(span(" ".repeat(w - used), Style::plain().on(bg)));
    }
    line
}

/// Half a row of the surface: the lower half of a cell above it, the upper half below, so the surface pads its text
/// by half a line on each side (libghostty, under sm and Fine, draws block elements edge to edge).
fn half_pad(w: usize, bg: Rgb, above: bool) -> Line {
    vec![span(if above { "▄" } else { "▀" }.repeat(w), Style::fg(bg))]
}

/// Lines of one item (tool runs are grouped by the caller).
pub fn item_lines(item: &Item, state: &SessionState, details: bool, w: usize) -> Vec<Line> {
    let content = w.saturating_sub(LEAD).max(10);
    let prose = content.min(PROSE - LEAD);
    match item {
        Item::Banner => {
            let mut first = vec![span("agy", accent().bold())];
            if let Some(name) = &state.name {
                first.push(span(format!("  {name}"), Style::fg(SECONDARY())));
            }
            let mut second = state.cwd_label.clone();
            if let Some(sid) = &state.sid {
                second.push_str(&format!("  ·  {sid}"));
            }
            vec![first, vec![span(truncate_str(&second, w.saturating_sub(1)), faded())]]
        }
        Item::User { text } => {
            let lines = wrap(&[plain(text.clone())], prose, true);
            indent(lines, vec![plain("› ")], vec![plain("  ")])
        }
        Item::Peer { from, text } => {
            let mut out = vec![vec![span("◆ ", accent()), span(from.clone(), accent().bold())]];
            let lines = wrap(&[plain(text.clone())], prose, true);
            out.extend(indent(lines, vec![plain("  ")], vec![plain("  ")]));
            out
        }
        Item::Assistant { text } => {
            let lines = markdown::render(text, prose, content);
            indent(lines, vec![span("● ", accent())], vec![plain("  ")])
        }
        Item::Thought { text } => {
            let st = Style::fg(SECONDARY()).italic();
            let lines = wrap(&[span(text.trim().to_string(), st)], prose, false);
            indent(lines, vec![span("· ", faded())], vec![plain("  ")])
        }
        Item::Tool(t) => {
            let mut out = vec![tool_row(std::slice::from_ref(t), content)];
            if details {
                out.extend(detail_lines(t, content));
            }
            out
        }
        Item::Note { kind, text } => {
            let st = match kind {
                Notice::Info => Style::fg(SECONDARY()),
                Notice::Error => Style::fg(ERROR()),
            };
            let lines = wrap(&[span(text.clone(), st)], prose.saturating_sub(2), false);
            indent(lines, vec![span("  ⎿ ", faded())], vec![plain("    ")])
        }
    }
}

/// `● verb | subject - meta` for a run of calls with one verb: the dot alone carries the state.
fn tool_row(run: &[Tool], content: usize) -> Line {
    let running = run.iter().any(|t| t.status == Status::Running);
    let failed = run.iter().any(|t| t.status == Status::Failed);
    let dot = if running {
        RUNNING_DOT()
    } else if failed {
        FAILED_DOT()
    } else {
        DONE_DOT()
    };
    let ink = if running { Style::fg(RUNNING_TEXT()) } else { faded() };
    let first = &run[0];
    let sep = if running { " : " } else { " | " };
    let mut text = if first.subject.is_empty() { first.verb.clone() } else { format!("{}{}{}", first.verb, sep, first.subject) };
    if !first.meta.is_empty() {
        text.push_str(&format!(" - {}", first.meta));
    }
    if run.len() > 1 {
        text.push_str(&format!("  ⎿ {} more", run.len() - 1));
    }
    let mut row = vec![span("● ", Style::fg(dot))];
    row.push(span(truncate_str(&text, content), if failed && !running { Style::fg(FAILED_DOT()) } else { ink }));
    row
}

fn detail_lines(t: &Tool, content: usize) -> Vec<Line> {
    let mut out = Vec::new();
    let room = content.saturating_sub(4);
    let gutter = || vec![plain("    ")];
    for d in &t.detail {
        match d {
            Detail::Text { text } => {
                let lines: Vec<&str> = text.lines().collect();
                for l in lines.iter().take(24) {
                    let mut row = gutter();
                    row.push(span(truncate_str(l, room), faded()));
                    out.push(row);
                }
                if lines.len() > 24 {
                    out.push(vec![plain("    "), span(format!("… {} more lines", lines.len() - 24), faded())]);
                }
            }
            Detail::Diff { path, old, new } => {
                if !path.is_empty() && !path.ends_with(t.subject.as_str()) {
                    out.push(vec![plain("    "), span(truncate_str(path, room), faded())]);
                }
                let diff = similar::TextDiff::from_lines(old.as_str(), new.as_str());
                let mut shown = 0;
                for group in diff.grouped_ops(2) {
                    for op in group {
                        for ch in diff.iter_changes(&op) {
                            if shown >= 40 {
                                continue;
                            }
                            let (mark, st) = match ch.tag() {
                                similar::ChangeTag::Insert => ("+ ", Style::fg(DIFF_ADD())),
                                similar::ChangeTag::Delete => ("- ", Style::fg(DIFF_DEL())),
                                similar::ChangeTag::Equal => ("  ", faded()),
                            };
                            let text = crate::text::sanitize(ch.value().trim_end_matches('\n'));
                            let mut row = gutter();
                            row.push(span(truncate_str(&format!("{mark}{text}"), room), st));
                            out.push(row);
                            shown += 1;
                        }
                    }
                }
            }
        }
    }
    out
}

/// The whole transcript at this width: items with blank lines between blocks, consecutive tool calls of one verb
/// folded into one row unless details are on.
pub fn transcript(state: &SessionState, ui: &mut UiState, w: usize) -> Vec<Line> {
    let mut out: Vec<Line> = Vec::new();
    let mut i = 0;
    let mut prev_tool = false;
    let n = state.items.len();
    while i < n {
        if matches!(state.items[i], Item::Thought { .. }) && !ui.details {
            i += 1;
            continue;
        }
        if let Item::Tool(t) = &state.items[i] {
            let mut run = vec![t.clone()];
            let mut j = i + 1;
            if !ui.details && t.status != Status::Failed {
                while j < n {
                    match &state.items[j] {
                        Item::Tool(u) if u.verb == t.verb && u.status != Status::Failed => {
                            run.push(u.clone());
                            j += 1;
                        }
                        Item::Thought { .. } => j += 1,
                        _ => break,
                    }
                }
            }
            if !prev_tool && !out.is_empty() {
                out.push(Vec::new());
            }
            if ui.details {
                out.extend(ui.cached_lines(i, state, w));
            } else {
                out.push(tool_row(&run, w.saturating_sub(LEAD).max(10)));
            }
            prev_tool = true;
            i = if ui.details { i + 1 } else { j };
            continue;
        }
        if !out.is_empty() {
            out.push(Vec::new());
        }
        out.extend(ui.cached_lines(i, state, w));
        prev_tool = false;
        i += 1;
    }
    out
}

fn fmt_elapsed(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m {:02}s", s / 60, s % 60),
        s => format!("{}h {}m", s / 3600, (s % 3600) / 60),
    }
}

fn fmt_tokens(n: u64) -> String {
    match n {
        n if n >= 1_000_000 => format!("{}M", (n as f64 / 1_000_000.0 * 10.0).round() / 10.0),
        n if n >= 1000 => format!("{}k", n / 1000),
        n => n.to_string(),
    }
}

/// The working mark: a small star turning through its shapes (SEOL kept this one over a breathing dot, 12/08).
const SPINNER: [&str; 6] = ["·", "✢", "✳", "✶", "✻", "✽"];

/// Rows under the transcript, and where the caret sits among them.
fn bottom(state: &SessionState, ui: &UiState, w: usize) -> (Vec<Line>, Option<(usize, usize)>) {
    let inner = w.saturating_sub(1).max(10);
    let mut rows: Vec<Line> = Vec::new();
    let working = ui.turn_started.is_some();
    if working && !state.plan.is_empty() {
        for (k, step) in state.plan.iter().enumerate().take(10) {
            let (mark, st) = match step.status.as_str() {
                "done" | "completed" => ("☒ ", faded()),
                "in_progress" => ("☐ ", Style::plain().bold()),
                _ => ("☐ ", Style::fg(SECONDARY())),
            };
            let lead = if k == 0 { "  ⎿ " } else { "    " };
            let mut st2 = st;
            st2.strike = mark == "☒ ";
            rows.push(vec![span(lead, faded()), span(mark, st), span(truncate_str(&step.title, inner.saturating_sub(6)), st2)]);
        }
    }
    let status = match (&state.phase, ui.turn_started) {
        (Phase::Starting, _) => Some(("Starting agy".to_string(), None)),
        (Phase::Loading, _) => Some(("Loading the conversation".to_string(), None)),
        (Phase::Ready, Some(started)) => Some(("Working".to_string(), Some(started.elapsed().as_secs()))),
        _ => None,
    };
    if let Some((label, secs)) = status {
        let tail = match secs {
            Some(s) => format!("  {} · esc to interrupt", fmt_elapsed(s)),
            None => String::new(),
        };
        let room = inner.saturating_sub(LEAD + width(&tail)).max(10);
        let label = truncate_str(&label, room);
        let glyph = SPINNER[(ui.tick / 2) % SPINNER.len()];
        rows.push(vec![span(format!("{glyph} "), accent()), span(label, Style::fg(RUNNING_TEXT())), span(tail, faded())]);
    }
    for q in state.queued.iter().take(3) {
        rows.push(vec![span("  ↳ ", faded()), span(truncate_str(&q.replace('\n', " "), inner.saturating_sub(4)), faded())]);
    }
    if state.queued.len() > 3 {
        rows.push(vec![span(format!("  ↳ {} more queued", state.queued.len() - 3), faded())]);
    }
    if let Some(n) = &ui.flash {
        rows.push(vec![span(format!("  {}", truncate_str(n, inner.saturating_sub(LEAD))), Style::fg(SECONDARY()))]);
    }
    let bg = SURFACE();
    if let Overlay::ProtoMismatch { server } = ui.overlay {
        rows.push(half_pad(w, bg, true));
        rows.push(on_surface(
            vec![
                plain("  "),
                span(
                    format!("agy-tui protocol mismatch (server v{server}, client v{})", crate::proto::PROTO_VERSION),
                    Style::fg(ERROR()).bold(),
                ),
            ],
            w,
            bg,
        ));
        rows.push(on_surface(
            vec![plain("  "), span("press enter or r to restart this session · esc to leave", Style::fg(SECONDARY()))],
            w,
            bg,
        ));
        rows.push(half_pad(w, bg, false));
        return (rows, None);
    }
    if let Overlay::Permission { selected } = ui.overlay {
        if let Some(perm) = state.permissions.front() {
            rows.push(half_pad(w, bg, true));
            rows.push(on_surface(
                vec![plain("  "), span("agy wants to ", Style::plain().bold()), span(truncate_str(&perm.title, inner.saturating_sub(16)), accent())],
                w,
                bg,
            ));
            rows.push(on_surface(Vec::new(), w, bg));
            for (k, (_, name)) in perm.options.iter().enumerate() {
                let sel = k == selected;
                let st = if sel { accent().bold() } else { Style::plain() };
                let line = vec![plain("  "), span(format!("{}  ", k + 1), faded()), span(name.clone(), st)];
                rows.push(on_surface(line, w, if sel { SURFACE_STRONG() } else { bg }));
            }
            rows.push(half_pad(w, bg, false));
            rows.push(vec![span("  enter to choose · esc to reject", faded())]);
            return (rows, None);
        }
    }
    // The prompt surface: half a row of padding above and below, the caret where the IME composes.
    rows.push(half_pad(w, bg, true));
    let room = w.saturating_sub(LEAD + 1).max(4);
    let (lines, (cr, cc)) = ui.input.layout(room);
    let visible = 8usize;
    let start = if lines.len() > visible { (cr + 1).saturating_sub(visible).min(lines.len() - visible) } else { 0 };
    let first = rows.len();
    if ui.input.is_empty() {
        let hint = match (working, ui.send_now) {
            (true, true) => "add to this turn  ·  alt+m to queue",
            (true, false) => "queue a follow-up  ·  alt+m to send now",
            _ => "message agy  ·  / for commands",
        };
        rows.push(on_surface(vec![span("› ", accent().bold()), span(truncate_str(hint, room), faded())], w, bg));
    } else {
        for (k, l) in lines.iter().enumerate().skip(start).take(visible) {
            let lead = if k == 0 { span("› ", accent().bold()) } else { plain("  ") };
            rows.push(on_surface(vec![lead, plain(l.clone())], w, bg));
        }
    }
    let caret = Some((first + cr - start, LEAD + cc));
    rows.push(half_pad(w, bg, false));
    match &ui.overlay {
        Overlay::Menu { title, entries, selected, .. } => {
            if let Some(t) = title {
                rows.push(vec![span(format!("  {t}"), Style::fg(SECONDARY()))]);
            }
            let first = selected.saturating_sub(7);
            for (k, (label, desc, current)) in entries.iter().enumerate().skip(first).take(8) {
                let sel = k == *selected;
                let st = if sel { accent().bold() } else { Style::plain() };
                let mut row = vec![plain("  "), span(if *current { "✓ " } else { "  " }, accent()), span(label.clone(), st)];
                let used = LEAD + 2 + width(label);
                if !desc.is_empty() && used + 4 < inner {
                    row.push(span(format!("  {}", truncate_str(desc, inner - used - 2)), faded()));
                }
                rows.push(if sel { on_surface(row, w, SURFACE_STRONG()) } else { row });
            }
        }
        _ => rows.push(footer(state, ui.details, inner)),
    }
    (rows, caret)
}

fn footer(state: &SessionState, details: bool, inner: usize) -> Line {
    let mut left = vec![state.model_label()];
    if let Some(m) = state.mode_label() {
        left.push(m);
    }
    if details {
        left.push("details (ctrl+o)".into());
    }
    let left = format!("  {}", left.join("  ·  "));
    let mut right = Vec::new();
    if let Some((used, size)) = state.usage {
        right.push(format!("{} / {}", fmt_tokens(used), fmt_tokens(size)));
    }
    if let Some((secs, clock)) = &state.last_turn {
        right.push(format!("{} · {}", fmt_elapsed(*secs), clock));
    }
    let right = right.join("  ·  ");
    let room = inner.saturating_sub(width(&right) + 1);
    let left = truncate_str(&left, room);
    let gap = inner.saturating_sub(width(&left) + width(&right));
    vec![span(left, faded()), plain(" ".repeat(gap)), span(right, faded())]
}

pub fn frame(state: &SessionState, ui: &mut UiState, w: usize, h: usize) -> Frame {
    let (mut low, caret) = bottom(state, ui, w);
    let max_low = h.saturating_sub(4).max(1);
    let mut cut_top = 0;
    if low.len() > max_low {
        cut_top = low.len() - max_low;
        low.drain(..cut_top);
    }
    // One quiet line between what agy said and where you answer.
    let gap = 1;
    let area = h.saturating_sub(low.len() + gap);
    let lines = transcript(state, ui, w);
    let total = lines.len();
    ui.scroll = ui.scroll.min(total.saturating_sub(area));
    let end = total - ui.scroll;
    let start = end.saturating_sub(area);
    let mut rows: Vec<Line> = lines[start..end].to_vec();
    if ui.scroll > 0 && !rows.is_empty() {
        let last = rows.len() - 1;
        rows[last] = vec![span(format!("  ↓ {} more lines · end returns to the bottom", ui.scroll), Style::fg(SECONDARY()))];
    }
    while rows.len() < area + gap {
        rows.push(Vec::new());
    }
    let caret = caret.and_then(|(r, c)| {
        let r = r.checked_sub(cut_top)?;
        Some(((area + gap + r) as u16, c as u16))
    });
    rows.extend(low);
    let rows = rows.into_iter().map(|l| if line_width(&l) > w { to_ansi(&truncate(&l, w)) } else { to_ansi(&l) }).collect();
    Frame { rows, caret }
}

/// Static ANSI frame for `SCREEN` (frame 14) and `.screen` (PHSC v1).
/// Rows are joined with `\r\n` (no trailing `\r\n` on the last row) inside synchronized output so
/// both libghostty playback and `sm_session.py:screen_lines()` (CSI-strip-only) work cleanly.
pub fn render_static_screen(state: &SessionState, cols: u16, rows: u16, bg: Rgb) -> Vec<u8> {
    set_background(bg);
    let w = (cols as usize).max(20);
    let h = (rows as usize).max(6);
    let mut ui = UiState::new(true);
    ui.sync_from(state);
    let f = frame(state, &mut ui, w, h);
    let mut out = String::with_capacity(4096);
    out.push_str("\x1b[?2026h\x1b[H\x1b[2J");
    for (i, row) in f.rows.iter().enumerate() {
        if i > 0 {
            out.push_str("\r\n");
        }
        out.push_str(row);
        out.push_str("\x1b[0m");
    }
    out.push_str("\x1b[?25l\x1b[?2026l");
    out.into_bytes()
}

/// Frozen `.screen` file payload in `peer-hold`'s PHSC v1 format (`PHSC\x01` + cols u16 BE + rows u16 BE + ANSI).
pub fn render_phsc_screen(state: &SessionState, cols: u16, rows: u16, bg: Rgb) -> Vec<u8> {
    let ansi = render_static_screen(state, cols, rows, bg);
    let mut saved = Vec::with_capacity(9 + ansi.len());
    saved.extend_from_slice(SCREEN_MAGIC);
    saved.extend_from_slice(&cols.to_be_bytes());
    saved.extend_from_slice(&rows.to_be_bytes());
    saved.extend_from_slice(&ansi);
    saved
}
