//! Session engine (`Engine`, owned by `serve` and standalone `App`) and standalone `App` wrapper.

use crate::acp::{self, Acp};
use crate::items::{self, Item, Notice, Status, Step, Tool};
use crate::peer::{self, Delivery};
use crate::proto::{Action, Event, MetaPatch, Permission, Phase, SessionState};
use crate::text::sanitize;
use crate::ui::{UiCommand, UiState};
use crossterm::event::Event as TermEvent;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

pub struct Turn {
    pub id: u64,
    pub started: Instant,
    /// Index of the first item added during this turn (after the prompt).
    pub first: usize,
}

enum Pending {
    Initialize,
    New,
    Load,
    StartModel,
    Prompt,
    Model(String),
    Mode(String),
    Thinking(String),
}

pub struct Options {
    pub name: Option<String>,
    pub resume: Option<String>,
    pub model: Option<String>,
    pub prompt: String,
    pub cwd: PathBuf,
    pub peer_socket: PathBuf,
    pub stderr_path: PathBuf,
}

pub struct Engine {
    pub acp: Acp,
    pub opts: Options,
    pub tx: Sender<crate::Ev>,
    pub state: SessionState,
    pub turn: Option<Turn>,
    pending: HashMap<u64, Pending>,
    setup_since: Instant,
    tools: HashMap<String, (usize, Value)>,
    /// The user message being replayed, raw, and its item index.
    replay_user: Option<(usize, String)>,
    endpoint: Option<Sender<(&'static str, Option<String>)>>,
    endpoint_errors: Option<Receiver<String>>,
    /// The model last written to model_file for this conversation.
    stored_model: Option<String>,
    /// Events emitted since last `take_events()`.
    events: Vec<Event>,
    pub fatal: Option<String>,
    pub quit: bool,
}

fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(|x| x.as_str()).unwrap_or("")
}

fn is_uuid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 5
        && [8, 4, 4, 4, 12]
            .iter()
            .zip(&parts)
            .all(|(n, p)| p.len() == *n && p.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()))
}

pub fn clock() -> String {
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        let h = tm.tm_hour;
        let (h12, ampm) = match h {
            0 => (12, "AM"),
            1..=11 => (h, "AM"),
            12 => (12, "PM"),
            _ => (h - 12, "PM"),
        };
        format!("{}:{:02} {}", h12, tm.tm_min, ampm)
    }
}

/// A string setting of the stock CLI (~/.gemini/antigravity-cli/settings.json).
pub fn settings_str(key: &str) -> Option<String> {
    let home = std::env::var_os("HOME")?;
    let raw = std::fs::read_to_string(std::path::Path::new(&home).join(".gemini/antigravity-cli/settings.json")).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    v.get(key).and_then(|m| m.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn default_send_now() -> bool {
    settings_str("queuedMessages").as_deref() != Some("queue")
}

/// Where the last model a conversation ran on is kept: ACP's session/load always starts on agy's default
/// (Gemini 4 Neon (High) in 1.5.26) whatever the conversation used before.
fn model_file(sid: &str) -> Option<PathBuf> {
    if !is_uuid(sid) {
        return None;
    }
    let base = match std::env::var_os("XDG_STATE_HOME").filter(|s| !s.is_empty()) {
        Some(s) => PathBuf::from(s),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".local/state"),
    };
    Some(base.join("agy-tui/model").join(sid))
}

fn saved_model(sid: &str) -> Option<String> {
    let raw = std::fs::read_to_string(model_file(sid)?).ok()?;
    Some(raw.trim().to_string()).filter(|s| !s.is_empty())
}

fn save_model(sid: &str, model: &str) -> std::io::Result<()> {
    let Some(path) = model_file(sid) else { return Ok(()) };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, format!("{model}\n"))?;
    std::fs::rename(&tmp, &path)
}

impl Engine {
    pub fn new(acp: Acp, opts: Options, tx: Sender<crate::Ev>) -> Engine {
        let cwd_label = items::short_path(&opts.cwd.to_string_lossy(), std::path::Path::new("/nonexistent"));
        let state = SessionState::new(opts.name.clone(), opts.resume.clone(), cwd_label);
        Engine {
            acp,
            opts,
            tx,
            state,
            turn: None,
            pending: HashMap::new(),
            setup_since: Instant::now(),
            tools: HashMap::new(),
            replay_user: None,
            endpoint: None,
            endpoint_errors: None,
            stored_model: None,
            events: Vec::new(),
            fatal: None,
            quit: false,
        }
    }

