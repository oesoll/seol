//! Wire protocol and canonical session state shared by `agy-tui serve`, `agy-tui attach`, and standalone mode.
//!
//! Uses peer-hold binary framing: `[type: u8][len: u32 BE][payload]`.

use crate::items::{Item, Notice, Status, Step};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;

pub const PROTO_VERSION: u32 = 1;
pub const SCREEN_MAGIC: &[u8] = b"PHSC\x01";

// Kept from peer-hold:
pub const T_HELLO: u8 = 1;
pub const T_INPUT: u8 = 2;
pub const T_RESIZE: u8 = 3;
pub const T_STATUS: u8 = 4;
pub const T_TAIL: u8 = 5;
pub const T_SCREEN: u8 = 6;
pub const T_OUTPUT: u8 = 10;
pub const T_EXIT: u8 = 11;
pub const T_STATUS_R: u8 = 12;
pub const T_TAIL_R: u8 = 13;
pub const T_SCREEN_R: u8 = 14;

// Native agy-tui protocol:
pub const T_SYNC_HELLO: u8 = 20;
pub const T_SYNC: u8 = 21;
pub const T_EVENT: u8 = 22;
pub const T_ACTION: u8 = 23;
pub const T_RESIZE_V: u8 = 24;

pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

pub fn frame(t: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + payload.len());
    v.push(t);
    v.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    v.extend_from_slice(payload);
    v
}

pub fn json_frame<T: Serialize>(t: u8, value: &T) -> Vec<u8> {
    let payload = serde_json::to_vec(value).unwrap_or_default();
    frame(t, &payload)
}

/// Pop one complete frame from the front of `buf`. Returns `Err(())` if frame exceeds `MAX_FRAME_LEN`.
pub fn take_frame(buf: &mut Vec<u8>) -> Result<Option<(u8, Vec<u8>)>, ()> {
    if buf.len() < 5 {
        return Ok(None);
    }
    let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
    if len > MAX_FRAME_LEN {
        return Err(());
    }
    if buf.len() < 5 + len {
        return Ok(None);
    }
    let t = buf[0];
    let payload = buf[5..5 + len].to_vec();
    buf.drain(..5 + len);
    Ok(Some((t, payload)))
}

pub fn size_payload(cols: u16, rows: u16) -> [u8; 4] {
    let c = cols.to_be_bytes();
    let r = rows.to_be_bytes();
    [c[0], c[1], r[0], r[1]]
}

pub fn read_size(p: &[u8]) -> Option<(u16, u16)> {
    if p.len() < 4 {
        return None;
    }
    let cols = u16::from_be_bytes([p[0], p[1]]);
    let rows = u16::from_be_bytes([p[2], p[3]]);
    (cols > 0 && rows > 0).then_some((cols, rows))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Starting,
    Loading,
    Ready,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Permission {
    pub id: Value,
    pub title: String,
    pub options: Vec<(String, String)>,
    pub kinds: Vec<String>,
}

/// Canonical session state owned by `serve` and mirrored by `attach`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionState {
    pub phase: Phase,
    pub name: Option<String>,
    pub sid: Option<String>,
    pub cwd_label: String,
    pub title: Option<String>,
    pub items: Vec<Item>,
    /// Elapsed milliseconds of the currently running turn, if any.
    pub turn_elapsed_ms: Option<u64>,
    pub queued: VecDeque<String>,
    pub plan: Vec<Step>,
    pub usage: Option<(u64, u64)>,
    pub last_turn: Option<(u64, String)>,
    pub models: Vec<(String, String)>,
    pub model_id: Option<String>,
    pub modes: Vec<(String, String, String)>,
    pub mode_id: Option<String>,
    pub thinking: Option<(String, Vec<(String, String)>)>,
    pub commands: Vec<(String, String)>,
    pub permissions: VecDeque<Permission>,
    pub closed_reason: Option<String>,
}

impl SessionState {
    pub fn new(name: Option<String>, sid: Option<String>, cwd_label: String) -> SessionState {
        SessionState {
            phase: Phase::Starting,
            name,
            sid,
            cwd_label,
            title: None,
            items: vec![Item::Banner],
            turn_elapsed_ms: None,
            queued: VecDeque::new(),
            plan: Vec::new(),
            usage: None,
            last_turn: None,
            models: Vec::new(),
            model_id: None,
            modes: Vec::new(),
            mode_id: None,
            thinking: None,
            commands: Vec::new(),
            permissions: VecDeque::new(),
            closed_reason: None,
        }
    }

