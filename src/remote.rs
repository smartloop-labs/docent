//! The agent another tool points this CLI at in place of the local one.
//!
//! `nearbox up` writes `$XDG_CONFIG_HOME/docent/agent` (`~/.config/docent/agent`
//! when that isn't set; `%APPDATA%\docent\agent` on Windows) and `nearbox down`
//! removes it:
//!
//! ```text
//! url=http://localhost:38540
//! connect=<a shell command that opens the way to it>
//! ```
//!
//! While it's there the CLI talks to that agent, not the local one, from any
//! shell. `SMARTLOOP_API_URL` still comes first, and `DOCENT_LOCAL=1` sets the
//! file aside for a run on this machine's agent.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

/// The agent the file names.
#[derive(Debug, PartialEq)]
pub struct Remote {
    /// Its base URL, without a trailing slash.
    pub url: String,
    /// Run through the shell when it can't be reached: opens a tunnel, starts
    /// a stopped machine.
    pub connect: Option<String>,
}

/// Where the file is looked for.
pub fn path() -> Option<PathBuf> {
    let dir = if cfg!(windows) {
        PathBuf::from(std::env::var_os("APPDATA")?)
    } else {
        match std::env::var_os("XDG_CONFIG_HOME").filter(|d| !d.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
        }
    };
    Some(dir.join("docent").join("agent"))
}

/// The file's `url=` and `connect=` lines; `#` starts a comment. Without a
/// URL there's nothing to use.
pub fn parse(text: &str) -> Option<Remote> {
    let mut url = None;
    let mut connect = None;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let Some((key, value)) = line.split_once('=') else { continue };
        let value = value.trim();
        match key.trim() {
            "url" if !value.is_empty() => url = Some(value.trim_end_matches('/').to_string()),
            "connect" if !value.is_empty() => connect = Some(value.to_string()),
            _ => {}
        }
    }
    Some(Remote { url: url?, connect })
}

/// The agent to use in place of the local one, read once; `None` without the
/// file, or with `DOCENT_LOCAL=1`.
pub fn get() -> Option<&'static Remote> {
    static REMOTE: OnceLock<Option<Remote>> = OnceLock::new();
    REMOTE
        .get_or_init(|| {
            if std::env::var("DOCENT_LOCAL").is_ok_and(|v| v == "1") {
                return None;
            }
            parse(&std::fs::read_to_string(path()?).ok()?)
        })
        .as_ref()
}

/// Before the CLI starts talking to it: when the agent from the file doesn't
/// answer, run its `connect` command once, its output on stderr.
/// `SMARTLOOP_API_URL` takes the file's place, so then nothing is done.
pub fn reach() {
    if std::env::var("SMARTLOOP_API_URL").is_ok() {
        return;
    }
    let Some(remote) = get() else { return };
    let Some(connect) = &remote.connect else { return };
    if answers(&remote.url) {
        return;
    }
    eprintln!("docent: connecting to the agent at {} (can take a minute)...", remote.url);
    let mut command = if cfg!(windows) {
        let mut c = std::process::Command::new("cmd");
        c.arg("/C");
        c
    } else {
        let mut c = std::process::Command::new("sh");
        c.arg("-c");
        c
    };
    let status = command.arg(connect).stdout(std::io::stderr()).status();
    if !status.is_ok_and(|s| s.success()) || !answers(&remote.url) {
        let file = path().map(|p| p.display().to_string()).unwrap_or_default();
        eprintln!("docent: the agent at {} isn't answering ({file}; DOCENT_LOCAL=1 docent uses this machine's)", remote.url);
    }
}

fn answers(url: &str) -> bool {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .and_then(|c| c.get(format!("{url}/health")).send())
        .is_ok_and(|r| r.status().is_success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_names_a_url_and_how_to_reach_it() {
        let text = "# written by nearbox up\nurl = http://localhost:38540/\nconnect=cd /x && npx tsx src/forward.ts --detach\n";
        assert_eq!(
            parse(text),
            Some(Remote {
                url: "http://localhost:38540".into(),
                connect: Some("cd /x && npx tsx src/forward.ts --detach".into()),
            })
        );
        assert_eq!(parse("url=http://box:1\n"), Some(Remote { url: "http://box:1".into(), connect: None }));
    }

    #[test]
    fn without_a_url_there_is_nothing_to_use() {
        assert_eq!(parse(""), None);
        assert_eq!(parse("connect=true\nurl=\n"), None);
        assert_eq!(parse("nonsense\n"), None);
    }
}