    /// Snapshot of canonical state with fresh live `turn_elapsed_ms`.
    pub fn snapshot(&self) -> SessionState {
        let mut s = self.state.clone();
        s.turn_elapsed_ms = self.turn.as_ref().map(|t| t.started.elapsed().as_millis() as u64);
        s
    }

    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    fn emit(&mut self, ev: Event) {
        self.state.apply_event(&ev);
        self.events.push(ev);
    }

    fn emit_meta(&mut self, patch: MetaPatch) {
        self.emit(Event::Meta(patch));
    }

    fn push_item(&mut self, item: Item) -> usize {
        self.emit(Event::ItemPush { item });
        self.state.items.len() - 1
    }

    pub fn note(&mut self, kind: Notice, text: impl Into<String>) {
        self.replay_user = None;
        self.push_item(Item::Note { kind, text: text.into() });
    }

    fn flash(&mut self, text: impl Into<String>, secs: u64) {
        self.emit(Event::Flash { text: text.into(), secs });
    }

    // ---- startup ----

    pub fn start(&mut self) {
        self.setup("initialize", json!({"protocolVersion": 1, "clientCapabilities": {}}), Pending::Initialize);
    }

    fn setup(&mut self, method: &str, params: Value, p: Pending) {
        match self.acp.request(method, params) {
            Ok(id) => {
                self.pending.insert(id, p);
                self.setup_since = Instant::now();
            }
            Err(e) => self.fail(format!("could not write to agy: {e}")),
        }
    }

    pub fn fail(&mut self, msg: String) {
        if self.fatal.is_none() {
            self.fatal = Some(msg);
        }
        self.quit = true;
    }

    fn read_session(&mut self, r: &Value) {
        let mut patch = MetaPatch::default();
        if let Some(m) = r.get("models") {
            let models: Vec<(String, String)> = m
                .get("availableModels")
                .and_then(|a| a.as_array())
                .map(|a| a.iter().map(|x| (str_of(x, "modelId").to_string(), sanitize(str_of(x, "name")))).filter(|(id, _)| !id.is_empty()).collect())
                .unwrap_or_default();
            let model_id = m.get("currentModelId").and_then(|x| x.as_str()).map(|s| s.to_string());
            patch.models = Some(models);
            patch.model_id = Some(model_id);
        }
        if let Some(m) = r.get("modes") {
            let modes: Vec<(String, String, String)> = m
                .get("availableModes")
                .and_then(|a| a.as_array())
                .map(|a| a.iter().map(|x| (str_of(x, "id").to_string(), sanitize(str_of(x, "name")), sanitize(str_of(x, "description")))).collect())
                .unwrap_or_default();
            let mode_id = m.get("currentModeId").and_then(|x| x.as_str()).map(|s| s.to_string());
            patch.modes = Some(modes);
            patch.mode_id = Some(mode_id);
        }
        self.emit_meta(patch);
        if let Some(opts) = r.get("configOptions").and_then(|x| x.as_array()) {
            self.read_config(opts);
        }
    }

    fn read_config(&mut self, opts: &[Value]) {
        let mut base = None;
        let mut patch = MetaPatch::default();
        let mut new_thinking = self.state.thinking.clone();
        for o in opts {
            match str_of(o, "id") {
                "model" => {
                    let v = str_of(o, "currentValue");
                    if !v.is_empty() {
                        base = Some(v.to_string());
                    }
                }
                "thought_level" => {
                    let choices: Vec<(String, String)> = o
                        .get("options")
                        .and_then(|x| x.as_array())
                        .map(|a| a.iter().map(|x| (str_of(x, "value").to_string(), sanitize(str_of(x, "name")))).collect())
                        .unwrap_or_default();
                    let t = Some((str_of(o, "currentValue").to_string(), choices));
                    new_thinking = t.clone();
                    patch.thinking = Some(t);
                }
                "mode" => {
                    let v = str_of(o, "currentValue");
                    if !v.is_empty() {
                        patch.mode_id = Some(Some(v.to_string()));
                    }
                }
                _ => {}
            }
        }
        if let Some(base) = base {
            let same = self.state.model_id.as_deref().map_or(false, |id| id == base || id.starts_with(&format!("{base}-")));
            if !same {
                let level = new_thinking.as_ref().map(|t| format!("{base}-{}", t.0));
                let has = |id: &str| self.state.models.iter().any(|(m, _)| m == id);
                let next = level.filter(|id| has(id)).or_else(|| has(&base).then(|| base.clone()));
                if next.is_some() {
                    patch.model_id = Some(next);
                }
            }
        }
        self.emit_meta(patch);
    }

