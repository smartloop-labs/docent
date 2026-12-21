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
//!
//! `/workspace` writes it too: the workspace's own address,
//! `https://<hash>.smartloop.ai`, and its name (`workspace=`), so the next run
//! talks to the same one. Choosing this machine removes it.

use std::path::PathBuf;
use std::sync::RwLock;
use std::time::Duration;

/// The agent the file names.
#[derive(Clone, Debug, PartialEq)]
pub struct Remote {
    /// Its base URL, without a trailing slash.
    pub url: String,
    /// Run through the shell when it can't be reached: opens a tunnel, starts
    /// a stopped machine.
    pub connect: Option<String>,
    /// The smartloop workspace it is, when `/workspace` chose it.
    pub workspace: Option<String>,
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
    let mut workspace = None;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let Some((key, value)) = line.split_once('=') else { continue };
        let value = value.trim();
        match key.trim() {
            "url" if !value.is_empty() => url = Some(value.trim_end_matches('/').to_string()),
            "connect" if !value.is_empty() => connect = Some(value.to_string()),
            "workspace" if !value.is_empty() => workspace = Some(value.to_string()),
            _ => {}
        }
    }
    Some(Remote { url: url?, connect, workspace })
}

/// The file's agent, read once, then as `/workspace` sets it.
static REMOTE: RwLock<Option<Option<Remote>>> = RwLock::new(None);

/// The agent to use in place of the local one; `None` without the file, or
/// with `DOCENT_LOCAL=1`.
pub fn get() -> Option<Remote> {
    if let Some(known) = REMOTE.read().ok()?.as_ref() {
        return known.clone();
    }
    let read = if std::env::var("DOCENT_LOCAL").is_ok_and(|v| v == "1") {
        None
    } else {
        path().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|t| parse(&t))
    };
    let mut slot = REMOTE.write().ok()?;
    slot.get_or_insert(read).clone()
}

/// Talk to `workspace`'s agent at `url` from now on, in this run and the
/// next: the file is written with both.
pub fn use_workspace(workspace: &str, url: &str) -> std::io::Result<()> {
    let remote = Remote { url: url.trim_end_matches('/').to_string(), connect: None, workspace: Some(workspace.to_string()) };
    let file = path().ok_or_else(|| std::io::Error::other("no config folder"))?;
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&file, format!("# written by docent /workspace\nurl={}\nworkspace={}\n", remote.url, workspace))?;
    set(Some(remote));
    Ok(())
}

/// Talk to this machine's agent from now on: the file goes.
pub fn use_local() -> std::io::Result<()> {
    if let Some(file) = path() {
        match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    set(None);
    Ok(())
}

fn set(remote: Option<Remote>) {
    if let Ok(mut slot) = REMOTE.write() {
        *slot = Some(remote);
    }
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
                workspace: None,
            })
        );
        assert_eq!(parse("url=http://box:1\n"), Some(Remote { url: "http://box:1".into(), connect: None, workspace: None }));
    }

    #[test]
    fn a_workspace_is_named_with_its_address() {
        let text = "# written by docent /workspace\nurl=https://abc.smartloop.ai/\nworkspace=research\n";
        assert_eq!(
            parse(text),
            Some(Remote { url: "https://abc.smartloop.ai".into(), connect: None, workspace: Some("research".into()) })
        );
    }

    #[test]
    fn without_a_url_there_is_nothing_to_use() {
        assert_eq!(parse(""), None);
        assert_eq!(parse("connect=true\nurl=\n"), None);
        assert_eq!(parse("nonsense\n"), None);
    }
}
