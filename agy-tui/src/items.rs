//! What the transcript holds, and how an ACP tool call reads as one tool-lines row.

use crate::text::sanitize;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Running,
    Done,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tool {
    pub verb: String,
    pub subject: String,
    pub meta: String,
    pub status: Status,
    /// Output and diffs, shown with Ctrl+O.
    pub detail: Vec<Detail>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Detail {
    Text { text: String },
    Diff { path: String, old: String, new: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Notice {
    Info,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Item {
    Banner,
    User { text: String },
    Peer { from: String, text: String },
    Assistant { text: String },
    Thought { text: String },
    Tool(Tool),
    Note { kind: Notice, text: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub title: String,
    pub status: String,
}

/// A peer delivery reads "[from NAME@HOST] body" and ends with "[peer-id:…]"; shown as who sent it and the body.
pub fn split_peer(text: &str) -> Option<(String, String)> {
    let rest = text.strip_prefix("[from ")?;
    let close = rest.find(']')?;
    let from = rest[..close].trim().to_string();
    let mut body = rest[close + 1..].trim_start().to_string();
    if let Some(p) = body.rfind("[peer-id:") {
        if body[p..].trim_end().ends_with(']') && !body[p..].contains('\n') {
            body.truncate(p);
        }
    }
    Some((from, body.trim_end().to_string()))
}

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(|x| x.as_str()).filter(|x| !x.is_empty())
}

/// A path as the user knows it: relative to the working folder when inside it, ~ for home.
pub fn short_path(p: &str, cwd: &Path) -> String {
    let path = Path::new(p);
    if let Ok(rel) = path.strip_prefix(cwd) {
        let r = rel.to_string_lossy().to_string();
        if !r.is_empty() {
            return r;
        }
    }
    // macOS reports /private/tmp for /tmp.
    if let Ok(rel) = path.strip_prefix(Path::new("/private").join(cwd.strip_prefix("/").unwrap_or(cwd))) {
        return rel.to_string_lossy().to_string();
    }
    if let Some(home) = std::env::var_os("HOME") {
        if let Ok(rel) = path.strip_prefix(&home) {
            return format!("~/{}", rel.to_string_lossy());
        }
    }
    p.to_string()
}

fn path_of(u: &Value) -> Option<String> {
    if let Some(p) = u.get("locations").and_then(|l| l.get(0)).and_then(|l| s(l, "path")) {
        return Some(p.to_string());
    }
    let input = u.get("rawInput").or_else(|| u.get("args"))?;
    for k in ["Path", "AbsolutePath", "TargetFile", "File", "path", "file_path", "DirectoryPath", "SearchPath"] {
        if let Some(p) = s(input, k) {
            return Some(p.to_string());
        }
    }
    None
}

/// The verb and subject of a tool-lines row: `run | ls -la`, `edit | notes.txt`.
pub fn describe(u: &Value, cwd: &Path) -> (String, String) {
    let name = s(u, "name").unwrap_or("");
    let kind = s(u, "kind").unwrap_or("other");
    let title = s(u, "title").unwrap_or(name);
    let input = u.get("rawInput").or_else(|| u.get("args")).cloned().unwrap_or(Value::Null);
    let path = || path_of(u).map(|p| short_path(&p, cwd));
    let first = |keys: &[&str]| keys.iter().find_map(|k| s(&input, k)).map(|x| x.to_string());
    let lower = name.to_lowercase();
    let verb = match lower.as_str() {
        "read_file" | "view_file" | "view_file_outline" | "view_code_item" | "read" => "read",
        "edit_file" | "replace_file_content" | "multi_replace_file_content" | "edit" => "edit",
        "write_to_file" | "write_file" | "create_file" => "write",
        "run_command" | "command_status" | "send_command_input" | "terminal" => "run",
        "grep_search" | "codebase_search" | "search" => "search",
        "find_by_name" => "find",
        "list_dir" | "list_directory" => "list",
        "read_url" | "read_url_content" | "execute_url" | "fetch" => "fetch",
        "search_web" | "web_search" => "web",
        n if n.starts_with("browser") => "browse",
        n if n.contains("subagent") || n == "invoke_agent" => "agent",
        _ => match kind {
            "read" => "read",
            "edit" => "edit",
            "delete" => "delete",
            "move" => "move",
            "search" => "search",
            "execute" => "run",
            "fetch" => "fetch",
            "think" => "think",
            _ => "",
        },
    };
    let verb = if verb.is_empty() { name.rsplit("__").next().unwrap_or(name).to_lowercase() } else { verb.to_string() };
    let subject = match verb.as_str() {
        "read" | "edit" | "write" | "delete" | "move" | "list" => path(),
        "run" => first(&["CommandLine", "command", "Command"]),
        "search" | "find" | "web" => first(&["Query", "query", "Pattern", "pattern", "SearchPattern"]).or_else(path),
        "fetch" => first(&["Url", "url", "URL"]),
        _ => None,
    };
    let subject = subject.unwrap_or_else(|| {
        let t = title.strip_prefix("File ").or_else(|| title.strip_prefix("Run ")).unwrap_or(title);
        if t.eq_ignore_ascii_case(name) { String::new() } else { t.to_string() }
    });
    (verb, sanitize(&subject).replace('\n', " "))
}

/// What a finished call says beside its subject (`+3 -1` for an edit, `exit 2` for a failed command), whether it
/// failed, and what Ctrl+O shows under it.
pub fn outcome(u: &Value) -> (String, bool, Vec<Detail>) {
    let mut detail = Vec::new();
    let (mut added, mut removed) = (0usize, 0usize);
    if let Some(items) = u.get("content").and_then(|c| c.as_array()) {
        for c in items {
            match s(c, "type") {
                Some("diff") => {
                    let old = c.get("oldText").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let new = c.get("newText").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let diff = similar::TextDiff::from_lines(&old, &new);
                    for op in diff.iter_all_changes() {
                        match op.tag() {
                            similar::ChangeTag::Insert => added += 1,
                            similar::ChangeTag::Delete => removed += 1,
                            similar::ChangeTag::Equal => {}
                        }
                    }
                    detail.push(Detail::Diff { path: s(c, "path").unwrap_or("").to_string(), old, new });
                }
                Some("content") => {
                    if let Some(t) = c.get("content").and_then(|x| s(x, "text")) {
                        detail.push(Detail::Text { text: sanitize(t) });
                    }
                }
                Some("terminal") => detail.push(Detail::Text { text: "(terminal output)".into() }),
                _ => {}
            }
        }
    }
    let exit = u.get("rawOutput").and_then(|o| o.get("exit_code")).and_then(|x| x.as_i64());
    let mut failed = s(u, "status") == Some("failed");
    let mut meta = Vec::new();
    if added + removed > 0 {
        meta.push(format!("+{added} -{removed}"));
    }
    if let Some(code) = exit.filter(|c| *c != 0) {
        failed = true;
        meta.push(format!("exit {code}"));
    }
    if detail.is_empty() {
        if let Some(o) = u.get("rawOutput") {
            let text = o.get("output").and_then(|x| x.as_str()).map(|x| x.to_string()).or_else(|| o.as_str().map(|x| x.to_string()));
            if let Some(t) = text.filter(|t| !t.trim().is_empty()) {
                detail.push(Detail::Text { text: sanitize(&t) });
            }
        }
    }
    (meta.join(", "), failed, detail)
}

pub fn steps(u: &Value) -> Option<Vec<Step>> {
    let input = u.get("rawInput").or_else(|| u.get("args"))?;
    let list = input.get("steps")?.as_array()?;
    Some(
        list.iter()
            .map(|x| Step { title: sanitize(s(x, "title").unwrap_or("")), status: s(x, "status").unwrap_or("pending").to_string() })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn peer_header_is_split() {
        let (from, body) = split_peer("[from lead@mac] do the thing\nsecond line\n[peer-id:abc123]").unwrap();
        assert_eq!(from, "lead@mac");
        assert_eq!(body, "do the thing\nsecond line");
    }

    #[test]
    fn run_command_reads_as_run() {
        let u = json!({"name": "run_command", "kind": "execute", "title": "ls -la", "rawInput": {"CommandLine": "ls -la"}});
        assert_eq!(describe(&u, Path::new("/x")), ("run".to_string(), "ls -la".to_string()));
    }

    #[test]
    fn edit_is_relative_with_counts() {
        let u = json!({"name": "edit_file", "kind": "edit", "title": "File notes.txt", "status": "completed",
            "locations": [{"path": "/w/notes.txt"}],
            "content": [{"type": "diff", "path": "/w/notes.txt", "oldText": "a\nb\n", "newText": "a\nB\n"}]});
        assert_eq!(describe(&u, Path::new("/w")).1, "notes.txt");
        assert_eq!(outcome(&u).0, "+1 -1");
    }

    #[test]
    fn nonzero_exit_fails() {
        let u = json!({"name": "run_command", "status": "completed", "rawOutput": {"output": "x", "exit_code": 2}});
        let (meta, failed, _) = outcome(&u);
        assert!(failed);
        assert_eq!(meta, "exit 2");
    }
}
