//! What a task did, kept as it runs and summarized once it settles.
//!
//! A task is the user's prompt and everything it sets going: tool rounds,
//! files written, commands and checks, fix rounds. The agent's last reply
//! often says little more than "Done.", so once nothing more is coming the
//! record goes to the agent's `/v1/chat/summary`, and a plain summary built
//! here stands in when that can't answer.

use std::time::Duration;

use reqwest::blocking::Client;
use serde_json::{Value, json};

/// The end of a failed command's output kept for the summary, in
/// characters.
const OUTPUT_KEPT: usize = 250;

/// The start of each command kept for the summary, in characters.
const COMMAND_KEPT: usize = 120;

/// Programs that only look around: a script of nothing else changes
/// nothing, and the files it led to are in the record already.
/// `sed` is one too, unless it edits in place.
const EXPLORING: &[&str] = &["ls", "cat", "grep", "rg", "find", "head", "tail", "wc", "pwd", "tree", "sed"];

/// Programs that do nothing worth keeping either way, in a script that
/// looks around: `cd x && grep …`, `grep … || echo "none"`.
const INCIDENTAL: &[&str] = &["cd", "echo"];

/// `git` subcommands that only look.
const GIT_LOOKING: &[&str] = &["status", "diff", "log", "show"];

/// Programs that cut down what a command printed, on the end of its pipe:
/// `cargo test 2>&1 | tail -10` is `cargo test` run again.
const FILTERS: &[&str] = &["head", "tail", "grep"];

/// How long the summary may take before the plain one stands in.
const SUMMARY_TIMEOUT: Duration = Duration::from_secs(30);

/// Files the plain summary names; the rest are counted.
const FILES_NAMED: usize = 4;

#[derive(Debug, Clone, PartialEq)]
struct FileChange {
    path: String,
    created: bool,
    added: usize,
    removed: usize,
}

#[derive(Debug, Clone, PartialEq)]
struct Command {
    command: String,
    /// `None` when a signal or the user ended it.
    exit_code: Option<i32>,
    output: String,
}

#[derive(Debug, Clone, PartialEq)]
struct Check {
    command: String,
    passed: bool,
}

/// What one task did so far.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskRecord {
    request: String,
    reply: String,
    files: Vec<FileChange>,
    commands: Vec<Command>,
    checks: Vec<Check>,
}

impl TaskRecord {
    pub fn new(request: &str) -> Self {
        TaskRecord { request: request.to_string(), ..Self::default() }
    }

    /// A file written: a second write of the same file adds to the first,
    /// and a file the task made stays made.
    pub fn file(&mut self, path: &str, created: bool, added: usize, removed: usize) {
        match self.files.iter_mut().find(|f| f.path == path) {
            Some(file) => {
                file.added += added;
                file.removed += removed;
            }
            None => self.files.push(FileChange { path: path.to_string(), created, added, removed }),
        }
    }

    /// A command that ended, with the end of what it printed if it didn't
    /// succeed. Only the latest run of each counts, as fix rounds run it
    /// again, and scripts that only look around aren't kept at all. A
    /// leading `cd <dir> &&` goes, as commands run in the project anyway,
    /// and so do filters on the end that only cut down what it printed.
    /// Only its first line is kept, as scripts can carry whole files.
    pub fn command(&mut self, command: &str, exit_code: Option<i32>, output: &str) {
        let command = without_filters(without_cd(command));
        if exploring(command) {
            return;
        }
        let output = if exit_code == Some(0) { String::new() } else { tail(output.trim(), OUTPUT_KEPT) };
        let command = shortened(command);
        self.commands.retain(|c| c.command != command);
        self.commands.push(Command { command, exit_code, output });
    }

    /// A check of the result: only the latest of each counts, as fix rounds
    /// run it again.
    pub fn check(&mut self, command: &str, passed: bool) {
        self.checks.retain(|c| c.command != command);
        self.checks.push(Check { command: command.to_string(), passed });
    }

    /// The agent's latest reply, its prose without code.
    pub fn reply(&mut self, prose: &str) {
        self.reply = prose.trim().to_string();
    }

    /// Whether the task is done work worth summing up: it changed files or
    /// checked them, and isn't waiting on a question to the user. Answers,
    /// lookups and questions are their own summary.
    pub fn worth_summarizing(&self) -> bool {
        let changed = !self.files.is_empty() || !self.checks.is_empty();
        changed && !self.reply.ends_with('?')
    }