    fn on_setup(&mut self, p: Pending, msg: &Value) {
        let r = match acp::result(msg) {
            Ok(r) => r.clone(),
            Err(e) => {
                return match p {
                    Pending::StartModel => {
                        let known: Vec<&str> = self.state.models.iter().map(|(m, _)| m.as_str()).collect();
                        let model = self.opts.model.clone().unwrap_or_default();
                        let tail = if known.is_empty() { String::new() } else { format!(" (available: {})", known.join(", ")) };
                        self.fail(format!("agy could not use model {model}: {e}{tail}"))
                    }
                    _ => self.fail(e),
                };
            }
        };
        match p {
            Pending::Initialize => {
                if r.get("protocolVersion").and_then(|v| v.as_u64()) != Some(1) {
                    return self.fail("agy did not negotiate ACP v1".into());
                }
                let cwd = self.opts.cwd.to_string_lossy().to_string();
                if let Some(sid) = self.opts.resume.clone() {
                    if r.pointer("/agentCapabilities/loadSession").and_then(|v| v.as_bool()) != Some(true) {
                        return self.fail("this agy does not support ACP conversation loading".into());
                    }
                    self.emit_meta(MetaPatch { phase: Some(Phase::Loading), ..Default::default() });
                    self.setup("session/load", json!({"cwd": cwd, "mcpServers": [], "sessionId": sid}), Pending::Load);
                } else {
                    self.setup("session/new", json!({"cwd": cwd, "mcpServers": []}), Pending::New);
                }
            }
            Pending::New | Pending::Load => {
                if let Pending::New = p {
                    let sid = str_of(&r, "sessionId").to_lowercase();
                    if !is_uuid(&sid) {
                        return self.fail("expected an agy conversation UUID".into());
                    }
                    self.emit_meta(MetaPatch { sid: Some(Some(sid)), ..Default::default() });
                } else if let Some(got) = r.get("sessionId").and_then(|x| x.as_str()) {
                    if Some(got) != self.state.sid.as_deref() {
                        return self.fail("agy loaded a different conversation".into());
                    }
                }
                self.read_session(&r);
                self.replay_user = None;
                if let (Pending::Load, None, Some(sid)) = (&p, &self.opts.model, self.state.sid.clone()) {
                    if let Some(want) = saved_model(&sid) {
                        self.stored_model = Some(want.clone());
                        if self.state.models.iter().any(|(id, _)| *id == want) && Some(&want) != self.state.model_id.as_ref() {
                            self.opts.model = Some(want);
                        }
                    }
                }
                if let Some(model) = self.opts.model.clone() {
                    self.emit_meta(MetaPatch { model_id: Some(Some(model.clone())), ..Default::default() });
                    let sid = self.state.sid.clone().unwrap_or_default();
                    self.setup("session/set_model", json!({"sessionId": sid, "modelId": model}), Pending::StartModel);
                } else {
                    self.ready();
                }
            }
            Pending::StartModel => {
                let model = self.opts.model.clone();
                self.emit_meta(MetaPatch { model_id: Some(model), ..Default::default() });
                self.ready();
            }
            _ => {}
        }
    }

    fn ready(&mut self) {
        let sid = self.state.sid.clone().unwrap_or_default();
        if let Some(name) = self.state.name.clone() {
            let ep = peer::Endpoint {
                name: name.clone(),
                sid: sid.clone(),
                socket: self.opts.peer_socket.clone(),
                bin: peer::bin_dir(),
            };
            if let Err(e) = peer::listen(&ep.socket, self.tx.clone()) {
                return self.fail(format!("peer socket: {e}"));
            }
            match ep.register("start", None) {
                Ok(row) => {
                    let got = str_of(&row, "name");
                    if got != name {
                        return self.fail(format!("conversation is registered under a different peer name: {got}"));
                    }
                }
                Err(e) => return self.fail(e),
            }
            let (tx, errs) = peer::adapter_worker(ep);
            self.endpoint = Some(tx);
            self.endpoint_errors = Some(errs);
        }
        self.emit_meta(MetaPatch { phase: Some(Phase::Ready), ..Default::default() });
        let first = std::mem::take(&mut self.opts.prompt);
        if !first.trim().is_empty() {
            let _ = self.start_turn(first);
        }
    }

    pub fn tick(&mut self) {
        if matches!(self.state.phase, Phase::Starting | Phase::Loading) && self.setup_since.elapsed() > Duration::from_secs(60) {
            self.fail("ACP startup timed out".into());
        }
        let errs: Vec<String> = self.endpoint_errors.as_ref().map(|r| r.try_iter().collect()).unwrap_or_default();
        for e in errs {
            self.note(Notice::Error, format!("peer: {e}"));
        }
        self.remember_model();
    }

