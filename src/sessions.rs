//! Which project each chat session belongs to, so `docent -s <id>` reopens
//! a conversation in its own project without `-p` as well. The agent keeps
//! a session's messages but not its project, which every turn names.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

const FILE: &str = "docent-sessions.json";
/// Sessions kept, the most recently used: old ones go, as few are resumed.
const KEEP: usize = 500;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Entry {
    project: String,
    /// When a turn last went in it, in seconds since the epoch.
    used: u64,
}

/// Each session's project, by session id.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Sessions(BTreeMap<String, Entry>);

impl Sessions {
    fn path() -> PathBuf {
        // Each test runs on a thread of its own: keep theirs apart, and out
        // of the real install dir.
        if cfg!(test) {
            let name = format!("docent-sessions-{}-{:?}.json", std::process::id(), std::thread::current().id());
            return std::env::temp_dir().join(name.replace(['(', ')'], ""));
        }
        crate::framework::install_dir().join(FILE)
    }

    /// One unreadable starts afresh: it only spares typing `-p`.
    fn load() -> Self {
        fs::read_to_string(Self::path()).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
    }

    fn save(&self) -> Result<(), String> {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("Failed to create {}: {}", dir.display(), e))?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        // Two docents may save at once: each writes a file of its own and
        // the last rename wins, whole.
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        fs::write(&tmp, text + "\n").map_err(|e| format!("Failed to write {}: {}", tmp.display(), e))?;
        fs::rename(&tmp, &path).map_err(|e| format!("Failed to save {}: {}", path.display(), e))
    }
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
}

/// Record that `session` chats in `project`.
pub fn remember(session: &str, project: &str) -> Result<(), String> {
    let mut sessions = Sessions::load();
    sessions.0.insert(session.to_string(), Entry { project: project.to_string(), used: now() });
    if sessions.0.len() > KEEP {
        let mut by_use: Vec<(u64, String)> = sessions.0.iter().map(|(id, e)| (e.used, id.clone())).collect();
        by_use.sort();
        for (_, id) in by_use.into_iter().take(sessions.0.len() - KEEP) {
            sessions.0.remove(&id);
        }
    }
    sessions.save()
}

/// The project `session` chatted in, if it's one recorded here.
pub fn project_of(session: &str) -> Option<String> {
    Sessions::load().0.remove(session).map(|e| e.project)
}

/// The session last chatted in `project`, other than `except`, and when.
pub fn latest_in(project: &str, except: &str) -> Option<(String, u64)> {
    Sessions::load()
        .0
        .into_iter()
        .filter(|(id, e)| e.project == project && id != except)
        .max_by_key(|(_, e)| e.used)
        .map(|(id, e)| (id, e.used))
}

/// A session's messages as the local agent keeps them, oldest first, and
/// when the last one was written.
pub struct History {
    pub messages: Vec<Message>,
    pub modified: std::time::SystemTime,
}

pub struct Message {
    pub user: bool,
    pub content: String,
}

impl History {
    /// What the user typed, in order: docent's own turns (a check's
    /// failure, edits that didn't apply) left out, and the shell runs a
    /// prompt carried taken off it.
    pub fn prompts(&self) -> Vec<String> {
        self.messages.iter().filter(|m| m.user).filter_map(|m| own_prompt(&m.content)).collect()
    }

    /// The last reply, if the session has one.
    pub fn last_reply(&self) -> Option<&str> {
        self.messages.iter().rev().find(|m| !m.user).map(|m| m.content.as_str())
    }
}

/// Where the agent kept conversations before it kept them in the project's
/// `.docent/conversations/`, and still keeps those of a folder not linked.
fn conversations() -> PathBuf {
    if cfg!(test) {
        let name = format!("docent-conversations-{}-{:?}", std::process::id(), std::thread::current().id());
        return std::env::temp_dir().join(name.replace(['(', ')'], ""));
    }
    crate::framework::install_dir().join("conversations")
}

/// `session`'s messages, read from where the local agent keeps them;
/// `None` when it has none (a remote agent keeps them elsewhere).
pub fn history(session: &str) -> Option<History> {
    // A session id names a file: nothing that would reach out of the folder.
    if session.is_empty() || !session.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) || session.starts_with('.') {
        return None;
    }
    let file = format!("{}.jsonl", session);
    let in_project = project_of(session).and_then(|p| crate::docent::conversation_dir(&p)).map(|dir| dir.join(&file));
    let path = in_project.filter(|p| p.exists()).unwrap_or_else(|| conversations().join(&file));
    let text = fs::read_to_string(&path).ok()?;
    let messages: Vec<Message> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|v| {
            let user = match v["role"].as_str()? {
                "user" => true,
                "assistant" => false,
                _ => return None,
            };
            let content = v["content"].as_str()?.trim().to_string();
            (!content.is_empty()).then_some(Message { user, content })
        })
        .collect();
    if messages.is_empty() {
        return None;
    }
    let modified = fs::metadata(&path).and_then(|m| m.modified()).unwrap_or_else(|_| std::time::SystemTime::now());
    Some(History { messages, modified })
}

/// What the user typed in a message sent: `None` for one docent sent on
/// its own. The `!command` runs a prompt carries go ahead of it, each
/// `I ran `…` in the shell; …:` and its output fenced.
pub fn own_prompt(content: &str) -> Option<String> {
    const OWN_TURNS: [&str; 4] = [
        "These changes from your last reply couldn't be made",
        "Fix the failing tests from `",
        "Fix the errors from `",
        "Fix the failed command: ",
    ];
    let mut rest = content.trim();
    if OWN_TURNS.iter().any(|p| rest.starts_with(p)) {
        return None;
    }
    while rest.starts_with("I ran `") {
        // A check's failure, not a run of the user's.
        let first = rest.lines().next().unwrap_or_default();
        if first.contains("in the project after your change") {
            return None;
        }
        // The output: from the line opening its fence to the line closing it.
        let open = rest.find("\n```")?;
        let after = &rest[open + 4..];
        let close = after.find("\n```")?;
        rest = after[close + 4..].trim_start();
    }
    (!rest.is_empty()).then(|| rest.to_string())
}