    /// The `/v1/chat/summary` request for it.
    pub fn body(&self, project: &str) -> Value {
        json!({
            "project_id": project,
            "request": self.request,
            "reply": self.reply,
            "files": self.files.iter().map(|f| json!({
                "path": f.path,
                "change": if f.created { "created" } else { "updated" },
                "added": f.added,
                "removed": f.removed,
            })).collect::<Vec<_>>(),
            "commands": self.commands.iter().map(|c| json!({
                "command": c.command,
                "exit_code": c.exit_code,
                "output": c.output,
            })).collect::<Vec<_>>(),
            "checks": self.checks.iter().map(|c| json!({"command": c.command, "passed": c.passed})).collect::<Vec<_>>(),
        })
    }

    /// A summary from the record alone, for when the agent can't write one:
    /// "Created src/a.rs (+12 −0). Ran 2 commands. `cargo test` passed."
    pub fn plain(&self) -> String {
        let mut sentences = Vec::new();
        if !self.files.is_empty() {
            let mut named: Vec<String> = self
                .files
                .iter()
                .take(FILES_NAMED)
                .map(|f| format!("{} {} (+{} −{})", if f.created { "created" } else { "updated" }, f.path, f.added, f.removed))
                .collect();
            if self.files.len() > FILES_NAMED {
                named.push(format!("{} more", self.files.len() - FILES_NAMED));
            }
            sentences.push(capitalized(&named.join(", ")));
        }
        if !self.commands.is_empty() {
            let failed: Vec<&str> = self
                .commands
                .iter()
                .filter(|c| c.exit_code != Some(0))
                .map(|c| c.command.trim_end_matches('…'))
                .collect();
            let ran = match self.commands.len() {
                1 => "Ran 1 command".to_string(),
                n => format!("Ran {} commands", n),
            };
            sentences.push(match failed.as_slice() {
                [] => ran,
                [one] => format!("{}; `{}` failed", ran, one),
                more => format!("{}; {} failed", ran, more.len()),
            });
        }
        for check in &self.checks {
            sentences.push(format!("`{}` {}", check.command, if check.passed { "passed" } else { "failed" }));
        }
        let mut out = sentences.join(". ");
        if !out.is_empty() {
            out.push('.');
        }
        out
    }
}