    fn remember_model(&mut self) {
        if !matches!(self.state.phase, Phase::Ready) || self.state.model_id.is_none() || self.state.model_id == self.stored_model {
            return;
        }
        let (Some(sid), Some(model)) = (self.state.sid.clone(), self.state.model_id.clone()) else { return };
        match save_model(&sid, &model) {
            Ok(()) => self.stored_model = Some(model),
            Err(e) => {
                self.stored_model = Some(model);
                self.note(Notice::Error, format!("could not keep the model for the next resume: {e}"));
            }
        }
    }

    // ---- ACP ----

    pub fn on_acp(&mut self, msg: Value) {
        if let Some(method) = msg.get("method").and_then(|m| m.as_str()).map(|s| s.to_string()) {
            if msg.get("id").is_some() {
                self.on_request(&method, &msg);
            } else if method == "session/update" {
                self.on_update(&msg["params"]);
            }
            return;
        }
        let Some(id) = msg.get("id").and_then(|i| i.as_u64()) else { return };
        let Some(p) = self.pending.remove(&id) else { return };
        match p {
            Pending::Initialize | Pending::New | Pending::Load | Pending::StartModel => self.on_setup(p, &msg),
            Pending::Prompt => self.on_turn_end(id, &msg),
            Pending::Model(m) => match acp::result(&msg) {
                Ok(_) => {
                    self.emit_meta(MetaPatch { model_id: Some(Some(m)), ..Default::default() });
                    let label = self.state.model_label();
                    self.flash(format!("model: {label}"), 3);
                }
                Err(e) => self.note(Notice::Error, format!("model: {e}")),
            },
            Pending::Mode(m) => match acp::result(&msg) {
                Ok(_) => {
                    self.emit_meta(MetaPatch { mode_id: Some(Some(m)), ..Default::default() });
                    let label = self.state.mode_label().unwrap_or_else(|| "Default".into());
                    self.flash(format!("mode: {label}"), 3);
                }
                Err(e) => self.note(Notice::Error, format!("mode: {e}")),
            },
            Pending::Thinking(v) => match acp::result(&msg) {
                Ok(r) => {
                    let old = self.state.thinking.as_ref().map(|t| t.0.clone()).unwrap_or_default();
                    if let Some(opts) = r.get("configOptions").and_then(|x| x.as_array()).cloned() {
                        self.read_config(&opts);
                    }
                    let mut patch = MetaPatch::default();
                    if let Some(mut t) = self.state.thinking.clone() {
                        t.0 = v.clone();
                        patch.thinking = Some(Some(t));
                    }
                    if let Some(id) = self.state.model_id.clone() {
                        if let Some(base) = id.strip_suffix(&format!("-{old}")) {
                            let next = format!("{base}-{v}");
                            if self.state.models.iter().any(|(m, _)| *m == next) {
                                patch.model_id = Some(Some(next));
                            }
                        }
                    }
                    self.emit_meta(patch);
                    self.flash(format!("thinking: {v}"), 3);
                }
                Err(e) => self.note(Notice::Error, format!("thinking: {e}")),
            },
        }
    }

    fn on_request(&mut self, method: &str, msg: &Value) {
        let id = msg["id"].clone();
        if method == "session/request_permission" {
            let params = &msg["params"];
            let tc = &params["toolCall"];
            let (verb, subject) = items::describe(tc, &self.opts.cwd);
            let title = if subject.is_empty() { sanitize(str_of(tc, "title")) } else { format!("{verb} {subject}") };
            let opts: Vec<&Value> = params.get("options").and_then(|o| o.as_array()).map(|a| a.iter().collect()).unwrap_or_default();
            let options = opts.iter().map(|o| (str_of(o, "optionId").to_string(), sanitize(str_of(o, "name")))).collect();
            let kinds = opts.iter().map(|o| str_of(o, "kind").to_string()).collect();
            let was_empty = self.state.permissions.is_empty();
            self.emit(Event::PermissionOpen { permission: Permission { id, title, options, kinds } });
            if was_empty {
                if let Some(tx) = &self.endpoint {
                    let _ = tx.send(("blocked", None));
                }
            }
            return;
        }
        let _ = self.acp.respond_error(id, -32601, "Unsupported by agy-tui");
    }