    pub fn model_label(&self) -> String {
        match &self.model_id {
            Some(id) => self.models.iter().find(|(m, _)| m == id).map(|(_, n)| n.clone()).unwrap_or_else(|| id.clone()),
            None => "agy".into(),
        }
    }

    pub fn mode_label(&self) -> Option<String> {
        let id = self.mode_id.as_deref()?;
        if id == "default" {
            return None;
        }
        Some(self.modes.iter().find(|(m, _, _)| m == id).map(|(_, n, _)| n.clone()).unwrap_or_else(|| id.to_string()))
    }

    pub fn turn_status_str(&self) -> &'static str {
        if !self.permissions.is_empty() {
            "blocked"
        } else if self.turn_elapsed_ms.is_some() {
            "running"
        } else {
            "idle"
        }
    }

    /// Apply one incremental server event to this state, returning what UI invalidations/side effects it implies.
    pub fn apply_event(&mut self, ev: &Event) -> ApplyOutcome {
        let mut out = ApplyOutcome::default();
        match ev {
            Event::ProtoMismatch { server } => {
                out.proto_mismatch = Some(*server);
            }
            Event::ItemPush { item } => {
                self.items.push(item.clone());
                out.pushed = true;
            }
            Event::ItemAppend { index, text } => {
                if let Some(item) = self.items.get_mut(*index) {
                    match item {
                        Item::Assistant { text: s } | Item::Thought { text: s } => {
                            s.push_str(text);
                            out.touched.push(*index);
                        }
                        _ => {}
                    }
                }
            }
            Event::ItemSet { index, item } => {
                if *index < self.items.len() {
                    self.items[*index] = item.clone();
                    out.touched.push(*index);
                } else if *index == self.items.len() {
                    self.items.push(item.clone());
                    out.pushed = true;
                }
            }
            Event::Meta(m) => {
                if let Some(phase) = m.phase {
                    self.phase = phase;
                }
                if let Some(sid) = &m.sid {
                    self.sid = sid.clone();
                    out.touched.push(0); // Banner shows sid
                }
                if let Some(title) = &m.title {
                    self.title = title.clone();
                }
                if let Some(models) = &m.models {
                    self.models = models.clone();
                }
                if let Some(model_id) = &m.model_id {
                    self.model_id = model_id.clone();
                }
                if let Some(modes) = &m.modes {
                    self.modes = modes.clone();
                }
                if let Some(mode_id) = &m.mode_id {
                    self.mode_id = mode_id.clone();
                }
                if let Some(thinking) = &m.thinking {
                    self.thinking = thinking.clone();
                }
                if let Some(commands) = &m.commands {
                    self.commands = commands.clone();
                }
                if let Some(usage) = &m.usage {
                    self.usage = *usage;
                }
                if let Some(plan) = &m.plan {
                    self.plan = plan.clone();
                }
                if let Some(queued) = &m.queued {
                    self.queued = queued.clone();
                }
                if let Some(last_turn) = &m.last_turn {
                    self.last_turn = last_turn.clone();
                }
                if let Some(closed_reason) = &m.closed_reason {
                    self.closed_reason = closed_reason.clone();
                }
            }
            Event::TurnStart { elapsed_ms } => {
                self.turn_elapsed_ms = Some(*elapsed_ms);
                self.plan.clear();
                out.turn_started = Some(*elapsed_ms);
                out.scroll_to_bottom = true;
            }
            Event::TurnEnd { last_turn } => {
                self.turn_elapsed_ms = None;
                self.last_turn = last_turn.clone();
                for (i, item) in self.items.iter_mut().enumerate() {
                    if let Item::Tool(t) = item {
                        if t.status == Status::Running {
                            t.status = Status::Failed;
                            out.touched.push(i);
                        }
                    }
                }
                out.turn_ended = true;
            }
            Event::PermissionOpen { permission } => {
                self.permissions.push_back(permission.clone());
                out.permissions_changed = true;
            }
            Event::PermissionResolved { id } => {
                if let Some(pos) = self.permissions.iter().position(|p| &p.id == id) {
                    self.permissions.remove(pos);
                    out.permissions_changed = true;
                }
            }
            Event::Flash { text, secs } => {
                out.flash = Some((text.clone(), *secs));
            }
        }
        out
    }
}