/// The agent's summary of the task in `body`, asked of the agent at `api`
/// (its `/v1` URL): `None` when it has none to give, an error when it
/// can't be asked (an older agent has no such call).
pub fn summarize(client: &Client, api: &str, body: &Value) -> Result<Option<String>, String> {
    let response = client
        .post(format!("{}/chat/summary", api))
        .timeout(SUMMARY_TIMEOUT)
        .json(body)
        .send()
        .map_err(|e| format!("Failed to summarize: {}", e))?;
    if !response.status().is_success() {
        return Err(format!("Failed to summarize: {}", response.status()));
    }
    let reply: Value = response.json().map_err(|e| format!("Failed to summarize: {}", e))?;
    Ok(reply["summary"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Whether every part of the script `command` runs a program in
/// `EXPLORING`, writing nothing: `grep -rn x . | head` is, while
/// `cat > a.rs` and `ls && cargo build` aren't.
fn exploring(command: &str) -> bool {
    // Output thrown away writes nothing.
    let command = command.replace("2>&1", "").replace("2>/dev/null", "").replace(">/dev/null", "");
    if command.contains('>') {
        return false;
    }
    let mut parts = command.split(['\n', '|', '&', ';']).map(str::trim).filter(|p| !p.is_empty()).peekable();
    parts.peek().is_some()
        && parts.all(|part| {
            let mut words = part.split_whitespace();
            let asking = part.split_whitespace().any(|w| w == "--help" || w == "--version");
            match words.next() {
                _ if asking => true,
                Some("sed") => !words.any(|w| w.starts_with("-i") || w.starts_with("--in-place")),
                Some("git") => words.next().is_some_and(|sub| GIT_LOOKING.contains(&sub)),
                Some(program) => EXPLORING.contains(&program) || INCIDENTAL.contains(&program),
                None => false,
            }
        })
}

/// The first line of `command`, at most `COMMAND_KEPT` characters of it,
/// marked when cut: a heredoc or a `sed` script carries what it writes.
fn shortened(command: &str) -> String {
    let first = command.lines().next().unwrap_or_default().trim_end();
    let cut = first.char_indices().nth(COMMAND_KEPT).map(|(at, _)| at);
    match cut {
        Some(at) => format!("{}…", &first[..at]),
        None if first.len() < command.trim_end().len() => format!("{first}…"),
        None => first.to_string(),
    }
}

/// `command` without the filters on the end of its pipe, and a `2>&1`
/// feeding them: `cargo clippy 2>&1 | grep -A 30 "a\|b"` is `cargo
/// clippy`. A command that is only a filter is left as it is.
fn without_filters(command: &str) -> &str {
    let mut rest = command.trim_end();
    while let Some(at) = last_pipe(rest) {
        let filter = rest[at + 1..].trim();
        let program = filter.split_whitespace().next().unwrap_or_default();
        let head = rest[..at].trim_end();
        if !FILTERS.contains(&program) || filter.contains('>') || head.is_empty() {
            break;
        }
        rest = head;
    }
    rest.strip_suffix("2>&1").map_or(rest, str::trim_end)
}

/// Where the last `|` piping one program into the next is, outside quotes
/// and not half of an `||`.
fn last_pipe(command: &str) -> Option<usize> {
    let bytes = command.as_bytes();
    let (mut quote, mut escaped, mut last) = (None, false, None);
    for (i, &b) in bytes.iter().enumerate() {
        match (quote, b) {
            _ if escaped => escaped = false,
            (_, b'\\') => escaped = true,
            (None, b'\'' | b'"') => quote = Some(b),
            (Some(q), _) if b == q => quote = None,
            (None, b'|') => {
                let doubled = bytes.get(i + 1) == Some(&b'|') || (i > 0 && bytes[i - 1] == b'|');
                last = if doubled { last } else { Some(i) };
            }
            _ => {}
        }
    }
    last
}

/// `command` without the `cd <dir> &&` it starts with, if any: models
/// start every command in the project's folder, by its whole path.
fn without_cd(command: &str) -> &str {
    let mut rest = command.trim_start();
    while let Some(after) = rest.strip_prefix("cd ") {
        match after.split_once("&&") {
            Some((dir, then)) if !dir.contains(['\n', ';', '|']) => rest = then.trim_start(),
            _ => break,
        }
    }
    rest
}

/// The last `max` characters of `text`, marked when cut.
fn tail(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let at = text.char_indices().nth(count - max).map_or(0, |(i, _)| i);
    format!("…{}", &text[at..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worked() -> TaskRecord {
        let mut task = TaskRecord::new("add a --verbose flag");
        task.file("src/main.rs", false, 10, 2);
        task.command("cargo build", Some(0), "Finished");
        task.check("cargo test", false);
        task.file("src/main.rs", false, 2, 1);
        task.check("cargo test", true);
        task.reply("Done.");
        task
    }

    #[test]
    fn writes_and_checks_of_the_same_file_add_up() {
        let task = worked();
        assert_eq!(task.files, vec![FileChange { path: "src/main.rs".into(), created: false, added: 12, removed: 3 }]);
        assert_eq!(task.checks, vec![Check { command: "cargo test".into(), passed: true }], "the latest run counts");
    }

    #[test]
    fn a_file_made_stays_made() {
        let mut task = TaskRecord::new("x");
        task.file("a.rs", true, 3, 0);
        task.file("a.rs", false, 1, 1);
        assert!(task.files[0].created);
    }

    /// The `/v1/chat/summary` request as smartloop's `TaskSummaryRequest`
    /// reads it: smartloop's tests parse the same file, so a field renamed
    /// on either side fails a test rather than every summary.
    const CONTRACT: &str = include_str!("../tests/fixtures/task-summary-request.json");

    #[test]
    fn the_body_keeps_to_the_summary_contract() {
        let mut task = worked();
        task.file("src/cli.rs", true, 40, 0);
        task.command("cargo run", None, "");
        let contract: Value = serde_json::from_str(CONTRACT).expect("the fixture is JSON");
        assert_eq!(task.body("p1"), contract);
    }

    /// A one-request HTTP server on a free port answering `status` with
    /// `body`: its `/v1` URL, and the request it got once answered.
    fn agent(status: &str, body: &str) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let response = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let served = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let (mut head, mut length) = (String::new(), 0);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
                if line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let mut sent = vec![0; length];
            reader.read_exact(&mut sent).unwrap();
            reader.get_mut().write_all(response.as_bytes()).unwrap();
            format!("{}{}", head.lines().next().unwrap_or_default(), String::from_utf8(sent).unwrap())
        });
        (url, served)
    }

    #[test]
    fn the_summary_is_asked_of_the_agent_and_read_from_its_answer() {
        let body = worked().body("p1");
        let ask = |status: &str, answer: &str| {
            let (url, served) = agent(status, answer);
            let got = summarize(&Client::new(), &url, &body);
            (got, served.join().unwrap())
        };
        let (got, request) = ask("200 OK", r#"{"summary": "  - Added a --verbose flag\n"}"#);
        assert_eq!(got, Ok(Some("- Added a --verbose flag".into())));
        assert!(request.starts_with("POST /v1/chat/summary HTTP/1.1"), "{}", request);
        let sent: Value = serde_json::from_str(&request[request.find('{').unwrap()..]).unwrap();
        assert_eq!(sent, body);
        // None to give: the plain summary stands in, with nothing wrong.
        assert_eq!(ask("200 OK", r#"{"summary": null}"#).0, Ok(None));
        assert_eq!(ask("200 OK", r#"{"summary": "  "}"#).0, Ok(None));
        // Not asked: why, for the user.
        assert_eq!(ask("404 Not Found", "").0, Err("Failed to summarize: 404 Not Found".into()));
        assert_eq!(ask("500 Internal Server Error", "{}").0, Err("Failed to summarize: 500 Internal Server Error".into()));
        assert!(ask("200 OK", "not json").0.is_err_and(|e| e.starts_with("Failed to summarize: ")));
    }

    #[test]
    fn the_body_is_what_the_agent_reads() {
        let body = worked().body("p1");
        assert_eq!(body["project_id"], "p1");
        assert_eq!(body["request"], "add a --verbose flag");
        assert_eq!(body["reply"], "Done.");
        assert_eq!(body["files"][0], json!({"path": "src/main.rs", "change": "updated", "added": 12, "removed": 3}));
        assert_eq!(body["commands"][0], json!({"command": "cargo build", "exit_code": 0, "output": ""}));
        assert_eq!(body["checks"], json!([{"command": "cargo test", "passed": true}]));
    }

    #[test]
    fn only_the_end_of_an_output_is_kept() {
        let mut task = TaskRecord::new("x");
        task.command("make", Some(1), &format!("{}error: at the end", "x".repeat(OUTPUT_KEPT * 2)));
        let output = &task.commands[0].output;
        assert!(output.ends_with("error: at the end") && output.starts_with('…'));
        assert_eq!(output.chars().count(), OUTPUT_KEPT + 1);
    }

    #[test]
    fn a_success_keeps_no_output() {
        let mut task = TaskRecord::new("x");
        task.command("cargo build", Some(0), "Compiling\nFinished");
        task.command("cargo run", Some(101), "panic");
        task.command("cargo watch", None, "stopped here");
        let outputs: Vec<&str> = task.commands.iter().map(|c| c.output.as_str()).collect();
        assert_eq!(outputs, ["", "panic", "stopped here"]);
    }

    #[test]
    fn only_the_latest_run_of_a_command_counts() {
        let mut task = TaskRecord::new("x");
        task.command("cargo build", Some(101), "error[E0425]");
        task.command("cargo fmt", Some(0), "");
        task.command("cargo build", Some(0), "Finished");
        assert_eq!(
            task.commands,
            vec![
                Command { command: "cargo fmt".into(), exit_code: Some(0), output: String::new() },
                Command { command: "cargo build".into(), exit_code: Some(0), output: String::new() },
            ]
        );
    }

    #[test]
    fn exploring_is_not_recorded() {
        let mut task = TaskRecord::new("x");
        for looked in [
            "ls",
            "grep -rn x .",
            "cat a.rs | head -20",
            "ls src\ncat src/main.rs",
            "rg foo | wc -l",
            "cd /p && grep -n \"fn a\" src/main.rs || echo \"No matches found\"",
            "cd /p && sed -n '30,50p' src/main.rs",
            "grep -rn x . 2>/dev/null",
            "find . -name '*.rs' 2>&1 | head",
            "git status",
            "git diff src/main.rs",
            "rustc --version",
            "cargo run --help | head -20",
            "./target/debug/docent --help | head -20",
        ] {
            task.command(looked, Some(1), "nothing");
        }
        assert!(task.commands.is_empty(), "{:?}", task.commands);
        let kept = [
            "cat > a.rs",
            "grep x a.rs > hits",
            "ls && cargo build",
            "cargo test",
            "sed -i '' 37d src/main.rs",
            "echo x > a.rs",
            "git checkout src/main.rs",
            "git commit -m 'show it'",
        ];
        for command in kept {
            task.command(command, Some(0), "");
        }
        let recorded: Vec<&str> = task.commands.iter().map(|c| c.command.as_str()).collect();
        assert_eq!(recorded, kept);
    }

    #[test]
    fn only_the_start_of_a_long_command_is_kept() {
        let mut task = TaskRecord::new("x");
        task.command("cat > temp.rs << 'EOF'\n/// a doc comment\nfn tail() {}\nEOF", Some(0), "");
        task.command(&format!("sed -i '' '289c\\ {}' src/summary.rs", "x".repeat(200)), Some(1), "sed: error");
        task.command("cargo build  \n", Some(0), "");
        let recorded: Vec<&str> = task.commands.iter().map(|c| c.command.as_str()).collect();
        assert_eq!(recorded[0], "cat > temp.rs << 'EOF'…");
        assert!(recorded[1].starts_with("sed -i '' '289c\\ xxx") && recorded[1].ends_with('…'), "{}", recorded[1]);
        assert_eq!(recorded[1].chars().count(), COMMAND_KEPT + 1);
        assert_eq!(recorded[2], "cargo build", "trailing blank lines aren't a cut");
    }

    #[test]
    fn filters_on_the_end_are_left_out() {
        let mut task = TaskRecord::new("x");
        task.command("cargo clippy --all-targets 2>&1 | head -n 30", Some(0), "");
        task.command(r#"cargo clippy --all-targets 2>&1 | grep -A 30 "a\|b""#, Some(0), "");
        task.command("cargo test --quiet 2>&1 | tail -10", Some(101), "1 failed");
        task.command("cargo clippy --all-targets", Some(1), "warning");
        task.command("cargo test --quiet", Some(0), "");
        task.command("make || grep x log", Some(2), "");
        task.command("cargo build | grep error > errors", Some(0), "");
        task.command("cargo run | sort", Some(0), "");
        let recorded: Vec<(&str, Option<i32>)> = task.commands.iter().map(|c| (c.command.as_str(), c.exit_code)).collect();
        assert_eq!(
            recorded,
            [
                ("cargo clippy --all-targets", Some(1)),
                ("cargo test --quiet", Some(0)),
                ("make || grep x log", Some(2)),
                ("cargo build | grep error > errors", Some(0)),
                ("cargo run | sort", Some(0)),
            ],
            "a filtered run is the same command, the latest counting"
        );
        assert_eq!(without_filters("grep x a.rs | head"), "grep x a.rs");
        assert_eq!(without_filters("| head"), "| head");
    }

    #[test]
    fn a_leading_cd_is_left_out() {
        let mut task = TaskRecord::new("x");
        task.command("cd /Users/me/src/p && cargo clippy --all-targets", Some(0), "");
        task.command("cd /p && cd sub && cargo build", Some(101), "error");
        task.command("cargo clippy --all-targets", Some(1), "warning");
        task.command("cd /p; make", Some(0), "");
        task.command("cd\n/p && make", Some(0), "");
        let recorded: Vec<(&str, Option<i32>)> = task.commands.iter().map(|c| (c.command.as_str(), c.exit_code)).collect();
        assert_eq!(
            recorded,
            [("cargo build", Some(101)), ("cargo clippy --all-targets", Some(1)), ("cd /p; make", Some(0)), ("cd…", Some(0))],
            "the same command with and without the cd is one command"
        );
    }

    #[test]
    fn only_finished_changes_are_worth_summarizing() {
        assert!(worked().worth_summarizing());

        let mut answer = TaskRecord::new("what does this do?");
        answer.reply("It parses flags.");
        assert!(!answer.worth_summarizing(), "a plain answer");

        let mut lookup = TaskRecord::new("add a CONTRIBUTING.md");
        lookup.command("grep -rn DEV- .", Some(0), "");
        assert!(!lookup.worth_summarizing(), "commands alone change nothing");

        let mut asking = worked();
        asking.reply("Which prefix format do you use?");
        assert!(!asking.worth_summarizing(), "it waits on the user");
    }

    #[test]
    fn the_plain_summary_says_what_changed_ran_and_passed() {
        assert_eq!(worked().plain(), "Updated src/main.rs (+12 −3). Ran 1 command. `cargo test` passed.");

        let mut task = TaskRecord::new("x");
        for i in 0..6 {
            task.file(&format!("f{i}.rs"), true, 1, 0);
        }
        task.command("ls", Some(0), "");
        task.command("cargo run\n--release", Some(101), "panic");
        assert_eq!(
            task.plain(),
            "Created f0.rs (+1 −0), created f1.rs (+1 −0), created f2.rs (+1 −0), created f3.rs (+1 −0), 2 more. \
             Ran 1 command; `cargo run` failed."
        );
    }
}