    fn answer_permission(&mut self, id: Value, option_id: Option<String>) {
        if !self.state.permissions.iter().any(|p| p.id == id) {
            return;
        }
        let outcome = match option_id {
            Some(opt) => json!({"outcome": "selected", "optionId": opt}),
            None => json!({"outcome": "cancelled"}),
        };
        let _ = self.acp.respond(id.clone(), json!({"outcome": outcome}));
        self.emit(Event::PermissionResolved { id });
        if self.state.permissions.is_empty() {
            if let Some(tx) = &self.endpoint {
                let state = if self.turn.is_some() { "working" } else { "idle" };
                let _ = tx.send((state, None));
            }
        }
    }

    fn on_update(&mut self, params: &Value) {
        if let (Some(sid), Some(got)) = (self.state.sid.as_deref(), params.get("sessionId").and_then(|s| s.as_str())) {
            if sid != got {
                return;
            }
        }
        let u = &params["update"];
        let kind = str_of(u, "sessionUpdate");
        let chunk = || sanitize(u.pointer("/content/text").and_then(|t| t.as_str()).unwrap_or(""));
        match kind {
            "user_message_chunk" => {
                if self.state.phase != Phase::Loading {
                    return;
                }
                let text = chunk();
                let (idx, raw) = match self.replay_user.take() {
                    Some((i, mut raw)) if i + 1 == self.state.items.len() => {
                        raw.push_str(&text);
                        (i, raw)
                    }
                    _ => (self.push_item(Item::User { text: String::new() }), text),
                };
                let item = match items::split_peer(&raw) {
                    Some((from, body)) => Item::Peer { from, text: body },
                    None => Item::User { text: raw.trim_end().to_string() },
                };
                self.emit(Event::ItemSet { index: idx, item });
                self.replay_user = Some((idx, raw));
            }
            "agent_message_chunk" | "agent_thought_chunk" => {
                self.replay_user = None;
                let text = chunk();
                if text.is_empty() {
                    return;
                }
                let thought = kind == "agent_thought_chunk";
                let last = self.state.items.len() - 1;
                match (&self.state.items[last], thought) {
                    (Item::Assistant { .. }, false) | (Item::Thought { .. }, true) => {
                        self.emit(Event::ItemAppend { index: last, text });
                    }
                    _ => {
                        if thought {
                            self.push_item(Item::Thought { text });
                        } else {
                            self.push_item(Item::Assistant { text });
                        }
                    }
                }
            }
            "tool_call" | "tool_call_update" => self.on_tool(u),
            "plan" => {
                if let Some(e) = u.get("entries").and_then(|e| e.as_array()) {
                    let plan = e
                        .iter()
                        .map(|x| Step { title: sanitize(str_of(x, "content")), status: str_of(x, "status").to_string() })
                        .collect();
                    self.emit_meta(MetaPatch { plan: Some(plan), ..Default::default() });
                }
            }
            "usage_update" => {
                let used = u.get("used").and_then(|x| x.as_u64());
                let size = u.get("size").and_then(|x| x.as_u64());
                if let (Some(a), Some(b)) = (used, size) {
                    self.emit_meta(MetaPatch { usage: Some(Some((a, b))), ..Default::default() });
                }
            }
            "available_commands_update" => {
                let commands = u
                    .get("availableCommands")
                    .and_then(|a| a.as_array())
                    .map(|a| a.iter().map(|c| (sanitize(str_of(c, "name")), sanitize(str_of(c, "description")))).filter(|(n, _)| !n.is_empty()).collect())
                    .unwrap_or_default();
                self.emit_meta(MetaPatch { commands: Some(commands), ..Default::default() });
            }
            "session_info_update" => {
                if let Some(t) = u.get("title").and_then(|t| t.as_str()) {
                    self.emit_meta(MetaPatch { title: Some(Some(sanitize(t))), ..Default::default() });
                }
            }
            "current_mode_update" => {
                if let Some(m) = u.get("currentModeId").and_then(|t| t.as_str()) {
                    self.emit_meta(MetaPatch { mode_id: Some(Some(m.to_string())), ..Default::default() });
                }
            }
            "config_option_update" => {
                if let Some(opts) = u.get("configOptions").and_then(|x| x.as_array()).cloned() {
                    self.read_config(&opts);
                }
            }
            _ => {}
        }
    }

