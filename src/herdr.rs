//! Reports docent's state to Herdr, the terminal workspace manager, when
//! docent runs in one of its panes.
//!
//! Herdr starts each pane with `HERDR_ENV=1`, the pane's id and its API
//! socket; an agent says what it's doing with `pane.report_agent` requests,
//! one JSON line each, over that socket. Nothing to set up: outside Herdr
//! none of this runs. Reports go from a thread of their own and are best
//! effort, so a Herdr that's gone never holds up the app.

use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

/// Who the reports come from and which agent they're about.
const AGENT: &str = "docent";
const SOURCE: &str = "herdr:docent";
/// How long one request may take, connecting and answering both.
const TIMEOUT: Duration = Duration::from_millis(500);

/// What Herdr shows for the pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// At the prompt, waiting for the user's next request.
    Idle,
    /// Answering, or running a command.
    Working,
    /// Waiting on the user to approve a command or give a password.
    Blocked,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Working => "working",
            State::Blocked => "blocked",
        }
    }
}

enum Message {
    Request(Value),
    /// Send what's queued, then say so.
    Flush(Sender<()>),
}

struct Reporter {
    pane: String,
    sender: Sender<Message>,
    /// The state last reported and the session it was for: a report goes
    /// only when either changes.
    last: std::sync::Mutex<(Option<State>, String)>,
}

static REPORTER: OnceLock<Reporter> = OnceLock::new();

/// Start reporting when running in a Herdr pane.
pub fn init() {
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    if var("HERDR_ENV").as_deref() != Some("1") {
        return;
    }
    let (Some(pane), Some(socket)) = (var("HERDR_PANE_ID"), var("HERDR_SOCKET_PATH")) else { return };
    let (sender, receiver) = mpsc::channel();
    let spawned = std::thread::Builder::new().name("herdr".into()).spawn(move || deliver(&socket, receiver));
    if spawned.is_ok() {
        let _ = REPORTER.set(Reporter { pane, sender, last: Default::default() });
    }
}

/// The conversation is now `session`, which `docent -s` resumes.
pub fn session(session: &str) {
    let Some(reporter) = REPORTER.get() else { return };
    reporter.send(
        "pane.report_agent_session",
        json!({"agent_session_id": session, "resume_argv": ["docent", "-s", session]}),
    );
    if let Ok(mut last) = reporter.last.lock() {
        *last = (None, session.to_string());
    }
}

/// Docent is now `state`; said to Herdr only when it changed.
pub fn state(state: State) {
    let Some(reporter) = REPORTER.get() else { return };
    let Ok(mut last) = reporter.last.lock() else { return };
    if last.0 == Some(state) {
        return;
    }
    last.0 = Some(state);
    let mut params = json!({"state": state.name()});
    // None yet while setup finds the project.
    if !last.1.is_empty() {
        params["agent_session_id"] = last.1.clone().into();
    }
    drop(last);
    reporter.send("pane.report_agent", params);
}

/// Docent is leaving the pane: Herdr goes back to watching it as a shell.
/// Waits a moment for the reports still queued.
pub fn release() {
    let Some(reporter) = REPORTER.get() else { return };
    reporter.send("pane.release_agent", json!({}));
    let (done, flushed) = mpsc::channel();
    if reporter.sender.send(Message::Flush(done)).is_ok() {
        let _ = flushed.recv_timeout(TIMEOUT * 2);
    }
}

impl Reporter {
    fn send(&self, method: &str, params: Value) {
        let _ = self.sender.send(Message::Request(request(method, &self.pane, params)));
    }
}

/// A request in Herdr's shape: the pane, who reports and an ordering `seq`
/// alongside `params`.
fn request(method: &str, pane: &str, mut params: Value) -> Value {
    let seq = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or_default();
    params["pane_id"] = pane.into();
    params["source"] = SOURCE.into();
    params["agent"] = AGENT.into();
    params["seq"] = seq.into();
    json!({"id": format!("{SOURCE}:{seq}"), "method": method, "params": params})
}

/// Send each request as it comes, a connection each, as Herdr's own
/// integrations do.
fn deliver(socket: &str, receiver: Receiver<Message>) {
    for message in receiver {
        match message {
            Message::Request(request) => send_one(socket, &request),
            Message::Flush(done) => {
                let _ = done.send(());
            }
        }
    }
}

#[cfg(unix)]
fn send_one(socket: &str, request: &Value) {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    let Ok(mut stream) = UnixStream::connect(socket) else { return };
    let _ = stream.set_write_timeout(Some(TIMEOUT));
    let _ = stream.set_read_timeout(Some(TIMEOUT));
    if stream.write_all(format!("{request}\n").as_bytes()).is_ok() {
        // The answer is only waited for, so the next request comes after.
        let _ = stream.read(&mut [0; 4096]);
    }
}

#[cfg(not(unix))]
fn send_one(_socket: &str, _request: &Value) {}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};

    #[test]
    fn a_request_names_the_pane_the_agent_and_its_order() {
        let first = request("pane.report_agent", "w1:p1", json!({"state": "working"}));
        assert_eq!(first["method"], "pane.report_agent");
        let params = &first["params"];
        assert_eq!((&params["pane_id"], &params["agent"], &params["source"]), (&json!("w1:p1"), &json!("docent"), &json!("herdr:docent")));
        assert_eq!(params["state"], "working");
        let second = request("pane.report_agent", "w1:p1", json!({}));
        assert!(second["params"]["seq"].as_u64() > first["params"]["seq"].as_u64());
    }

    #[test]
    fn requests_reach_the_socket_one_line_each() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("herdr.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let received: Arc<Mutex<Vec<Value>>> = Arc::default();
        let store = received.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                store.lock().unwrap().push(serde_json::from_str(&line).unwrap());
                (&stream).write_all(b"{\"result\":{}}\n").unwrap();
            }
        });
        let (sender, receiver) = mpsc::channel();
        let socket = path.to_string_lossy().into_owned();
        std::thread::spawn(move || deliver(&socket, receiver));

        for state in ["working", "blocked"] {
            sender.send(Message::Request(request("pane.report_agent", "w1:p1", json!({"state": state})))).unwrap();
        }
        let (done, flushed) = mpsc::channel();
        sender.send(Message::Flush(done)).unwrap();
        flushed.recv_timeout(Duration::from_secs(5)).unwrap();

        let states: Vec<Value> = received.lock().unwrap().iter().map(|r| r["params"]["state"].clone()).collect();
        assert_eq!(states, vec![json!("working"), json!("blocked")]);
    }

    #[test]
    fn a_herdr_that_is_gone_is_passed_over() {
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || deliver("/nonexistent/herdr.sock", receiver));
        sender.send(Message::Request(request("pane.report_agent", "w1:p1", json!({"state": "idle"})))).unwrap();
        let (done, flushed) = mpsc::channel();
        sender.send(Message::Flush(done)).unwrap();
        flushed.recv_timeout(Duration::from_secs(2)).unwrap();
    }
}