/// `then` as said from `now`: `just now`, `5 min ago`, `3h ago`,
/// `yesterday`, `4 days ago`.
pub fn ago(then: std::time::SystemTime, now: std::time::SystemTime) -> String {
    let secs = now.duration_since(then).map(|d| d.as_secs()).unwrap_or_default();
    match secs {
        0..60 => "just now".to_string(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86400 => format!("{}h ago", secs / 3600),
        86400..172800 => "yesterday".to_string(),
        _ => format!("{} days ago", secs / 86400),
    }
}

/// Where a test writes a session's messages, as the agent would.
#[cfg(test)]
pub fn write_history(session: &str, messages: &[(&str, &str)]) {
    let dir = conversations();
    fs::create_dir_all(&dir).unwrap();
    let lines: Vec<String> =
        messages.iter().map(|(role, content)| serde_json::json!({"role": role, "content": content}).to_string()).collect();
    fs::write(dir.join(format!("{}.jsonl", session)), lines.join("\n") + "\n").unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_prompts_leave_out_what_docent_sent() {
        assert_eq!(own_prompt("fix it ?").as_deref(), Some("fix it ?"));
        assert_eq!(own_prompt("Fix the failed command: git push"), None);
        assert_eq!(own_prompt("These changes from your last reply couldn't be made, so ..."), None);
        assert_eq!(own_prompt("I ran `npm test` in the project after your change; it failed:\n```\nx\n```"), None);
        let carried = "I ran `ls` in the shell; it exited with 0:\n```\n$ ls\n\nsrc\n```\n\nI ran `pwd` in the shell; it exited with 0:\n```\n/x\n```\n\nmerge the PR";
        assert_eq!(own_prompt(carried).as_deref(), Some("merge the PR"));
        // Runs with no prompt after them went on their own.
        assert_eq!(own_prompt("I ran `ls` in the shell; it exited with 0:\n```\nsrc\n```"), None);
    }

    #[test]
    fn a_history_reads_from_the_agents_record() {
        write_history("cli-h", &[("user", "add a flag"), ("assistant", "Added."), ("user", "Fix the errors from `cargo`"), ("assistant", "Fixed.")]);
        let read = history("cli-h").unwrap();
        assert_eq!(read.prompts(), ["add a flag"]);
        assert_eq!(read.last_reply(), Some("Fixed."));
        assert!(history("../cli-h").is_none() && history("nope").is_none());
    }

    #[test]
    fn a_history_is_read_from_the_projects_folder_first() {
        let root = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(root.path()).unwrap();
        crate::docent::link(&root, "p-conv").unwrap();
        remember("cli-p", "p-conv").unwrap();
        // Kept by the agent before, in its home: still read.
        write_history("cli-p", &[("user", "in the home"), ("assistant", "Old.")]);
        assert_eq!(history("cli-p").unwrap().prompts(), ["in the home"]);
        // Kept in the project's data folder under `~/.docent/`: read from there.
        let dir = crate::docent::conversation_dir("p-conv").unwrap();
        assert_eq!(dir, crate::docent::data(&root).unwrap().join("conversations"));
        assert!(!dir.starts_with(&root));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("cli-p.jsonl"), "{\"role\":\"user\",\"content\":\"in the project\"}\n").unwrap();
        assert_eq!(history("cli-p").unwrap().prompts(), ["in the project"]);
    }

    #[test]
    fn times_read_as_ago() {
        let now = std::time::SystemTime::now();
        let at = |secs| now - std::time::Duration::from_secs(secs);
        assert_eq!(ago(at(5), now), "just now");
        assert_eq!(ago(at(300), now), "5 min ago");
        assert_eq!(ago(at(7200), now), "2h ago");
        assert_eq!(ago(at(90000), now), "yesterday");
        assert_eq!(ago(at(4 * 86400), now), "4 days ago");
    }

    #[test]
    fn a_session_remembers_its_project() {
        let _ = fs::remove_file(Sessions::path());
        assert_eq!(project_of("cli-1"), None);
        remember("cli-1", "p-1").unwrap();
        remember("cli-2", "p-2").unwrap();
        assert_eq!(project_of("cli-1").as_deref(), Some("p-1"));
        // A session moved on to another project goes there.
        remember("cli-1", "p-3").unwrap();
        assert_eq!(project_of("cli-1").as_deref(), Some("p-3"));
        assert_eq!(project_of("cli-2").as_deref(), Some("p-2"));
        let _ = fs::remove_file(Sessions::path());
    }

    #[test]
    fn only_the_latest_sessions_are_kept() {
        let _ = fs::remove_file(Sessions::path());
        let mut sessions = Sessions::default();
        for i in 0..KEEP as u64 {
            sessions.0.insert(format!("old-{}", i), Entry { project: "p".into(), used: i });
        }
        sessions.save().unwrap();
        remember("new", "p").unwrap();
        let kept = Sessions::load();
        assert_eq!(kept.0.len(), KEEP);
        assert!(kept.0.contains_key("new") && !kept.0.contains_key("old-0") && kept.0.contains_key("old-1"));
        let _ = fs::remove_file(Sessions::path());
    }
}