    fn on_tool(&mut self, u: &Value) {
        self.replay_user = None;
        let id = str_of(u, "toolCallId").to_string();
        let name = u
            .get("name")
            .and_then(|x| x.as_str())
            .or_else(|| self.tools.get(&id).and_then(|(_, raw)| raw.get("name").and_then(|x| x.as_str())))
            .unwrap_or("")
            .to_string();
        if name == "update_steps" {
            if let Some(s) = items::steps(u) {
                self.emit_meta(MetaPatch { plan: Some(s), ..Default::default() });
            }
            return;
        }
        let raw = match self.tools.get_mut(&id) {
            Some((_, raw)) => {
                if let (Some(obj), Some(new)) = (raw.as_object_mut(), u.as_object()) {
                    for (k, v) in new {
                        if !v.is_null() {
                            obj.insert(k.clone(), v.clone());
                        }
                    }
                }
                raw.clone()
            }
            None => u.clone(),
        };
        let (verb, subject) = items::describe(&raw, &self.opts.cwd);
        let (meta, failed, detail) = items::outcome(&raw);
        let status = match str_of(&raw, "status") {
            "completed" if failed => Status::Failed,
            "completed" => Status::Done,
            "failed" => Status::Failed,
            _ => Status::Running,
        };
        let tool = Tool { verb, subject, meta, status, detail };
        match self.tools.get(&id).map(|(i, _)| *i) {
            Some(i) => {
                self.emit(Event::ItemSet { index: i, item: Item::Tool(tool) });
                self.tools.insert(id, (i, raw));
            }
            None => {
                let i = self.push_item(Item::Tool(tool));
                self.tools.insert(id, (i, raw));
            }
        }
    }

    // ---- turns ----