#[derive(Default, Debug)]
pub struct ApplyOutcome {
    pub pushed: bool,
    pub touched: Vec<usize>,
    pub turn_started: Option<u64>,
    pub turn_ended: bool,
    pub scroll_to_bottom: bool,
    pub permissions_changed: bool,
    pub flash: Option<(String, u64)>,
    pub proto_mismatch: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<Phase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sid: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<(String, String)>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modes: Option<Vec<(String, String, String)>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode_id: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Option<(String, Vec<(String, String)>)>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commands: Option<Vec<(String, String)>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Option<(u64, u64)>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<Vec<Step>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued: Option<VecDeque<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_turn: Option<Option<(u64, String)>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_reason: Option<Option<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncHello {
    pub proto: u32,
    pub cols: u16,
    pub rows: u16,
    #[serde(default)]
    pub passive: bool,
    #[serde(default)]
    pub bg: Option<[u8; 3]>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResizeV {
    pub cols: u16,
    pub rows: u16,
    #[serde(default)]
    pub bg: Option<[u8; 3]>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncSnapshot {
    pub proto: u32,
    pub state: SessionState,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    ProtoMismatch { server: u32 },
    ItemPush { item: Item },
    ItemAppend { index: usize, text: String },
    ItemSet { index: usize, item: Item },
    Meta(MetaPatch),
    TurnStart { elapsed_ms: u64 },
    TurnEnd { last_turn: Option<(u64, String)> },
    PermissionOpen { permission: Permission },
    PermissionResolved { id: Value },
    Flash { text: String, secs: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Action {
    Prompt { text: String, #[serde(default = "default_true")] steer: bool },
    Cancel,
    SetModel { model_id: String },
    SetMode { mode_id: String },
    SetThinking { value: String },
    AnswerPermission { id: Value, option_id: Option<String> },
    ClearQueue,
    Exit,
}

fn default_true() -> bool {
    true
}

/// Plain-text conversation tail (no ANSI, no banner, no thoughts), capped to the last `max_lines` lines.
pub fn format_tail(state: &SessionState, max_lines: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    for item in &state.items {
        match item {
            Item::Banner | Item::Thought { .. } => {}
            Item::User { text } => {
                if !lines.is_empty() {
                    lines.push(String::new());
                }
                for (i, l) in text.lines().enumerate() {
                    if i == 0 {
                        lines.push(format!("› {l}"));
                    } else {
                        lines.push(format!("  {l}"));
                    }
                }
            }
            Item::Peer { from, text } => {
                if !lines.is_empty() {
                    lines.push(String::new());
                }
                lines.push(format!("◆ {from}"));
                for l in text.lines() {
                    lines.push(format!("  {l}"));
                }
            }
            Item::Assistant { text } => {
                if !lines.is_empty() {
                    lines.push(String::new());
                }
                let trimmed = text.trim();
                for (i, l) in trimmed.lines().enumerate() {
                    if i == 0 {
                        lines.push(format!("● {l}"));
                    } else {
                        lines.push(format!("  {l}"));
                    }
                }
            }
            Item::Tool(t) => {
                let sep = if t.status == Status::Running { " : " } else { " | " };
                let mut row = if t.subject.is_empty() {
                    t.verb.clone()
                } else {
                    format!("{}{}{}", t.verb, sep, t.subject)
                };
                if !t.meta.is_empty() {
                    row.push_str(&format!(" - {}", t.meta));
                }
                if t.status == Status::Failed && !t.meta.contains("exit ") {
                    row.push_str(" (failed)");
                } else if t.status == Status::Running {
                    row.push_str(" (running)");
                }
                lines.push(format!("● {row}"));
            }
            Item::Note { kind, text } => {
                let tag = match kind {
                    Notice::Info => "⎿",
                    Notice::Error => "⚠",
                };
                for l in text.lines() {
                    lines.push(format!("  {tag} {l}"));
                }
            }
        }
    }
    if let Some(perm) = state.permissions.front() {
        lines.push(format!("[blocked: permission requested — {}]", perm.title));
    } else if let Some(ms) = state.turn_elapsed_ms {
        lines.push(format!("[working ({}s)]", ms / 1000));
    } else if state.phase == Phase::Starting {
        lines.push("[starting agy]".into());
    } else if state.phase == Phase::Loading {
        lines.push("[loading conversation]".into());
    }
    while lines.last().map_or(false, |l| l.is_empty()) {
        lines.pop();
    }
    if max_lines == 0 || lines.is_empty() {
        return String::new();
    }
    let start = lines.len().saturating_sub(max_lines);
    let mut out = lines[start..].join("\n");
    out.push('\n');
    out
}

/// First 32 hex chars of SHA-256 (exact match to `peer_core.key`).
pub fn sha256_hex32(input: &str) -> String {
    let digest = sha256(input.as_bytes());
    let mut hex = String::with_capacity(32);
    for b in &digest[..16] {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::items::Tool;
    use serde_json::json;

    #[test]
    fn sha256_matches_python_peer_core_key() {
        // hashlib.sha256(b"agy:4b102ba2-29b9-4335-b2a5-8b67a9eb61bb").hexdigest()[:32]
        assert_eq!(sha256_hex32("abc"), "ba7816bf8f01cfea414140de5dae2223");
        assert_eq!(sha256_hex32(""), "e3b0c44298fc1c149afbf4c8996fb924");
    }

    #[test]
    fn frame_roundtrip() {
        let mut buf = Vec::new();
        buf.extend(frame(T_STATUS, b""));
        buf.extend(frame(T_TAIL, &40u32.to_be_bytes()));
        assert_eq!(take_frame(&mut buf).unwrap(), Some((T_STATUS, vec![])));
        assert_eq!(take_frame(&mut buf).unwrap(), Some((T_TAIL, 40u32.to_be_bytes().to_vec())));
        assert_eq!(take_frame(&mut buf).unwrap(), None);
    }

    #[test]
    fn events_reproduce_live_state() {
        let mut server = SessionState::new(Some("w1".into()), None, "~/proj".into());
        let mut client = server.clone();

        let events = vec![
            Event::Meta(MetaPatch {
                phase: Some(Phase::Ready),
                sid: Some(Some("4b102ba2-29b9-4335-b2a5-8b67a9eb61bb".into())),
                models: Some(vec![("m1".into(), "Model 1".into())]),
                model_id: Some(Some("m1".into())),
                ..Default::default()
            }),
            Event::ItemPush { item: Item::User { text: "hello".into() } },
            Event::TurnStart { elapsed_ms: 0 },
            Event::ItemPush { item: Item::Assistant { text: "hel".into() } },
            Event::ItemAppend { index: 2, text: "lo world".into() },
            Event::ItemPush {
                item: Item::Tool(Tool {
                    verb: "run".into(),
                    subject: "ls".into(),
                    meta: String::new(),
                    status: Status::Running,
                    detail: vec![],
                }),
            },
            Event::ItemSet {
                index: 3,
                item: Item::Tool(Tool {
                    verb: "run".into(),
                    subject: "ls".into(),
                    meta: String::new(),
                    status: Status::Done,
                    detail: vec![],
                }),
            },
            Event::PermissionOpen {
                permission: Permission {
                    id: json!(9),
                    title: "run rm".into(),
                    options: vec![("allow".into(), "Allow".into())],
                    kinds: vec!["allow_once".into()],
                },
            },
            Event::PermissionResolved { id: json!(9) },
            Event::TurnEnd { last_turn: Some((3, "3:05 PM".into())) },
        ];
        for ev in &events {
            // Round-trip through JSON wire format!
            let raw = serde_json::to_vec(ev).unwrap();
            let decoded: Event = serde_json::from_slice(&raw).unwrap();
            server.apply_event(ev);
            client.apply_event(&decoded);
        }
        assert_eq!(client, server);
        assert_eq!(client.items.len(), 4);
        assert_eq!(client.items[2], Item::Assistant { text: "hello world".into() });

        let tail = format_tail(&client, 10);
        assert!(tail.contains("› hello"));
        assert!(tail.contains("● hello world"));
        assert!(tail.contains("● run | ls"));
        assert!(!tail.contains("~/proj")); // no banner
    }
}