    fn start_turn(&mut self, text: String) -> Result<&'static str, String> {
        let sid = self.state.sid.clone().unwrap_or_default();
        let item = match items::split_peer(&text) {
            Some((from, body)) => Item::Peer { from, text: body },
            None => Item::User { text: text.trim_end().to_string() },
        };
        self.replay_user = None;
        self.push_item(item);
        match self.acp.request("session/prompt", json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]})) {
            Ok(id) => {
                self.pending.insert(id, Pending::Prompt);
                if let Some(t) = self.turn.as_mut() {
                    t.id = id;
                    return Ok("steer");
                }
                self.turn = Some(Turn { id, started: Instant::now(), first: self.state.items.len() });
                self.emit(Event::TurnStart { elapsed_ms: 0 });
                if let Some(tx) = &self.endpoint {
                    let _ = tx.send(("working", None));
                }
                Ok("start")
            }
            Err(e) => {
                let msg = format!("could not send to agy: {e}");
                self.note(Notice::Error, msg.clone());
                Err(msg)
            }
        }
    }

    fn on_turn_end(&mut self, id: u64, msg: &Value) {
        if self.turn.as_ref().map(|t| t.id) != Some(id) {
            return;
        }
        let turn = self.turn.take().unwrap();
        let failed: Option<String> = match acp::result(msg) {
            Ok(r) => match str_of(r, "stopReason") {
                "end_turn" | "" => self.agy_error(turn.first),
                "cancelled" => {
                    self.note(Notice::Info, "Interrupted");
                    None
                }
                stop @ ("max_tokens" | "max_turn_requests" | "refusal") => {
                    let why = match stop {
                        "max_tokens" => "stopped: the reply hit the output limit",
                        "max_turn_requests" => "stopped: too many model requests in one turn",
                        _ => "agy refused to continue",
                    };
                    self.note(Notice::Error, why);
                    Some(why.to_string())
                }
                other => {
                    self.note(Notice::Info, format!("stopped: {}", sanitize(other)));
                    None
                }
            },
            Err(e) => {
                self.note(Notice::Error, e.clone());
                Some(e)
            }
        };
        let last_turn = Some((turn.started.elapsed().as_secs(), clock()));
        self.emit(Event::TurnEnd { last_turn });
        if let Some(tx) = &self.endpoint {
            let _ = tx.send(match failed {
                Some(why) => ("failed", Some(why)),
                None => ("idle", None),
            });
        }
        if !self.state.queued.is_empty() {
            let mut next_q = self.state.queued.clone();
            let next = next_q.pop_front().unwrap();
            self.emit_meta(MetaPatch { queued: Some(next_q), ..Default::default() });
            let _ = self.start_turn(next);
        }
    }

    fn agy_error(&mut self, first: usize) -> Option<String> {
        let title = agy_error_title(self.state.items.get(first..)?)?;
        if title.eq_ignore_ascii_case("Verification Required") {
            self.note(Notice::Error, "agy's account needs the user (403 \"Verify your account to continue\"): verify it, then send again");
        }
        Some(title)
    }

    pub fn cancel(&mut self) {
        if self.turn.is_none() {
            return;
        }
        while let Some(p) = self.state.permissions.front().cloned() {
            self.answer_permission(p.id, None);
        }
        if !self.state.queued.is_empty() {
            self.emit_meta(MetaPatch { queued: Some(VecDeque::new()), ..Default::default() });
        }
        let sid = self.state.sid.clone().unwrap_or_default();
        let _ = self.acp.notify("session/cancel", json!({"sessionId": sid}));
        self.flash("interrupting…", 2);
    }

    pub fn on_action(&mut self, action: Action) {
        match action {
            Action::Prompt { text, steer } => {
                let t = text.trim();
                if t.is_empty() {
                    return;
                }
                if self.state.phase == Phase::Closed {
                    self.flash("agy is not running", 3);
                    return;
                }
                let waiting_permission = !self.state.permissions.is_empty();
                if self.state.phase != Phase::Ready || (self.turn.is_some() && (!steer || waiting_permission)) {
                    let mut q = self.state.queued.clone();
                    q.push_back(text);
                    self.emit_meta(MetaPatch { queued: Some(q), ..Default::default() });
                    return;
                }
                let _ = self.start_turn(text);
            }
            Action::Cancel => self.cancel(),
            Action::SetModel { model_id } => {
                let sid = self.state.sid.clone().unwrap_or_default();
                match self.acp.request("session/set_model", json!({"sessionId": sid, "modelId": model_id})) {
                    Ok(id) => {
                        self.pending.insert(id, Pending::Model(model_id));
                    }
                    Err(e) => self.note(Notice::Error, format!("could not write to agy: {e}")),
                }
            }
            Action::SetMode { mode_id } => {
                let sid = self.state.sid.clone().unwrap_or_default();
                match self.acp.request("session/set_mode", json!({"sessionId": sid, "modeId": mode_id})) {
                    Ok(id) => {
                        self.pending.insert(id, Pending::Mode(mode_id));
                    }
                    Err(e) => self.note(Notice::Error, format!("could not write to agy: {e}")),
                }
            }
            Action::SetThinking { value } => {
                let sid = self.state.sid.clone().unwrap_or_default();
                match self
                    .acp
                    .request("session/set_config_option", json!({"sessionId": sid, "configId": "thought_level", "value": value}))
                {
                    Ok(id) => {
                        self.pending.insert(id, Pending::Thinking(value));
                    }
                    Err(e) => self.note(Notice::Error, format!("could not write to agy: {e}")),
                }
            }
            Action::AnswerPermission { id, option_id } => self.answer_permission(id, option_id),
            Action::ClearQueue => {
                if !self.state.queued.is_empty() {
                    self.emit_meta(MetaPatch { queued: Some(VecDeque::new()), ..Default::default() });
                }
            }
            Action::Exit => {
                self.quit = true;
            }
        }
    }

    pub fn on_peer(&mut self, d: Delivery) {
        let r = if self.state.phase != Phase::Ready {
            Err("agy session is not ready".to_string())
        } else if Some(d.session.as_str()) != self.state.sid.as_deref() || d.id.is_empty() {
            Err(peer::INVALID.to_string())
        } else if !self.state.permissions.is_empty() {
            Err("agy is waiting for a permission answer; try again when idle".to_string())
        } else if d.text.trim().is_empty() {
            Err("empty prompt".to_string())
        } else {
            match self.start_turn(d.text) {
                Ok(mode) => Ok(mode),
                Err(_) => return,
            }
        };
        let _ = d.reply.send(r);
    }

    pub fn on_closed(&mut self, why: Option<String>) {
        if self.state.phase == Phase::Closed {
            return;
        }
        let code = self.acp.exit_code();
        let mut msg = why.unwrap_or_else(|| match code {
            Some(c) => format!("agy exited ({c})"),
            None => "agy closed its output".into(),
        });
        let tail = std::fs::read_to_string(&self.opts.stderr_path).unwrap_or_default();
        let tail: Vec<&str> = tail.lines().filter(|l| !l.trim().is_empty()).collect();
        if let Some(last) = tail.last() {
            msg.push_str(&format!(": {}", sanitize(last)));
        }
        if self.state.phase != Phase::Ready {
            return self.fail(msg);
        }
        self.turn = None;
        self.emit_meta(MetaPatch {
            phase: Some(Phase::Closed),
            closed_reason: Some(Some(msg.clone())),
            ..Default::default()
        });
        self.emit(Event::TurnEnd { last_turn: self.state.last_turn.clone() });
        if let Some(tx) = self.endpoint.take() {
            let _ = tx.send(("stop", None));
        }
        self.note(Notice::Error, format!("{msg} · ctrl+d to leave"));
    }

    /// Leave cleanly: stop the turn, tell peer, stop agy.
    pub fn shutdown(&mut self) {
        if self.turn.is_some() {
            let sid = self.state.sid.clone().unwrap_or_default();
            let _ = self.acp.notify("session/cancel", json!({"sessionId": sid}));
        }
        if let Some(tx) = self.endpoint.take() {
            let _ = tx.send(("stop", None));
            drop(tx);
            if let Some(errs) = self.endpoint_errors.take() {
                let end = Instant::now() + Duration::from_secs(5);
                while errs.recv_timeout(end.saturating_duration_since(Instant::now())).is_ok() {}
            }
        }
        self.acp.terminate();
    }
}

/// Standalone `agy-tui` (no subcommand): local `Engine` + `UiState` in one process.
pub struct App {
    pub engine: Engine,
    pub ui: UiState,
}

impl App {
    pub fn new(acp: Acp, opts: Options, tx: Sender<crate::Ev>) -> App {
        let engine = Engine::new(acp, opts, tx);
        let mut ui = UiState::new(default_send_now());
        ui.sync_from(&engine.state);
        App { engine, ui }
    }

    fn flush_events(&mut self) {
        for ev in self.engine.take_events() {
            // Engine already mutated `self.engine.state`; mirror side effects onto `UiState`.
            let out = outcome_for_local(&ev);
            self.ui.apply_outcome(&self.engine.state, out);
        }
    }

    pub fn start(&mut self) {
        self.engine.start();
        self.flush_events();
    }

    pub fn on_acp(&mut self, msg: Value) {
        self.engine.on_acp(msg);
        self.flush_events();
    }

    pub fn on_closed(&mut self, why: Option<String>) {
        self.engine.on_closed(why);
        self.flush_events();
    }

    pub fn on_peer(&mut self, d: Delivery) {
        self.engine.on_peer(d);
        self.flush_events();
    }

    pub fn on_term(&mut self, ev: TermEvent) {
        match self.ui.on_term(ev, &self.engine.state) {
            UiCommand::Action(a) => self.engine.on_action(a),
            UiCommand::Quit => self.engine.quit = true,
            UiCommand::None | UiCommand::RestartMismatch | UiCommand::LeaveMismatch | UiCommand::ThemeChanged(_) | UiCommand::Resized(_, _) => {}
        }
        self.flush_events();
    }

    pub fn tick(&mut self) {
        self.engine.tick();
        self.ui.tick(&self.engine.state);
        self.flush_events();
    }

    pub fn shutdown(&mut self) {
        self.engine.shutdown();
    }
}

fn outcome_for_local(ev: &Event) -> crate::proto::ApplyOutcome {
    let mut out = crate::proto::ApplyOutcome::default();
    match ev {
        Event::ItemPush { .. } => out.pushed = true,
        Event::ItemAppend { index, .. } | Event::ItemSet { index, .. } => out.touched.push(*index),
        Event::Meta(m) => {
            if m.sid.is_some() {
                out.touched.push(0);
            }
        }
        Event::TurnStart { elapsed_ms } => {
            out.turn_started = Some(*elapsed_ms);
            out.scroll_to_bottom = true;
        }
        Event::TurnEnd { .. } => out.turn_ended = true,
        Event::PermissionOpen { .. } | Event::PermissionResolved { .. } => out.permissions_changed = true,
        Event::Flash { text, secs } => out.flash = Some((text.clone(), *secs)),
        Event::ProtoMismatch { server } => out.proto_mismatch = Some(*server),
    }
    out
}

/// The "⚠ TITLE" line agy writes for a failed model call, when it is the last reply in these items.
fn agy_error_title(items: &[Item]) -> Option<String> {
    let last = items.iter().rev().find_map(|i| match i {
        Item::Assistant { text } => Some(text.trim()),
        _ => None,
    })?;
    let title = last.strip_prefix('⚠')?.trim();
    (!title.is_empty() && !title.contains('\n')).then(|| title.to_string())
}

#[cfg(test)]
mod agy_error_tests {
    use super::*;

    #[test]
    fn agy_error_line_is_the_failure() {
        let items = vec![Item::User { text: "hi".into() }, Item::Assistant { text: "\n⚠ Verification Required\n".into() }];
        assert_eq!(agy_error_title(&items[1..]).as_deref(), Some("Verification Required"));
    }

    #[test]
    fn ordinary_replies_are_not_failures() {
        assert_eq!(agy_error_title(&[Item::Assistant { text: "done".into() }]), None);
        assert_eq!(agy_error_title(&[Item::Assistant { text: "⚠ careful:\nthis file is big".into() }]), None);
        assert_eq!(
            agy_error_title(&[Item::Assistant { text: "⚠ Quota".into() }, Item::Assistant { text: "all good".into() }]),
            None
        );
        assert_eq!(agy_error_title(&[]), None);
    }
}
