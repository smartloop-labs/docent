//! `docent run` as a full-screen app, laid out like Claude Code:
//!
//! ```text
//! > what is the capital of France?
//!
//! ■ Paris is the capital of France.
//!
//!   References
//!   [1] https://en.wikipedia.org/wiki/Paris
//!   ⎿  sl-mini · 7 tokens · 0.4 tok/s · 16s
//!
//! [-] Reading en.wikipedia.org… (4s)
//! ╭──────────────────────────────────────────────────────╮
//! │ > _                                                  │
//! ╰──────────────────────────────────────────────────────╯
//!   [enter] send  [esc] interrupt  [?] shortcuts
//! ```
//!
//! The conversation fills the screen. The agent's steps (`chat.status`)
//! show on the live status line above the prompt, with what's running and
//! for how long, and a line per running download; a finished reply keeps
//! only the model that answered.
//! First-run setup (framework, agent, embeddings, chat model) shows as the
//! checklist under the banner before chat opens. Models and status open
//! as panels under the prompt.
//!
//! Blocking work (setup, the agent's REST calls, model downloads) runs on
//! plain threads and reports through a channel, so quitting never waits for
//! a download to finish.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    MouseButton, MouseEvent, MouseEventKind,
};
use futures_util::StreamExt;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Padding, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, Wrap};
use ratatui::{DefaultTerminal, Frame};
use reqwest::blocking::Client;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::chat::{self, ChatEvent, TurnStats};
use crate::progress::{self, Steps, format_duration, format_size};
use crate::usage::{CreditUsage, SearchUsage};
use crate::{ModelRow, apidocs, docent, files, framework, lsp, mcp, prerun, skills, summary};

const TICK: Duration = Duration::from_millis(100);
/// How often the welcome card's agent state is re-read.
const AGENT_EVERY: Duration = Duration::from_secs(3);
/// How often an unchanged `agent_state` is sent again, so a monitor can
/// tell a long wait from a docent that's gone.
const STATE_REPEAT: Duration = Duration::from_secs(15);
/// The most lines the prompt grows to before it scrolls.
const PROMPT_LINES: u16 = 6;
/// Lines one wheel notch scrolls, and one page key.
const WHEEL_LINES: u16 = 3;
const PAGE_LINES: u16 = 10;
/// How long after an Esc a second one clears the prompt. Generous, since a
/// quick double press can reach us as one Esc (crossterm reads two ESC bytes
/// that arrive together as a single key); the footer then asks for another.
const DOUBLE_ESC: Duration = Duration::from_secs(2);
/// Cells in `/usage`'s bar.
const USAGE_BAR: usize = 30;
/// A bar turning in brackets.
const SPINNER: [&str; 4] = ["[-]", "[\\]", "[|]", "[/]"];

/// Run the app until the user quits, then print how the session went and
/// the command that resumes it with `--session`.
pub fn run(client: &Client, prompt: Option<String>, project: Option<String>, session: Option<String>) {
    let started = Instant::now();
    let asked = session.clone();
    // A session resumed goes back to its own project, unless one's asked for.
    let project = project.or_else(|| session.as_deref().and_then(crate::sessions::project_of));
    let runtime = tokio::runtime::Runtime::new()
        .unwrap_or_else(|e| crate::fail(format!("Failed to start async runtime: {}", e)));
    let mut terminal = ratatui::init();
    // The wheel scrolls the chat. Put mouse reporting back on a panic too,
    // or the shell gets escape codes for every move.
    // Dropping a file on the terminal pastes its path; bracketed paste
    // hands the app the whole path at once.
    let _ = crossterm::execute!(std::io::stdout(), EnableMouseCapture, EnableBracketedPaste);
    // Where the terminal supports it, have Shift+Enter reported apart from
    // Enter, for a new line in the prompt.
    let enhanced = crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
    if enhanced {
        let _ = crossterm::execute!(
            std::io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    }
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = crossterm::execute!(std::io::stdout(), DisableMouseCapture, DisableBracketedPaste);
        if enhanced {
            let _ = crossterm::execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
        }
        crate::telemetry::session_end("panic");
        crate::telemetry::shutdown();
        hook(info);
    }));
    let mut app = App::new(client.clone(), prompt, project, session);
    // A `sudo` in a command asks for its password here, at the prompt.
    let tx = app.tx.clone();
    let askpass = crate::askpass::Askpass::start(move |ask| {
        let _ = tx.send(AppEvent::Password(ask));
    });
    if let Some(askpass) = &askpass {
        let _ = COMMAND_ENV.set(askpass.env().to_vec());
    }
    app.askpass = askpass;
    let result = runtime.block_on(app.run(&mut terminal));
    let _ = crossterm::execute!(std::io::stdout(), DisableMouseCapture, DisableBracketedPaste);
    if enhanced {
        let _ = crossterm::execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
    }
    ratatui::restore();
    // A chat turn may still be streaming; don't wait for it.
    runtime.shutdown_background();
    // Herdr first: telemetry may wait on a slow collector.
    crate::herdr::release();
    crate::telemetry::session_end("quit");
    crate::telemetry::shutdown();
    // An agent this session started goes with it, unless another session
    // still uses it.
    if crate::is_local() && framework::stop_launched() {
        eprintln!("Stopped the agent this session started");
    }
    match result {
        Ok(mut exit) => {
            exit.resumed = asked.as_deref() == Some(exit.session.as_str());
            // `-s` alone finds the project again once it's recorded.
            exit.remembered = exit
                .project
                .as_ref()
                .is_some_and(|(id, _)| crate::sessions::project_of(&exit.session).as_deref() == Some(id.as_str()));
            let color = std::io::IsTerminal::is_terminal(&std::io::stderr());
            eprint!("{}", exit_screen(&exit, started.elapsed(), color));
        }
        Err(e) => crate::fail(e),
    }
}

/// How the chat ended, for the screen printed once the terminal is back.
struct Exit {
    session: String,
    /// The project chatted in, `(id, name)`, if one was opened.
    project: Option<(String, String)>,
    /// Messages sent in this session since it began or was last cleared.
    prompts: usize,
    /// Whether the session is the one asked for with `--session`, so it
    /// has history from before even with nothing sent this time.
    resumed: bool,
    /// Whether the session's project is recorded, so `--session` alone
    /// reopens it there; otherwise the command names the project too.
    remembered: bool,
}

/// What's printed on quitting: how long the chat ran and what it did, and
/// the command that picks the conversation up again, or that there's
/// nothing to pick up. Colors are palette slots, like the rest of docent.
fn exit_screen(exit: &Exit, elapsed: Duration, color: bool) -> String {
    let paint = |code: &str, text: &str| {
        if color { format!("\x1b[{}m{}\x1b[0m", code, text) } else { text.to_string() }
    };
    let dim = |text: &str| paint("2", text);
    let mut facts = vec![crate::progress::format_duration(elapsed)];
    match exit.prompts {
        0 => {}
        1 => facts.push("1 message".to_string()),
        n => facts.push(format!("{} messages", n)),
    }
    if let Some((_, name)) = &exit.project {
        facts.push(format!("project {}", name));
    }
    let mut out = String::from("\n");
    out.push_str(&format!("{} {}\n\n", paint("35", "■ Docent session ended"), dim(&format!("· {}", facts.join(" · ")))));
    if exit.prompts == 0 && !exit.resumed {
        out.push_str(&format!("{}\n\n", dim("Nothing was sent, so there's no conversation to resume.")));
        return out;
    }
    let mut command = String::from("docent");
    if let Some((id, _)) = exit.project.as_ref().filter(|_| !exit.remembered) {
        command.push_str(&format!(" -p {}", shell_word(id)));
    }
    command.push_str(&format!(" -s {}", shell_word(&exit.session)));
    out.push_str(&format!("{}\n", dim("Pick up this conversation where it left off:")));
    out.push_str(&format!("  {}\n\n", paint("1", &command)));
    out.push_str(&format!("{} {}\n", dim("Session ID:"), exit.session));
    out.push_str(&format!("{}\n\n", dim("Keep it to come back later; a plain `docent` starts a fresh session.")));
    out
}

/// `word`, quoted for a POSIX shell when it holds more than plain
/// characters, so the resume command pastes as it is.
fn shell_word(word: &str) -> String {
    let plain = !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:/@+=".contains(c));
    if plain { word.to_string() } else { format!("'{}'", word.replace('\'', "'\\''")) }
}

/// What background work reports to the app.
enum AppEvent {
    Setup(StepEvent),
    SetupDone(Result<(), String>),
    Projects(Result<Vec<serde_json::Value>, String>),
    /// The account's workspaces, for `/workspace`.
    Workspaces(Result<Vec<crate::workspaces::Workspace>, String>),
    /// Chat in this project from now on: one just created, imported, or
    /// named with `/project <name>`.
    SwitchProject(Project),
    Models(Result<Vec<ModelRow>, String>),
    /// A newer docent release than this one, for the footer.
    Update(String),
    /// The project's MCP servers, for `/mcp`.
    Mcp(Result<Vec<mcp::Server>, String>),
    Chat(ChatEvent),
    TurnDone(Result<TurnStats, String>),
    Download(usize, StepEvent),
    DownloadDone(usize),
    /// A command's `sudo` asks for a password.
    Password(crate::askpass::Ask),
    Notice(String),
    Warning(String),
    Error(String),
    Status(Vec<(String, String)>),
    /// The account's web search usage; `None` when signed out.
    Usage(Option<SearchUsage>),
    /// `/usage`: this month's credits, read with the searches.
    Credits(Option<CreditUsage>),
    /// The folder's skills went to the project: list them again.
    SkillsPushed,
    /// What the agent is doing for this project, for the welcome card;
    /// `None` when it doesn't answer.
    Agent(Option<String>, Option<crate::AgentState>),
    /// Who's signed in, for the welcome card; `None` when no one is.
    Account(Option<String>),
    /// The MCP servers of this project, by id, for the welcome card.
    Connections(String, Vec<mcp::Server>),
    /// The skills of this project, by id, for the slash-command hints.
    Skills(String, Vec<(String, String)>),
    /// A shell run's process is up: its run's id and process id, for a
    /// stop.
    Started(usize, u32),
    /// A shell run printed more: its run's id, and all it printed so far.
    Printed(usize, String),
    /// A `!command` finished: its run's id, its output and how it ended.
    /// `None` when it goes on in the background, told once; its end comes
    /// later as another `Shell`.
    Shell(usize, String, Option<Ended>),
    /// A turn's files were uploaded: their ids, for its tool rounds.
    Uploaded(Vec<String>),
    /// A reply's script finished, or went on in the background: as
    /// `Shell`, with the project it ran for.
    Ran(usize, String, String, Option<Ended>),
    /// A reply's scripts left unrun, as one before them failed or was
    /// stopped: off the running list, and out of the chat.
    Unrun(Vec<usize>),
    /// A check of the project after files were written: its shell entry's
    /// id, output and end.
    Check(usize, String, Ended),
    /// The language servers' errors in the files written: the check's id,
    /// the servers asked, and what they report.
    Diagnostics(usize, Vec<&'static str>, Vec<lsp::Problem>),
    /// The pre-run skill's lookup is done: the turn it held goes now.
    PreRun(Box<PreRun>),
}

/// One `Steps` call, carried from a worker thread to the app.
#[derive(Clone)]
enum StepEvent {
    Add(String),
    Name(usize, String),
    Detail(usize, String),
    Start(usize),
    Note(usize, String),
    Progress(usize, u64, u64),
    Warn(String),
    Done(usize),
    Fail(usize, String),
}

/// `Steps` for a worker thread: each call goes to the app as an event.
struct Remote {
    tx: UnboundedSender<AppEvent>,
    wrap: Box<dyn Fn(StepEvent) -> AppEvent + Send>,
    count: usize,
}

impl Remote {
    fn new(tx: UnboundedSender<AppEvent>, wrap: impl Fn(StepEvent) -> AppEvent + Send + 'static) -> Self {
        Remote { tx, wrap: Box::new(wrap), count: 0 }
    }

    fn send(&self, event: StepEvent) {
        let _ = self.tx.send((self.wrap)(event));
    }
}

impl Steps for Remote {
    fn add(&mut self, label: &str) -> usize {
        self.send(StepEvent::Add(label.to_string()));
        self.count += 1;
        self.count - 1
    }
    fn add_name(&mut self, step: usize, name: &str) {
        self.send(StepEvent::Name(step, name.to_string()));
    }
    fn set_detail(&mut self, step: usize, detail: &str) {
        self.send(StepEvent::Detail(step, detail.to_string()));
    }
    fn start(&mut self, step: usize) {
        self.send(StepEvent::Start(step));
    }
    fn note(&mut self, step: usize, detail: &str) {
        self.send(StepEvent::Note(step, detail.to_string()));
    }
    fn progress(&mut self, step: usize, done: u64, total: u64) {
        self.send(StepEvent::Progress(step, done, total));
    }
    fn warn(&mut self, text: &str) {
        self.send(StepEvent::Warn(text.to_string()));
    }
    fn done(&mut self, step: usize) {
        self.send(StepEvent::Done(step));
    }
    /// The app shows the failure; this worker has nothing left to do, so it
    /// waits until the process exits.
    fn fail(&mut self, step: usize, message: String) -> ! {
        self.send(StepEvent::Fail(step, message));
        loop {
            std::thread::park();
        }
    }
    fn len(&self) -> usize {
        self.count
    }
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Pending,
    Active,
    Done,
    Failed,
}

struct StepRow {
    label: String,
    state: State,
    detail: String,
    /// Bytes so far and in all, while the step's bar shows.
    bytes: Option<(u64, u64)>,
    downloaded: Option<u64>,
    started: Option<Instant>,
}

/// A checklist drawn in the app, fed by `StepEvent`s: the same rows as
/// `progress::Checklist` draws on stderr.
struct StepList {
    steps: Vec<StepRow>,
    started: Instant,
    /// How long it took, once every step is done.
    took: Option<Duration>,
    failure: Option<String>,
}

impl StepList {
    fn new() -> Self {
        StepList { steps: Vec::new(), started: Instant::now(), took: None, failure: None }
    }

    fn apply(&mut self, event: StepEvent) {
        match event {
            StepEvent::Add(label) => self.steps.push(StepRow {
                label,
                state: State::Pending,
                detail: String::new(),
                bytes: None,
                downloaded: None,
                started: None,
            }),
            StepEvent::Name(i, name) => {
                if let Some(label) = progress::with_name(&self.steps[i].label, &name) {
                    self.steps[i].label = label;
                }
            }
            StepEvent::Detail(i, detail) => self.steps[i].detail = detail,
            StepEvent::Start(i) => self.start(i),
            StepEvent::Note(i, detail) => {
                self.start(i);
                self.steps[i].detail = detail;
                self.steps[i].bytes = None;
            }
            StepEvent::Progress(i, done, total) => {
                self.start(i);
                let s = &mut self.steps[i];
                if s.bytes.is_none() {
                    s.detail.clear();
                }
                s.bytes = Some((done, total));
                s.downloaded = Some(total.max(done));
            }
            // Warnings go to the status pane; see `App::apply_setup`.
            StepEvent::Warn(_) => {}
            StepEvent::Done(i) => {
                let s = &mut self.steps[i];
                if s.state != State::Done {
                    s.state = State::Done;
                    s.bytes = None;
                    if s.detail.is_empty()
                        && let Some(size) = s.downloaded
                    {
                        s.detail = format_size(size);
                    }
                }
            }
            StepEvent::Fail(i, message) => {
                self.steps[i].state = State::Failed;
                self.steps[i].bytes = None;
                self.failure = Some(message);
            }
        }
    }

    fn start(&mut self, i: usize) {
        let s = &mut self.steps[i];
        if s.state == State::Pending {
            s.state = State::Active;
            s.started = Some(Instant::now());
        }
    }

    fn finish(&mut self) {
        for s in &mut self.steps {
            if matches!(s.state, State::Pending | State::Active) {
                s.state = State::Done;
                s.bytes = None;
            }
        }
        self.took = Some(self.started.elapsed());
    }

    fn active(&self) -> Option<&StepRow> {
        self.steps.iter().find(|s| s.state == State::Active)
    }
}

/// A project as `/project` lists it.
#[derive(Clone, Debug, PartialEq)]
struct Project {
    id: String,
    name: String,
    description: String,
    /// Made by the agent itself, e.g. the default one.
    system: bool,
}

impl Project {
    fn from_json(project: &serde_json::Value) -> Self {
        let field = |k: &str| project[k].as_str().unwrap_or_default().to_string();
        Project {
            id: field("id"),
            name: field("name"),
            description: field("description"),
            system: project["system"].as_bool().unwrap_or_default(),
        }
    }

    /// Whether `/project <wanted>` means this one: its id, or its name in
    /// any case.
    fn named(&self, wanted: &str) -> bool {
        self.id == wanted || self.name.eq_ignore_ascii_case(wanted)
    }
}

/// A model download started from the models panel.
struct Download {
    model: String,
    list: StepList,
    finished: bool,
    /// Asked to stop: its end is said as a notice, not an error.
    cancelling: bool,
}

enum Entry {
    User(String),
    Reply(Reply),
    Shell(Shell),
    /// The last reply's shell commands, with their folder, waiting to be
    /// allowed or skipped.
    Ask(std::path::PathBuf, Vec<String>),
    Notice(String),
    Warning(String),
    Error(String),
    /// What a settled task did, under the last of its entries.
    Summary(String),
    /// A prompt's work all done: how long it took, from the prompt to its
    /// settling and any summary, and the tokens its replies streamed.
    Finished(Duration, u64),
    /// The setup while it runs, on one line: the step it's at, as a model
    /// downloading on a first start, with its bar. Drawn from the app's
    /// `setup`, and gone once that's done, for the notice that says so.
    Setup,
}

/// A file a reply wrote as it streamed: what it was before (`None`, new)
/// and what the reply made it, reported once the reply's in.
struct Early {
    path: String,
    old: Option<String>,
    new: String,
}

/// A `!command`, a reply's script or a check run in the working directory,
/// with what it printed so far and how it ended.
struct Shell {
    id: usize,
    command: String,
    /// What it printed so far, as a terminal would show it.
    output: String,
    /// How it ended; `None` while it runs.
    ended: Option<Ended>,
    /// Given with `&` at its end, as `npm run dev &`: started in the
    /// background, nothing waits for it to end.
    background: bool,
    /// Told to the agent as running in the background, so its end is told
    /// as that one's.
    detached: bool,
}

/// How a shell run ended.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Ended {
    Exited(i32),
    /// By a signal from outside.
    Killed,
    /// By the user: `x` in `/tasks`, a click on `✕ stop`, or quitting.
    Stopped,
}

impl Ended {
    /// The exit code, as a terminal's `$?`: none for a signal.
    fn code(self) -> Option<i32> {
        match self {
            Ended::Exited(code) => Some(code),
            _ => None,
        }
    }

    /// Whether the run went wrong. A stop isn't a failure: the user
    /// wanted it.
    fn failed(self) -> bool {
        !matches!(self, Ended::Exited(0) | Ended::Stopped)
    }

    /// How it ended, for the agent: "exited with 1".
    fn describe(self) -> String {
        match self {
            Ended::Exited(code) => format!("exited with {}", code),
            Ended::Killed => "was killed by a signal".to_string(),
            Ended::Stopped => "was stopped by me".to_string(),
        }
    }
}

/// A shell run still going, listed under the prompt and in `/tasks`, for a
/// click on it.
struct Job {
    id: usize,
    command: String,
    started: Instant,
    /// The shell's process id once it runs; its group is what a stop ends.
    pid: Option<u32>,
    /// Set to stop it: the run's thread ends the process, and the run
    /// ends as stopped rather than failed.
    stopped: Arc<AtomicBool>,
}

/// Where a shell run's thread reports: the run's id, the app's channel,
/// and the flag a stop sets.
struct Report {
    id: usize,
    tx: UnboundedSender<AppEvent>,
    stopped: Arc<AtomicBool>,
}

/// A piece of a reply as it was laid out, and what it was laid out from:
/// where it starts, the width, the file it gives (if any) and whether the
/// agent was shown that file whole, and its text.
struct Piece {
    start: usize,
    width: u16,
    path: Option<String>,
    whole: bool,
    key: String,
    /// Laid out while its file was still coming in, only named.
    pending: bool,
    lines: Vec<Line<'static>>,
}

/// A reply as laid out: its text's length, the width, whether it was
/// still coming in, and its lines.
type Laid = (usize, u16, bool, Vec<Line<'static>>);

/// One answer as it streams in. The agent's steps show on the status line
/// while it runs; only the model that answered stays with the reply.
#[derive(Default)]
struct Reply {
    /// Problems worth keeping, e.g. a dropped connection that was retried.
    warnings: Vec<String>,
    model: Option<String>,
    text: String,
    citations: Vec<chat::Reference>,
    stats: Option<TurnStats>,
    /// Why it ended early: stopped by the user, or an error.
    ended: Option<String>,
    /// `text` as last drawn, with its length and width and whether it was
    /// still coming in: the conversation redraws every tick, and only a
    /// reply still streaming changes, or one that's just ended.
    rendered: std::cell::RefCell<Option<Laid>>,
    /// When it was last laid out: a reply streaming in is laid out again
    /// at most once a tick, not once a chunk.
    rendered_at: std::cell::Cell<Option<Instant>>,
    /// Each piece of `text` (a run of prose or a code block) as last laid
    /// out: as a reply streams in only its last piece changes, so the ones
    /// before it, a file's diff above all, aren't laid out again.
    pieces: std::cell::RefCell<Vec<Piece>>,
    /// The folder the reply's files are written into, when it was asked to
    /// make them: a file block shows as its change against the file there.
    root: Option<std::path::PathBuf>,
    /// Each file as it was in `root` before the reply, by path, read once:
    /// the reply's files are written when it ends, and the change is
    /// against what was there.
    olds: std::cell::RefCell<std::collections::HashMap<String, Option<String>>>,
    /// The files the agent was shown whole: a reply giving back less of
    /// one is still all of it.
    whole: Vec<String>,
    /// Its blocks done and dealt with as it streams.
    applied: usize,
    /// The files written as their blocks were done, before the reply was.
    written: Vec<String>,
}

impl Reply {
    /// Write each file whose block is done since the last call, as soon as
    /// it is, rather than when the reply is, new or there already.
    fn write_done(&mut self, root: &std::path::Path) {
        let blocks = files::blocks(&self.text);
        while let Some(block) = blocks.get(self.applied).filter(|b| b.closed) {
            self.applied += 1;
            // The reply up to this block, as edits and appends are made on
            // the files as they were before it, and on its blocks before.
            let upto: Vec<&str> = self.text.lines().take(block.end).collect();
            // Up to a block done in the whole reply: it ends there.
            let found = files::extract_with(&upto.join("\n"), true, |p| self.old(p));
            let Some(file) = found.files.into_iter().find(|f| f.path == block.file.path) else { continue };
            // Read as it was before it's written over: the reply's diffs and
            // its report are against that.
            let _ = self.old(&file.path);
            let mut whole = self.whole.clone();
            whole.extend(found.edited);
            let plan = files::plan(root, vec![file], &whole);
            let ready = [plan.new, plan.changed].concat();
            for path in files::write(root, &ready).0 {
                if !self.written.contains(&path) {
                    self.written.push(path);
                }
            }
        }
    }

    /// `text` rendered as markdown at `width`, its links and bare web
    /// addresses clickable, and its code blocks drawn as blocks: see
    /// `code_lines`.
    fn body(&self, width: u16) -> Vec<Line<'static>> {
        self.layout(width);
        self.rendered.borrow().as_ref().map(|(_, _, _, lines)| lines.clone()).unwrap_or_default()
    }

    /// Lay `text` out at `width` for `body`, unless it's laid out as it
    /// is. A frame measures each entry before it draws, so a reply is laid
    /// out when it's measured, and the frame draws what it measured.
    fn layout(&self, width: u16) {
        let text = self.text.trim_end();
        let mut rendered = self.rendered.borrow_mut();
        let streaming = self.stats.is_none() && self.ended.is_none();
        let fresh = self.rendered_at.get().is_some_and(|at| at.elapsed() < TICK);
        match &*rendered {
            // By the length as it came, so a line just ended counts.
            Some((len, at, was, _)) if *len == self.text.len() && *at == width && *was == streaming => {}
            // Still coming in, and laid out a moment ago: that will do until
            // the next tick.
            Some((_, at, true, _)) if streaming && fresh && *at == width => {}
            _ => {
                self.rendered_at.set(Some(Instant::now()));
                // While the reply comes in, a file still being given is only
                // named: its change shows once its block is done, as a
                // coding harness shows an edit once it's made.
                let replying = streaming;
                let blocks = if self.root.is_some() { files::blocks(text) } else { Vec::new() };
                let mut lines: Vec<Line<'static>> = Vec::new();
                let mut pieces = self.pieces.borrow_mut();
                let mut laid: Vec<Piece> = Vec::new();
                for (i, (code, segment, start)) in segments(text).into_iter().enumerate() {
                    let block = blocks.iter().find(|b| b.fence == start);
                    let file = block.map(|b| &b.file);
                    // A shell block's heredocs that write files, each shown
                    // as its change.
                    let span = start + segment.lines().count();
                    let docs: Vec<&files::Block> = match (code, file) {
                        // Not an edit's pairs, fenced by `segments` when bare.
                        (true, None) if !segment.lines().nth(1).is_some_and(files::is_search) => {
                            blocks.iter().filter(|b| b.fence > start && b.fence < span).collect()
                        }
                        _ => Vec::new(),
                    };
                    let streaming = code && (file.is_some() || !docs.is_empty()) && !files::block_closed(&segment);
                    let pending = replying && streaming;
                    // A file still coming in is laid out again only once
                    // another of its lines is done, not on every chunk: its
                    // diff against the file there is the costly part.
                    // An open block is the reply's last piece, so its last
                    // line is done when the reply ends in a newline.
                    let key = match segment.rfind('\n') {
                        Some(end) if streaming && !self.text.ends_with('\n') => segment[..end].to_string(),
                        _ => segment.clone(),
                    };
                    let path = file.map(|f| f.path.clone()).or_else(|| {
                        (!docs.is_empty()).then(|| docs.iter().map(|d| d.file.path.as_str()).collect::<Vec<_>>().join("\n"))
                    });
                    let whole = path.as_ref().is_some_and(|p| self.whole.contains(p));
                    let part = match pieces.get(i) {
                        Some(p)
                            if p.start == start
                                && p.width == width
                                && p.path == path
                                && p.whole == whole
                                && p.key == key
                                && p.pending == pending =>
                        {
                            p.lines.clone()
                        }
                        _ => match (code, file) {
                            (true, Some(_)) if block.is_some_and(|b| b.edit.is_some()) => {
                                self.edit_part(block.unwrap(), &blocks, pending, &segment, width)
                            }
                            (true, Some(file)) if pending => streaming_part(&file.path, &file.content, false, width),
                            (true, Some(file)) => self.file_part(&file.path, &file.content, false, streaming, &segment, width),
                            (true, None) if !docs.is_empty() => self.heredoc_part(&segment, start, &docs, replying, width),
                            // An edit of a file the reply never names: not
                            // made, and shown as its change all the same.
                            // So are a reply's pairs when it wasn't asked
                            // for files: its change, never its markup.
                            (true, None) if segment.lines().any(files::is_search) => {
                                let mut part = Vec::new();
                                if self.root.is_some() && !pending {
                                    part.push(Line::from(vec![
                                        Span::styled("← ", dim()),
                                        Span::styled("not changed: the reply doesn't say which file this is for", Style::new().fg(Color::Yellow)),
                                    ]));
                                }
                                part.extend(pairs_part(&segment, width));
                                part
                            }
                            (true, None) => code_lines(&segment, width),
                            (false, _) => prose_lines(&segment, width),
                        },
                    };
                    laid.push(Piece { start, width, path, whole, key, pending, lines: part.clone() });
                    if part.is_empty() {
                        continue;
                    }
                    if !lines.is_empty() {
                        lines.push(Line::default());
                    }
                    lines.extend(part);
                }
                *pieces = laid;
                *rendered = Some((self.text.len(), width, streaming, lines));
            }
        }
    }

    /// A file the reply gives, `content` in place of the file there or, by
    /// a `>>` heredoc, `append`ed to it: its change as a diff. `code` is the
    /// block that gives it, shown as it is when it holds less than the file.
    fn file_part(&self, path: &str, content: &str, append: bool, streaming: bool, code: &str, width: u16) -> Vec<Line<'static>> {
        let old = self.old(path);
        let new = match (&old, append) {
            (Some(old), true) => format!("{old}{content}"),
            _ => content.to_string(),
        };
        match old.as_deref() {
            // A comment standing in for lines of the file: not written, see
            // `apply_reply`, and shown as it is, not as lines taken out.
            Some(old) if !streaming && files::elides(old, &new) => {
                let mut part = vec![Line::from(vec![
                    Span::styled("← ", dim()),
                    Span::styled(path.to_string(), Style::new().bold()),
                    Span::styled(" · leaves lines out, so not written over the file", dim()),
                ])];
                part.extend(code_lines(code, width));
                part
            }
            // Holding less than the file, it isn't all of it: shown as it
            // is, since as a change the rest of the file would read as
            // taken out; and not written, see `reply_files`.
            Some(old) if !append && !streaming && !self.whole.iter().any(|w| w == path) && files::partial(old, &new) => {
                let mut part = vec![Line::from(vec![
                    Span::styled("← ", dim()),
                    Span::styled(path.to_string(), Style::new().bold()),
                    Span::styled(" · less than the file, so not written over it", dim()),
                ])];
                part.extend(code_lines(code, width));
                part
            }
            _ => diff_lines(&files::diff(path, old.as_deref(), &new, streaming), width),
        }
    }

    /// A shell block, `segment` from line `start` of the reply, whose
    /// heredocs `docs` write files: each heredoc as its file's change, the
    /// commands around them as code.
    fn heredoc_part(&self, segment: &str, start: usize, docs: &[&files::Block], replying: bool, width: u16) -> Vec<Line<'static>> {
        let lines: Vec<&str> = segment.lines().collect();
        let opener = lines.first().copied().unwrap_or("```");
        let fence = files::opening_fence(opener).map_or_else(|| "```".to_string(), |(f, _)| f);
        let body_end = if files::block_closed(segment) { lines.len() - 1 } else { lines.len() };
        let mut out: Vec<Line<'static>> = Vec::new();
        let push = |out: &mut Vec<Line<'static>>, part: Vec<Line<'static>>| {
            if part.is_empty() {
                return;
            }
            if !out.is_empty() {
                out.push(Line::default());
            }
            out.extend(part);
        };
        let shell = |from: usize, to: usize| {
            let chunk = &lines[from.min(to)..to];
            if chunk.iter().all(|l| l.trim().is_empty()) {
                return Vec::new();
            }
            code_lines(&format!("{}\n{}\n{}", opener, chunk.join("\n"), fence), width)
        };
        let mut at = 1;
        for doc in docs {
            let from = (doc.fence - start).clamp(at, body_end);
            let to = (doc.end - start).clamp(from, body_end);
            push(&mut out, shell(at, from));
            let code = format!("{}\n{}\n{}", opener, lines[from..to].join("\n"), fence);
            let part = if replying && !doc.closed {
                streaming_part(&doc.file.path, &doc.file.content, doc.append, width)
            } else {
                self.file_part(&doc.file.path, &doc.file.content, doc.append, !doc.closed, &code, width)
            };
            push(&mut out, part);
            at = to;
        }
        push(&mut out, shell(at, body_end));
        out
    }

    /// An edit block `block` of the reply's `blocks`, `segment` its text:
    /// streaming, its search and replace text as they come; done, its
    /// change to the file, as the reply's blocks before it left it; or why
    /// it can't be made.
    fn edit_part(&self, block: &files::Block, blocks: &[files::Block], pending: bool, segment: &str, width: u16) -> Vec<Line<'static>> {
        let path = &block.file.path;
        // Still coming, its SEARCH/REPLACE text is held back: the change
        // shows as a diff once the block's done.
        if pending {
            let received = segment.lines().count().saturating_sub(1);
            return vec![Line::from(vec![
                Span::styled("● ", dim()),
                Span::styled(path.clone(), Style::new().bold()),
                Span::styled(format!(" · editing… {} line{}", received, if received == 1 { "" } else { "s" }), dim()),
            ])];
        }
        // The file as the blocks before this one leave it.
        let mut before = self.old(path);
        for earlier in blocks.iter().filter(|b| b.fence < block.fence && b.file.path == *path) {
            before = match &earlier.edit {
                Some(edits) => files::apply_edits(before.as_deref(), edits).ok().or(before),
                None if earlier.append => Some(format!("{}{}", before.unwrap_or_default(), earlier.file.content)),
                None => Some(earlier.file.content.clone()),
            };
        }
        match files::apply_edits(before.as_deref(), block.edit.as_deref().unwrap_or_default()) {
            Ok(after) => diff_lines(&files::diff(path, before.as_deref(), &after, false), width),
            Err(why) => {
                let mut part = vec![Line::from(vec![
                    Span::styled("← ", dim()),
                    Span::styled(path.clone(), Style::new().bold()),
                    Span::styled(format!(" · not changed: {}", files::plainly(&why)), Style::new().fg(Color::Yellow)),
                ])];
                part.extend(pairs_part(segment, width));
                part
            }
        }
    }

    /// The file at `path` under the reply's folder as it was before the
    /// reply, read the first time it's asked for; none when it's new.
    fn old(&self, path: &str) -> Option<String> {
        let root = self.root.as_ref()?;
        self.olds.borrow_mut().entry(path.to_string()).or_insert_with(|| std::fs::read_to_string(root.join(path)).ok()).clone()
    }
}

/// An edit block that wasn't made, `segment` its text, as the change each
/// of its pairs asks for: the lines to go and the lines to come, diffed by
/// line, never its SEARCH and REPLACE lines. With no pair that can be read,
/// its lines as code without them.
fn pairs_part(segment: &str, width: u16) -> Vec<Line<'static>> {
    let lines: Vec<&str> = segment.lines().collect();
    let indent = lines.iter().find(|l| files::is_search(l)).map_or("", |l| &l[..l.len() - l.trim_start().len()]);
    let mut body: Vec<&str> = lines.iter().map(|l| l.strip_prefix(indent).unwrap_or(l)).collect();
    // A pair still coming in, or cut off: what has come of it.
    if let Some(open) = body.iter().rposition(|l| files::is_search(l))
        && !body[open..].iter().any(|l| files::is_replace(l))
    {
        while body.last().is_some_and(|l| files::opening_fence(l).is_some()) {
            body.pop();
        }
        if !body[open..].iter().any(|l| files::is_divider(l)) {
            body.push("=======");
        }
        body.push(">>>>>>> REPLACE");
    }
    let mut out: Vec<Line<'static>> = Vec::new();
    for edit in files::edits(&body) {
        let mut diff = files::diff("", Some(&edit.search), &edit.replace, false);
        diff.lines.retain(|l| !matches!(l, files::DiffLine::Hunk { .. }));
        if !out.is_empty() {
            out.push(Line::default());
        }
        out.extend(diff_lines(&diff, width).into_iter().skip(1));
    }
    if out.is_empty() {
        let markup = |l: &str| files::is_search(l) || files::is_replace(l) || files::own_edit_path(l).is_some() || files::is_own_edit_end(l);
        let kept: Vec<&str> = body.into_iter().filter(|l| !markup(l)).collect();
        out = code_lines(&kept.join("\n"), width);
    }
    out
}

/// A file a reply is still giving: its name and how many lines have come,
/// not its code. Once its block is done it's written, and it shows as its
/// change against the file there; a whole file streaming in line by line
/// would scroll hundreds of lines past for a change of a few.
fn streaming_part(path: &str, content: &str, append: bool, _width: u16) -> Vec<Line<'static>> {
    let lines = content.lines().count();
    vec![Line::from(vec![
        Span::styled("● ", dim()),
        Span::styled(path.to_string(), Style::new().bold()),
        Span::styled(
            format!(" · {}{} line{}", if append { "adding " } else { "" }, lines, if lines == 1 { "" } else { "s" }),
            dim(),
        ),
    ])]
}

/// `text` split into its prose and its fenced code blocks, in order, each
/// with whether it's code and the line it starts on. A fence left open
/// runs to the end, as it does while a reply streams.
fn segments(text: &str) -> Vec<(bool, String, usize)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<(bool, String, usize)> = Vec::new();
    let (mut prose, mut i) = (0, 0);
    while i < lines.len() {
        // SEARCH/REPLACE pairs with no fence are an edit all the same:
        // drawn as a block, fenced here, not run together as prose.
        if let Some((end, closed)) = files::bare_edit(&lines, i) {
            if prose < i {
                out.push((false, lines[prose..i].join("\n"), prose));
            }
            let body = &lines[i..end];
            let longest = body.iter().map(|l| l.trim_start().chars().take_while(|c| *c == '`').count()).max().unwrap_or(0);
            let fence = "`".repeat(longest.max(2) + 1);
            let close = if closed { format!("\n{fence}") } else { String::new() };
            out.push((true, format!("{fence}\n{}{close}", body.join("\n")), i));
            i = end;
            prose = end;
            continue;
        }
        // So is one written in a form of the model's own.
        if let Some((_, end)) = files::own_edit(&lines, i) {
            if prose < i {
                out.push((false, lines[prose..i].join("\n"), prose));
            }
            out.push((true, format!("````\n{}\n````", lines[i..end].join("\n")), i));
            i = end;
            prose = end;
            continue;
        }
        let Some((fence, info)) = files::opening_fence(lines[i]) else {
            i += 1;
            continue;
        };
        if prose < i {
            out.push((false, lines[prose..i].join("\n"), prose));
        }
        // A fence in a heredoc's body is the body's: see `files::close_of`.
        let end = files::close_of(&lines, i, &fence, info).map_or(lines.len(), |c| c + 1);
        out.push((true, lines[i..end].join("\n"), i));
        i = end;
        prose = end;
    }
    if prose < lines.len() {
        out.push((false, lines[prose..].join("\n"), prose));
    }
    out
}

/// A reply's prose, its code blocks and files left out.
fn prose_of(text: &str) -> String {
    segments(text).into_iter().filter(|(code, ..)| !code).map(|(_, prose, _)| prose).collect::<Vec<_>>().join("\n")
}

/// `markdown` laid out at `width`, links and bare web addresses clickable.
fn prose_lines(markdown: &str, width: u16) -> Vec<Line<'static>> {
    let options = tui_markdown::Options::new(Markdown).table_width(width).table_row_dividers(true);
    let (marked, urls) = crate::links::mark_links(markdown);
    let mut lines: Vec<Line<'static>> = tui_markdown::from_str_with_options(&marked, &options)
        .lines
        .into_iter()
        .map(|line| {
            let spans = line.spans.into_iter().map(|s| Span::styled(s.content.into_owned(), s.style));
            Line::from(spans.collect::<Vec<_>>()).style(line.style)
        })
        .collect();
    crate::links::resolve(&mut lines, &urls);
    lines
}

/// A code block's background and plain text: the terminal's own, so code
/// reads in the theme it's shown in, light or dark, as the prose does.
/// Its syntax colors become the theme's too (`slot`).
const CODE_BG: Color = Color::Reset;
const CODE_FG: Color = Color::Reset;
/// Columns a tab in code takes it to.
const CODE_TAB: usize = 4;
/// Columns of background either side of the code in a block.
const CODE_PAD: usize = 2;

/// A fenced code block laid out as a block: each line in the theme's
/// colours on its background, tabs expanded, split into rows of `width`
/// rather than wrapped as prose, each row filled to the width, with
/// `CODE_PAD` columns of background either side of the code and a row of
/// it below.
fn code_lines(markdown: &str, width: u16) -> Vec<Line<'static>> {
    let mut rows = Vec::new();
    for line in tui_markdown::from_str_with_options(markdown, &tui_markdown::Options::new(Markdown)).lines {
        let mut column = 0;
        let mut spans: Vec<Span<'static>> = Vec::new();
        for span in line.spans {
            let mut text = String::new();
            for c in span.content.chars() {
                if c == '\t' {
                    let n = CODE_TAB - column % CODE_TAB;
                    text.extend(std::iter::repeat_n(' ', n));
                    column += n;
                } else {
                    text.push(c);
                    column += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                }
            }
            let mut style = span.style.bg(CODE_BG).fg(span.style.fg.map_or(CODE_FG, slot));
            if span.style.fg == Some(CODE_COMMENT) {
                style = style.add_modifier(Modifier::DIM);
            }
            spans.push(Span::styled(text, style));
        }
        rows.push((spans, dim()));
    }
    block_lines(rows, width)
}

/// Base16 Ocean Dark's comment color: drawn as dim plain text, as the rest
/// of Docent's faint text is. Its gray slot can't be trusted: Solarized
/// Dark makes bright black the background itself.
const CODE_COMMENT: Color = Color::Rgb(0x65, 0x73, 0x7e);

/// The terminal slot for a color tui-markdown highlights code in, from
/// Base16 Ocean Dark: its plain text and comments the terminal's,
/// and each accent the slot nearest its hue, so the terminal's theme picks
/// every shade. Named colors pass through.
fn slot(color: Color) -> Color {
    let Color::Rgb(r, g, b) = color else { return color };
    match (r, g, b) {
        (0xbf, 0x61, 0x6a) | (0xab, 0x79, 0x67) => return Color::Red,
        (0xd0, 0x87, 0x70) | (0xeb, 0xcb, 0x8b) => return Color::Yellow,
        (0xa3, 0xbe, 0x8c) => return Color::Green,
        (0x96, 0xb5, 0xb4) => return Color::Cyan,
        (0x8f, 0xa1, 0xb3) => return Color::Blue,
        (0xb4, 0x8e, 0xad) => return Color::Magenta,
        _ => {}
    }
    let (max, min) = (r.max(g).max(b) as f32, r.min(g).min(b) as f32);
    if max == 0.0 || (max - min) / max < 0.25 {
        return CODE_FG;
    }
    let (r, g, b) = (r as f32, g as f32, b as f32);
    let hue = if max == r {
        (60.0 * (g - b) / (max - min)).rem_euclid(360.0)
    } else if max == g {
        60.0 * (b - r) / (max - min) + 120.0
    } else {
        60.0 * (r - g) / (max - min) + 240.0
    };
    match hue as u32 {
        0..12 | 330.. => Color::Red,
        12..70 => Color::Yellow,
        70..160 => Color::Green,
        160..200 => Color::Cyan,
        200..260 => Color::Blue,
        _ => Color::Magenta,
    }
}

/// Background of a line put in by a change, and of one taken out: the
/// terminal's, with the line's text in the theme's green or red instead.
const ADDED_BG: Color = Color::Reset;
const REMOVED_BG: Color = Color::Reset;

/// A file's change laid out as a block, the way opencode shows an edit:
/// a line naming the file with what the change adds and removes, then
/// its hunks, a dim `⋯` between them, each line numbered once (where it
/// is in the new file, or in the old for one taken out), those put in
/// green and those taken out red, with their sign ahead of them.
fn diff_lines(diff: &files::Diff, width: u16) -> Vec<Line<'static>> {
    use files::DiffLine;
    let mut head = vec![
        Span::styled(if diff.created { "# " } else { "← " }, dim()),
        Span::styled(diff.path.clone(), Style::new().bold()),
        Span::styled(format!("  +{}", diff.added), Style::new().fg(Color::Green)),
    ];
    if !diff.created {
        head.push(Span::styled(format!(" −{}", diff.removed), Style::new().fg(Color::Red)));
    }
    let mut lines = vec![Line::from(head)];
    // The gutter holds one line number, as wide as the largest.
    let largest = diff.lines.iter().map(|l| match l {
        DiffLine::Keep(o, n, _) => (*o).max(*n),
        DiffLine::Add(n, _) => *n,
        DiffLine::Remove(o, _) => *o,
        _ => 0,
    }).max().unwrap_or(0);
    let digits = largest.to_string().len().max(2);
    let gutter = |n: usize, bg: Color| {
        Span::styled(format!("{:>digits$} ", n), Style::new().fg(CODE_FG).bg(bg).add_modifier(Modifier::DIM))
    };
    let mut hunks = 0;
    let code = |text: &str, fg: Color, bg: Color| Span::styled(expand_tabs(text, CODE_TAB), Style::new().fg(fg).bg(bg));
    let rows: Vec<(Vec<Span<'static>>, Style)> = diff
        .lines
        .iter()
        .filter_map(|line| Some(match line {
            DiffLine::Hunk { .. } => {
                hunks += 1;
                if hunks == 1 {
                    return None;
                }
                (vec![Span::styled(format!("{:>digits$}", "⋯"), Style::new().fg(CODE_FG).bg(CODE_BG).add_modifier(Modifier::DIM))], dim())
            }
            DiffLine::Keep(_, new, text) => {
                (vec![gutter(*new, CODE_BG), Span::styled(" ", Style::new().bg(CODE_BG)), code(text, CODE_FG, CODE_BG)], dim())
            }
            DiffLine::Add(new, text) => (
                vec![
                    gutter(*new, ADDED_BG),
                    Span::styled("+", Style::new().fg(Color::Green).bg(ADDED_BG)),
                    code(text, Color::Green, ADDED_BG),
                ],
                Style::new().fg(Color::Green),
            ),
            DiffLine::Remove(old, text) => (
                vec![
                    gutter(*old, REMOVED_BG),
                    Span::styled("-", Style::new().fg(Color::Red).bg(REMOVED_BG)),
                    code(text, Color::Red, REMOVED_BG),
                ],
                Style::new().fg(Color::Red),
            ),
            DiffLine::Fold(n) => (
                vec![Span::styled(format!("… {} more lines", n), Style::new().fg(CODE_FG).bg(CODE_BG).add_modifier(Modifier::DIM))],
                dim(),
            ),
        }))
        .collect();
    lines.extend(block_lines(rows, width));
    lines
}

/// Rows of spans laid out as a block: each split
/// into rows of `width` rather than wrapped as prose, behind a `┃` bar in
/// its row's style (dim for code, green or red for a changed line), the
/// bar and a space taking `CODE_PAD` columns, and a blank row below. Only
/// terminal slots: no background, so the block reads in any theme.
fn block_lines(rows: Vec<(Vec<Span<'static>>, Style)>, width: u16) -> Vec<Line<'static>> {
    let pad = if width as usize > 2 * CODE_PAD { CODE_PAD } else { 0 };
    let width = (width as usize).saturating_sub(2 * pad);
    let mut out = Vec::new();
    for (spans, bar) in rows {
        if width == 0 {
            out.push(Line::from(spans));
            continue;
        }
        let (mut row, mut used): (Vec<Span<'static>>, usize) = (margin(pad, bar), 0);
        for span in spans {
            let mut piece = String::new();
            for c in span.content.chars() {
                let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                if used + w > width && used > 0 {
                    row.push(Span::styled(std::mem::take(&mut piece), span.style));
                    out.push(Line::from(std::mem::replace(&mut row, margin(pad, bar))));
                    used = 0;
                }
                piece.push(c);
                used += w;
            }
            if !piece.is_empty() {
                row.push(Span::styled(piece, span.style));
            }
        }
        out.push(Line::from(row));
    }
    if width > 0 && !out.is_empty() {
        out.push(Line::default());
    }
    out
}

/// The key that opens the running commands: `ctrl+b`, which under tmux
/// is its prefix, so there it's pressed twice, as Claude Code has it.
fn tasks_key() -> &'static str {
    if std::env::var_os("TMUX").is_some() { "ctrl+b ctrl+b" } else { "ctrl+b" }
}

/// The `pad` columns a block row starts with: its bar, in `bar`, then
/// spaces.
fn margin(pad: usize, bar: Style) -> Vec<Span<'static>> {
    if pad == 0 { Vec::new() } else { vec![Span::styled("┃", bar), Span::raw(" ".repeat(pad - 1))] }
}

/// tui-markdown's styles, but with table borders dim like ours (its dark
/// gray is the background color in some themes), headings and code without
/// their `#` and ``` markers. Links don't reach it: `links::mark_links`
/// draws them.
#[derive(Clone)]
struct Markdown;

impl tui_markdown::StyleSheet for Markdown {
    /// Dim, like our other borders, in place of the default dark gray,
    /// which is the background color in some themes and hides the table.
    fn table_border(&self) -> Style {
        dim()
    }

    /// Inline code in the theme's cyan on the terminal's background, in
    /// place of white on black, a dark chip on a light theme.
    fn code(&self) -> Style {
        Style::new().fg(Color::Cyan)
    }

    /// Headings in the accent and the terminal's text, bold, in place of
    /// a cyan background and the bright cyan slot, which some themes make
    /// a gray (Solarized).
    fn heading(&self, level: u8) -> Style {
        match level {
            1 => Style::new().fg(accent()).bold().underlined(),
            2 => Style::new().fg(accent()).bold(),
            3 => Style::new().bold(),
            _ => Style::new().bold().italic(),
        }
    }

    /// List bullets in the accent, in place of the bright blue slot.
    fn list_marker(&self) -> Style {
        Style::new().fg(accent())
    }

    /// Front matter in yellow, in place of the bright yellow slot.
    fn metadata_block(&self) -> Style {
        Style::new().fg(Color::Yellow)
    }

    /// The ``` drawn above and below a code block by default; none drops
    /// both lines.
    fn code_block_fence(&self) -> &str {
        ""
    }

    /// The `#`s drawn before a heading by default; none drops them.
    fn heading_marker(&self, _level: u8) -> &str {
        ""
    }
}

enum Overlay {
    None,
    Models { rows: Option<Result<Vec<ModelRow>, String>>, selected: usize },
    /// `/mcp`: the project's MCP servers.
    Mcp { rows: Option<Result<Vec<mcp::Server>, String>>, selected: usize },
    /// `/project`: the projects to switch to, then "+ New project" and
    /// "+ Import project".
    /// `deleting` once ctrl+d has asked to delete the selected one, until
    /// it's pressed again.
    Projects { rows: Option<Result<Vec<Project>, String>>, selected: usize, deleting: bool },
    /// `/workspace`: the account's workspaces, then this machine.
    Workspaces { rows: Option<Result<Vec<crate::workspaces::Workspace>, String>>, selected: usize },
    Help,
    /// `/status`: rows fill in once the agent answers.
    Status(Option<Vec<(String, String)>>),
    /// `/usage`: this month's credits, re-read on opening (`loading` until
    /// the agent answers).
    Usage { loading: bool },
    /// A shell run, clicked: all it printed, under the prompt.
    Shell(usize),
    /// `ctrl+b`: the commands still running, one selected from the
    /// keyboard, to expand or stop.
    Jobs { selected: usize },
}

enum Phase {
    /// First-run setup is running (or failed); chat opens when it's done.
    Setup,
    /// Looking up the project to chat in.
    Connecting,
    Ready,
}


/// What docent is doing, as the `agent_state` telemetry event reports it:
/// `working`, `blocked`, `idle` or `error`, what it's about, and the tool
/// when there is one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Activity {
    state: &'static str,
    reason: String,
    tool: Option<&'static str>,
}

impl Activity {
    fn new(state: &'static str, reason: impl Into<String>) -> Activity {
        Activity { state, reason: reason.into(), tool: None }
    }
}

/// How the user's last prompt ended, for the idle state's reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// No prompt sent yet.
    Ready,
    /// Its replies and commands are done.
    Done,
    /// The user stopped its reply or command.
    Interrupted,
    /// Its reply failed. The user has to send it again.
    Failed,
}

struct Turn {
    started: Instant,
    task: tokio::task::JoinHandle<()>,
    /// Index of its `Entry::Reply`.
    entry: usize,
    /// Content chunks so far, for the status line.
    tokens: u64,
    /// The latest `chat.status` message, for the status line.
    activity: Option<String>,
    /// Where the files its reply gives are written: only for a turn asked
    /// to make them.
    files_dir: Option<std::path::PathBuf>,
    /// The files the agent was shown whole, which its reply may give back.
    whole: Vec<String>,
    /// The tool calls the reply ended with, run once it's in.
    calls: Vec<chat::ToolCall>,
}

/// What a turn sent, kept for its tool rounds: each round sends it again,
/// with the calls and their results so far after the user's message.
#[derive(Clone, Default)]
struct Sent {
    system: Option<String>,
    message: String,
    /// Ids of the files uploaded with it.
    attachments: Vec<String>,
    /// The files dropped on its prompt, where they are: the agent's tools
    /// find one by its name, though it's outside the folder.
    dropped: Vec<std::path::PathBuf>,
    cwd: Option<std::path::PathBuf>,
    files_dir: Option<std::path::PathBuf>,
    /// The files the agent has read whole, with `explore`, which a reply
    /// may give back whole.
    whole: Vec<String>,
    /// Characters of file contents one `explore` call returns, for the
    /// model's window.
    budget: usize,
}

/// What the pre-run skill looks up for a turn: the `deps` its `prompt`,
/// as typed, names, or `guessed` of a scope it names.
struct Lookup {
    deps: Vec<prerun::Dep>,
    guessed: bool,
    prompt: String,
}

/// A turn held for the pre-run skill to read the API of the `deps` it
/// uses, `guessed` of a scope its prompt names, and what it `found`;
/// `waited` on when they were read in the background.
struct PreRun {
    id: usize,
    project: String,
    sent: Sent,
    files: Vec<Attachment>,
    deps: Vec<prerun::Dep>,
    guessed: bool,
    found: Vec<prerun::Api>,
    waited: bool,
}

/// A turn's native tool calling: the reply asks for `bash` calls, they run
/// as a reply's fenced commands do, asked about first unless auto-approve
/// is on, and their results go back in a turn of their own so the agent
/// goes on until it's done.
#[derive(Default)]
struct Tooling {
    sent: Sent,
    /// The assistant and tool messages of the rounds so far.
    rounds: Vec<serde_json::Value>,
    /// The last reply's calls, waiting on their results.
    calls: Vec<Call>,
    /// The command whose run failed last, to tell one failing again.
    failed: Option<String>,
    /// Why the next round isn't sent, once it's known it won't be.
    stop: Option<String>,
    /// Asked once already to answer, after a reply with nothing in it.
    nudged: bool,
    /// The overview was given, and no file read since: asked for again, it
    /// isn't sent twice.
    overview: bool,
    /// `explore` calls running that read nothing new: the overview again,
    /// arguments that name no path, or lines all read already.
    unread: u32,
    /// What the turn's reads have given so far, as a walk of a tree keeps
    /// the nodes it has been to: a file's lines are sent once, and once
    /// more at most after other reads.
    seen: files::Seen,
    /// Files the last reply's calls opened, an image or a PDF, to attach
    /// to the turn with its next round.
    attach: Vec<Attachment>,
}

/// `explore` calls running that read nothing new before the rounds stop:
/// a model that doesn't take what it's told goes on asking for ever.
const UNREAD_CALLS: u32 = 3;

/// What `explore` says to the overview asked for again.
const OVERVIEW_AGAIN: &str = "You already have the overview: it's the result of your earlier `explore` call, above, and nothing has changed since. Don't ask for it again. Read the files the request concerns by their `paths`, as {\"paths\": [\"src/app.rs\"]}, or answer from what you have.";

/// One tool call of a reply, as it runs.
struct Call {
    id: String,
    /// The command it runs; none for a call that won't run.
    command: Option<String>,
    /// The shell run it's shown as, once started.
    run: Option<usize>,
    /// What goes back to the agent, once known.
    result: Option<String>,
    /// What the user's next prompt carries instead, should the rounds stop
    /// here: how the run ended, as for a `!command`.
    context: Option<String>,
}

impl Tooling {
    /// A reply of `text` ended calling `calls`: they're kept, with the
    /// reply as the round's assistant message. The commands to run, and
    /// the text to show them in the reply with, as fenced commands show.
    /// A call that can't run, of an unknown tool or with no command, has
    /// its result at once.
    fn called(&mut self, text: &str, calls: Vec<chat::ToolCall>) -> (Vec<String>, String) {
        let content = if text.trim().is_empty() { serde_json::Value::Null } else { text.into() };
        self.rounds.push(serde_json::json!({
            "role": "assistant",
            "content": content,
            "tool_calls": calls.iter().map(chat::ToolCall::to_json).collect::<Vec<_>>(),
        }));
        let (mut commands, mut shown) = (Vec::new(), String::new());
        self.calls = calls
            .into_iter()
            .map(|call| {
                let mut c = Call { id: call.id, command: None, run: None, result: None, context: None };
                // Reading the project only reads: it's done at once, with
                // no question, and what was read whole may be given back so.
                if call.name == files::EXPLORE_TOOL {
                    let started = Instant::now();
                    let (result, note) = self.explore(&call.arguments);
                    let error = result.strip_prefix("Error: ").map(|e| e.lines().next().unwrap_or_default());
                    crate::telemetry::tool_result(files::EXPLORE_TOOL, error, started.elapsed());
                    shown.push_str(&format!("\n\n{}\n", note));
                    c.result = Some(result);
                    return c;
                }
                // An image or a PDF: opened, read or written at once too,
                // in the folder and nowhere else.
                if crate::media::is_tool(&call.name) {
                    let started = Instant::now();
                    let done = match self.sent.files_dir.clone().or_else(|| self.sent.cwd.clone()) {
                        Some(root) => {
                            let budget = if self.sent.budget == 0 { files::DEFAULT_BUDGET } else { self.sent.budget };
                            crate::media::run(&call.name, &root, &call.arguments, budget, &self.sent.dropped)
                        }
                        None => crate::media::Done {
                            result: "Error: there's no project folder to read.".to_string(),
                            note: "No folder to read".to_string(),
                            attach: None,
                        },
                    };
                    let error = done.result.strip_prefix("Error: ").map(|e| e.lines().next().unwrap_or_default());
                    crate::telemetry::tool_result(&call.name, error, started.elapsed());
                    shown.push_str(&format!("\n\n{}\n", done.note));
                    if let Some(path) = done.attach {
                        self.attach.push(Attachment { label: String::new(), path });
                    }
                    c.result = Some(done.result);
                    return c;
                }
                match bash_command(&call.name, &call.arguments) {
                    // A turn whose files are written from the reply changes
                    // none through the shell: the agent is told to give it
                    // as an edit block, and the command isn't run.
                    Ok((command, _))
                        if let Some(file) = self
                            .sent
                            .files_dir
                            .as_deref()
                            .and_then(|root| crate::shellwrite::writes(&command, root)) =>
                    {
                        crate::telemetry::tool_decision(chat::TOOL_NAME, false, "file_write");
                        shown.push_str(&format!(
                            "\n\nAsked to change {} through the shell; told to give it as an edit block\n",
                            file
                        ));
                        c.result = Some(TOOL_WRITES_FILES.replace("{}", &file));
                    }
                    Ok((command, description)) => {
                        let note = description.map_or_else(String::new, |d| format!("# {}\n", d.replace('\n', " ")));
                        shown.push_str(&format!("\n\n```sh\n{}{}\n```\n", note, command));
                        // The same command twice in one reply runs once.
                        if commands.contains(&command) {
                            c.result = Some("Not run: the same command as another call of this reply; see its result.".into());
                        } else {
                            commands.push(command.clone());
                            c.command = Some(command);
                        }
                    }
                    Err(why) => c.result = Some(why),
                }
                c
            })
            .collect();
        (commands, shown)
    }

    /// Run an `explore` call of `arguments` in the turn's folder: what goes
    /// back to the agent, and a line for the reply on what it read. The
    /// overview is given once until a file is read; asked for again, with
    /// arguments that name no path, or for nothing but lines it has read
    /// already of files that haven't changed, the agent is told so, and
    /// `UNREAD_CALLS` of those running stop the rounds.
    fn explore(&mut self, arguments: &str) -> (String, String) {
        let Some(root) = self.sent.files_dir.clone().or_else(|| self.sent.cwd.clone()) else {
            return ("Error: there's no project folder to read.".to_string(), "No folder to read".to_string());
        };
        let paths = match explore_paths(arguments) {
            Ok(paths) => paths,
            Err(why) => {
                self.read_nothing();
                return (why, "Asked to read with arguments that name no path".to_string());
            }
        };
        if paths.is_empty() {
            if self.overview {
                self.read_nothing();
                return (OVERVIEW_AGAIN.to_string(), "Asked for the overview again".to_string());
            }
            self.overview = true;
            return (files::explore_overview(&root), "Read the codebase's overview".to_string());
        }
        // A document dropped on the prompt isn't in the folder: its text
        // came with the message, and the agent is told where.
        let (given, paths): (Vec<String>, Vec<String>) = paths.into_iter().partition(|asked| {
            let name = asked.trim().trim_start_matches("./");
            crate::media::dropped_named(&self.sent.dropped, name).is_some() && !root.join(name).exists()
        });
        let told: String = given.iter().map(|asked| dropped_told(asked.trim())).collect();
        if paths.is_empty() {
            self.read_nothing();
            return (told, format!("{} came with the message", given.iter().map(|p| p.trim()).collect::<Vec<_>>().join(", ")));
        }
        let budget = if self.sent.budget == 0 { files::DEFAULT_BUDGET } else { self.sent.budget };
        // The turn's reads are a walk: lines given aren't given again
        // straight after, nor a third time, while their file is as it
        // was, so a model can't go round the same ones for ever.
        let read = files::explore_walk(&root, &paths, budget, &mut self.seen);
        let shown: Vec<&str> = paths.iter().map(|p| p.trim()).take(6).collect();
        let more = if paths.len() > 6 { format!(" and {} more", paths.len() - 6) } else { String::new() };
        if read.new == 0 {
            self.read_nothing();
            let note = if read.again > 0 { "Asked to read {} again" } else { "Couldn't read {}" };
            return (told + &read.text, note.replace("{}", &format!("{}{}", shown.join(", "), more)));
        }
        // Later results push the overview out of the agent's window: after
        // a read it may be asked for again.
        (self.overview, self.unread) = (false, 0);
        for path in read.whole {
            if !self.sent.whole.contains(&path) {
                self.sent.whole.push(path);
            }
        }
        (told + &read.text, format!("Read {}{}", shown.join(", "), more))
    }

    /// An `explore` call read nothing new: enough of them running, and the
    /// agent isn't asked to go on.
    fn read_nothing(&mut self) {
        self.unread += 1;
        if self.unread >= UNREAD_CALLS {
            self.stop = Some(format!(
                "The agent called `{}` {} times running without reading anything new, so it isn't asked to go on",
                files::EXPLORE_TOOL,
                self.unread
            ));
        }
    }

    /// The call waiting to run `command`, not started yet.
    fn waiting(&mut self, command: &str) -> Option<&mut Call> {
        self.calls.iter_mut().find(|c| c.command.as_deref() == Some(command) && c.run.is_none() && c.result.is_none())
    }

    /// Give the calls of `commands` not run, nor started, `result`.
    fn resolve(&mut self, commands: &[String], result: &str) {
        for command in commands {
            while let Some(call) = self.waiting(command) {
                call.result = Some(result.to_string());
            }
        }
    }
}

/// What `explore` says to a file dropped on the prompt, asked for by `name`.
fn dropped_told(name: &str) -> String {
    format!(
        "\n`{name}`: not read; it was dropped on the prompt and isn't in the project folder. Its text is in the user's \
         message, under `ATTACHMENT [{name}]:`. Answer from that; for the pages of a PDF, `{}` reads it by this name.\n",
        crate::media::PDF_READ_TOOL
    )
}

/// What the agent is told of the documents among `files`, dropped on the
/// prompt: where their text is, and that they aren't files of the folder,
/// so it doesn't go looking for them. Nothing of images, which it reads
/// with a tool of its own.
fn dropped_note(files: &[Attachment]) -> Option<String> {
    let names: Vec<String> = files.iter().filter(|file| !is_image(&file.path)).map(|file| format!("`{}`", file.name())).collect();
    let (it, its, is) = match names.len() {
        0 => return None,
        1 => ("It", "its text is", "isn't a file"),
        _ => ("They", "the text of each is", "aren't files"),
    };
    Some(format!(
        "(Attached to this message: {}. {it} {is} of the project folder: {its} at the top of this message, under \
         `ATTACHMENT [its name]:`. Answer from that text; don't look for the file.)",
        names.join(", ")
    ))
}

/// The paths an `explore` call's `arguments` name, none for the overview:
/// under `paths`, or the `path`, `files` or `file` a model writes instead,
/// as a list or one string (a list written as a string too). An error, for
/// the agent, for arguments that name none though they hold something:
/// read as the overview, a model that misnames the key is given it over
/// and over and never learns why.
fn explore_paths(arguments: &str) -> Result<Vec<String>, String> {
    const KEYS: [&str; 4] = ["paths", "path", "files", "file"];
    let usage = "give {\"paths\": [\"src/app.rs\"]} to read files, or {} for the overview. Nothing was read.";
    // No arguments at all is how some servers send a call with none.
    let arguments: serde_json::Value = match arguments.trim() {
        "" => serde_json::Value::Null,
        text => serde_json::from_str(text).map_err(|e| format!("Error: the arguments aren't valid JSON ({}); {}", e, usage))?,
    };
    let object = match &arguments {
        serde_json::Value::Null => return Ok(Vec::new()),
        serde_json::Value::Object(object) => object,
        _ => return Err(format!("Error: the arguments aren't a JSON object; {}", usage)),
    };
    let Some((key, value)) = KEYS.iter().find_map(|k| object.get(*k).filter(|v| !v.is_null()).map(|v| (*k, v))) else {
        let given: Vec<String> = object.iter().filter(|(_, v)| !v.is_null()).map(|(k, _)| format!("`{}`", k)).collect();
        if given.is_empty() {
            return Ok(Vec::new());
        }
        return Err(format!("Error: `{}` takes only `paths`, not {}; {}", files::EXPLORE_TOOL, given.join(", "), usage));
    };
    let listed = |list: &[serde_json::Value]| -> Result<Vec<String>, String> {
        list.iter()
            .map(|p| p.as_str().map(|p| p.trim().to_string()).ok_or_else(|| format!("Error: `{}` holds something that isn't a path; {}", key, usage)))
            .filter(|p| p.as_ref().map_or(true, |p| !p.is_empty()))
            .collect()
    };
    match value {
        serde_json::Value::Array(list) => listed(list),
        serde_json::Value::String(one) => match serde_json::from_str::<serde_json::Value>(one) {
            // A list written as a string: `"[\"src/app.rs\"]"`.
            Ok(serde_json::Value::Array(list)) => listed(&list),
            _ if one.trim().is_empty() => Ok(Vec::new()),
            _ => Ok(vec![one.trim().to_string()]),
        },
        _ => Err(format!("Error: `{}` isn't a list of paths; {}", key, usage)),
    }
}

/// The command a `bash` call runs, and what it says the command does; an
/// error, for the agent, for a call of another tool or with no command.
fn bash_command(name: &str, arguments: &str) -> Result<(String, Option<String>), String> {
    // `bash` by habit, on Windows too, runs as the tool offered there.
    if name != chat::TOOL_NAME && name != "bash" {
        return Err(format!(
            "Error: there's no tool named `{}` to run here; the tools run here are `{}`, `{}`, `{}`, `{}` and `{}`.",
            name,
            chat::TOOL_NAME,
            files::EXPLORE_TOOL,
            crate::media::IMAGE_TOOL,
            crate::media::PDF_READ_TOOL,
            crate::media::PDF_WRITE_TOOL
        ));
    }
    let arguments: serde_json::Value = serde_json::from_str(arguments)
        .map_err(|e| format!("Error: the arguments aren't valid JSON ({}); give {{\"command\": \"...\"}}.", e))?;
    let command = arguments["command"].as_str().map(str::trim).filter(|c| !c.is_empty());
    let Some(command) = command else {
        return Err("Error: no `command` given; give {\"command\": \"...\"}.".to_string());
    };
    let description = arguments["description"].as_str().map(str::trim).filter(|d| !d.is_empty()).map(str::to_string);
    Ok((command.to_string(), description))
}

/// What a tool call that ran gives back: how it ended, then what it
/// printed, as a terminal shows it, its middle cut past `TOOL_KEPT`
/// characters, as an error is at the start or the end.
fn tool_output(output: &str, ended: Option<Ended>) -> String {
    let status = match ended {
        Some(Ended::Exited(code)) => format!("Exit code: {}", code),
        Some(Ended::Killed) => "Killed by a signal".to_string(),
        Some(Ended::Stopped) => "Stopped by the user".to_string(),
        None => "Still running in the background; its output so far".to_string(),
    };
    let lines: Vec<String> =
        output.lines().map(|l| trace_of(l).map_or_else(|| l.to_string(), |c| format!("$ {}", c))).collect();
    let printed = lines.join("\n");
    let printed = if printed.trim().is_empty() { "(no output)".to_string() } else { head_tail(&printed, TOOL_KEPT) };
    format!("{}\n{}", status, printed)
}

/// `text` with its middle cut, past `n` characters: the first and last
/// halves of `n` kept, and a note of how much went.
fn head_tail(text: &str, n: usize) -> String {
    let count = text.chars().count();
    if count <= n {
        return text.to_string();
    }
    let half = n / 2;
    let head_end = text.char_indices().nth(half).map_or(text.len(), |(i, _)| i);
    let tail_start = text.char_indices().nth(count - half).map_or(text.len(), |(i, _)| i);
    format!("{}\n…({} characters cut)…\n{}", &text[..head_end], count - 2 * half, &text[tail_start..])
}

/// A check of the project in `project`, shown in shell entry `id`.
struct Check {
    id: usize,
    project: String,
    command: String,
    /// Asked of the language servers, not run: the folder and the files,
    /// to check with the build once they're clean.
    servers: Option<(std::path::PathBuf, Vec<String>)>,
    /// The project's folder, where its tests run once it builds.
    root: std::path::PathBuf,
    /// The project's tests, run by the post-run skill once it builds.
    tests: bool,
}

/// What a check's end calls for, by its exit code and whether the round
/// before got anywhere.
#[derive(Debug, PartialEq)]
enum AfterCheck {
    Passed,
    /// Ask the agent to fix it: the round this makes.
    Fix(u32),
    /// A fix brought the check back to what it said before, so the
    /// rounds go in circles: left to the user, as another would too.
    Stalled,
    /// `FIX_ROUNDS` fixes and still failing: left to the user.
    OutOfRounds,
}

/// Words for a reply being written, when the model writing it isn't known.
const WORKING_WORDS: [&str; 12] = [
    "Generating",
    "Composing",
    "Crafting",
    "Drafting",
    "Working",
    "Thinking",
    "Pondering",
    "Brewing",
    "Cooking",
    "Assembling",
    "Tinkering",
    "Conjuring",
];

/// One of `WORKING_WORDS`, by when the turn `started`: the same all
/// through a turn, another the next.
fn working_word(started: Instant) -> &'static str {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    started.hash(&mut hasher);
    WORKING_WORDS[(hasher.finish() % WORKING_WORDS.len() as u64) as usize]
}

/// Errors from the language servers shown, and sent to the agent.
const DIAGNOSTICS_SHOWN: usize = 30;

/// Times the agent's asked again for edits that didn't apply, before it's
/// left to the user.
const EDIT_ROUNDS: u32 = 2;

/// Added to the last tool result when the agent answered its results with
/// nothing at all.
const ANSWER_AFTER_TOOLS: &str = "(Your last reply was empty, so nothing was done. You have what you read above: now \
answer the request. If it asks for changes, give them in your reply as edit blocks, or new files whole, as the \
instructions describe; call a tool only if you still need something. Otherwise answer it in words.)";

/// `rounds` with `reminder` after the last tool result's content: the agent
/// keeps only the rounds after the last user message, so a reminder sent as
/// one would drop what the tools returned.
fn with_reminder(rounds: &[serde_json::Value], reminder: &str) -> Vec<serde_json::Value> {
    let mut rounds = rounds.to_vec();
    if let Some(last) = rounds.iter_mut().rev().find(|m| m["role"] == "tool") {
        let result = last["content"].as_str().unwrap_or_default();
        last["content"] = format!("{result}\n\n{reminder}").into();
    }
    rounds
}
/// Characters of a file sent back with an edit that didn't apply.
const EDIT_SHOWN: usize = 40_000;

/// Rounds of fixes for one prompt's failing check, before it's left to
/// the user.
const FIX_ROUNDS: u32 = 5;
/// Of those, the rounds for failing tests: a test can want more than the
/// code changed, and that's for the user to say.
const TEST_ROUNDS: u32 = 3;

/// The loop goes on as long as the errors are not fixed, round after round,
/// and stops when the check's `output` is one it gave earlier in the turn,
/// as a fix that undoes the last one would go round again, or after
/// `FIX_ROUNDS`.
fn after_check(code: Option<i32>, output: &str, fix_round: u32, failures: &[String]) -> AfterCheck {
    match code {
        Some(0) => AfterCheck::Passed,
        _ if failures.iter().any(|f| f == output) => AfterCheck::Stalled,
        _ if fix_round >= FIX_ROUNDS => AfterCheck::OutOfRounds,
        _ => AfterCheck::Fix(fix_round + 1),
    }
}

struct App {
    client: Client,
    tx: UnboundedSender<AppEvent>,
    rx: UnboundedReceiver<AppEvent>,
    phase: Phase,
    setup: StepList,
    project: Option<(String, String)>,
    wanted_project: Option<String>,
    /// `/workspace <name>`: switch to it once the list is in.
    wanted_workspace: Option<String>,
    session: String,
    pending_prompt: Option<String>,
    entries: Vec<Entry>,
    turn: Option<Turn>,
    downloads: Vec<Download>,
    overlay: Overlay,
    input: String,
    /// Cursor position in `input`, in chars.
    cursor: usize,
    history: Vec<String>,
    history_at: Option<usize>,
    /// When Esc was last pressed at the prompt, so a second one clears it.
    last_esc: Option<Instant>,
    /// Lines scrolled up from the bottom of the conversation; 0 follows it.
    scroll_back: u16,
    /// How far up the conversation goes, as of the last draw.
    scroll_limit: std::cell::Cell<u16>,
    /// Each entry's height as last laid out, by index: the width and the
    /// entry's version it was measured at, and its rows.
    heights: std::cell::RefCell<Vec<Option<(u16, u64, usize)>>>,
    /// The conversation pane as last drawn, row by row, for copying a
    /// selection out of it, and the link under each cell, for clicking.
    shown: std::cell::RefCell<Shown>,
    /// Text being selected with the mouse, in screen cells.
    selection: Option<Selection>,
    /// Where the left button went down in the footer, for a click on an
    /// action there, which isn't selected over.
    pressed: Option<(u16, u16)>,
    /// What the last selection copied, flashed in the footer for a moment.
    copied: Option<(usize, Instant)>,
    /// The link last clicked, flashed in the footer as it opens.
    opened: Option<(String, Instant)>,
    /// A file last clicked that's gone since its link was made.
    missing: Option<(String, Instant)>,
    /// Kept for the app's life: on X11 the clipboard empties when its owner
    /// goes away.
    clipboard: Option<arboard::Clipboard>,
    ticks: usize,
    /// The prompt takes a token for `/login`, masked, instead of a message.
    token_entry: bool,
    /// Passwords commands ask for, the first at the prompt, masked; with
    /// what was typed before it came, put back once it's answered.
    passwords: std::collections::VecDeque<crate::askpass::Ask>,
    stashed: Option<(String, usize)>,
    /// Where a command's `sudo` asks: kept for the app's life, as its
    /// folder goes when it's dropped.
    askpass: Option<crate::askpass::Askpass>,
    /// Files dropped on the prompt, each shown there as a chip such as
    /// `[Image 1]` until the message is sent.
    attachments: Vec<Attachment>,
    /// Prompts sent while a turn (or what follows it) was still going, in
    /// order: each goes once everything before it is done. Esc takes the
    /// last one back before it interrupts.
    queued: Vec<Queued>,
    /// `!command` runs not yet sent: the next prompt carries them to the
    /// agent, so they stay in the session's history.
    shell_context: Vec<String>,
    /// Ids for `!command` runs, so each result finds its entry.
    shell_runs: usize,
    /// The language servers started this session, kept for the next turn.
    lsp: Arc<lsp::Lsp>,
    /// Checks asked of the language servers, for their ids.
    lsp_runs: usize,
    /// The shell runs still going, which `/tasks` and a click end, and quitting too.
    jobs: Vec<Job>,
    /// The check running on the project after a reply's files were
    /// written, if one is.
    check: Option<Check>,
    /// Rounds of fixing a failed check since the user's last prompt.
    fix_round: u32,
    /// Of those, the rounds of fixing failed tests.
    test_round: u32,
    /// The files the last reply wrote as it streamed, each with whether
    /// it made it and the lines added and removed: reported and checked
    /// with the rest once it's in.
    early: Vec<Early>,
    /// Rounds the agent's been asked again for edits that didn't apply,
    /// since the user last asked something.
    edit_round: u32,
    /// Whether the agent's been asked again for the files a reply only
    /// described, in a folder still empty, since the user last asked.
    files_asked: bool,
    /// Whether the agent's been asked for the manifest its source needs,
    /// such as `Cargo.toml`, since the user last asked.
    manifest_asked: bool,
    /// The widest context window among the project's enabled models, in
    /// tokens, once the models are known: how much of the project a prompt
    /// may carry.
    window: Option<u64>,
    /// The project's enabled models, once read; empty asks for one on the
    /// card.
    enabled_models: Option<Vec<String>>,
    /// Models' display names by code name, from the last list read, for
    /// showing "Qwen3.5 4B" where the agent says `qwen3.5-4b`.
    model_labels: std::collections::HashMap<String, String>,
    /// What the check said each time it failed this turn, to tell a round
    /// that brought back errors already seen.
    failures: Vec<String>,
    /// The last reply's shell commands, with their folder, waiting for the
    /// check of its files to pass before they run.
    commands: Option<(std::path::PathBuf, Vec<String>)>,
    /// Those commands once checked, waiting to be allowed: Enter runs
    /// them, Tab runs them and every later reply's too, Esc skips them.
    ask: Option<(std::path::PathBuf, Vec<String>)>,
    /// Allowed for the session: a reply's commands run without asking.
    always_run: bool,
    /// The last turn's tool calling, when it works in a folder of the
    /// user's.
    tooling: Option<Tooling>,
    /// What the user's last prompt has done so far, across its tool and
    /// fix rounds, summarized once it settles.
    task: Option<summary::TaskRecord>,
    /// When the user's last prompt was sent, and the tokens its replies
    /// have streamed since, for the line that ends it.
    task_started: Instant,
    task_tokens: u64,
    /// Rounds of fixing a reply's failed command since the user's last
    /// prompt, so a command that keeps failing doesn't go on forever.
    command_round: u32,
    /// Whether the next turn's the user's prompt, for the pre-run skill
    /// to look up the libraries it uses; its fix rounds aren't.
    look_up: bool,
    /// The pre-run lookup the turn waits on, by its id.
    pre_run: Option<usize>,
    /// Lookups started, for their ids.
    pre_runs: usize,
    /// The latest `chat.status` step of the turn streaming, for the
    /// `agent_state` reason.
    step: Option<String>,
    /// How the user's last prompt ended.
    outcome: Outcome,
    /// The last `agent_state` sent, and when.
    reported: Option<(Activity, Instant)>,
    /// A session has begun: until then `agent_state` would go out with no
    /// `session.id`, and a monitor would file it under a session of none.
    begun: bool,
    /// Libraries the pre-run skill found no installed package of, said
    /// once a session.
    not_installed: Vec<prerun::Dep>,
    /// The current API the pre-run skill found for the user's prompt, told
    /// in its every round.
    reference: Option<String>,
    /// The highlighted slash-command hint while typing a command.
    hint_at: usize,
    /// The project's skills as `(name, description)`, hinted and run as
    /// `/<name>`.
    skills: Vec<(String, String)>,
    /// What the agent is doing, as the welcome card shows it; `None` until
    /// first asked.
    agent: Option<crate::AgentState>,
    /// Who's signed in, as the welcome card shows it: `None` until known,
    /// then the account or `None` for signed out.
    account: Option<Option<String>>,
    /// The project's MCP servers, once read: ready, and still connecting.
    connections: Option<(usize, usize)>,
    /// When the agent's state was last asked for; `None` while asking.
    agent_asked: Option<Instant>,
    /// This month's web search usage, shown in the footer once known.
    search: Option<SearchUsage>,
    /// A newer release's version, for the footer to ask for an upgrade.
    update: Option<String>,
    /// Whether this project's models were read since opening it, so the
    /// nudge to pick one comes once.
    models_checked: bool,
    /// This month's credits, read with `search`.
    credits: Option<CreditUsage>,
    /// The tip under the welcome card, put away with Esc.
    tip_dismissed: bool,
    /// The session and project last recorded together, so each pair is
    /// written once.
    remembered: Option<(String, String)>,
    /// The session was asked for with `--session`: the welcome says where
    /// it left off.
    resuming: bool,
    /// Whether the welcome back, or the pointer to the last session, was
    /// given: once, for the project first opened.
    greeted: bool,
    quit: bool,
}

impl App {
    fn new(client: Client, prompt: Option<String>, project: Option<String>, session: Option<String>) -> Self {
        let (tx, rx) = unbounded_channel();
        let resuming = session.is_some();
        App {
            client,
            tx,
            rx,
            phase: Phase::Setup,
            setup: StepList::new(),
            project: None,
            wanted_project: project,
            wanted_workspace: None,
            session: session.unwrap_or_else(chat::new_session_id),
            pending_prompt: prompt.filter(|p| !p.trim().is_empty()),
            entries: Vec::new(),
            turn: None,
            downloads: Vec::new(),
            overlay: Overlay::None,
            input: String::new(),
            cursor: 0,
            history: Vec::new(),
            history_at: None,
            last_esc: None,
            scroll_back: 0,
            scroll_limit: std::cell::Cell::new(0),
            heights: std::cell::RefCell::new(Vec::new()),
            shown: std::cell::RefCell::new(Shown::default()),
            selection: None,
            pressed: None,
            copied: None,
            opened: None,
            missing: None,
            clipboard: None,
            ticks: 0,
            token_entry: false,
            passwords: std::collections::VecDeque::new(),
            stashed: None,
            askpass: None,
            attachments: Vec::new(),
            queued: Vec::new(),
            shell_context: Vec::new(),
            shell_runs: 0,
            lsp: Arc::default(),
            lsp_runs: 0,
            jobs: Vec::new(),
            check: None,
            fix_round: 0,
            test_round: 0,
            edit_round: 0,
            files_asked: false,
            manifest_asked: false,
            early: Vec::new(),
            window: None,
            enabled_models: None,
            model_labels: std::collections::HashMap::new(),
            commands: None,
            ask: None,
            always_run: false,
            tooling: None,
            task: None,
            task_started: Instant::now(),
            task_tokens: 0,
            command_round: 0,
            look_up: false,
            pre_run: None,
            pre_runs: 0,
            step: None,
            outcome: Outcome::Ready,
            reported: None,
            begun: false,
            not_installed: Vec::new(),
            reference: None,
            failures: Vec::new(),
            hint_at: 0,
            skills: Vec::new(),
            agent: None,
            account: None,
            connections: None,
            agent_asked: Some(Instant::now() - AGENT_EVERY),
            search: None,
            update: None,
            models_checked: false,
            credits: None,
            tip_dismissed: false,
            remembered: None,
            resuming,
            greeted: false,
            quit: false,
        }
    }

    /// The event loop. Returns how the chat ended, or an error that should
    /// print once the terminal is restored.
    async fn run(mut self, terminal: &mut DefaultTerminal) -> Result<Exit, String> {
        self.start_setup();
        let mut keys = EventStream::new();
        let mut tick = tokio::time::interval(TICK);
        while !self.quit {
            self.settle();
            self.send_queued();
            crate::herdr::state(self.herdr_state());
            self.report_activity();
            terminal
                .draw(|frame| self.draw(frame))
                .map_err(|e| format!("Failed to draw: {}", e))?;
            tokio::select! {
                event = keys.next() => match event {
                    Some(Ok(Event::Key(key))) if key.kind == KeyEventKind::Press => self.key(key),
                    Some(Ok(Event::Mouse(mouse))) if matches!(self.overlay, Overlay::None) => self.mouse(mouse),
                    // Pasting is typing too: it closes an open panel.
                    Some(Ok(Event::Paste(text))) => {
                        self.overlay = Overlay::None;
                        self.paste(&text)
                    }
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return Err(format!("Failed to read input: {}", e)),
                    None => break,
                },
                Some(event) = self.rx.recv() => {
                    self.apply(event);
                    // Take everything queued before drawing again, so a fast
                    // download doesn't redraw once per chunk.
                    while let Ok(event) = self.rx.try_recv() {
                        self.apply(event);
                    }
                }
                _ = tick.tick() => {
                    self.ticks += 1;
                    self.poll_agent();
                }
            }
        }
        // Nothing started here outlives it: a dev server left behind would
        // hold its port, unseen.
        self.stop_jobs(|_| true);
        let prompts = self.entries.iter().filter(|e| matches!(e, Entry::User(_))).count();
        Ok(Exit { session: self.session, project: self.project, prompts, resumed: false, remembered: false })
    }

    /// What Herdr shows for this pane: waiting on the user for a command's
    /// approval or a password, answering or running a command, or idle.
    fn herdr_state(&self) -> crate::herdr::State {
        if self.ask.is_some() || !self.passwords.is_empty() {
            crate::herdr::State::Blocked
        } else if self.turn.is_some() || self.jobs.iter().any(|j| self.shell_of(j.id).is_none_or(|s| !s.background)) {
            crate::herdr::State::Working
        } else {
            crate::herdr::State::Idle
        }
    }

    /// What docent is doing, in more detail than Herdr's state: what it
    /// waits on the user for, which part of a turn it's in, and how the
    /// last prompt ended once it's idle.
    fn activity(&self) -> Activity {
        if self.ask.is_some() {
            return Activity { tool: Some("bash"), ..Activity::new("blocked", "approval") };
        }
        if !self.passwords.is_empty() {
            return Activity::new("blocked", "password");
        }
        if let Some(turn) = &self.turn {
            return match self.step.as_deref() {
                _ if turn.tokens > 0 => Activity::new("working", "streaming"),
                Some(step) if step != "streaming" => Activity::new("working", format!("server:{step}")),
                _ => Activity::new("working", "thinking"),
            };
        }
        if self.check.is_some() {
            return Activity::new("working", "check");
        }
        if self.foreground_job() {
            // A reply's command, or one the user ran with `!`.
            return if self.commands.is_some() || self.tooling.is_some() {
                Activity { tool: Some("bash"), ..Activity::new("working", "tool:bash") }
            } else {
                Activity::new("working", "command")
            };
        }
        if self.pre_run.is_some() {
            return Activity::new("working", "lookup");
        }
        if !self.idle() || self.task.is_some() {
            return Activity::new("working", "busy");
        }
        match self.outcome {
            Outcome::Ready => Activity::new("idle", "ready"),
            Outcome::Done => Activity::new("idle", "turn_done"),
            Outcome::Interrupted => Activity::new("idle", "interrupted"),
            Outcome::Failed => Activity::new("error", "turn_failed"),
        }
    }

    /// Send the `agent_state` event when what docent is doing changed, and
    /// again every `STATE_REPEAT` while it hasn't.
    fn report_activity(&mut self) {
        if !self.begun {
            return;
        }
        let now = self.activity();
        if self.reported.as_ref().is_some_and(|(last, at)| *last == now && at.elapsed() < STATE_REPEAT) {
            return;
        }
        crate::telemetry::agent_state(now.state, &now.reason, now.tool);
        self.reported = Some((now, Instant::now()));
    }

    // ----- background work -------------------------------------------------

    /// Run `work` on its own thread; it reports through the channel.
    fn spawn(&self, work: impl FnOnce(Client, UnboundedSender<AppEvent>) + Send + 'static) {
        let (client, tx) = (self.client.clone(), self.tx.clone());
        std::thread::spawn(move || work(client, tx));
    }

    fn start_setup(&self) {
        self.spawn(|client, tx| {
            let mut list = Remote::new(tx.clone(), AppEvent::Setup);
            let result = framework::prepare(&mut list, &client, &crate::base_url(), crate::is_local());
            let _ = tx.send(AppEvent::SetupDone(result));
        });
    }

    /// The current project's folder, when it has one: claim the project as
    /// docent's, and push its skills.
    fn follow_project(&mut self) {
        let Some(project) = self.project.clone() else { return };
        let Some(root) = project_root(&project.0) else { return };
        let Some(link) = docent::linked(&root) else { return };
        if link.project != project.0 || cfg!(test) {
            return;
        }
        // A folder docent linked is docent's project: one made before
        // projects carried a client is marked so now, and stays out of
        // Studio's list. Quietly: an agent that doesn't know the field yet
        // refuses, and the next run tries again.
        let id = project.0.clone();
        self.spawn(move |client, _| {
            let _ = crate::try_claim_project(&client, &id);
        });
        // What the old sync uploaded goes, once: indexed, the agent reads it
        // again on every request.
        let old = root.clone();
        self.spawn(move |client, tx| match docent::retire_documents(&client, &old) {
            Ok(0) => {}
            Ok(n) => drop(tx.send(AppEvent::Notice(format!(
                "Removed {} document{} the old sync uploaded; the agent reads the folder itself now",
                n,
                if n == 1 { "" } else { "s" }
            )))),
            Err(e) => drop(tx.send(AppEvent::Warning(format!("Removing what the old sync uploaded: {}", e)))),
        });
        self.push_skills(root);
    }

    /// Bring the project's skills in line with `root`'s `.docent/skills/`,
    /// saying what changed and what failed.
    fn push_skills(&self, root: std::path::PathBuf) {
        if cfg!(test) {
            return;
        }
        self.spawn(move |client, tx| match docent::push_skills(&client, &root) {
            Ok(pushed) => {
                let line = pushed.line();
                if !line.is_empty() {
                    let _ = tx.send(AppEvent::Notice(format!("Skills: {}", line)));
                    let _ = tx.send(AppEvent::SkillsPushed);
                }
                for failure in pushed.failures {
                    let _ = tx.send(AppEvent::Warning(format!("Skill {}", failure)));
                }
            }
            Err(e) => drop(tx.send(AppEvent::Warning(format!("Skills: {}", e)))),
        });
    }

    fn load_projects(&self) {
        self.spawn(|client, tx| {
            let _ = tx.send(AppEvent::Projects(crate::try_fetch_projects(&client)));
        });
    }

    /// Re-read the web search usage from the platform. Also the last step
    /// of each turn, which may have spent a search.
    fn load_usage(&self) {
        self.spawn(|client, tx| send_usage(&client, &tx));
    }

    /// Ask GitHub whether a newer release is out, once a session.
    fn check_update(&self) {
        if cfg!(test) {
            return;
        }
        self.spawn(|_, tx| {
            if let Some(version) = crate::update::newer_release() {
                let _ = tx.send(AppEvent::Update(version));
            }
        });
    }

    fn load_models(&self) {
        let Some((id, _)) = self.project.clone() else { return };
        self.spawn(move |client, tx| {
            let _ = tx.send(AppEvent::Models(crate::model_rows(&client, &id)));
        });
    }

    /// How to show the model the agent calls `name`: its display name once
    /// the list has been read, else `name` as it is.
    fn model_label(&self, name: &str) -> String {
        self.model_labels.get(name).cloned().unwrap_or_else(|| name.to_string())
    }

    /// Download `name` and enable it, or with `cloud`, run it in the cloud
    /// instead.
    fn enable_model(&mut self, name: String, cloud: bool) {
        let Some((project, _)) = self.project.clone() else { return };
        let label = self.model_label(&name);
        if self.downloads.iter().any(|d| d.model == name && !d.finished) {
            return;
        }
        let id = self.downloads.len();
        self.downloads.push(Download { model: name.clone(), list: StepList::new(), finished: false, cancelling: false });
        // Said in the conversation; its progress is in /models.
        self.entries.push(Entry::Notice(if cloud { format!("Enabling {} in the cloud", label) } else { format!("Downloading {}", label) }));
        self.spawn(move |client, tx| {
            let mut list = Remote::new(tx.clone(), move |e| AppEvent::Download(id, e));
            crate::enable_steps(&mut list, &client, &project, &name, cloud);
            let _ = tx.send(AppEvent::DownloadDone(id));
            let _ = tx.send(AppEvent::Notice(format!("{} enabled", label)));
        });
    }

    /// Stop the running download of `name`. The agent ends its `/v1/init`
    /// stream with a `cancelled` event, which ends the download here and
    /// leaves the model off.
    fn cancel_download(&mut self, name: String) {
        let Some(download) = self.downloads.iter_mut().find(|d| d.model == name && !d.finished) else { return };
        if download.cancelling {
            return;
        }
        download.cancelling = true;
        let label = self.model_label(&name);
        self.spawn(move |client, tx| {
            let event = match crate::cancel_download(&client, &name) {
                Ok(true) => return,
                // Nothing running: it finished before the cancel landed.
                Ok(false) => AppEvent::Notice(format!("{} had already finished downloading", label)),
                Err(e) => AppEvent::Error(e),
            };
            let _ = tx.send(event);
        });
    }

    fn disable_model(&mut self, name: String) {
        let Some((project, _)) = self.project.clone() else { return };
        let label = self.model_label(&name);
        self.spawn(move |client, tx| {
            let event = match crate::patch_project_model(&client, &project, &name, false) {
                Ok(()) => AppEvent::Notice(format!("{} disabled", label)),
                Err(e) => AppEvent::Error(e),
            };
            let _ = tx.send(event);
            let _ = tx.send(AppEvent::Models(crate::model_rows(&client, &project)));
        });
    }

    /// Send a turn: `shown` is the prompt as typed (chips and all), `message`
    /// what the agent gets. Attached files are uploaded first. A turn that's
    /// `making` files works in the folder the chat was opened in, and the
    /// files its reply gives are written there.
    fn send_turn(&mut self, shown: String, message: String, files: Vec<Attachment>, making: bool) {
        let Some((project, _)) = self.project.clone() else { return };
        let files_dir = if making { chat::making_dir(&project) } else { None };
        // Asked to make something, the reply comes as files to write; in a
        // code project, as code that fits the files already there, which
        // the agent reads with `explore` as it needs.
        // The machine, the folder and how to give files go as the system
        // message, the request alone as the user's: the agent repeats the
        // user's message in its prompt and reads what's around it as data,
        // and a small model then describes files instead of giving them.
        let mut system = None;
        let (mut deps, mut guessed) = (Vec::new(), false);
        let mut kind = "";
        if let Some(root) = &files_dir {
            let context = match code_kind(root) {
                Some(project_kind) => {
                    kind = project_kind;
                    // The pre-run skill looks up the libraries the user's
                    // prompt names, as typed, not with the output of
                    // commands run since, which names libraries it doesn't
                    // use.
                    let libraries = if std::mem::take(&mut self.look_up) { prerun::dependencies(root, kind) } else { Vec::new() };
                    (deps, guessed) = prerun::relevant(&libraries, &shown);
                    format!("{}\n\n", files::project_brief(root, kind))
                }
                None if files::is_empty_folder(root) => format!("{}\n\n", files::EMPTY_FOLDER),
                None => String::new(),
            };
            // What the user asked to be remembered goes ahead of the
            // project, and the post-run skill, on how to keep more, with
            // the rest of how to reply.
            system = Some(format!(
                "{}\n{}\n\n{}{}{}\n\n{}\n\n{}",
                files::system_context(),
                files::folder_note(root),
                files::memory_note(root),
                context,
                files::HINT,
                skills::body(skills::POST_RUN),
                files::EDIT_EXAMPLE
            ));
            if let Some(reference) = &self.reference {
                system = system.map(|system| format!("{system}\n\n{reference}"));
            }
            // Its language server starts now, indexing while the reply comes,
            // to be ready for the files it gives.
            if !cfg!(test)
                && let Some(kind) = files::project_kind(root)
            {
                let (lsp, root, kind) = (self.lsp.clone(), root.clone(), kind.to_string());
                std::thread::spawn(move || lsp.warm(&root, &kind));
            }
        }
        // The framework takes it from here: its orchestrator picks the
        // model and decides whether to search the web, for coding as for
        // anything else. Docent is the harness around its answer.
        let cwd = files_dir.clone().or_else(|| chat::turn_dir(&project));
        self.entries.push(Entry::User(shown.clone()));
        if making && files_dir.is_none() {
            let warning = match docent::folder(&project) {
                Some(folder) => format!(
                    "This project is linked to {}, so no files will be written here; open docent there",
                    folder.display()
                ),
                None => "This folder is linked to another project, so no files will be written; switch to it with /project".to_string(),
            };
            self.entries.push(Entry::Warning(warning));
        }
        let budget = files::budget_for(self.window);
        let dropped = files.iter().map(|file| file.path.clone()).collect();
        let sent = Sent { system, message, attachments: Vec::new(), dropped, cwd, files_dir, whole: Vec::new(), budget };
        if deps.is_empty() {
            return self.start_sent(project, sent, files);
        }
        let lookup = Lookup { deps, guessed, prompt: shown };
        self.pre_run(project, sent, files, lookup, kind);
    }

    /// Start the turn `sent`, its tool rounds from none.
    fn start_sent(&mut self, project: String, sent: Sent, files: Vec<Attachment>) {
        // A turn with a working directory offers `bash`, run there; the
        // framework offers `web_search` on every turn and runs it itself.
        // Its tool rounds start over: it's a new request, not one going on.
        self.tooling = Some(Tooling { sent: sent.clone(), ..Default::default() });
        self.start_turn(project, sent, files, Vec::new());
    }

    /// The pre-run skill: the current API of the libraries the turn `sent`
    /// uses, by its `lookup`, told to the agent with it. Those kept from an
    /// earlier turn are told straight away; the rest are read from the
    /// packages installed for the project, a `kind` of it, and a guess
    /// weighed, while the turn waits.
    fn pre_run(&mut self, project: String, sent: Sent, files: Vec<Attachment>, lookup: Lookup, kind: &str) {
        let Lookup { deps, guessed, prompt } = lookup;
        let Some(root) = sent.files_dir.clone() else { return self.start_sent(project, sent, files) };
        self.pre_runs += 1;
        let id = self.pre_runs;
        // Those not kept are read, if they can be: one not locked yet isn't
        // installed either, nor has a package without types any API to
        // read, and each is said so without a read.
        let (deps, unread): (Vec<prerun::Dep>, Vec<prerun::Dep>) = deps
            .into_iter()
            .partition(|d| prerun::kept(&root, d) || (apidocs::readable(kind, d) && !apidocs::untyped(&root, d)));
        let missing: Vec<prerun::Dep> = deps.iter().filter(|d| !prerun::kept(&root, d)).cloned().collect();
        let said = [missing.clone(), unread].concat();
        // A few named and kept are told straight away; scoring the many a
        // guess weighs is too long a wait at the prompt, so it's done with
        // any reading, in the background.
        if (missing.is_empty() && !guessed) || cfg!(test) {
            let found = prerun::look_up(&root, kind, &deps, &prompt, false);
            return self.pre_run_done(PreRun { id, project, sent, files, deps: said, guessed, found, waited: false });
        }
        if !missing.is_empty() {
            let names: Vec<String> = missing.iter().map(|d| d.to_string()).collect();
            let from = if names.len() == 1 { "its installed package" } else { "their installed packages" };
            self.entries.push(Entry::Notice(format!("Reading the API of {} from {from} (esc stops)", names.join(", "))));
        }
        self.pre_run = Some(id);
        let kind = kind.to_string();
        self.spawn(move |_, tx| {
            let found = prerun::look_up(&root, &kind, &deps, &prompt, true);
            let _ = tx.send(AppEvent::PreRun(Box::new(PreRun { id, project, sent, files, deps: said, guessed, found, waited: true })));
        });
    }

    /// A pre-run lookup's end: what it found goes with the turn, which
    /// starts, unless it was stopped or the project changed meanwhile.
    /// Those `deps` read for and not installed are said, once a session.
    fn pre_run_done(&mut self, done: PreRun) {
        let PreRun { id, project, mut sent, files, deps, guessed, found, waited } = done;
        // One read in the background is waited on, unless it was stopped
        // since; one only read from the cache never was.
        if waited && self.pre_run.take_if(|p| *p == id).is_none() {
            return;
        }
        if self.project.as_ref().is_none_or(|(p, _)| *p != project) {
            return;
        }
        // Only for those the prompt names: a guess weighs many, most of
        // which it was never going to tell.
        let missed: Vec<prerun::Dep> = deps
            .into_iter()
            .filter(|d| !guessed && !found.iter().any(|f| f.dep == *d) && !self.not_installed.contains(d))
            .collect();
        // A package installed without types has no API to read, and
        // building won't give it one.
        let root = sent.files_dir.clone().unwrap_or_default();
        let (untyped, absent): (Vec<&prerun::Dep>, Vec<&prerun::Dep>) =
            missed.iter().partition(|d| apidocs::untyped(&root, d));
        let names = |deps: Vec<&prerun::Dep>| deps.iter().map(|d| d.to_string()).collect::<Vec<_>>().join(", ");
        if !absent.is_empty() {
            self.entries.push(Entry::Notice(format!(
                "Found no installed API for {}, so the agent goes without it; building the project installs it",
                names(absent)
            )));
        }
        if !untyped.is_empty() {
            let ships = if untyped.len() == 1 { "ships" } else { "ship" };
            self.entries.push(Entry::Notice(format!(
                "{} {ships} no types, so the agent goes without its API",
                names(untyped)
            )));
        }
        self.not_installed.extend(missed);
        let found = if guessed { prerun::guess(found) } else { found };
        if !found.is_empty() {
            let names: Vec<String> = found.iter().map(|f| f.dep.to_string()).collect();
            self.entries.push(Entry::Notice(format!("Using the current API of {}", names.join(", "))));
        }
        self.reference = prerun::reference(&found);
        if let Some(reference) = &self.reference {
            sent.system = sent.system.map(|system| format!("{system}\n\n{reference}"));
        }
        self.start_sent(project, sent, files);
    }

    /// Stream the turn `sent`, with `files` uploaded first and the tool
    /// `rounds` so far after its message, into a new reply.
    fn start_turn(&mut self, project: String, sent: Sent, files: Vec<Attachment>, rounds: Vec<serde_json::Value>) {
        self.step = None;
        self.entries.push(Entry::Reply(Reply { root: sent.files_dir.clone(), whole: sent.whole.clone(), ..Default::default() }));
        let entry = self.entries.len() - 1;
        self.scroll_back = 0;
        // Made per turn: the agent picks its port once it's up, and a new
        // one each time it restarts.
        let chat = chat::openai_client(crate::api_url());
        // Recorded on its first turn, so `--session` alone finds the
        // project again.
        if self.remembered.as_ref() != Some(&(self.session.clone(), project.clone())) {
            if let Err(e) = crate::sessions::remember(&self.session, &project) {
                self.entries.push(Entry::Warning(format!("Couldn't record this session's project: {}", e)));
            }
            self.remembered = Some((self.session.clone(), project.clone()));
        }
        let (tx, session, client) = (self.tx.clone(), self.session.clone(), self.client.clone());
        let (files_dir, whole) = (sent.files_dir.clone(), sent.whole.clone());
        // The task as recorded so far, for the framework's `summarize` tool.
        let record = self.task.as_ref().map(|t| t.body(&project));
        // Only an agent on this machine can write to the project's folder.
        let conversation_dir = crate::is_local().then(|| crate::docent::conversation_dir(&project)).flatten();
        let task = tokio::spawn(async move {
            let events = tx.clone();
            let mut on = move |event| {
                let _ = events.send(AppEvent::Chat(event));
            };
            let mut ids = sent.attachments.clone();
            for file in files {
                on(ChatEvent::Status { step: "upload".to_string(), message: format!("Uploading {}", file.name()), done: false });
                let client = client.clone();
                let uploaded = tokio::task::spawn_blocking(move || crate::upload_asset(&client, &file.path)).await;
                match uploaded {
                    Ok(Ok(id)) => ids.push(id),
                    Ok(Err(e)) => return drop(tx.send(AppEvent::TurnDone(Err(e)))),
                    Err(e) => return drop(tx.send(AppEvent::TurnDone(Err(format!("Upload failed: {}", e))))),
                }
            }
            // Kept for the turn's tool rounds, which send them again
            // rather than uploading them again.
            if ids.len() > sent.attachments.len() {
                let _ = tx.send(AppEvent::Uploaded(ids.clone()));
            }
            let request = chat::Request {
                system: sent.system.as_deref(),
                message: &sent.message,
                attachments: &ids,
                project_id: &project,
                session_id: &session,
                tools: sent.cwd.is_some(),
                rounds: &rounds,
                task: record.as_ref(),
                conversation_dir: conversation_dir.as_deref(),
            };
            let result = chat::stream_turn(&chat, &request, &mut on).await;
            let _ = tx.send(AppEvent::TurnDone(result));
        });
        self.turn = Some(Turn {
            started: Instant::now(),
            task,
            entry,
            tokens: 0,
            activity: None,
            files_dir,
            whole,
            calls: Vec::new(),
        });
    }

    /// Whether a turn of `prompt` makes files: always in a code project the
    /// chat was opened in, and elsewhere when the prompt asks for something
    /// to be made, names a file of the folder, as a pasted error does, or
    /// asks for something to be remembered, which is kept in the folder.
    fn making(&self, prompt: &str) -> bool {
        let Some((project, _)) = &self.project else { return false };
        files::wants_files(prompt)
            || chat::making_dir(project).is_some_and(|dir| {
                code_kind(&dir).is_some() || files::mentions_file(&dir, prompt) || files::wants_memory(prompt)
            })
    }

    /// Write the files a reply gave into the turn's folder, new and changed
    /// alike, as the reply is the edit, then say what changed in each, by
    /// lines; those already as given are left be, and so is a file the
    /// agent wasn't shown `whole` when the reply gives back less of it.
    /// The files written.
    fn reply_files(&mut self, root: &std::path::Path, found: Vec<files::File>, whole: &[String]) -> Vec<String> {
        // Those written as the reply streamed, against the files before it.
        let early = std::mem::take(&mut self.early);
        if found.is_empty() && early.is_empty() {
            return Vec::new();
        }
        let plan = files::plan(root, found, whole);
        if !plan.refused.is_empty() {
            self.entries.push(Entry::Warning(format!("Not written, outside {}: {}", root.display(), plan.refused.join(", "))));
        }
        if !plan.kept.is_empty() {
            let paths: Vec<&str> = plan.kept.iter().map(|f| f.path.as_str()).collect();
            self.entries.push(Entry::Warning(format!(
                "Not written, as the reply holds less than the file and the agent wasn't shown it whole: {}; the change \
                 shows above",
                paths.join(", ")
            )));
        }
        // Each file's lines added and removed, against what's there now.
        let changes: Vec<(&files::File, bool, (usize, usize))> = plan
            .new
            .iter()
            .map(|f| (f, true, files::line_changes("", &f.content)))
            .chain(plan.changed.iter().map(|f| {
                let old = std::fs::read_to_string(root.join(&f.path)).unwrap_or_default();
                (f, false, files::line_changes(&old, &f.content))
            }))
            .collect();
        let (mut written, failed) = files::write(root, &[plan.new.as_slice(), plan.changed.as_slice()].concat());
        if !written.is_empty() || !early.is_empty() {
            self.entries.push(Entry::Notice(format!("Changed in {}:", root.display())));
        }
        let mine = |path: &String| early.iter().any(|e| e.path == *path);
        let reported = early
            .iter()
            .map(|e| {
                let (added, removed) = files::line_changes(e.old.as_deref().unwrap_or(""), &e.new);
                (e.path.as_str(), e.old.is_none(), added, removed)
            })
            .chain(
                changes
                    .iter()
                    .filter(|(f, ..)| written.contains(&f.path) && !mine(&f.path))
                    .map(|(f, created, (added, removed))| (f.path.as_str(), *created, *added, *removed)),
            );
        for (path, created, added, removed) in reported {
            let what = if created { "created" } else { "updated" };
            self.entries.push(Entry::Notice(format!("  {} {} (+{} −{})", what, path, added, removed)));
            crate::telemetry::lines_changed(added, removed);
            if let Some(task) = &mut self.task {
                task.file(path, created, added, removed);
            }
        }
        for e in &early {
            if !written.contains(&e.path) {
                written.push(e.path.clone());
            }
        }
        for failure in failed {
            self.entries.push(Entry::Error(format!("Failed to write {}", failure)));
        }
        // A skill among them goes to the project now.
        if written.iter().any(|p| docent::is_skill(p)) {
            self.push_skills(root.to_path_buf());
        }
        self.scroll_back = 0;
        written
    }

    /// Run `command` with the shell in the working directory, showing its
    /// output as it comes. Ending in `&`, as `npm run dev &`, it's started
    /// in the background: the next prompt doesn't wait for it, and `x` in
    /// `/tasks` ends it, or a click on its entry.
    fn run_shell(&mut self, command: String) {
        if command.is_empty() {
            return self.entries.push(Entry::Error("Give a command to run: !<command>".to_string()));
        }
        // A `cd` run in a shell of its own would change nothing here: docent
        // moves itself, so its folder, the agent's and its commands' follow.
        if let Some(target) = cd_target(&command) {
            return self.change_dir(target);
        }
        let (command, background) = detached(&command);
        let (id, report) = self.shell_entry(command.clone(), background);
        self.spawn(move |_, tx| {
            let (output, ended) = run_command(&command, None, background, report);
            let _ = tx.send(AppEvent::Shell(id, output, ended));
        });
    }

    /// `!cd`: make `target` the working directory, as a shell would.
    fn change_dir(&mut self, target: std::path::PathBuf) {
        self.scroll_back = 0;
        match std::env::set_current_dir(&target) {
            Ok(()) => {
                let here = std::env::current_dir().unwrap_or(target);
                self.entries.push(Entry::Notice(format!("Now in {}", shown_folder(&here))));
            }
            Err(e) => self.entries.push(Entry::Error(format!("cd {}: {}", target.display(), e))),
        }
    }

    /// A shell entry for `command`, and its run as a job: the entry's id,
    /// and what the run's thread reports through.
    fn shell_entry(&mut self, command: String, background: bool) -> (usize, Report) {
        self.shell_runs += 1;
        let id = self.shell_runs;
        let shell = Shell { id, command: command.clone(), output: String::new(), ended: None, background, detached: false };
        self.entries.push(Entry::Shell(shell));
        let stopped = Arc::new(AtomicBool::new(false));
        self.jobs.push(Job { id, command, started: Instant::now(), pid: None, stopped: stopped.clone() });
        self.scroll_back = 0;
        (id, Report { id, tx: self.tx.clone(), stopped })
    }

    /// The shell entry of run `id`, unless a `/clear` took it.
    fn shell_of(&self, id: usize) -> Option<&Shell> {
        self.entries.iter().find_map(|e| match e {
            Entry::Shell(s) if s.id == id => Some(s),
            _ => None,
        })
    }

    /// The shell entry of run `id`, unless a `/clear` took it.
    fn shell_mut(&mut self, id: usize) -> Option<&mut Shell> {
        self.entries.iter_mut().find_map(|e| match e {
            Entry::Shell(s) if s.id == id => Some(s),
            _ => None,
        })
    }

    /// Run `id` reported in: ended, its job is done with; its entry shows
    /// its output and its end, or that it goes on in the background. What
    /// the agent is told of it, for the next prompt.
    fn shell_reported(&mut self, id: usize, output: &str, ended: Option<Ended>) -> Option<String> {
        if ended.is_some() {
            self.jobs.retain(|j| j.id != id);
            // The running commands panel follows the list: an empty one
            // closes it, and the selection stays on a row.
            if let Overlay::Jobs { selected } = &mut self.overlay {
                match self.jobs.len() {
                    0 => self.overlay = Overlay::None,
                    n => *selected = (*selected).min(n - 1),
                }
            }
        }
        let shell = self.shell_mut(id)?;
        let context = shell_context(&shell.command, output, ended, shell.detached);
        shell.output = output.to_string();
        shell.ended = ended;
        shell.detached |= ended.is_none();
        Some(context)
    }

    /// Stop the jobs `which` picks: their commands. Each run's thread sees
    /// the flag and ends its run as stopped; the process is ended here as
    /// well, so quitting leaves none behind.
    fn stop_jobs(&self, which: impl Fn(&Job) -> bool) -> Vec<String> {
        let mut stopped = Vec::new();
        for job in self.jobs.iter().filter(|j| which(j)) {
            job.stopped.store(true, Ordering::Relaxed);
            if let Some(pid) = job.pid {
                terminate(pid, false);
            }
            stopped.push(job.command.clone());
        }
        stopped
    }

    /// Check that the project at `root` still builds after `written`
    /// changed, with the command for its kind, or each file's own, as a
    /// shell entry; what comes of it is handled when it ends.
    fn run_check(&mut self, root: &std::path::Path, written: &[String]) {
        // The files written go to their language servers first, as
        // opencode has an edit's errors from the server: quicker than the
        // build, and they're the files' own.
        if !cfg!(test) && lsp::Lsp::serves(written) {
            let Some((project, _)) = self.project.clone() else { return };
            self.lsp_runs += 1;
            let id = self.lsp_runs;
            let servers = Some((root.to_path_buf(), written.to_vec()));
            let (lsp, dir, written) = (self.lsp.clone(), root.to_path_buf(), written.to_vec());
            let command = "the language server".to_string();
            self.check = Some(Check { id, project, command, servers, root: dir.clone(), tests: false });
            self.spawn(move |_, tx| {
                let (asked, problems) = lsp.errors(&dir, &written);
                let _ = tx.send(AppEvent::Diagnostics(id, asked, problems));
            });
            return;
        }
        self.run_build_check(root, written);
    }

    /// Check that the project at `root` still builds after `written`
    /// changed, by its build command or each file's own.
    fn run_build_check(&mut self, root: &std::path::Path, written: &[String]) {
        if let Some(command) = files::check_command(root, code_kind(root), written) {
            self.run_check_command(root, command, false);
        }
    }

    /// The checks passed, or none applied, for the files written in
    /// `root`: the post-run skill runs the project's tests, if it has
    /// any, and then the reply's commands run.
    fn checks_passed(&mut self, root: &std::path::Path) {
        let tests = files::test_command(root, code_kind(root));
        if !tests.is_some_and(|command| self.run_check_command(root, command, true)) {
            self.run_commands();
        }
    }

    /// Run `command` in `root` as the check, the project's `tests` or its
    /// build, in a shell entry of its own; whether it runs, as it needs a
    /// project.
    fn run_check_command(&mut self, root: &std::path::Path, command: String, tests: bool) -> bool {
        let Some((project, _)) = self.project.clone() else { return false };
        let (id, report) = self.shell_entry(command.clone(), false);
        let root = root.to_path_buf();
        self.check = Some(Check { id, project, command: command.clone(), servers: None, root: root.clone(), tests });
        if !cfg!(test) {
            self.spawn(move |_, tx| {
                let (output, ended) = run_command(&command, Some(&root), false, report);
                let _ = tx.send(AppEvent::Check(id, output, ended.unwrap_or(Ended::Killed)));
            });
        }
        true
    }

    /// A check ended: passed, it's said; failed, the agent is asked to fix
    /// the errors, again and again until they are, or until a round fixes
    /// nothing.
    fn check_ended(&mut self, id: usize, output: String, ended: Ended) {
        self.shell_reported(id, &output, Some(ended));
        let Some(check) = self.check.take_if(|c| c.id == id && c.servers.is_none()) else { return };
        self.check_outcome(check, ended.code(), output);
    }

    /// The language servers have answered about the files written: their
    /// errors go to the agent to fix as a failed check's do; none, the
    /// build is checked.
    fn diagnostics_ended(&mut self, id: usize, servers: Vec<&'static str>, problems: Vec<lsp::Problem>) {
        let Some(mut check) = self.check.take_if(|c| c.id == id && c.servers.is_some()) else { return };
        let Some((root, written)) = check.servers.clone() else { return };
        if servers.is_empty() {
            // None would start: the build is the check.
            return self.run_build_check(&root, &written);
        }
        check.command = servers.join(", ");
        if problems.is_empty() {
            if self.project.as_ref().is_some_and(|(p, _)| *p == check.project) {
                let files = if written.len() == 1 { written[0].clone() } else { format!("{} files", written.len()) };
                self.entries.push(Entry::Notice(format!("{}: no errors in {}", check.command, files)));
                self.run_build_check(&root, &written);
                if self.check.is_none() {
                    self.checks_passed(&root);
                }
            }
            return;
        }
        let shown: Vec<String> = problems.iter().take(DIAGNOSTICS_SHOWN).map(|p| p.to_string()).collect();
        let more = problems.len().saturating_sub(DIAGNOSTICS_SHOWN);
        let mut output = shown.join("\n");
        if more > 0 {
            output.push_str(&format!("\n…and {more} more"));
        }
        self.entries.push(Entry::Error(format!("{} reports {} error(s):\n{}", check.command, problems.len(), output)));
        self.check_outcome(check, Some(1), output);
    }

    /// What a check that ended with `code` and `output` calls for: a
    /// build passed, the project's tests; they passed, the reply's
    /// commands; failed, a round of fixes, unless the rounds go in circles
    /// or have run out.
    fn check_outcome(&mut self, check: Check, code: Option<i32>, output: String) {
        // The project switched meanwhile: its errors aren't this one's.
        if self.project.as_ref().is_none_or(|(p, _)| *p != check.project) {
            self.commands = None;
            self.answer_ask(false, false);
            return;
        }
        // The failures seen are kept through a pass: tests that fail as
        // they did before a build was fixed go round in circles too.
        let outcome = match after_check(code, &output, self.fix_round, &self.failures) {
            AfterCheck::Fix(_) if check.tests && self.test_round >= TEST_ROUNDS => AfterCheck::OutOfRounds,
            outcome => outcome,
        };
        if let Some(task) = &mut self.task {
            task.check(&check.command, outcome == AfterCheck::Passed);
        }
        match outcome {
            AfterCheck::Passed => {
                let fixed = if self.fix_round > 0 { format!(" after {} fix(es)", self.fix_round) } else { String::new() };
                self.entries.push(Entry::Notice(format!("{} passed{}", check.command, fixed)));
                if check.tests {
                    self.run_commands();
                } else {
                    self.checks_passed(&check.root);
                }
            }
            AfterCheck::Fix(round) => {
                self.fix_round = round;
                if check.tests {
                    self.test_round += 1;
                }
                self.failures.push(output.clone());
                self.entries.push(Entry::Notice(format!("Asking the agent to fix it (round {}; esc stops)", round)));
                let shown = match check.tests {
                    true => format!("Fix the failing tests from `{}`", check.command),
                    false => format!("Fix the errors from `{}`", check.command),
                };
                let what = match check.servers {
                    Some(_) => format!("The language server ({}) reports these errors in the files after your change", check.command),
                    None if check.tests => format!("Your change builds, but I ran the tests with `{}` and they failed", check.command),
                    None => format!("I ran `{}` in the project after your change; it failed", check.command),
                };
                let message = format!(
                    "{what}:\n```\n{}\n```\nFix these errors in the project's files, as before: each file you \
                     change given again whole, every line of it, as a heredoc.",
                    head(&output, SHELL_KEPT)
                );
                self.send_turn(shown, message, Vec::new(), true);
            }
            outcome @ (AfterCheck::Stalled | AfterCheck::OutOfRounds) => {
                self.failures.clear();
                let how = if outcome == AfterCheck::Stalled { "fails with errors it gave before" } else { "still fails" };
                self.entries.push(Entry::Warning(format!(
                    "{} {} after {} fix(es); the errors are above",
                    check.command,
                    how,
                    self.fix_round
                )));
                // The tool calls among them are dropped with them: the
                // agent's next round would only build on broken files.
                self.tooling = None;
                if let Some((_, commands)) = self.commands.take() {
                    self.entries.push(Entry::Warning(format!(
                        "Not run, as the check failed: {}",
                        one_line(&commands)
                    )));
                }
            }
        }
        self.scroll_back = 0;
    }

    /// A reply's files `found` and `commands`, in `root`: written and
    /// checked, as a coding harness writes its edits, then the commands
    /// asked about.
    fn reply_done(
        &mut self,
        root: std::path::PathBuf,
        mut found: files::Extracted,
        mut whole: Vec<String>,
        commands: Vec<String>,
        cut_off: bool,
    ) {
        if cut_off {
            self.entries.push(Entry::Warning(
                "The reply stopped at the model's output limit, so it may be incomplete".to_string(),
            ));
        }
        // Cut off partway through a file, the reply leaves it as it is. One
        // there already is asked for again as edit blocks, as a failed edit
        // is: given whole, it would likely be cut off again. A new one can't
        // be given as edits, so it's only said.
        let (there, new): (Vec<String>, Vec<String>) = std::mem::take(&mut found.cut).into_iter().partition(|p| root.join(p).is_file());
        found.failed.extend(there.into_iter().map(|p| (p, files::CUT.to_string())));
        if !new.is_empty() {
            self.entries.push(Entry::Warning(format!(
                "Not written, as the reply stopped partway through: {}; ask again, for less at a time",
                new.join(", ")
            )));
        }
        // Asked to make something in an empty folder, a small model may say
        // what it made without giving the files: asked once more for them.
        // One calling tools may only be looking around first.
        let calling = self.tooling.as_ref().is_some_and(|t| !t.calls.is_empty());
        if found.files.is_empty() && found.failed.is_empty() && new.is_empty() && !calling && !self.files_asked && files::is_empty_folder(&root) {
            self.files_asked = true;
            return self.ask_for_files();
        }
        // An edited file is the file there with the edits made: all of it.
        whole.extend(found.edited);
        self.apply_reply(root, found.files, &whole, commands, found.failed);
    }

    /// Write a reply's files, check them, then ask about its commands.
    /// Edits that couldn't be made go back to the agent first, with the
    /// files as they are, as opencode hands a failed edit back to the model.
    fn apply_reply(
        &mut self,
        root: std::path::PathBuf,
        found: Vec<files::File>,
        whole: &[String],
        commands: Vec<String>,
        mut failed: Vec<(String, String)>,
    ) {
        // A file with a comment standing in for lines of it isn't written:
        // it's asked for again whole, as an edit that couldn't be made is.
        let (found, elided): (Vec<files::File>, Vec<files::File>) = found.into_iter().partition(|f| {
            std::fs::read_to_string(root.join(&f.path)).map_or(true, |old| !files::elides(&old, &f.content))
        });
        failed.extend(elided.into_iter().map(|f| (f.path, files::ELIDED.to_string())));
        let written = self.reply_files(&root, found, whole);
        let runs = !commands.is_empty();
        // The reply's commands run once its files are in and checked: a
        // fix round's reply has none of its own, so the first reply's wait.
        if runs {
            self.commands = Some((root.clone(), commands));
        }
        if !failed.is_empty() {
            for (path, why) in &failed {
                self.entries.push(Entry::Warning(format!("Not changed, {}: {}", path, files::plainly(why))));
            }
            if self.edit_round < EDIT_ROUNDS {
                self.edit_round += 1;
                return self.resend_edits(&root, &failed);
            }
            self.entries.push(Entry::Warning(format!(
                "The edits still don't apply after {} tries; ask again, or change the files by hand",
                EDIT_ROUNDS
            )));
        }
        // Source with no manifest won't build, nor can it be checked: the
        // manifest is asked for first, and the check runs on its reply.
        if !self.manifest_asked
            && let Some((manifest, lang)) = files::missing_manifest(&root, &written)
        {
            self.manifest_asked = true;
            return self.ask_for_manifest(manifest, lang, &written);
        }
        if !written.is_empty() {
            self.run_check(&root, &written);
            if self.check.is_none() {
                self.checks_passed(&root);
            }
            return;
        }
        // A fix that's a command to run may yet change them: said only of
        // one that's neither.
        if self.fix_round > 0 && !runs {
            self.entries.push(Entry::Warning("The fix changed no file, so the errors stand; see them above".to_string()));
        }
        self.run_commands();
    }

    /// Ask the agent for the `manifest` the `lang` files it `wrote` need.
    fn ask_for_manifest(&mut self, manifest: &str, lang: &str, wrote: &[String]) {
        self.entries.push(Entry::Notice(format!("No {manifest} came with that reply; asking the agent for it")));
        let layout = if manifest == "Cargo.toml" {
            " A program's code goes in `src/main.rs`: if you wrote it elsewhere, give it again whole at that path."
        } else {
            ""
        };
        let message = format!(
            "You wrote {}, but the folder has no `{manifest}`, so the {lang} project can't build. Give `{manifest}` \
             now, whole, in a fenced block marked `sh`: a line `cat > {manifest} <<'EOF'`, its complete contents with \
             every dependency the code uses, then `EOF` alone on its line.{layout}",
            wrote.iter().map(|p| format!("`{p}`")).collect::<Vec<_>>().join(", ")
        );
        self.send_turn(format!("Add {manifest}"), message, Vec::new(), true);
    }

    /// Ask the agent for the files its last reply described but didn't give;
    /// the folder is still empty.
    fn ask_for_files(&mut self) {
        self.entries.push(Entry::Notice("No files came with that reply; asking the agent for them".to_string()));
        let message = format!(
            "Your last reply gave no files, so nothing was written and the working folder is still empty. Give \
             every file it needs now, each whole in a fenced block marked `sh`: a line `cat > path/to/file <<'EOF'`, \
             the file's complete contents, then `EOF` alone on its line.\n\n{}",
            files::EMPTY_FOLDER
        );
        self.send_turn("Write the files".to_string(), message, Vec::new(), true);
    }

    /// The agent answered its tool results with nothing: asked once to go
    /// on, the reminder riding on the last result, as the agent drops the
    /// rounds after a user message; nothing again, it's said so.
    fn answer_after_tools(&mut self) {
        let Some(mut tooling) = self.tooling.take() else { return };
        let Some((project, _)) = self.project.clone() else { return };
        if tooling.nudged {
            self.entries.push(Entry::Warning(
                "The agent read the project but gave no answer again; try asking another way, or another model with /models"
                    .to_string(),
            ));
            return;
        }
        tooling.nudged = true;
        self.entries.push(Entry::Notice("The agent read the project but answered nothing; asking it to go on".to_string()));
        let mut nudge = ANSWER_AFTER_TOOLS.to_string();
        if tooling.sent.files_dir.is_some() {
            nudge = format!("{nudge}\n\n{}", files::EDIT_EXAMPLE);
        }
        let rounds = with_reminder(&tooling.rounds, &nudge);
        let sent = tooling.sent.clone();
        self.tooling = Some(tooling);
        self.start_turn(project, sent, Vec::new(), rounds);
    }

    /// Ask the agent again for the edits that `failed` in `root`, with
    /// each file as it is now.
    fn resend_edits(&mut self, root: &std::path::Path, failed: &[(String, String)]) {
        let mut paths: Vec<&str> = failed.iter().map(|(p, _)| p.as_str()).collect();
        paths.dedup();
        let reasons: Vec<String> = failed.iter().map(|(p, why)| format!("- {p}: {why}")).collect();
        let files: Vec<String> = paths
            .iter()
            .map(|p| match std::fs::read_to_string(root.join(p)) {
                Ok(text) => format!("`{p}` as it is now:\n````\n{}\n````", head(&text, EDIT_SHOWN)),
                Err(_) => format!("`{p}` isn't there."),
            })
            .collect();
        self.entries.push(Entry::Notice(format!("Asking the agent for those edits again (try {} of {})", self.edit_round, EDIT_ROUNDS)));
        let message = format!(
            "These changes from your last reply couldn't be made, so those files weren't changed:\n{}\n\n{}\n\nGive \
             just those changes again as edit blocks, their SEARCH lines copied exactly from the files as they are \
             now, above, with a line or two around them so each is found once. Don't repeat the changes that were \
             made.\n\n{}",
            reasons.join("\n"),
            files.join("\n\n"),
            files::EDIT_EXAMPLE
        );
        self.send_turn(format!("Redo the edits to {}", paths.join(", ")), message, Vec::new(), true);
    }

    /// The last reply's shell commands, checked, are shown and asked
    /// about, as opencode asks before a tool runs; allowed for the session
    /// already, they run at once.
    fn run_commands(&mut self) {
        // None waiting, the reply's tool calls that needed none may go on.
        let Some((root, commands)) = self.commands.take() else { return self.tool_round_done() };
        if self.always_run {
            for _ in &commands {
                crate::telemetry::tool_decision(chat::TOOL_NAME, true, "config");
            }
            return self.run_allowed(root, commands);
        }
        // An earlier question still open is answered by this one.
        self.entries.retain(|e| !matches!(e, Entry::Ask(..)));
        self.entries.push(Entry::Ask(root.clone(), commands.clone()));
        self.ask = Some((root, commands));
        self.scroll_back = 0;
    }

    /// The commands asked about, answered: `run` runs them, else they're
    /// skipped and said so; `always` keeps running them for the session.
    fn answer_ask(&mut self, run: bool, always: bool) {
        let Some((root, commands)) = self.ask.take() else { return };
        self.entries.retain(|e| !matches!(e, Entry::Ask(..)));
        let source = match (run, always) {
            (false, _) => "user_reject",
            (true, true) => "user_permanent",
            (true, false) => "user_temporary",
        };
        for _ in &commands {
            crate::telemetry::tool_decision(chat::TOOL_NAME, run, source);
        }
        if !run {
            self.entries.push(Entry::Notice(format!("Skipped: {}", one_line(&commands))));
            self.scroll_back = 0;
            // A tool call skipped is answered so: the agent hears it wasn't
            // run and goes on without it, as it can't go on with no result.
            if let Some(tooling) = &mut self.tooling {
                tooling.resolve(&commands, TOOL_DECLINED);
            }
            return self.tool_round_done();
        }
        if always {
            self.always_run = true;
            self.entries.push(Entry::Notice("Auto-approve on: a reply's commands run without asking (tab turns it off)".to_string()));
        }
        self.run_allowed(root, commands);
    }

    /// The commands of `commands` fit to run: one with a placeholder to
    /// fill in, as `<your-username>`, is left out and said so, as it
    /// would only fail, or do the wrong thing.
    fn runnable(&mut self, commands: Vec<String>) -> Vec<String> {
        let mut fit = Vec::new();
        for command in commands {
            let holes = files::placeholders(&command);
            if holes.is_empty() {
                fit.push(command);
            } else {
                self.entries.push(Entry::Warning(format!(
                    "Not run, as it has {} to fill in: {}",
                    if holes.len() == 1 { "a placeholder" } else { "placeholders" },
                    holes.join(", ")
                )));
            }
        }
        fit
    }

    /// Run `commands` in `root`, each block as one script, one after the
    /// other, shown like a `!` command; one ending in `&` is left running
    /// in the background and the next starts. What they print goes to the
    /// agent with the next prompt, so it can go on from there.
    fn run_allowed(&mut self, root: std::path::PathBuf, commands: Vec<String>) {
        let Some((project, _)) = self.project.clone() else { return };
        let mut runs = Vec::new();
        let asked = commands.clone();
        let commands = self.runnable(commands);
        // Said before they start, so it's plain what the answer set going.
        if !commands.is_empty() {
            let how = if self.always_run { "Auto-approved: running" } else { "Running" };
            self.entries.push(Entry::Notice(format!("{} {} in {}", how, count_commands(&commands), shown_folder(&root))));
        }
        for command in commands {
            let (shown, background) = detached(&co_authored(&command));
            let (id, report) = self.shell_entry(shown.clone(), background);
            if let Some(call) = self.tooling.as_mut().and_then(|t| t.waiting(&command)) {
                call.run = Some(id);
            }
            runs.push((id, shown, background, report));
        }
        // A call whose command was left out, for a placeholder in it.
        if let Some(tooling) = &mut self.tooling {
            tooling.resolve(&asked, "Not run: the command has a placeholder to fill in, such as <name>.");
        }
        self.tool_round_done();
        if cfg!(test) {
            return;
        }
        self.spawn(move |_, tx| {
            let mut runs = runs.into_iter();
            while let Some((id, command, background, report)) = runs.next() {
                let (output, ended) = run_command(&command, Some(&root), background, report);
                let _ = tx.send(AppEvent::Ran(id, project.clone(), output, ended));
                // The rest would build on what this one didn't do, or on
                // what the user cut short; they're listed as running from
                // the start, so they go, or they'd wait there forever.
                if ended.is_some_and(|e| e.failed() || e == Ended::Stopped) {
                    let _ = tx.send(AppEvent::Unrun(runs.map(|(id, ..)| id).collect()));
                    break;
                }
            }
        });
    }

    /// Runs `ids` that never started, as one before them failed or was
    /// stopped: off the running list, and their entries out of the chat,
    /// with a note of what wasn't run.
    fn unrun(&mut self, ids: &[usize]) {
        if ids.is_empty() {
            return;
        }
        if let Some(tooling) = &mut self.tooling {
            for call in tooling.calls.iter_mut().filter(|c| c.run.is_some_and(|r| ids.contains(&r)) && c.result.is_none()) {
                call.result = Some("Not run, as the command before it failed or was stopped.".to_string());
            }
        }
        let commands: Vec<String> = ids.iter().filter_map(|id| self.shell_of(*id).map(|s| s.command.clone())).collect();
        self.jobs.retain(|j| !ids.contains(&j.id));
        if let Overlay::Jobs { selected } = &mut self.overlay {
            match self.jobs.len() {
                0 => self.overlay = Overlay::None,
                n => *selected = (*selected).min(n - 1),
            }
        }
        self.entries.retain(|e| !matches!(e, Entry::Shell(s) if ids.contains(&s.id)));
        if !commands.is_empty() {
            self.entries.push(Entry::Notice(format!("Not run: {}", one_line(&commands))));
        }
        self.tool_round_done();
    }

    /// A reply's script ended. Failed, the agent is asked to put it right,
    /// with other commands or with files, for a few rounds only. Done, it
    /// isn't asked anything: what was printed rides with the next prompt.
    fn ran(&mut self, id: usize, project: String, output: String, ended: Option<Ended>) {
        if let Some(ended) = ended
            && let Some(job) = self.jobs.iter().find(|j| j.id == id)
        {
            let error = (ended.failed() || ended == Ended::Stopped).then(|| ended.describe());
            crate::telemetry::tool_result(chat::TOOL_NAME, error.as_deref(), job.started.elapsed());
            // The agent's commits carry docent's trailer (see co_authored).
            if error.is_none()
                && let Some(shell) = self.shell_of(id)
            {
                crate::telemetry::commits(shell.command.matches(CO_AUTHOR).count());
            }
        }
        if let Some(ended) = ended
            && let Some(command) = self.shell_of(id).map(|s| s.command.clone())
            && let Some(task) = &mut self.task
        {
            task.command(&command, ended.code(), &strip_ansi(&output));
        }
        if self.tooling.as_ref().is_some_and(|t| t.calls.iter().any(|c| c.run == Some(id))) {
            return self.tool_ran(id, project, output, ended);
        }
        let Some(context) = self.shell_reported(id, &output, ended) else { return };
        let command = self.shell_mut(id).map(|s| s.command.clone()).unwrap_or_default();
        self.shell_context.push(context);
        let failed = ended.is_some_and(Ended::failed);
        // Stopped by the user, the rest is theirs to say.
        if ended == Some(Ended::Stopped)
            || !failed
            || self.turn.is_some()
            || self.project.as_ref().is_none_or(|(p, _)| *p != project)
        {
            return;
        }
        if self.command_round >= COMMAND_ROUNDS {
            if failed {
                self.entries.push(Entry::Warning(format!(
                    "Still failing after {} round(s); the output is above, and goes to the agent with your next prompt",
                    self.command_round
                )));
            }
            return;
        }
        self.command_round += 1;
        let ran = std::mem::take(&mut self.shell_context).join("\n\n");
        self.entries.push(Entry::Notice(format!("Asking the agent to fix it (round {}; esc stops)", self.command_round)));
        let shown = format!("Fix the failed command: {}", command.lines().next().unwrap_or_default());
        let message = format!(
            "{}\n\nThat was a command you gave me, run in the project folder, and it failed. Put it right: give \
             the commands to run instead, in a fenced `sh` block, or the files to change, whole, as before. \
             Don't repeat a command that already did its part.",
            ran
        );
        self.send_turn(shown, message, Vec::new(), true);
    }

    /// Tool call run `id` ended: its result is kept for the agent, and once
    /// the reply's calls all have theirs, the turn goes on. Stopped by the
    /// user, the rounds stop too, and what it printed rides with the next
    /// prompt, as the rest is theirs to say.
    fn tool_ran(&mut self, id: usize, project: String, output: String, ended: Option<Ended>) {
        let context = self.shell_reported(id, &output, ended);
        let elsewhere = self.project.as_ref().is_none_or(|(p, _)| *p != project);
        if ended == Some(Ended::Stopped) || elsewhere {
            self.tooling = None;
            if !elsewhere {
                self.shell_context.extend(context);
            }
            return;
        }
        let Some(tooling) = &mut self.tooling else { return };
        let Some(call) = tooling.calls.iter_mut().find(|c| c.run == Some(id)) else { return };
        call.result = Some(tool_output(&output, ended));
        call.context = context;
        let command = call.command.clone().unwrap_or_default();
        if ended.is_some_and(Ended::failed) {
            // The same command failing again won't do better a third time.
            if tooling.failed.as_deref() == Some(command.as_str()) {
                tooling.stop = Some(format!(
                    "`{}` failed again, so the agent isn't asked to go on; its output is above, and goes with your next prompt",
                    command.lines().next().unwrap_or_default()
                ));
            }
            tooling.failed = Some(command);
        } else {
            tooling.failed = None;
        }
        self.tool_round_done();
    }

    /// The last reply's tool calls, once each has its result and nothing
    /// else is going on (its files' check, a question about its commands,
    /// another turn), go back to the agent in a turn of their own, which
    /// carries on the same request. That's not done when a command failed
    /// twice running: then the results
    /// ride with the next prompt instead, as a `!command`'s do.
    fn tool_round_done(&mut self) {
        let ready = self.tooling.as_ref().is_some_and(|t| !t.calls.is_empty() && t.calls.iter().all(|c| c.result.is_some()));
        if !ready || self.turn.is_some() || self.check.is_some() || self.ask.is_some() || self.commands.is_some() {
            return;
        }
        let Some(mut tooling) = self.tooling.take() else { return };
        let Some((project, _)) = self.project.clone() else { return };
        let calls = std::mem::take(&mut tooling.calls);
        if let Some(why) = tooling.stop.take() {
            self.entries.push(Entry::Warning(why));
            self.shell_context.extend(calls.into_iter().filter_map(|c| c.context));
            self.scroll_back = 0;
            return;
        }
        for call in calls {
            tooling.rounds.push(serde_json::json!({
                "role": "tool",
                "tool_call_id": call.id,
                "content": call.result.unwrap_or_default(),
            }));
        }
        let (sent, rounds) = (tooling.sent.clone(), tooling.rounds.clone());
        // What the calls opened goes up with the round, and stays attached.
        let opened = std::mem::take(&mut tooling.attach);
        self.tooling = Some(tooling);
        self.start_turn(project, sent, opened, rounds);
    }

    fn stop_turn(&mut self) {
        if self.turn.is_some() || self.pre_run.is_some() {
            self.outcome = Outcome::Interrupted;
        }
        self.commands = None;
        self.tooling = None;
        self.task = None;
        if self.pre_run.take().is_some() {
            self.entries.push(Entry::Notice("Stopped reading the API; the prompt wasn't sent".to_string()));
        }
        if let Some(turn) = self.turn.take() {
            turn.task.abort();
            if let Some(Entry::Reply(reply)) = self.entries.get_mut(turn.entry) {
                reply.ended = Some("Interrupted".to_string());
            }
        }
    }

    // ----- events ------------------------------------------------------------

    fn apply(&mut self, event: AppEvent) {
        match event {
            AppEvent::Setup(StepEvent::Warn(text)) => self.entries.push(Entry::Warning(text)),
            AppEvent::Setup(event) => {
                // A step that did real work stays in the conversation as a
                // notice, like any other, e.g. `■ Downloaded embeddings
                // (417 MB)`. Starting the agent, loading the model and the
                // like only show while they run: the card says where they
                // ended up.
                let finished = match event {
                    StepEvent::Done(i) => self.setup.steps.get(i).is_some_and(|s| s.state != State::Done).then_some(i),
                    _ => None,
                };
                self.setup.apply(event);
                if let Some(i) = finished.filter(|&i| step_worth_noting(&self.setup.steps[i])) {
                    let text = step_notice(&self.setup.steps[i]);
                    self.entries.retain(|e| !matches!(e, Entry::Setup));
                    self.entries.push(Entry::Notice(text));
                }
                // The step it's at shows below the finished ones, from the first.
                if !self.setup.steps.is_empty() && !self.entries.iter().any(|e| matches!(e, Entry::Setup)) {
                    self.entries.push(Entry::Setup);
                }
            }
            AppEvent::SetupDone(Ok(())) => {
                self.setup.finish();
                self.entries.retain(|e| !matches!(e, Entry::Setup));
                // Timed only after work worth noting, a first install's
                // downloads say; an everyday start just shows the card.
                if let Some(took) = self.setup.took.filter(|_| self.setup.steps.iter().any(step_worth_noting)) {
                    self.entries.push(Entry::Notice(format!("Setup complete in {}", format_duration(took))));
                }
                self.phase = Phase::Connecting;
                self.load_projects();
                self.load_usage();
                self.check_update();
                if let Some(tip) = home_tip().filter(|_| !cfg!(test)) {
                    self.entries.push(Entry::Warning(tip));
                }
            }
            AppEvent::SetupDone(Err(e)) => self.setup.failure = Some(e),
            AppEvent::Projects(result) => self.projects_loaded(result),
            AppEvent::Workspaces(result) => self.workspaces_loaded(result),
            AppEvent::SwitchProject(project) => self.switch_project((project.id, project.name)),
            AppEvent::Models(result) => {
                if let Ok(list) = &result {
                    self.window = list.iter().filter(|m| m.enabled).filter_map(|m| m.context).max();
                    self.model_labels.extend(
                        list.iter().filter(|m| !m.display_name.is_empty()).map(|m| (m.name.clone(), m.display_name.clone())),
                    );
                    self.enabled_models = Some(list.iter().filter(|m| m.enabled).map(|m| m.label().to_string()).collect());
                    if !std::mem::replace(&mut self.models_checked, true)
                        && let Some(nudge) = model_nudge(list)
                    {
                        // Only said: the user opens /models and picks.
                        self.entries.push(Entry::Warning(nudge));
                    }
                }
                if let Overlay::Models { rows, selected } = &mut self.overlay {
                    let result = result.map(panel_models);
                    if let Ok(list) = &result {
                        *selected = (*selected).min(list.len().saturating_sub(1));
                    }
                    *rows = Some(result);
                }
            }
            AppEvent::Mcp(result) => {
                // The card counts them too.
                if let Ok(list) = &result {
                    self.connections = Some(connection_counts(list));
                }
                if let Overlay::Mcp { rows, selected } = &mut self.overlay {
                    if let Ok(list) = &result {
                        *selected = (*selected).min(list.len().saturating_sub(1));
                    }
                    *rows = Some(result);
                }
            }
            AppEvent::Chat(event) => self.chat_event(event),
            AppEvent::TurnDone(result) => {
                let Some(turn) = self.turn.take() else { return };
                    // A turn can add a skill ("save this as a skill"); read the
                // list again so `/` hints it without reopening the project.
                self.load_skills();
                // A reply to tool results with nothing in it: no text, no
                // calls. The server ends such a turn with a bare `stop`, so
                // it would just finish, the request left undone.
                let mut said_nothing = false;
                    if let Some(Entry::Reply(reply)) = self.entries.get_mut(turn.entry) {
                    match result {
                        Ok(stats) => {
                            crate::telemetry::active(stats.elapsed);
                            self.task_tokens += stats.tokens;
                            reply.stats = Some(stats);
                            if let Some(task) = &mut self.task {
                                task.reply(&prose_of(&reply.text));
                            }
                            said_nothing = turn.calls.is_empty()
                                && reply.text.trim().is_empty()
                                && self.tooling.as_ref().is_some_and(|t| !t.rounds.is_empty());
                            if said_nothing {
                                // Asked again below, once the reply's let go.
                            } else if let Some(root) = turn.files_dir {
                                if reply.root.is_none() {
                                    reply.root = Some(root.clone());
                                }
                                // The files as they were before the reply,
                                // some of its own being written already.
                                let found = files::extract_with(&reply.text, !stats.cut_off, |p| reply.old(p));
                                let mut commands = files::commands(&reply.text);
                                // A reply that called tools runs those: its
                                // fenced commands, if any, only illustrate.
                                if !turn.calls.is_empty() {
                                    let text = reply.text.clone();
                                    commands = Vec::new();
                                    if let Some(tooling) = &mut self.tooling {
                                        let (asked, shown) = tooling.called(&text, turn.calls);
                                        commands = asked;
                                        reply.text.push_str(&shown);
                                    }
                                }
                                self.early = reply
                                    .written
                                    .iter()
                                    .map(|path| Early {
                                        path: path.clone(),
                                        old: reply.old(path),
                                        new: found.files.iter().find(|f| f.path == *path).map_or(String::new(), |f| f.content.clone()),
                                    })
                                    .collect();
                                // The post-run skill: what the reply gave to
                                // remember is kept for the next sessions.
                                let remembered = files::remembered(&reply.text);
                                match files::remember(&root, &remembered) {
                                    Ok(added) if added.is_empty() => {}
                                    Ok(added) => self.entries.push(Entry::Notice(format!("Remembered: {}", added.join("; ")))),
                                    Err(e) => self.entries.push(Entry::Error(format!("Couldn't save to memory: {}", e))),
                                }
                                self.reply_done(root, found, turn.whole, commands, stats.cut_off);
                                self.tool_round_done();
                            } else if !turn.calls.is_empty()
                                && let Some(tooling) = &mut self.tooling
                                && let Some(cwd) = tooling.sent.cwd.clone()
                            {
                                // A turn that makes no files still runs its
                                // tool calls, in its working directory.
                                let text = reply.text.clone();
                                let (commands, shown) = tooling.called(&text, turn.calls);
                                reply.text.push_str(&shown);
                                if !commands.is_empty() {
                                    self.commands = Some((cwd, commands));
                                }
                                self.run_commands();
                            } else if !turn.calls.is_empty()
                                && let Some(tooling) = &mut self.tooling
                            {
                                // No working directory: no tool of
                                // Docent's was offered, and a command the
                                // model calls anyway has nowhere to run.
                                let text = reply.text.clone();
                                let (commands, shown) = tooling.called(&text, turn.calls);
                                tooling.resolve(&commands, "Not run: this turn has no working folder; only `web_search` and `web_fetch` are available.");
                                reply.text.push_str(&shown);
                                self.tool_round_done();
                            }
                        }
                        Err(e) => {
                            reply.ended = Some(e);
                            // Failed, the task didn't finish: it ends on
                            // the error, as a stopped one does.
                            self.task = None;
                            self.outcome = Outcome::Failed;
                        }
                    }
                }
                if said_nothing {
                    self.answer_after_tools();
                }
                self.load_usage();
            }
            AppEvent::Download(id, StepEvent::Warn(text)) => {
                let model = self.model_label(&self.downloads[id].model);
                self.entries.push(Entry::Warning(format!("{}: {}", model, text)));
            }
            AppEvent::Download(id, event) => {
                if let StepEvent::Fail(_, message) = &event {
                    let download = &mut self.downloads[id];
                    self.entries.push(if download.cancelling {
                        Entry::Notice(message.clone())
                    } else {
                        Entry::Error(message.clone())
                    });
                    download.finished = true;
                    self.load_models();
                }
                self.downloads[id].list.apply(event);
            }
            AppEvent::DownloadDone(id) => {
                self.downloads[id].list.finish();
                self.downloads[id].finished = true;
                self.load_models();
            }
            AppEvent::Password(ask) => {
                if self.passwords.is_empty() {
                    self.stashed = Some((std::mem::take(&mut self.input), self.cursor));
                    self.cursor = 0;
                }
                self.passwords.push_back(ask);
                // At the prompt, in view: a panel open closes.
                self.overlay = Overlay::None;
                self.scroll_back = 0;
            }
            AppEvent::Notice(text) => self.entries.push(Entry::Notice(text)),
            AppEvent::Warning(text) => self.entries.push(Entry::Warning(text)),
            AppEvent::Status(rows) => {
                if let Overlay::Status(shown) = &mut self.overlay {
                    *shown = Some(rows);
                }
            }
            AppEvent::Error(text) => self.entries.push(Entry::Error(text)),
            AppEvent::Check(id, output, code) => self.check_ended(id, output, code),
            AppEvent::Diagnostics(id, servers, problems) => self.diagnostics_ended(id, servers, problems),
            AppEvent::PreRun(done) => self.pre_run_done(*done),
            AppEvent::Ran(id, project, output, code) => self.ran(id, project, output, code),
            AppEvent::Uploaded(ids) => {
                if let Some(tooling) = &mut self.tooling {
                    tooling.sent.attachments = ids;
                }
            }
            AppEvent::Unrun(ids) => self.unrun(&ids),
            AppEvent::Started(id, pid) => {
                if let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) {
                    job.pid = Some(pid);
                }
            }
            AppEvent::Printed(id, output) => {
                if let Some(shell) = self.shell_mut(id).filter(|s| s.ended.is_none()) {
                    shell.output = output;
                }
            }
            // Gone with a /clear, there's nothing to show or keep.
            AppEvent::Shell(id, output, ended) => {
                if let Some(context) = self.shell_reported(id, &output, ended) {
                    self.shell_context.push(context);
                }
            }
            AppEvent::Usage(usage) => self.search = usage,
            AppEvent::Update(version) => self.update = Some(version),
            AppEvent::Credits(credits) => {
                self.credits = credits;
                if let Overlay::Usage { loading, .. } = &mut self.overlay {
                    *loading = false;
                }
            }
            AppEvent::Account(account) => self.account = Some(account),
            AppEvent::Connections(project, servers) => {
                if self.project.as_ref().is_some_and(|(id, _)| *id == project) {
                    self.connections = Some(connection_counts(&servers));
                }
            }
            AppEvent::SkillsPushed => self.load_skills(),
            AppEvent::Agent(project, state) => {
                self.agent_asked = Some(Instant::now());
                // Asked before a switch: ask again, for this one.
                if project.as_deref() != self.project.as_ref().map(|(id, _)| id.as_str()) {
                    self.agent_asked = Some(Instant::now() - AGENT_EVERY);
                    return;
                }
                let down = || crate::AgentState { state: "not responding".to_string(), memory: None, documents: 0, pending: 0 };
                let state = state.unwrap_or_else(down);
                self.agent = Some(state);
            }
            // Only for the project still chatted in.
            AppEvent::Skills(project, skills) => {
                if self.project.as_ref().is_some_and(|(id, _)| *id == project) {
                    self.skills = skills;
                }
            }
        }
    }

    /// Pick the project: the one asked for, else the folder's (one made for
    /// a folder never linked), else at home the system one, general_chat.
    /// Once chatting, the list is for `/project` instead.
    fn projects_loaded(&mut self, result: Result<Vec<serde_json::Value>, String>) {
        if !matches!(self.phase, Phase::Connecting) {
            return self.project_list_loaded(result);
        }
        let projects = match result {
            Ok(projects) => projects,
            Err(e) => {
                self.entries.push(Entry::Error(e));
                return;
            }
        };
        let field = |p: &serde_json::Value, k: &str| p[k].as_str().unwrap_or_default().to_string();
        // Without one asked for, the project the folder is linked to.
        let link = folder_root()
            .filter(|root| docent::refusal(root).is_none())
            .and_then(|root| docent::linked(&root));
        let linked = link
            .as_ref()
            .map(|l| l.project.clone())
            .filter(|id| projects.iter().any(|p| field(p, "id") == *id));
        // A folder never linked, or linked to a project the agent no longer
        // has, opened without a project asked for, gets a project of its
        // own, named after it: never the one the last folder left current.
        if self.wanted_project.is_none()
            && linked.is_none()
            && let Some(root) = folder_root().filter(|root| docent::refusal(root).is_none())
            && let Some(folder) = root.file_name().map(|name| name.to_string_lossy().into_owned())
        {
            self.phase = Phase::Ready;
            return self.adopt_folder(root, folder, &projects);
        }
        let chosen = match self.wanted_project.as_ref().or(linked.as_ref()) {
            Some(id) => projects
                .iter()
                .find(|p| field(p, "id") == *id)
                .map(|p| (field(p, "id"), field(p, "name")))
                .or_else(|| Some((id.clone(), id.clone()))),
            // Only home (or above) gets here, as any other folder has a
            // project of its own.
            None => home_project(&projects).map(|p| (field(p, "id"), field(p, "name"))),
        };
        self.phase = Phase::Ready;
        self.open_project(chosen);
    }

    /// `self.session` is under way in the current project. A session counts
    /// only once it has one, as setup may still replace the startup id.
    fn session_began(&mut self) {
        crate::telemetry::session_started(&self.session);
        crate::herdr::session(&self.session);
        // The new session's first event says what docent is doing, and
        // how the last session's prompt ended isn't part of it.
        self.reported = None;
        self.outcome = Outcome::Ready;
        self.begun = true;
    }

    /// Chat in `chosen`, the project found for the folder the chat opened
    /// in.
    fn open_project(&mut self, chosen: Option<(String, String)>) {
        match chosen {
            Some(project) => {
                self.project = Some(project);
                self.session_began();
                // Its folder's skills go to it, wherever the folder is.
                self.follow_project();
                // Read now, so a project with no model enabled says so at once.
                self.load_models();
                self.load_skills();
                self.load_connections();
                self.load_account();
                self.greet();
                if let Some(prompt) = self.pending_prompt.take() {
                    let making = self.making(&prompt);
                    self.send_turn(prompt.clone(), prompt, Vec::new(), making);
                }
            }
            None => self.entries.push(Entry::Error("No projects found; create one with /project new <name>".to_string())),
        }
    }

    /// What happened last, said once the first project opens: a session
    /// resumed gets where it left off, what was asked in it and its last
    /// exchange; a fresh one, what the project's last session was about.
    fn greet(&mut self) {
        if std::mem::replace(&mut self.greeted, true) {
            return;
        }
        let now = std::time::SystemTime::now();
        if self.resuming {
            let Some(history) = crate::sessions::history(&self.session) else {
                if crate::is_local() {
                    self.entries.push(Entry::Warning(format!(
                        "No earlier messages found for session {}; it starts from here",
                        self.session
                    )));
                }
                return;
            };
            let prompts = history.prompts();
            let project = self.project.as_ref().map(|(_, name)| format!(" in {}", name)).unwrap_or_default();
            self.entries.push(Entry::Notice(format!(
                "Welcome back: resuming your session from {}{} · {}",
                crate::sessions::ago(history.modified, now),
                project,
                messages(history.messages.len())
            )));
            if let Some(asked) = asked_line(&prompts) {
                self.entries.push(Entry::Notice(asked));
            }
            // The last exchange, as it was: the prompt, if the last message
            // the user sent was theirs, and the reply that ended it.
            let last_user = history.messages.iter().rev().find(|m| m.user);
            if let Some(prompt) = last_user.and_then(|m| crate::sessions::own_prompt(&m.content)) {
                self.entries.push(Entry::User(prompt));
            }
            if let Some(reply) = history.last_reply() {
                self.entries.push(Entry::Reply(Reply { text: reply.to_string(), ..Default::default() }));
            }
            self.entries.push(Entry::Notice("Pick up where it left off: the agent has the whole conversation".to_string()));
            return;
        }
        let Some((id, _)) = self.project.as_ref() else { return };
        let Some((last, _)) = crate::sessions::latest_in(id, &self.session) else { return };
        let Some(history) = crate::sessions::history(&last) else { return };
        let modified = history.modified;
        // Only one still fresh: a week on, it's not "last time" any more.
        if now.duration_since(modified).is_ok_and(|d| d > Duration::from_secs(7 * 86400)) {
            return;
        }
        let Some(prompt) = history.prompts().pop() else { return };
        self.entries.push(Entry::Notice(format!(
            "Last time here ({}, {}): {}",
            crate::sessions::ago(modified, now),
            messages(history.messages.len()),
            quoted(&prompt)
        )));
    }

    /// Give `root`, a folder never linked, a project of its own: one named
    /// after it that has no folder yet, else a new one. The chat switches
    /// to it, and the folder is linked to it but not synced: nothing is
    /// pushed but its skills.
    fn adopt_folder(&mut self, root: std::path::PathBuf, folder: String, projects: &[serde_json::Value]) {
        let field = |p: &serde_json::Value, k: &str| p[k].as_str().unwrap_or_default().to_string();
        let taken: Vec<(String, String)> = projects.iter().map(|p| (field(p, "id"), field(p, "name"))).collect();
        // Another client's project of that name is never taken over: the
        // new one is numbered past it.
        let theirs: Vec<String> = projects.iter().filter(|p| !crate::is_docents(p)).map(|p| field(p, "id")).collect();
        let (name, existing) = adopted(&folder, &taken, |id| theirs.iter().any(|t| t == id) || docent::folder(id).is_some());
        self.entries.push(Entry::Notice(match &existing {
            Some(_) => format!("Linking {} to project {}", root.display(), name),
            None => format!("Creating project {} for {}", name, root.display()),
        }));
        if cfg!(test) {
            return;
        }
        self.spawn(move |client, tx| {
            let project = match existing {
                Some(id) => Ok((id, name)),
                None => crate::try_create_project(&client, &name, None).map(|p| {
                    let p = Project::from_json(&p);
                    (p.id, p.name)
                }),
            };
            let (id, name) = match project {
                Ok(project) => project,
                Err(e) => return drop(tx.send(AppEvent::Error(e))),
            };
            // Linked first, so the folder keeps its project and its skills
            // go to it on the switch. No documents are pushed: the agent
            // reads the folder itself with `explore`.
            if let Err(e) = docent::link(&root, &id) {
                return drop(tx.send(AppEvent::Error(e)));
            }
            let project = Project { id, name, description: String::new(), system: false };
            let _ = tx.send(AppEvent::SwitchProject(project));
        });
    }

    /// Fill the `/project` panel: on opening, the current project selected;
    /// a reload (after a delete, or ctrl+r) keeps the selection where it was.
    fn project_list_loaded(&mut self, result: Result<Vec<serde_json::Value>, String>) {
        let Overlay::Projects { rows, selected, deleting } = &mut self.overlay else { return };
        *deleting = false;
        let list: Vec<Project> = match result {
            Ok(projects) => projects.iter().filter(|p| crate::is_docents(p)).map(Project::from_json).collect(),
            Err(e) => return *rows = Some(Err(e)),
        };
        let current = self.project.as_ref().map(|(id, _)| id.clone());
        *selected = match rows {
            None => list.iter().position(|p| Some(&p.id) == current.as_ref()).unwrap_or(0),
            // The two rows after the list, "+ New project" and "+ Import
            // project", stay chosen as the list shrinks.
            Some(Ok(old)) if *selected >= old.len() => list.len() + (*selected - old.len()).min(1),
            Some(_) => (*selected).min(list.len() + 1),
        };
        *rows = Some(Ok(list));
    }

    /// Chat in `project` from now on, in a new session: the conversation so
    /// far belongs to the old one, so it's cleared as `/clear` does. The
    /// agent is told too, so it stays the current project after a restart.
    fn switch_project(&mut self, project: (String, String)) {
        if self.project.as_ref().is_some_and(|(id, _)| *id == project.0) {
            return self.entries.push(Entry::Notice(format!("Already in project {}", project.1)));
        }
        self.stop_turn();
        self.entries.clear();
        self.attachments.clear();
        self.session = chat::new_session_id();
        self.scroll_back = 0;
        self.window = None;
        self.enabled_models = None;
        self.models_checked = false;
        self.skills.clear();
        self.connections = None;
        // What the last project's documents were doing isn't this one's.
        self.agent = None;
        if self.agent_asked.is_some() {
            self.agent_asked = Some(Instant::now() - AGENT_EVERY);
        }
        self.entries.push(Entry::Notice(format!("Switched to project {}", project.1)));
        let id = project.0.clone();
        self.project = Some(project);
        self.session_began();
        self.follow_project();
        self.load_models();
        self.load_skills();
        self.load_connections();
        // A prompt given on the command line waits for the project opened
        // for the folder.
        if let Some(prompt) = self.pending_prompt.take() {
            let making = self.making(&prompt);
            self.send_turn(prompt.clone(), prompt, Vec::new(), making);
        }
        if cfg!(test) {
            return;
        }
        self.spawn(move |client, tx| {
            if let Err(e) = crate::set_current_project(&client, &id) {
                let _ = tx.send(AppEvent::Error(e));
            }
        });
    }

    fn chat_event(&mut self, event: ChatEvent) {
        // The model's summary of the task, kept for when it settles.
        if let ChatEvent::Summary(summary) = &event {
            if let Some(task) = self.task.as_mut() {
                task.summarized(summary);
            }
            return;
        }
        // A step the server has finished is no longer what it's on.
        if let ChatEvent::Status { step, done, .. } = &event
            && self.turn.is_some()
        {
            if !done {
                self.step = Some(step.clone());
            } else if self.step.as_ref() == Some(step) {
                self.step = None;
            }
        }
        let Some(turn) = self.turn.as_mut() else { return };
        let Some(Entry::Reply(reply)) = self.entries.get_mut(turn.entry) else { return };
        match event {
            ChatEvent::Content(content) => {
                turn.tokens += 1;
                let mut before = reply.text.len();
                // A call the model wrote in its own markup never reaches
                // here: the server sends every model's calls as
                // `tool_calls`. An edit block a model wrote as one does,
                // as no tool takes it, and becomes the block it means.
                // Only what just came is looked at, with a little before
                // it for a tag split between chunks: the whole reply on
                // every chunk stalls the terminal on a long one.
                reply.text.push_str(&content);
                let tail = floor_boundary(&reply.text, before.saturating_sub(MARKUP_TAIL));
                let tail = reply.text[..tail].rfind('\n').map_or(0, |i| i + 1);
                if content.contains('\n') && files::has_edit_call_markup(&reply.text[tail..]) {
                    reply.text = files::edit_calls_as_blocks(&reply.text);
                    // Lines from `tail` on may have changed; look at them
                    // all for a block they end.
                    before = before.min(tail);
                }
                // A file's written once its block is done, not when the
                // reply is; looked for only when a line just ended that
                // may end one.
                let from = floor_boundary(&reply.text, before.min(reply.text.len()));
                let start = reply.text[..from].rfind('\n').map_or(0, |i| i + 1);
                let ended = reply.text[start..].rfind('\n').map(|i| &reply.text[start..start + i]);
                if ended.is_some_and(|lines| lines.lines().any(files::may_close_block))
                    && let Some(root) = &turn.files_dir
                {
                    reply.write_done(root);
                }
            }
            ChatEvent::Citations(list) => {
                reply.citations = chat::references(&list, self.project.as_ref().map(|(id, _)| id.as_str()));
            }
            ChatEvent::Status { step, message, .. } => {
                if step == "model"
                    && let Some(name) = chat::selected_model(&message)
                {
                    // Fields, not model_label(): turn and reply hold self.
                    reply.model = Some(self.model_labels.get(&name).cloned().unwrap_or(name));
                }
                if step == "streaming" {
                    // The agent's "Generating response" says nothing a
                    // reader needs; the model writing the answer does, or,
                    // not known, a word for it, kept for the turn.
                    turn.activity = Some(match &reply.model {
                        Some(model) => format!("Generating with {}", model),
                        None => working_word(turn.started).to_string(),
                    });
                } else {
                    // Indexing the folder shows too ("Checking documents in
                    // ~/src", "Indexing README.md"): a turn waits on it before
                    // it's answered, which in a large folder takes a while.
                    turn.activity = Some(home_tilde(message.trim_end_matches(['.', '…'])));
                }
            }
            ChatEvent::Retrying(e) => reply.warnings.push(format!("Connection dropped, retrying: {}", e)),
            ChatEvent::ToolCalls(calls) => turn.calls = calls,
            ChatEvent::Summary(_) => {}
        }
    }

    // ----- keys ------------------------------------------------------------

    /// The wheel scrolls; a left-button drag over the conversation selects,
    /// and letting go copies the selection; a click on a link opens it.
    fn mouse(&mut self, mouse: MouseEvent) {
        let at = (mouse.column, mouse.row);
        match mouse.kind {
            // Over the models panel, the wheel moves through the models.
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if matches!(self.overlay, Overlay::Models { .. }) && self.shown.borrow().footer.contains(at.into()) =>
            {
                let code = if mouse.kind == MouseEventKind::ScrollUp { KeyCode::Up } else { KeyCode::Down };
                self.key_models(KeyEvent::new(code, KeyModifiers::NONE));
            }
            MouseEventKind::ScrollUp => self.scroll(WHEEL_LINES as i32),
            MouseEventKind::ScrollDown => self.scroll(-(WHEEL_LINES as i32)),
            MouseEventKind::Down(MouseButton::Left) => {
                let (area, footer) = (self.shown.borrow().area, self.shown.borrow().footer);
                self.selection = area.contains(at.into()).then_some(Selection { anchor: at, head: at });
                self.pressed = footer.contains(at.into()).then_some(at);
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(selection) = &mut self.selection {
                    let area = self.shown.borrow().area;
                    selection.head = clamp_to(area, at);
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let clicked = self.selection.as_ref().filter(|s| s.anchor == s.head).map(|s| s.anchor);
                let clicked = clicked.or(self.pressed.take().filter(|&down| down == at));
                if let Some(url) = clicked.and_then(|at| self.shown.borrow().link_at(at)) {
                    self.selection = None;
                    return match crate::links::action_of(&url) {
                        Some(action) => self.act(action),
                        None => self.open(url),
                    };
                }
                let text = self.selection.as_ref().filter(|s| s.anchor != s.head).map(|s| self.selected_text(s));
                match text.filter(|t| !t.trim().is_empty()) {
                    Some(text) => self.copy(text),
                    None => self.selection = None,
                }
            }
            _ => {}
        }
    }

    /// The selected cells' text, a line per screen row, trailing blanks off.
    fn selected_text(&self, selection: &Selection) -> String {
        let shown = self.shown.borrow();
        let (area, rows) = (&shown.area, &shown.rows);
        selection
            .rows(*area)
            .map(|(y, from, to)| {
                let row = &rows[(y - area.y) as usize];
                let line: String = row[(from - area.x) as usize..=(to - area.x) as usize].concat();
                line.trim_end().to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// A clicked action: `stop/<id>` ends shell run `id`, as `x` in `/tasks` does,
    /// without a notice, as the run's entry says it's stopped; `show/<id>`
    /// expands the run under the prompt; `copy/upgrade` copies the command
    /// the update notice offers, as the footer can't be selected over.
    fn act(&mut self, action: &str) {
        if action == "copy/upgrade" {
            return self.copy(crate::update::upgrade_command().to_string());
        }
        let (what, id) = action.split_once('/').unwrap_or_default();
        let Ok(id) = id.parse::<usize>() else { return };
        match what {
            "stop" => {
                self.stop_jobs(|job| job.id == id);
            }
            "show" if self.shell_of(id).is_some() => self.overlay = Overlay::Shell(id),
            _ => {}
        }
    }

    /// Open a clicked link in the browser, or a file in its app, when it's
    /// still there.
    fn open(&mut self, url: String) {
        if let Some(path) = crate::links::file_path(&url).filter(|p| !p.is_file()) {
            self.opened = None;
            self.missing = Some((path.display().to_string(), Instant::now()));
            return;
        }
        self.missing = None;
        if !cfg!(test) {
            crate::open_browser(&url);
        }
        self.opened = Some((url, Instant::now()));
    }

    /// Put `text` on the system clipboard, or where there's none (over SSH),
    /// ask the terminal to with OSC 52.
    fn copy(&mut self, text: String) {
        self.copied = Some((text.chars().count(), Instant::now()));
        if cfg!(test) {
            return;
        }
        if self.clipboard.is_none() {
            self.clipboard = arboard::Clipboard::new().ok();
        }
        let copied = self.clipboard.as_mut().is_some_and(|c| c.set_text(text.clone()).is_ok());
        if !copied {
            use std::io::Write;
            let mut out = std::io::stdout();
            let _ = write!(out, "\x1b]52;c;{}\x07", base64(text.as_bytes()));
            let _ = out.flush();
        }
    }

    fn key(&mut self, key: KeyEvent) {
        // Typing moves on from a selection.
        self.selection = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match (key.code, ctrl) {
            (KeyCode::Char('c'), true) => {
                self.quit = true;
                return;
            }
            // A password asked for takes every key until it's answered.
            _ if !self.passwords.is_empty() => {
                self.overlay = Overlay::None;
                return self.key_chat(key);
            }
            (KeyCode::Char('o'), true) => return self.open_models(),
            (KeyCode::Char('p'), true) => return self.open_projects(),
            (KeyCode::Char('b'), true) => return self.open_jobs(),
            _ => {}
        }
        let handled = match self.overlay {
            Overlay::None => false,
            Overlay::Models { .. } => self.key_models(key),
            Overlay::Mcp { .. } => self.key_mcp(key),
            Overlay::Projects { .. } => self.key_projects(key),
            Overlay::Workspaces { .. } => self.key_workspaces(key),
            Overlay::Jobs { .. } => self.key_jobs(key),
            // `x` stops the run shown while it goes.
            Overlay::Shell(id) if key.code == KeyCode::Char('x') => {
                self.stop_jobs(|job| job.id == id);
                true
            }
            Overlay::Help | Overlay::Status(_) | Overlay::Usage { .. } | Overlay::Shell(_) => {
                let close = matches!(key.code, KeyCode::Esc | KeyCode::Enter);
                if close {
                    self.overlay = Overlay::None;
                }
                close
            }
        };
        // A panel keeps only its own keys; anything else is typing, which
        // closes it and goes to the prompt.
        if !handled {
            self.overlay = Overlay::None;
            self.key_chat(key);
        }
    }

    fn open_models(&mut self) {
        if self.project.is_none() {
            return;
        }
        self.overlay = Overlay::Models { rows: None, selected: 0 };
        self.load_models();
    }

    /// `/models <name> caps <list|auto>`: set a model's capabilities here,
    /// over the catalog's, so the planner routes to it: what the model has
    /// (`text`, `vision`, `reasoning`, `thinking`), not what a turn is
    /// about; `auto` goes back to the catalog's.
    fn set_capabilities(&mut self, name: String, list: &str) {
        let capabilities = match capability_list(list) {
            Ok(caps) => caps,
            Err(e) => return self.entries.push(Entry::Error(e)),
        };
        if cfg!(test) {
            return self.entries.push(Entry::Notice(format!("Setting {} capabilities: {}", name, capabilities.join(", "))));
        }
        let reload = matches!(self.overlay, Overlay::Models { .. });
        let project = self.project.clone();
        self.spawn(move |client, tx| {
            let _ = tx.send(match crate::set_model_capabilities(&client, &name, &capabilities) {
                Ok(now) if capabilities.is_empty() => {
                    AppEvent::Notice(format!("{} capabilities as the catalog has them: {}", name, now.join(", ")))
                }
                Ok(now) => AppEvent::Notice(format!("{} capabilities set here: {}", name, now.join(", "))),
                Err(e) => AppEvent::Error(e),
            });
            if reload && let Some((id, _)) = project {
                let _ = tx.send(AppEvent::Models(crate::model_rows(&client, &id)));
            }
        });
    }

    /// `/models <name> thinking on|off`, or ctrl+t in the models panel: turn
    /// a model's reasoning on or off, for every project. Off, a reasoning
    /// model answers without first thinking in a block the agent holds back,
    /// which on a slow machine can be most of the wait.
    fn set_thinking(&mut self, name: String, on: bool) {
        if cfg!(test) {
            return self.entries.push(Entry::Notice(format!("Turning {} reasoning {}", name, if on { "on" } else { "off" })));
        }
        let reload = matches!(self.overlay, Overlay::Models { .. });
        let project = self.project.clone();
        let label = self.model_label(&name);
        self.spawn(move |client, tx| {
            let _ = tx.send(match crate::set_model_thinking(&client, &name, on) {
                Ok(true) => AppEvent::Notice(format!("{} reasoning on: it thinks before it answers", label)),
                Ok(false) => AppEvent::Notice(format!("{} reasoning off: it answers without thinking first, sooner", label)),
                Err(e) => AppEvent::Error(e),
            });
            if reload && let Some((id, _)) = project {
                let _ = tx.send(AppEvent::Models(crate::model_rows(&client, &id)));
            }
        });
    }

    fn open_mcp(&mut self) {
        if self.project.is_none() {
            return;
        }
        self.overlay = Overlay::Mcp { rows: None, selected: 0 };
        self.load_mcp();
    }

    /// `/project`: list the projects to switch to. Also with none to chat
    /// in yet, so one can be created.
    /// `/tasks` or `ctrl+b`: the commands still running, the first
    /// selected; none, said so.
    fn open_jobs(&mut self) {
        if self.jobs.is_empty() {
            self.entries.push(Entry::Notice("Nothing is running".to_string()));
            self.scroll_back = 0;
            return;
        }
        self.overlay = Overlay::Jobs { selected: 0 };
    }

    /// The running commands panel's keys; false for any other, which is
    /// typing. `enter` expands the selected run, `x` stops it.
    fn key_jobs(&mut self, key: KeyEvent) -> bool {
        let Overlay::Jobs { selected } = &mut self.overlay else { return false };
        let count = self.jobs.len();
        let id = self.jobs.get(*selected).map(|job| job.id);
        match key.code {
            KeyCode::Esc => self.overlay = Overlay::None,
            KeyCode::Up => *selected = selected.saturating_sub(1),
            KeyCode::Down => *selected = (*selected + 1).min(count.saturating_sub(1)),
            KeyCode::Enter => {
                if let Some(id) = id.filter(|&id| self.shell_of(id).is_some()) {
                    self.overlay = Overlay::Shell(id);
                }
            }
            KeyCode::Char('x') => {
                if let Some(id) = id {
                    self.stop_jobs(|job| job.id == id);
                }
            }
            _ => return false,
        }
        true
    }

    fn open_projects(&mut self) {
        if !matches!(self.phase, Phase::Ready) {
            return;
        }
        self.overlay = Overlay::Projects { rows: None, selected: 0, deleting: false };
        self.load_projects();
    }

    /// `/workspace`: the list to pick from; `/workspace <name>` switches to
    /// it once the list is in (`local` or `this` for this machine).
    fn open_workspaces(&mut self, name: Option<String>) {
        if std::env::var("SMARTLOOP_API_URL").is_ok() {
            return self.entries.push(Entry::Error("SMARTLOOP_API_URL names the agent; unset it to choose a workspace".into()));
        }
        if let Some(name) = name {
            if ["local", "this", "machine"].contains(&name.to_lowercase().as_str()) {
                return self.choose_workspace(None);
            }
            self.wanted_workspace = Some(name);
        } else {
            self.overlay = Overlay::Workspaces { rows: None, selected: 0 };
        }
        self.load_workspaces();
    }

    fn load_workspaces(&self) {
        self.spawn(|client, tx| {
            let _ = tx.send(AppEvent::Workspaces(crate::workspaces::fetch(&client)));
        });
    }

    /// The list is in: switch to the one asked for by name, or show it with
    /// the current one (else this machine's row) selected.
    fn workspaces_loaded(&mut self, result: Result<Vec<crate::workspaces::Workspace>, String>) {
        if let Some(wanted) = self.wanted_workspace.take() {
            return match result {
                Ok(list) => match list.into_iter().find(|w| w.name.eq_ignore_ascii_case(&wanted) || w.id == wanted) {
                    Some(ws) => self.choose_workspace(Some(ws)),
                    None => self.entries.push(Entry::Error(format!("No workspace {wanted}; /workspace lists yours"))),
                },
                Err(e) => self.entries.push(Entry::Error(e)),
            };
        }
        let Overlay::Workspaces { rows, selected } = &mut self.overlay else { return };
        if let Ok(list) = &result {
            let current = crate::workspaces::current();
            *selected = list.iter().position(|w| Some(&w.name) == current.as_ref()).unwrap_or(list.len());
        }
        *rows = Some(result);
    }

    /// Talk to `ws`'s agent (None: this machine's) from now on: a new
    /// session, and the agent's checks and projects again, as at a start.
    fn choose_workspace(&mut self, ws: Option<crate::workspaces::Workspace>) {
        self.overlay = Overlay::None;
        // A workspace naming no models takes this Docent's
        // (.cargo/config.toml), so its sandbox matches the agent here.
        let ws = match ws {
            Some(w) if w.no_models() => match crate::workspaces::adopt_models(&self.client, &w) {
                Ok(saved) => {
                    let (base, embedding) = (saved.base_model.clone(), saved.embedding_model.clone());
                    let note = if w.status.is_some() { " from its next sandbox (t5m down, then up)" } else { "" };
                    self.entries.push(Entry::Notice(format!(
                        "Workspace {} now uses {} and embeddings {}{note}",
                        saved.name,
                        base.as_deref().unwrap_or("slp's default model"),
                        embedding.as_deref().unwrap_or("slp's default"),
                    )));
                    Some(saved)
                }
                Err(e) => {
                    self.entries.push(Entry::Error(format!("Could not store the models on workspace {}: {e}", w.name)));
                    Some(w)
                }
            },
            other => other,
        };
        let current = crate::workspaces::current();
        let done = match &ws {
            Some(ws) if current.as_deref() == Some(ws.name.as_str()) => {
                return self.entries.push(Entry::Notice(format!("Already in workspace {}", ws.name)));
            }
            Some(ws) if !ws.usable() => return self.entries.push(Entry::Error(ws.why_not())),
            Some(ws) => crate::remote::use_workspace(&ws.name, ws.url.as_deref().unwrap_or_default()),
            None if crate::remote::get().is_none() => {
                return self.entries.push(Entry::Notice("Already on this machine's agent".into()));
            }
            None => crate::remote::use_local(),
        };
        if let Err(e) = done {
            return self.entries.push(Entry::Error(format!("Could not switch: {e}")));
        }
        self.stop_turn();
        self.entries.clear();
        self.attachments.clear();
        self.session = chat::new_session_id();
        self.scroll_back = 0;
        self.window = None;
        self.enabled_models = None;
        self.models_checked = false;
        self.skills.clear();
        self.connections = None;
        self.agent = None;
        // Its projects are that agent's: the folder's is looked up there.
        self.project = None;
        self.entries.push(Entry::Notice(match &ws {
            Some(ws) => format!("Switched to workspace {} ({})", ws.name, ws.url.as_deref().unwrap_or_default()),
            None => "Switched to this machine's agent".to_string(),
        }));
        self.phase = Phase::Setup;
        self.setup = StepList::new();
        self.start_setup();
    }

    /// The workspaces panel's keys; false for any other, which is typing.
    fn key_workspaces(&mut self, key: KeyEvent) -> bool {
        let Overlay::Workspaces { rows, selected } = &mut self.overlay else { return false };
        let list = rows.as_ref().and_then(|r| r.as_ref().ok());
        let count = list.map_or(0, Vec::len);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.overlay = Overlay::None,
            KeyCode::Up => *selected = selected.saturating_sub(1),
            KeyCode::Down => *selected = (*selected + 1).min(count),
            KeyCode::Char('r') if ctrl => {
                *rows = None;
                self.load_workspaces();
            }
            KeyCode::Enter if list.is_some() => {
                let chosen = list.and_then(|l| l.get(*selected)).cloned();
                self.choose_workspace(chosen);
            }
            _ => return false,
        }
        true
    }

    /// Ask for the new project's name in the prompt, as `/project new `.
    fn start_new_project(&mut self) {
        self.overlay = Overlay::None;
        self.input = "/project new ".to_string();
        self.cursor = self.input.chars().count();
        self.history_at = None;
    }

    /// Ask for the archive in the prompt, as `/project import `, where a
    /// dropped zip lands as its path.
    fn start_import_project(&mut self) {
        self.overlay = Overlay::None;
        self.input = "/project import ".to_string();
        self.cursor = self.input.chars().count();
        self.history_at = None;
    }

    /// `/project new <name>`: create a blank project and switch to it.
    fn create_project(&mut self, name: String) {
        if name.is_empty() {
            return self.entries.push(Entry::Error("Name the project: /project new <name>".to_string()));
        }
        self.spawn(move |client, tx| {
            let _ = tx.send(match crate::try_create_project(&client, &name, None) {
                Ok(project) => {
                    let _ = tx.send(AppEvent::Notice(format!("Project {} created", name)));
                    AppEvent::SwitchProject(Project::from_json(&project))
                }
                Err(e) => AppEvent::Error(e),
            });
        });
    }

    /// `/project import <zip>`: create a project from an exported archive,
    /// typed or dropped as a path, and switch to it.
    fn import_project(&mut self, path: &str) {
        let path = match dropped_files(path).as_deref() {
            Some([path]) => path.display().to_string(),
            _ if path.is_empty() => {
                return self.entries.push(Entry::Error("Give the archive: /project import <zip>".to_string()));
            }
            _ => return self.entries.push(Entry::Error(format!("No such file: {}", path))),
        };
        self.entries.push(Entry::Notice(format!("Importing {}", path)));
        self.spawn(move |client, tx| {
            let _ = tx.send(match crate::try_import_project(&client, &path, None) {
                Ok(project) => {
                    let project = Project::from_json(&project);
                    let _ = tx.send(AppEvent::Notice(format!("Project {} imported", project.name)));
                    AppEvent::SwitchProject(project)
                }
                Err(e) => AppEvent::Error(e),
            });
        });
    }

    /// `/project <name or id>`: switch straight to it.
    fn find_project(&mut self, wanted: String) {
        self.spawn(move |client, tx| {
            let _ = tx.send(match crate::try_fetch_projects(&client) {
                Ok(list) => match list.iter().filter(|p| crate::is_docents(p)).map(Project::from_json).find(|p| p.named(&wanted)) {
                    Some(project) => AppEvent::SwitchProject(project),
                    None => AppEvent::Error(format!("No project named {}; /project lists them", wanted)),
                },
                Err(e) => AppEvent::Error(e),
            });
        });
    }

    /// Delete a project other than the one in use, then reload the panel.
    fn delete_project(&mut self, project: Project) {
        if self.project.as_ref().is_some_and(|(id, _)| *id == project.id) {
            return self.entries.push(Entry::Error(format!(
                "{} is the project in use; switch to another before deleting it",
                project.name
            )));
        }
        self.spawn(move |client, tx| {
            let _ = tx.send(match crate::try_delete_project(&client, &project.id) {
                Ok(()) => AppEvent::Notice(format!("Project {} deleted", project.name)),
                Err(e) => AppEvent::Error(e),
            });
            let _ = tx.send(AppEvent::Projects(crate::try_fetch_projects(&client)));
        });
    }

    fn load_mcp(&self) {
        let Some((id, _)) = self.project.clone() else { return };
        self.spawn(move |client, tx| {
            let _ = tx.send(AppEvent::Mcp(mcp::list(&client, &id)));
        });
    }

    /// `/mcp add <url>`: register the server, opening the browser when it
    /// wants a sign-in, then say once it's connected (or why not).
    fn add_mcp(&mut self, url: &str) {
        let url = match mcp::parse_url(url) {
            Ok(url) => url,
            Err(e) => return self.entries.push(Entry::Error(e)),
        };
        let Some((project, _)) = self.project.clone() else { return };
        self.entries.push(Entry::Notice(format!("Adding MCP server {}", url)));
        self.spawn(move |client, tx| {
            let id = match mcp::add(&client, &project, &url) {
                Ok(mcp::Added::Server(server)) => Some(server.id),
                Ok(mcp::Added::SignIn(auth_url)) => {
                    crate::open_browser(&auth_url);
                    let _ = tx.send(AppEvent::Notice(format!("Sign in to the MCP server in the browser: {}", auth_url)));
                    None
                }
                Err(e) => return drop(tx.send(AppEvent::Error(e))),
            };
            let _ = tx.send(AppEvent::Mcp(mcp::list(&client, &project)));
            let event = match mcp::watch(&client, &project, &url, id.as_deref()) {
                Some(server) if server.state == "failed" => AppEvent::Error(format!(
                    "MCP server {} failed to connect: {}",
                    server.name,
                    server.error.unwrap_or_else(|| "no reason given".to_string())
                )),
                Some(server) => AppEvent::Notice(format!(
                    "MCP server {} connected with {} tool{}",
                    server.name,
                    server.tools,
                    if server.tools == 1 { "" } else { "s" }
                )),
                None if id.is_none() => AppEvent::Error(format!("MCP server {} wasn't signed in to; /mcp add it again to retry", url)),
                None => AppEvent::Warning(format!("MCP server {} is still connecting; /mcp shows when it's ready", url)),
            };
            let _ = tx.send(event);
            let _ = tx.send(AppEvent::Mcp(mcp::list(&client, &project)));
        });
    }

    fn remove_mcp(&mut self, server: mcp::Server) {
        let Some((project, _)) = self.project.clone() else { return };
        self.spawn(move |client, tx| {
            let _ = tx.send(match mcp::remove(&client, &project, &server.id) {
                Ok(()) => AppEvent::Notice(format!("MCP server {} removed", server.name)),
                Err(e) => AppEvent::Error(e),
            });
            let _ = tx.send(AppEvent::Mcp(mcp::list(&client, &project)));
        });
    }

    /// `/memory`: the notes kept in this folder; `/memory clear` forgets
    /// them.
    fn memory_command(&mut self, action: Option<&str>) {
        let Some(root) = self.project.as_ref().and_then(|(p, _)| chat::making_dir(p)) else {
            return self.entries.push(Entry::Error(
                "Notes are kept in the project's folder; open docent there, or /sync this one".to_string(),
            ));
        };
        let entry = match action {
            None => match files::memory(&root) {
                notes if notes.is_empty() => {
                    Entry::Notice("Nothing remembered here yet; ask, as \"remember we use pnpm\"".to_string())
                }
                // A notice a line, as a notice's own lines run together.
                notes => {
                    let path = files::memory_path(&root).map(|p| p.display().to_string()).unwrap_or_default();
                    self.entries.push(Entry::Notice(format!("Remembered in {}:", path)));
                    let lines = notes.iter().map(|n| Entry::Notice(format!("  - {n}")));
                    return self.entries.extend(lines);
                }
            },
            Some("clear") => match files::memory_path(&root).map(|path| (std::fs::remove_file(&path), path)) {
                Some((Ok(()), _)) => Entry::Notice("Forgot everything remembered here".to_string()),
                None => Entry::Notice("Nothing remembered here".to_string()),
                Some((Err(e), _)) if e.kind() == std::io::ErrorKind::NotFound => Entry::Notice("Nothing remembered here".to_string()),
                Some((Err(e), path)) => Entry::Error(format!("Couldn't remove {}: {}", path.display(), e)),
            },
            Some(other) => Entry::Error(format!("Unknown /memory {}; try /memory or /memory clear", other)),
        };
        self.entries.push(entry);
    }

    fn open_status(&mut self) {
        self.overlay = Overlay::Status(None);
        self.spawn(|client, tx| {
            let _ = tx.send(AppEvent::Status(crate::status_rows(&client)));
        });
    }

    fn open_usage(&mut self) {
        self.overlay = Overlay::Usage { loading: true };
        self.load_usage();
    }

    /// Re-read what the agent is doing every `AGENT_EVERY`, one ask at a
    /// time, once it's set up.
    fn poll_agent(&mut self) {
        if !matches!(self.phase, Phase::Ready) || !self.agent_asked.is_some_and(|at| at.elapsed() >= AGENT_EVERY) {
            return;
        }
        self.agent_asked = None;
        let project = self.project.as_ref().map(|(id, _)| id.clone());
        self.spawn(move |client, tx| {
            let state = crate::agent_state(&client, project.as_deref());
            let _ = tx.send(AppEvent::Agent(project, state));
        });
    }

    /// Read the project's MCP servers, for the welcome card.
    fn load_connections(&self) {
        let Some((project, _)) = self.project.clone() else { return };
        if cfg!(test) {
            return;
        }
        self.spawn(move |client, tx| {
            if let Ok(servers) = mcp::list(&client, &project) {
                let _ = tx.send(AppEvent::Connections(project, servers));
            }
        });
    }

    /// Read who's signed in, for the welcome card.
    fn load_account(&self) {
        if cfg!(test) {
            return;
        }
        self.spawn(|client, tx| {
            let _ = tx.send(AppEvent::Account(crate::account(&client)));
        });
    }

    /// Read the project's skills for the hints; without them, `/<skill>`
    /// still reaches the agent, just unhinted.
    fn load_skills(&self) {
        let Some((project, _)) = self.project.clone() else { return };
        if cfg!(test) {
            return;
        }
        self.spawn(move |client, tx| {
            if let Ok(skills) = crate::project_skills(&client, &project) {
                let _ = tx.send(AppEvent::Skills(project, skills));
            }
        });
    }

    fn key_chat(&mut self, key: KeyEvent) {
        let hints = self.command_hints();
        if !hints.is_empty() {
            let selected = hints[self.hint_at.min(hints.len() - 1)].0.clone();
            match key.code {
                KeyCode::Up => return self.hint_at = self.hint_at.saturating_sub(1),
                KeyCode::Down => return self.hint_at = (self.hint_at + 1).min(hints.len() - 1),
                KeyCode::Tab => {
                    self.input = format!("{} ", selected);
                    self.cursor = self.input.chars().count();
                    return;
                }
                KeyCode::Enter => {
                    self.input = selected;
                    return self.submit();
                }
                KeyCode::Esc => {
                    self.input.clear();
                    self.cursor = 0;
                    return;
                }
                _ => {}
            }
        }
        let before = self.input.clone();
        self.key_edit(key);
        if self.input != before {
            self.hint_at = 0;
        }
    }

    /// The slash commands matching what's typed so far, while it's still one
    /// word starting with `/`: the CLI's own and the project's skills
    /// together, by name.
    fn command_hints(&self) -> Vec<(String, String)> {
        if self.secret() || !self.input.starts_with('/') || self.input.contains(' ') {
            return Vec::new();
        }
        let typed = self.input.to_lowercase();
        // A skill named like a command can't be reached by its name.
        let skills = self
            .skills
            .iter()
            .filter(|(name, _)| !is_command(&format!("/{}", name)))
            .map(|(name, what)| {
                // Its description, or its name when it has none.
                (format!("/{}", name), if what.is_empty() { name.clone() } else { what.clone() })
            });
        let mut hints: Vec<(String, String)> = COMMANDS
            .iter()
            .map(|(name, what)| (name.to_string(), what.to_string()))
            .chain(skills)
            .filter(|(name, _)| name.to_lowercase().starts_with(&typed))
            .collect();
        hints.sort_by_key(|(name, _)| name.to_lowercase());
        hints
    }

    /// Whether `/<word>` names one of the project's skills, as the agent
    /// matches it: ignoring case, spaces, dashes and underscores.
    fn is_skill(&self, command: &str) -> bool {
        let wanted = skill_key(command.trim_start_matches('/'));
        !wanted.is_empty() && self.skills.iter().any(|(name, _)| skill_key(name) == wanted)
    }

    fn key_edit(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // Any other key in between makes the next Esc a first one again.
        let last_esc = self.last_esc.take();
        let esc_again = key.code == KeyCode::Esc && last_esc.is_some_and(|t| t.elapsed() < DOUBLE_ESC);
        let asked = self.asking() && self.input.is_empty();
        match key.code {
            KeyCode::Esc if !self.passwords.is_empty() => self.answer_password(false),
            KeyCode::Enter if !self.passwords.is_empty() => self.answer_password(true),
            KeyCode::Esc if self.token_entry => {
                self.token_entry = false;
                self.input.clear();
                self.cursor = 0;
            }
            // Esc interrupts the reply: the next queued prompt goes at once.
            KeyCode::Esc if self.turn.is_some() || self.pre_run.is_some() => self.stop_turn(),
            // Up on an empty prompt takes back the last queued one, to edit.
            KeyCode::Up if self.input.is_empty() && !self.queued.is_empty() => {
                let last = self.queued.pop().expect("queued is not empty");
                self.input = last.input;
                self.cursor = self.input.len();
                self.attachments = last.attachments;
                self.history_at = None;
            }
            // The reply's commands, asked about: run, run from now on, or skip.
            KeyCode::Enter if asked && key.modifiers.is_empty() => self.answer_ask(true, false),
            KeyCode::Tab if asked => self.answer_ask(true, true),
            KeyCode::Esc if asked => self.answer_ask(false, false),
            // Esc on an empty prompt stops the command running in front.
            KeyCode::Esc if self.input.is_empty() && self.foreground_job() => {
                let stopped = self.stop_jobs(|j| self.shell_of(j.id).is_some_and(|s| !s.background));
                // Stopped partway, the task didn't finish: no line ends it,
                // as when its reply is stopped.
                self.task = None;
                self.outcome = Outcome::Interrupted;
                self.entries.push(Entry::Notice(format!("Stopped: {}", one_line(&stopped))));
                self.scroll_back = 0;
            }
            // Esc on an empty prompt, with nothing else to stop, puts the
            // welcome card's tip away.
            KeyCode::Esc if self.input.is_empty() && !self.tip_dismissed => self.tip_dismissed = true,
            // On an empty prompt, Tab turns auto-approve on or off: whether
            // a reply's commands run without asking.
            KeyCode::Tab if self.input.is_empty() && !self.secret() => {
                self.always_run = !self.always_run;
                let state = if self.always_run {
                    "on: a reply's commands run without asking"
                } else {
                    "off: a reply's commands are asked about"
                };
                self.entries.push(Entry::Notice(format!("Auto-approve {}", state)));
                self.scroll_back = 0;
            }
            // Esc twice clears the prompt, attachments and all.
            KeyCode::Esc if esc_again => {
                self.input.clear();
                self.attachments.clear();
                self.cursor = 0;
                self.history_at = None;
            }
            KeyCode::Esc if !self.input.is_empty() => self.last_esc = Some(Instant::now()),
            // A new line in the prompt: Shift+Enter where the terminal tells
            // it apart, Alt+Enter and Ctrl+J everywhere.
            KeyCode::Enter if key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) && !self.secret() => {
                self.insert("\n")
            }
            KeyCode::Char('j') if ctrl && !self.secret() => self.insert("\n"),
            KeyCode::Enter => self.submit(),
            KeyCode::Char('u') if ctrl => {
                self.input.clear();
                self.cursor = 0;
            }
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = self.input.chars().count(),
            KeyCode::Char('?') if self.input.is_empty() && !self.secret() => self.overlay = Overlay::Help,
            KeyCode::Char(c) if !ctrl => {
                let at = self.byte_at(self.cursor);
                self.input.insert(at, c);
                self.cursor += 1;
            }
            KeyCode::Backspace if self.cursor > 0 => {
                // A chip goes as a whole, and its file with it.
                let before: String = self.input.chars().take(self.cursor).collect();
                if let Some(i) = self.attachments.iter().position(|a| before.ends_with(&a.label)) {
                    let label = self.attachments.remove(i).label;
                    let start = self.byte_at(self.cursor - label.chars().count());
                    self.input.replace_range(start..self.byte_at(self.cursor), "");
                    self.cursor -= label.chars().count();
                    return;
                }
                self.cursor -= 1;
                let at = self.byte_at(self.cursor);
                self.input.remove(at);
            }
            KeyCode::Delete if self.cursor < self.input.chars().count() => {
                let at = self.byte_at(self.cursor);
                self.input.remove(at);
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.input.chars().count()),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => {
                self.cursor = self.input.chars().count();
                self.scroll_back = 0;
            }
            // The arrows move between the prompt's lines, and past its first
            // or last one step through earlier prompts.
            KeyCode::Up => {
                if !self.move_line(-1) {
                    self.recall(-1)
                }
            }
            KeyCode::Down => {
                if !self.move_line(1) {
                    self.recall(1)
                }
            }
            KeyCode::PageUp => self.scroll(PAGE_LINES as i32),
            KeyCode::PageDown => self.scroll(-(PAGE_LINES as i32)),
            _ => {}
        }
    }

    /// Scroll the conversation `lines` up (negative: down), no further than
    /// its first line or its end.
    fn scroll(&mut self, lines: i32) {
        let back = (self.scroll_back as i32 + lines).clamp(0, self.scroll_limit.get() as i32);
        self.scroll_back = back as u16;
    }

    /// A paste: dropped files become chips, anything else is typed in.
    fn paste(&mut self, text: &str) {
        if self.secret() {
            return self.insert(text.trim());
        }
        match dropped_files(text) {
            // The archive for `/project import`, as its path.
            Some(_) if self.input.trim_start().starts_with("/project import") => {
                if !self.input.ends_with(' ') {
                    self.insert(" ");
                }
                self.insert(text.trim());
            }
            // An exported project, on an empty prompt: the import, to confirm
            // with Enter. Not straight away, as it switches projects.
            Some(paths) if self.input.trim().is_empty() && matches!(paths.as_slice(), [path] if is_archive(path)) => {
                self.input = format!("/project import {}", text.trim());
                self.cursor = self.input.chars().count();
            }
            Some(paths) => {
                for path in self.files_dropped(paths) {
                    // An image is attached as a small JPEG, made with what
                    // the system has: fewer tokens to read, and a photo as
                    // a phone keeps it is one the agent doesn't take.
                    let path = if is_image(&path) || crate::media::is_convertible_image(&path) {
                        match crate::media::simplify(&path) {
                            Ok((image, _)) => image,
                            Err(why) => {
                                let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
                                self.entries.push(Entry::Error(format!("Can't attach {}: it {}", name, why)));
                                continue;
                            }
                        }
                    } else {
                        path
                    };
                    if !is_image(&path) && !is_document(&path) {
                        let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
                        let why = if is_archive(&path) {
                            "to import it as a project, drop it on an empty prompt".to_string()
                        } else {
                            "only images, and PDF, Word, PowerPoint, Excel, CSV, text, HTML and JSON documents".to_string()
                        };
                        self.entries.push(Entry::Error(format!("Can't attach {}: {}", name, why)));
                        continue;
                    }
                    let kind = if is_image(&path) { "Image" } else { "Doc" };
                    let n = self.attachments.iter().filter(|a| a.label.starts_with(&format!("[{} ", kind))).count() + 1;
                    let label = format!("[{} {}]", kind, n);
                    let before = self.input.chars().take(self.cursor).last();
                    if before.is_some_and(|c| c != ' ') {
                        self.insert(" ");
                    }
                    self.insert(&label);
                    self.insert(" ");
                    self.attachments.push(Attachment { label, path });
                }
            }
            None => self.insert(&text.replace("\r\n", "\n").replace('\r', "\n")),
        }
    }

    /// The files to attach of what was dropped: a file as it is, a folder
    /// as the images and documents in it and the folders under it. No more
    /// than `FOLDER_FILES` of one folder, and it says so of the rest, and of
    /// a folder with none.
    fn files_dropped(&mut self, paths: Vec<std::path::PathBuf>) -> Vec<std::path::PathBuf> {
        let mut files = Vec::new();
        for path in paths {
            if !path.is_dir() {
                files.push(path);
                continue;
            }
            let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
            let mut found = Vec::new();
            folder_files(&path, 0, &mut found);
            if found.is_empty() {
                self.entries.push(Entry::Error(format!("Can't attach {}: no images or documents in it", name)));
            } else if found.len() > FOLDER_FILES {
                self.entries.push(Entry::Error(format!(
                    "Attached the first {} of the {} files in {}; drop the others themselves",
                    FOLDER_FILES,
                    found.len(),
                    name
                )));
                found.truncate(FOLDER_FILES);
            }
            files.extend(found);
        }
        files
    }

    /// Move the cursor to the same column one line up or down, if there is
    /// such a line.
    fn move_line(&mut self, step: isize) -> bool {
        let chars: Vec<char> = self.input.chars().collect();
        let starts: Vec<usize> =
            std::iter::once(0).chain(chars.iter().enumerate().filter(|(_, c)| **c == '\n').map(|(i, _)| i + 1)).collect();
        let row = starts.iter().rposition(|&s| s <= self.cursor).unwrap_or(0);
        let col = self.cursor - starts[row];
        let target = row as isize + step;
        if target < 0 || target as usize >= starts.len() {
            return false;
        }
        let start = starts[target as usize];
        let end = starts.get(target as usize + 1).map_or(chars.len(), |s| s - 1);
        self.cursor = (start + col).min(end);
        true
    }

    fn insert(&mut self, text: &str) {
        let at = self.byte_at(self.cursor);
        self.input.insert_str(at, text);
        self.cursor += text.chars().count();
    }

    fn byte_at(&self, chars: usize) -> usize {
        self.input.char_indices().nth(chars).map_or(self.input.len(), |(i, _)| i)
    }

    /// Step through earlier prompts, like a shell. Going back the cursor lands
    /// on a prompt's first line, so the next Up goes on back past a long one.
    fn recall(&mut self, step: isize) {
        if self.history.is_empty() {
            return;
        }
        let last = self.history.len() as isize;
        let at = self.history_at.map_or(last, |i| i as isize) + step;
        if at >= last {
            self.history_at = None;
            self.input.clear();
        } else {
            let at = at.max(0) as usize;
            self.history_at = Some(at);
            self.input = self.history[at].clone();
        }
        self.cursor = match self.input.find('\n') {
            Some(i) if step < 0 => self.input[..i].chars().count(),
            _ => self.input.chars().count(),
        };
    }

    /// Whether the prompt takes something secret, shown as dots: a token
    /// for `/login`, or a password a command asks for.
    fn secret(&self) -> bool {
        self.token_entry || !self.passwords.is_empty()
    }

    /// Answer the password asked for first: with what's typed, or, `given`
    /// false, decline it, and the command's `sudo` fails. What was typed
    /// before it came is put back once none is left to answer.
    fn answer_password(&mut self, given: bool) {
        let Some(ask) = self.passwords.pop_front() else { return };
        let password = std::mem::take(&mut self.input);
        self.cursor = 0;
        let _ = ask.reply.send(given.then_some(password));
        if self.passwords.is_empty()
            && let Some((input, cursor)) = self.stashed.take()
        {
            (self.input, self.cursor) = (input, cursor);
        }
    }

    fn submit(&mut self) {
        let input = self.input.trim().to_string();
        if self.token_entry {
            if input.is_empty() {
                return;
            }
            self.token_entry = false;
            self.input.clear();
            self.cursor = 0;
            return self.login(input);
        }
        if input.is_empty() {
            return;
        }
        let mut words = input.split_whitespace();
        let command = words.next().unwrap_or_default();
        match command {
            "/login" => match words.next() {
                None | Some("--device") => self.device_login(),
                Some("--token") => self.token_entry = true,
                Some(token) => self.login(token.to_string()),
            },
            "/logout" => {
                let project = self.project.clone();
                self.spawn(move |client, tx| {
                    let _ = tx.send(match crate::try_logout(&client) {
                        Ok(()) => AppEvent::Notice("Logged out".to_string()),
                        Err(e) => AppEvent::Error(e),
                    });
                    refresh_models(&client, &tx, project);
                    send_usage(&client, &tx);
                    let _ = tx.send(AppEvent::Account(crate::account(&client)));
                })
            }
            "/quit" | "/exit" | "/q" | "exit" => self.quit = true,
            "/models" => match words.next() {
                None | Some("list") => self.open_models(),
                Some(name) => {
                    let name = name.to_string();
                    let rest: Vec<&str> = words.collect();
                    match rest.as_slice() {
                        ["caps" | "capabilities", list] => self.set_capabilities(name, list),
                        ["thinking" | "reasoning", "on"] => self.set_thinking(name, true),
                        ["thinking" | "reasoning", "off"] => self.set_thinking(name, false),
                        _ => self.entries.push(Entry::Error(
                            "Try /models <name> caps <coding,dp,...> to set a model's capabilities here, or /models <name> caps auto; \
                             /models <name> thinking off to have it answer without reasoning first"
                                .to_string(),
                        )),
                    }
                }
            },
            "/mcp" => match words.next() {
                None | Some("list") => self.open_mcp(),
                Some("add") => self.add_mcp(&words.collect::<Vec<_>>().join(" ")),
                // A bare URL adds it too.
                Some(url) if url.contains("://") => self.add_mcp(url),
                Some(other) => self.entries.push(Entry::Error(format!("Unknown /mcp {}; try /mcp add <url>", other))),
            },
            "/project" | "/projects" => {
                let rest = words.clone().skip(1).collect::<Vec<_>>().join(" ");
                match words.next() {
                    None | Some("list") => self.open_projects(),
                    Some("new") => self.create_project(rest),
                    Some("import") => self.import_project(&rest),
                    Some(_) => self.find_project(input.split_once(' ').map_or("", |(_, name)| name).trim().to_string()),
                }
            }
            "/workspace" | "/workspaces" => match words.next() {
                None | Some("list") => self.open_workspaces(None),
                Some(name) => self.open_workspaces(Some(name.to_string())),
            },
            "/tasks" => self.open_jobs(),
            "/help" | "/?" => self.overlay = Overlay::Help,
            "/status" => self.open_status(),
            "/memory" => self.memory_command(words.next()),
            "/usage" => self.open_usage(),
            "/upgrade" => {
                crate::open_browser(crate::UPGRADE_URL);
                self.entries.push(Entry::Notice(format!("Opening {} in the browser", crate::UPGRADE_URL)));
            }
            // A clean slate: the conversation goes, and so does the agent's
            // memory of it, with a new session.
            "/clear" => {
                self.queued.clear();
                self.stop_turn();
                self.entries.clear();
                self.attachments.clear();
                self.shell_context.clear();
                self.commands = None;
                self.ask = None;
                self.tooling = None;
                self.session = chat::new_session_id();
                self.session_began();
                self.scroll_back = 0;
            }
            // `!command` runs in the working directory, its output kept for
            // the agent with the next prompt.
            _ if input.starts_with('!') => self.run_shell(input[1..].trim().to_string()),
            // `/<skill>` goes to the agent, which runs that skill.
            // A path isn't a command: it goes to the agent like any other prompt.
            _ if command.starts_with('/') && !command[1..].contains('/') && !self.is_skill(command) => {
                self.entries.push(Entry::Error(format!("Unknown command {}; try /help", command)));
            }
            _ => {
                // Only once there's a project.
                if self.project.is_none() {
                    return;
                }
                // The chips still in the prompt are the files to send.
                let files: Vec<Attachment> =
                    std::mem::take(&mut self.attachments).into_iter().filter(|a| input.contains(&a.label)).collect();
                // One turn at a time: the rest wait their turn, in order.
                if !self.idle() || !self.queued.is_empty() {
                    self.queued.push(Queued { input: input.clone(), attachments: files });
                } else {
                    self.send_prompt(input.clone(), files);
                }
            }
        }
        // Never keep a pasted token in the history.
        let kept = if command == "/login" { command.to_string() } else { input.clone() };
        self.history.push(kept);
        self.history_at = None;
        self.input.clear();
        self.cursor = 0;
    }

    /// Send a prompt typed in the chat as a new turn.
    fn send_prompt(&mut self, input: String, files: Vec<Attachment>) {
        crate::telemetry::user_prompt(&input);
        // The agent reads each chip as its file's name.
        let mut message = input.clone();
        for file in &files {
            message = message.replace(&file.label, &file.name());
        }
        if let Some(note) = dropped_note(&files) {
            message = format!("{}\n\n{}", message, note);
        }
        if !self.shell_context.is_empty() {
            message = format!("{}\n\n{}", std::mem::take(&mut self.shell_context).join("\n\n"), message);
        }
        let making = self.making(&input);
        self.fix_round = 0;
        self.test_round = 0;
        self.edit_round = 0;
        self.files_asked = false;
        self.manifest_asked = false;
        self.command_round = 0;
        self.failures.clear();
        self.look_up = true;
        self.reference = None;
        self.task = Some(summary::TaskRecord::new(&input));
        self.outcome = Outcome::Done;
        self.task_started = Instant::now();
        self.task_tokens = 0;
        self.send_turn(input, message, files, making);
    }

    /// A reply's commands are asked about, and the prompt answers: no
    /// reply streaming, no token being typed.
    fn asking(&self) -> bool {
        self.ask.is_some() && self.turn.is_none() && !self.secret()
    }

    /// A command running in the foreground, a reply's or a `!` one, that
    /// Esc stops.
    fn foreground_job(&self) -> bool {
        self.jobs.iter().any(|j| self.shell_of(j.id).is_some_and(|s| !s.background))
    }

    /// Nothing between the last prompt and the next: no reply streaming,
    /// no question about its files or commands open, no check or command
    /// of its running (fix rounds start from those).
    fn idle(&self) -> bool {
        self.turn.is_none()
            && self.pre_run.is_none()
            && self.ask.is_none()
            && self.commands.is_none()
            && self.check.is_none()
            && !self.entries.iter().any(|e| matches!(e, Entry::Shell(s) if !s.background && s.ended.is_none()))
    }

    /// The user's task, once nothing more of it is coming, ends on a line
    /// saying how long it took. One that changed or checked files, or that
    /// the model summed up, is summarized above that line: in the model's
    /// words, from its `summarize` call during the task, or plainly from the
    /// record. Nothing is asked for here, so the next prompt goes at once.
    fn settle(&mut self) {
        let calling = self.tooling.as_ref().is_some_and(|t| t.calls.iter().any(|c| c.result.is_none()));
        if self.task.is_none() || calling || !self.idle() {
            return;
        }
        let Some(task) = self.task.take() else { return };
        if self.project.is_some() && task.worth_summarizing() {
            self.entries.push(Entry::Summary(task.outcome()));
        }
        self.entries.push(self.finished());
        self.scroll_back = 0;
    }

    /// The line the user's last prompt ends on: how long since it was
    /// sent, and the tokens its replies streamed.
    fn finished(&self) -> Entry {
        Entry::Finished(self.task_started.elapsed(), self.task_tokens)
    }

    /// Send the next queued prompt once the one before it is all done.
    fn send_queued(&mut self) {
        if self.queued.is_empty() || self.project.is_none() || !self.idle() {
            return;
        }
        let next = self.queued.remove(0);
        self.send_prompt(next.input, next.attachments);
    }

    /// Sign in with `token`, then refresh the models panel: models behind a
    /// sign-in become available.
    fn login(&mut self, token: String) {
        let project = self.project.clone();
        self.spawn(move |client, tx| {
            let _ = tx.send(match crate::try_login(&client, &token) {
                Ok(who) => AppEvent::Notice(who),
                Err(e) => AppEvent::Error(e),
            });
            refresh_models(&client, &tx, project);
            send_usage(&client, &tx);
            let _ = tx.send(AppEvent::Account(crate::account(&client)));
        });
    }


    /// Sign in with a code entered on any device's browser, then refresh as
    /// a token sign-in does.
    fn device_login(&mut self) {
        let project = self.project.clone();
        self.spawn(move |client, tx| {
            let notify = tx.clone();
            let result = crate::device_login(&client, |code, url| {
                let _ = notify.send(AppEvent::Notice(format!("To sign in, open {} and confirm the code {}", url, code)));
            });
            let _ = tx.send(match result {
                Ok(who) => AppEvent::Notice(who),
                Err(e) => AppEvent::Error(e),
            });
            refresh_models(&client, &tx, project);
            send_usage(&client, &tx);
            let _ = tx.send(AppEvent::Account(crate::account(&client)));
        });
    }

    /// The models panel's keys; false for any other, which is typing.
    fn key_models(&mut self, key: KeyEvent) -> bool {
        let Overlay::Models { rows, selected } = &mut self.overlay else { return false };
        let count = rows.as_ref().and_then(|r| r.as_ref().ok()).map_or(0, Vec::len);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.overlay = Overlay::None,
            KeyCode::Up => *selected = selected.saturating_sub(1),
            KeyCode::Down => *selected = (*selected + 1).min(count.saturating_sub(1)),
            KeyCode::PageUp => *selected = selected.saturating_sub(MODELS_PAGE),
            KeyCode::PageDown => *selected = (*selected + MODELS_PAGE).min(count.saturating_sub(1)),
            KeyCode::Home => *selected = 0,
            KeyCode::End => *selected = count.saturating_sub(1),
            KeyCode::Char('r') if ctrl => self.load_models(),
            KeyCode::Enter => {
                let Some(row) = rows.as_ref().and_then(|r| r.as_ref().ok()).and_then(|r| r.get(*selected)) else {
                    return true;
                };
                let row = row.clone();
                let signed_out = self.account == Some(None);
                match enter_action(&row, signed_out) {
                    EnterAction::Disable => self.disable_model(row.name),
                    EnterAction::Locked => self.entries.push(Entry::Error(if self.search.is_some() {
                        format!("{} needs the pro plan; /upgrade to use it", row.label())
                    } else {
                        format!("{} needs a sign-in; /login first", row.label())
                    })),
                    EnterAction::Enable(cloud) => self.enable_model(row.name, cloud),
                    // Enter never downloads: a model is fetched only when
                    // asked for with ctrl+d.
                    EnterAction::NeedsDownload => {
                        if !self.downloads.iter().any(|d| d.model == row.name && !d.finished) {
                            self.entries.push(Entry::Notice(format!("{} isn't downloaded; ctrl+d downloads it", row.label())));
                        }
                    }
                }
            }
            KeyCode::Char('d') if ctrl => {
                // Download the local copy (and enable it). One too big for
                // this machine with a cloud copy isn't offered as a
                // download: Enter runs it in the cloud.
                if let Some(row) = rows.as_ref().and_then(|r| r.as_ref().ok()).and_then(|r| r.get(*selected)).cloned()
                    && can_download(&row)
                {
                    self.enable_model(row.name, false);
                }
            }
            KeyCode::Char('x') if ctrl => {
                if let Some(row) = rows.as_ref().and_then(|r| r.as_ref().ok()).and_then(|r| r.get(*selected)).cloned() {
                    self.cancel_download(row.name);
                }
            }
            KeyCode::Char('t') if ctrl => {
                if let Some(row) = rows.as_ref().and_then(|r| r.as_ref().ok()).and_then(|r| r.get(*selected)).cloned()
                    && let Some(on) = row.thinking
                {
                    self.set_thinking(row.name, !on);
                }
            }
            _ => return false,
        }
        true
    }

    /// The MCP panel's keys; false for any other, which is typing (a new
    /// server is added from the prompt with `/mcp add <url>`).
    fn key_mcp(&mut self, key: KeyEvent) -> bool {
        let Overlay::Mcp { rows, selected } = &mut self.overlay else { return false };
        let list = rows.as_ref().and_then(|r| r.as_ref().ok());
        let count = list.map_or(0, Vec::len);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.overlay = Overlay::None,
            KeyCode::Up => *selected = selected.saturating_sub(1),
            KeyCode::Down => *selected = (*selected + 1).min(count.saturating_sub(1)),
            KeyCode::Char('r') if ctrl => self.load_mcp(),
            KeyCode::Char('d') if ctrl => {
                if let Some(server) = list.and_then(|l| l.get(*selected)).cloned() {
                    self.remove_mcp(server);
                }
            }
            KeyCode::Delete => {
                if let Some(server) = list.and_then(|l| l.get(*selected)).cloned() {
                    self.remove_mcp(server);
                }
            }
            _ => return false,
        }
        true
    }

    /// The projects panel's keys; false for any other, which is typing.
    /// The last rows, "+ New project" (or ctrl+n) and "+ Import project",
    /// start `/project new ` or `/project import ` in the prompt. Deleting takes ctrl+d twice, as nothing
    /// brings a project back.
    fn key_projects(&mut self, key: KeyEvent) -> bool {
        let Overlay::Projects { rows, selected, deleting } = &mut self.overlay else { return false };
        let list = rows.as_ref().and_then(|r| r.as_ref().ok());
        let count = list.map_or(0, Vec::len);
        let chosen = list.and_then(|l| l.get(*selected)).cloned();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let delete = matches!((key.code, ctrl), (KeyCode::Char('d'), true) | (KeyCode::Delete, _));
        // Any key but a second delete takes the question back.
        let asked = std::mem::take(deleting);
        match key.code {
            _ if delete => match chosen {
                Some(project) if asked => self.delete_project(project),
                Some(_) => *deleting = true,
                None => {}
            },
            KeyCode::Esc if asked => {}
            KeyCode::Esc => self.overlay = Overlay::None,
            KeyCode::Up => *selected = selected.saturating_sub(1),
            KeyCode::Down => *selected = (*selected + 1).min(count + 1),
            KeyCode::Char('r') if ctrl => self.load_projects(),
            KeyCode::Char('n') if ctrl => self.start_new_project(),
            KeyCode::Enter => match chosen {
                Some(project) => {
                    self.overlay = Overlay::None;
                    self.switch_project((project.id, project.name));
                }
                None if list.is_some() && *selected == count => self.start_new_project(),
                None if list.is_some() => self.start_import_project(),
                None => {}
            },
            _ => return false,
        }
        true
    }

    // ----- drawing -------------------------------------------------------

    fn draw(&self, frame: &mut Frame) {
        let status = self.status_lines();
        // Command hints take the footer's place while a command is typed,
        // and an open panel takes it in the same way, under the prompt.
        let hints = self.hint_lines(frame.area().width as usize);
        let room = frame.area().height.saturating_sub(12);
        // The commands still running are listed over the key hints.
        let under = match self.panel_height(frame.area().width) {
            Some(height) => height.min(room),
            None if hints.is_empty() => (1 + self.jobs.len().min(room as usize)) as u16,
            None => hints.len().max(1) as u16,
        };
        // A blank row at the top, and one between the conversation and the
        // status line, so neither sits cramped against its neighbor.
        let queued = self.queued_lines(frame.area().width as usize);
        let [_, body, _, status_area, queued_area, input, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(status.len().max(1) as u16),
            Constraint::Length(queued.len() as u16),
            Constraint::Length(self.input_rows(frame.area().width) + 2),
            Constraint::Length(under),
        ])
        .areas(frame.area());

        self.draw_conversation(frame, body);
        frame.render_widget(Paragraph::new(status), status_area);
        frame.render_widget(Paragraph::new(queued), queued_area);
        self.draw_input(frame, input);
        match &self.overlay {
            Overlay::None if hints.is_empty() => self.draw_footer(frame, footer),
            Overlay::None => frame.render_widget(Paragraph::new(hints), footer),
            Overlay::Models { rows, selected } => self.draw_models(frame, footer, rows, *selected),
            Overlay::Mcp { rows, selected } => self.draw_mcp(frame, footer, rows, *selected),
            Overlay::Projects { rows, selected, deleting } => self.draw_projects(frame, footer, rows, *selected, *deleting),
            Overlay::Workspaces { rows, selected } => self.draw_workspaces(frame, footer, rows, *selected),
            Overlay::Help => {
                let block = panel(&bar_hints(&[("esc", "close")]));
                frame.render_widget(Paragraph::new(help_lines()).block(block), footer);
            }
            Overlay::Status(rows) => {
                let block = panel(&bar_hints(&[("esc", "close")]));
                frame.render_widget(Paragraph::new(self.status_panel_lines(rows)).block(block), footer);
            }
            Overlay::Usage { loading } => {
                let block = panel(&bar_hints(&[("esc", "close")]));
                frame.render_widget(Paragraph::new(self.usage_panel_lines(*loading)).block(block), footer);
            }
            Overlay::Shell(id) => self.draw_shell(frame, footer, *id),
            Overlay::Jobs { selected } => self.draw_jobs(frame, footer, *selected),
        }
        // After the footer, whose actions it keeps.
        self.keep_shown(frame, body, footer);
    }

    /// The queued prompts, one row each over the prompt: the first line,
    /// cut to the width, the last few only when there are many.
    fn queued_lines(&self, width: usize) -> Vec<Line<'static>> {
        const SHOWN: usize = 4;
        let mut lines = Vec::new();
        let hidden = self.queued.len().saturating_sub(SHOWN);
        if hidden > 0 {
            lines.push(Line::from(Span::styled(format!("  … {} more queued", hidden), dim())));
        }
        for q in &self.queued[hidden..] {
            let first = q.input.lines().next().unwrap_or_default();
            let room = width.saturating_sub(13);
            let text: String = if first.chars().count() > room {
                format!("{}…", first.chars().take(room.saturating_sub(1)).collect::<String>())
            } else {
                first.to_string()
            };
            // Tagged apart, so it doesn't read as part of the prompt below.
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled("[queued]", Style::new().fg(Color::Yellow)),
                Span::raw(" "),
                Span::styled(text, dim()),
            ]));
        }
        lines
    }

    /// Rows an open panel needs under the prompt, border included.
    fn panel_height(&self, width: u16) -> Option<u16> {
        let rows = match &self.overlay {
            Overlay::None => return None,
            // The header, then each model's row, on as many lines as it
            // takes (the panel's left padding off the width).
            Overlay::Models { rows: Some(Ok(list)), selected } => {
                let inner = (width as usize).saturating_sub(1);
                1 + self.model_table(list, *selected, inner).1.len() + model_key(inner).len()
            }
            Overlay::Models { .. } => 1,
            Overlay::Mcp { rows: Some(Ok(list)), .. } => list.len().max(1),
            Overlay::Mcp { .. } => 1,
            Overlay::Projects { rows: Some(Ok(list)), .. } => list.len() + 2,
            Overlay::Projects { .. } => 1,
            Overlay::Workspaces { rows: Some(Ok(list)), .. } => list.len() + 1,
            Overlay::Workspaces { .. } => 1,
            Overlay::Help => help_lines().len(),
            Overlay::Status(rows) => self.status_panel_lines(rows).len(),
            Overlay::Usage { loading } => self.usage_panel_lines(*loading).len(),
            // Its command, all it printed, and how it ended or that it runs.
            Overlay::Shell(id) => self.shell_of(*id).map_or(1, |s| s.command.lines().count() + s.output.lines().count() + 1),
            Overlay::Jobs { .. } => self.jobs.len().max(1),
        };
        // And the row of keys under them.
        Some(rows as u16 + 1)
    }

    /// The live line above the prompt, like Claude Code's: what's running
    /// and for how long, plus a line per running download.
    fn status_lines(&self) -> Vec<Line<'static>> {
        // Muted, so it doesn't pull the eye from the reply.
        let spinner = Span::styled(format!("{} ", self.spinner()), dim());
        let mut lines = Vec::new();
        let working = |what: String, detail: String| {
            Line::from(vec![
                spinner.clone(),
                Span::styled(format!("{}…", what), dim()),
                Span::styled(format!(" ({})", detail), dim()),
            ])
        };
        // Indexing isn't shown: it runs in the background.
        match (&self.phase, &self.turn) {
            // Setup's steps are in the conversation, each with its bar: the
            // line says only that the agent's being reached, before any.
            (Phase::Setup, _) if self.setup.failure.is_none() => {
                if self.setup.steps.is_empty() {
                    lines.push(working("Connecting to the agent".to_string(), format_duration(self.setup.started.elapsed())));
                }
            }
            (Phase::Connecting, _) => {
                let took = format_duration(self.setup.started.elapsed());
                lines.push(working("Connecting".to_string(), took));
            }
            (_, Some(turn)) => {
                let what = turn.activity.clone().unwrap_or_else(|| "Thinking".to_string());
                let mut detail = format_duration(turn.started.elapsed());
                if turn.tokens > 0 {
                    detail.push_str(&format!(" · {} tokens", turn.tokens));
                }
                lines.push(working(what, detail));
            }
            _ => {}
        }
        lines
    }

    /// The welcome card: the lantern with the name, the account and its plan,
    /// the models, the agent and the folder beside it; first commands under
    /// them.
    ///
    /// ```text
    /// ╭──────────────────────────────────────────────────────────────╮
    /// │                                                              │
    /// │   █▀█      Docent 1.0.105                                    │
    /// │ ▀█████▀    someone@example.com (Pro)                         │
    /// │  █████     qwen3.5-2b +1 more                                │
    /// │  █▀█▀█     ▰▰▰▱▱▱▱▱▱▱ 31% memory                             │
    /// │ ▀▀▀▀▀▀▀    ~/source/docent                                   │
    /// │                                                              │
    /// │ Here are some commands to get you started                    │
    /// │   /login     sign in for web search and more models          │
    /// │   /models    pick a model; the one for your system is marked │
    /// │   /status    account, model, agent and versions              │
    /// ╰──────────────────────────────────────────────────────────────╯
    /// ```
    /// The agent's state at a glance: a green square when it's healthy, the
    /// spinner while it indexes or is first asked, and a red square with what's
    /// wrong otherwise.
    fn agent_mark(&self) -> Span<'static> {
        match self.agent.as_ref().map(|a| a.state.as_str()) {
            Some("healthy") => Span::styled("■", Style::new().fg(Color::Green)),
            None | Some("indexing") => Span::styled(self.spinner(), Style::new().fg(accent())),
            Some(problem) => Span::styled(format!("■ {}", problem), Style::new().fg(Color::Red)),
        }
    }

    /// The card's details, a line each beside the lantern: the name and
    /// version, who's signed in and on which plan, the models, the agent's state and
    /// memory, and the folder docent runs in, shortened to `room`.
    fn card_details(&self, room: usize) -> Vec<Vec<Span<'static>>> {
        let name = vec![
            Span::styled("Docent", Style::new().fg(accent()).add_modifier(Modifier::BOLD)),
            Span::styled(format!(" {}", env!("CARGO_PKG_VERSION")), dim()),
        ];
        // How much memory the enabled models take, which also says it's up;
        // the spinner before it while indexing. Without a figure, the mark
        // alone, as for a problem.
        let state = self.agent.as_ref().map(|a| a.state.as_str());
        let memory = self.agent.as_ref().and_then(|a| a.memory).filter(|_| matches!(state, Some("healthy" | "indexing")));
        let mut agent = Vec::new();
        match memory {
            Some(memory) => {
                if state == Some("indexing") {
                    agent.push(self.agent_mark());
                    agent.push(Span::raw(" "));
                }
                agent.extend(memory_bar(memory));
                agent.push(Span::styled(format!(" {}% memory", memory), dim()));
            }
            None => agent.push(self.agent_mark()),
        }
        let model = match self.enabled_models.as_deref() {
            None => vec![Span::styled("…", dim())],
            Some([]) => {
                let warn = Style::new().fg(Color::Yellow);
                let mut spans = vec![Span::styled("⚠ no model enabled · ", warn), Span::styled("ctrl+o", key_style())];
                spans.push(Span::styled(" to pick one", warn));
                spans
            }
            Some([one]) => vec![Span::raw(one.clone())],
            Some([first, rest @ ..]) => vec![Span::raw(first.clone()), Span::styled(format!(" +{} more", rest.len()), dim())],
        };
        // The plan once the credits are in; the address alone till then.
        let account = match &self.account {
            None => vec![Span::styled("…", dim())],
            Some(Some(who)) => {
                let mut spans = vec![Span::raw(who.clone())];
                if let Some(credits) = &self.credits {
                    spans.push(Span::styled(format!(" ({})", credits.plan_label()), dim()));
                }
                spans
            }
            Some(None) => vec![Span::styled("not signed in · /login", dim())],
        };
        let here = std::env::current_dir().map(|dir| shown_folder(&dir)).unwrap_or_default();
        let folder = vec![Span::styled(fit_path(&here, room), dim())];
        vec![name, account, model, agent, folder]
    }

    fn welcome(&self, width: u16) -> Vec<Line<'static>> {
        let width = width as usize;
        let border = dim();
        // The lantern, in palette slots: the mark alone, no wordmark.
        let color = Color::Indexed;
        let lantern: Vec<Line<'static>> = crate::lantern()
            .into_iter()
            .map(|row| {
                Line::from(
                    row.into_iter()
                        .map(|cell| {
                            let mut style = Style::new();
                            if let Some(fg) = cell.fg {
                                style = style.fg(color(fg));
                            }
                            if let Some(bg) = cell.bg {
                                style = style.bg(color(bg));
                            }
                            Span::styled(cell.ch.to_string(), style)
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        // Room inside the border at most; the card itself is only as wide as
        // what it holds.
        let inner = width.saturating_sub(4);
        // The details beside the lantern from its top row, four columns off
        // its widest, each cut to the room left; under it when that's too
        // little.
        let mark = lantern.iter().map(Line::width).max().unwrap_or(0) + 4;
        let mut body: Vec<Line<'static>> = if inner >= mark + 24 {
            let room = inner - mark;
            let details = self.card_details(room);
            (0..lantern.len().max(details.len()))
                .map(|i| {
                    let mut spans = lantern.get(i).cloned().unwrap_or_default().spans;
                    if let Some(detail) = details.get(i) {
                        let used: usize = spans.iter().map(|s| s.width()).sum();
                        spans.push(Span::raw(" ".repeat(mark.saturating_sub(used))));
                        spans.extend(fit(detail, room));
                    }
                    Line::from(spans)
                })
                .collect()
        } else {
            let details = self.card_details(inner);
            let mut body = lantern;
            body.push(Line::default());
            body.extend(details.iter().map(|d| Line::from(fit(d, inner))));
            body
        };

        // First commands, under the logo and details, when there's room.
        let tips = getting_started();
        if tips.iter().all(|t| t.width() <= inner) {
            body.push(Line::default());
            body.extend(tips);
        }

        // Shrunk to its content, with two columns of margin on the right.
        let inner = (body.iter().map(Line::width).max().unwrap_or(0) + 2).min(inner);
        let rule = "─".repeat(inner + 2);
        let mut lines = vec![Line::styled(format!("╭{}╮", rule), border)];
        let blank = Line::default();
        for line in std::iter::once(&blank).chain(body.iter()) {
            let used = line.width().min(inner);
            let mut spans = vec![Span::styled("│ ", border)];
            spans.extend(line.spans.iter().cloned());
            spans.push(Span::raw(" ".repeat(inner - used)));
            spans.push(Span::styled(" │", border));
            lines.push(Line::from(spans));
        }
        lines.push(Line::styled(format!("╰{}╯", rule), border));
        lines
    }

    /// Remember the conversation as drawn, for copying and for clicking its
    /// links, make the links hyperlinks, and highlight the selection over it.
    /// The footer's actions are kept for clicking too; it isn't selected
    /// over.
    fn keep_shown(&self, frame: &mut Frame, area: Rect, footer: Rect) {
        let buffer = frame.buffer_mut();
        let rows = (area.top()..area.bottom())
            .map(|y| (area.left()..area.right()).map(|x| buffer[(x, y)].symbol().to_string()).collect())
            .collect();
        // Tests read the screen back as text, so they go without the escapes.
        let links = crate::links::apply(buffer, area, !cfg!(test));
        let footer_links = crate::links::apply(buffer, footer, !cfg!(test));
        *self.shown.borrow_mut() = Shown { area, rows, links, footer, footer_links };
        if let Some(selection) = &self.selection {
            for (y, from, to) in selection.rows(area) {
                for x in from..=to {
                    buffer[(x, y)].set_style(Style::new().add_modifier(Modifier::REVERSED));
                }
            }
        }
    }

    /// One entry of the conversation as drawn, after a blank line.
    fn entry_lines(&self, entry: &Entry, width: u16, lines: &mut Vec<Line<'static>>) {
        // A command running in the background is listed under the prompt
        // instead, out of the conversation's way until it ends.
        if matches!(entry, Entry::Shell(s) if s.background && s.ended.is_none()) {
            return;
        }
        lines.push(Line::default());
        match entry {
            Entry::User(text) => {
                for (i, line) in text.lines().enumerate() {
                    let mark = if i == 0 { "> " } else { "  " };
                    lines.push(Line::from(vec![Span::styled(mark, dim()), Span::styled(line.to_string(), dim())]));
                }
            }
            Entry::Reply(reply) => reply_lines(reply, width, lines),
            Entry::Shell(shell) => shell_lines(shell, self.spinner(), SHELL_SHOWN, lines),
            Entry::Ask(_, commands) => ask_lines(commands, width, lines),
            Entry::Notice(text) => {
                lines.push(Line::from(vec![Span::styled("■ ", Style::new().fg(Color::Green)), Span::raw(text.clone())]))
            }
            Entry::Warning(text) => lines.push(Line::from(vec![
                Span::styled("■ ", Style::new().fg(Color::Yellow)),
                Span::styled(text.clone(), dim()),
            ])),
            Entry::Error(text) => lines.push(error_line(text)),
            Entry::Summary(text) => {
                lines.push(Line::from(vec![
                    Span::styled("■ ", Style::new().fg(accent())),
                    Span::styled("Summary", Style::new().add_modifier(Modifier::BOLD)),
                ]));
                for line in prose_lines(text, reply_width(width)) {
                    lines.push(Line::from(std::iter::once(Span::raw("  ")).chain(line.spans).collect::<Vec<_>>()));
                }
            }
            Entry::Finished(took, tokens) => lines.push(Line::styled(finished_line(*took, *tokens), dim())),
            Entry::Setup => lines.push(setup_line(&self.setup)),
        }
    }

    /// The welcome card that opens the conversation, like a first message,
    /// and scrolls away with it, with the tip under it till Esc puts it
    /// away, and the setup's card and failure.
    fn head_lines(&self, width: u16) -> Vec<Line<'static>> {
        let mut lines = self.welcome(width);
        if !self.tip_dismissed {
            lines.extend(tip());
        }
        if let Some(e) = &self.setup.failure {
            lines.push(Line::default());
            lines.push(error_line(e));
        }
        lines
    }

    /// Draw the conversation: only the entries the screen shows, from the
    /// one the scroll position lands in to the last, so a long conversation
    /// costs no more to draw than a short one. Each entry's height is kept
    /// from the last time it was laid out, so the whole is still measured
    /// for scrolling.
    fn draw_conversation(&self, frame: &mut Frame, area: Rect) {
        let width = area.width;
        let rows_of = |lines: &[Line<'static>]| Paragraph::new(lines.to_vec()).wrap(Wrap { trim: false }).line_count(width);
        let head = self.head_lines(width);
        let head_rows = rows_of(&head);
        let mut cache = self.heights.borrow_mut();
        if cache.len() > self.entries.len() {
            cache.clear();
        }
        cache.resize(self.entries.len(), None);
        let heights: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .map(|(i, entry)| {
                // A reply's version is the text it's laid out from: laid
                // out now, so the frame measures and draws the same lines.
                // At the width `reply_lines` draws it at: laid out at
                // another, it was laid out twice a frame, diffs and all,
                // and an idle screen kept a core busy.
                if let Entry::Reply(reply) = entry {
                    reply.layout(reply_width(width));
                }
                match cache[i] {
                    Some((w, version, rows)) if w == width && version == entry_version(entry) => rows,
                    _ => {
                        let mut lines = Vec::new();
                        self.entry_lines(entry, width, &mut lines);
                        let rows = rows_of(&lines);
                        cache[i] = Some((width, entry_version(entry), rows));
                        rows
                    }
                }
            })
            .collect();
        let total = head_rows + heights.iter().sum::<usize>();
        let height = area.height as usize;
        // Anchored to the bottom, just above the prompt: a short conversation
        // sits low and grows upward, as in Claude Code.
        let bottom = total.saturating_sub(height);
        self.scroll_limit.set(bottom.min(u16::MAX as usize) as u16);
        let top = bottom.saturating_sub(self.scroll_back as usize);
        // Back from the last entry to the one that holds row `top`.
        let mut start = total;
        let mut first = self.entries.len();
        while first > 0 && start > top {
            first -= 1;
            start -= heights[first];
        }
        let mut lines = Vec::new();
        if start > top {
            lines.extend(head);
            start = 0;
        }
        for entry in &self.entries[first..] {
            self.entry_lines(entry, width, &mut lines);
        }
        let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
        let drawn = (total.min(height)) as u16;
        let area = Rect { y: area.y + area.height - drawn, height: drawn, ..area };
        frame.render_widget(paragraph.scroll(((top - start).min(u16::MAX as usize) as u16, 0)), area);
    }

    /// Rows the prompt shows at `width`: each line typed, wrapped, up to
    /// `PROMPT_LINES`.
    fn input_rows(&self, width: u16) -> u16 {
        let label = if !self.passwords.is_empty() {
            "password: "
        } else if self.token_entry {
            "token: "
        } else if self.input.starts_with('!') {
            "! "
        } else {
            "> "
        };
        let input = if !self.secret() && self.input.starts_with('!') { &self.input[1..] } else { self.input.as_str() };
        let room = width.saturating_sub(label.len() as u16 + 1) as usize;
        (prompt_rows(input, room).len() as u16).clamp(1, PROMPT_LINES)
    }

    fn draw_input(&self, frame: &mut Frame, area: Rect) {
        // Between two rules across the screen, as in Claude Code; in the
        // brand color while a `!command` is typed, as it runs in the shell.
        let shell = !self.secret() && self.input.starts_with('!');
        // A reply's commands asked about: the prompt is the question, in the
        // card's yellow, until something else is typed.
        let asked = self.asking() && self.input.is_empty();
        let rules = if shell {
            Style::new().fg(accent())
        } else if asked {
            Style::new().fg(Color::Yellow)
        } else {
            dim()
        };
        let block = Block::new().borders(Borders::TOP | Borders::BOTTOM).border_style(rules);
        let inner = block.inner(area);
        let ready = matches!(self.phase, Phase::Ready) && self.project.is_some();
        // A shell command has `!` ahead of it, as Claude Code's shell mode
        // does: the `!` typed is what the mark stands for, so it isn't
        // shown twice, and the cursor moves up with it.
        let label = if !self.passwords.is_empty() {
            "password: "
        } else if self.token_entry {
            "token: "
        } else if shell {
            "! "
        } else if asked {
            "? "
        } else {
            "> "
        };
        let mark = if asked { Color::Yellow } else { accent() };
        let prompt = Span::styled(label, Style::new().fg(mark).bold());
        // A token or password shows as dots.
        let input = if self.secret() {
            "•".repeat(self.input.chars().count())
        } else if shell {
            self.input[1..].to_string()
        } else {
            self.input.clone()
        };
        let cursor = if shell { self.cursor.saturating_sub(1) } else { self.cursor };
        let line = if let Some(ask) = self.passwords.front().filter(|_| input.is_empty()) {
            // What the command asks, as it would in a terminal.
            Line::from(vec![prompt, Span::styled(ask.prompt.clone(), dim())])
        } else if self.token_entry && input.is_empty() {
            Line::from(vec![prompt, Span::styled("paste your Smartloop token", dim())])
        } else if input.is_empty() && !ready && !shell {
            // A shell command runs with no agent, so `!` isn't held up.
            Line::from(vec![prompt, Span::styled("waiting for setup…", dim())])
        } else {
            // Each line typed wraps at the prompt's width, under the text
            // rather than the mark; when there are more rows than room, the
            // rows follow the cursor.
            let indent = label.len() as u16;
            let room = inner.width.saturating_sub(indent + 1) as usize;
            let rows = prompt_rows(&input, room);
            let chars: Vec<char> = input.chars().collect();
            let row = cursor_row(&rows, cursor);
            let col: usize = chars[rows[row].0..cursor.min(chars.len())]
                .iter()
                .map(|c| unicode_width::UnicodeWidthChar::width(*c).unwrap_or(0))
                .sum();
            let first = (row + 1).saturating_sub(inner.height as usize);
            let mut shown = Vec::new();
            for (i, &(start, end)) in rows.iter().enumerate().skip(first).take(inner.height as usize) {
                let mark = if i == 0 { prompt.clone() } else { Span::raw(" ".repeat(indent as usize)) };
                let text: String = chars[start..end].iter().collect();
                let mut spans = vec![mark, Span::raw(text)];
                // Until something's typed, say what the prompt takes.
                if asked {
                    let (root, commands) = self.ask.as_ref().expect("asked");
                    spans.push(Span::styled(run_question(root, commands, room), Style::new().bold()));
                } else if input.is_empty() && shell {
                    spans.push(Span::styled("a command to run in the folder; & at its end runs it in the background", dim()));
                } else if input.is_empty() && !self.secret() {
                    spans.push(Span::styled("Ask anything, or drop a file to attach it", dim()));
                }
                shown.push(Line::from(spans));
                if i == row && matches!(self.overlay, Overlay::None) {
                    let x = inner.x + indent + col as u16;
                    let y = inner.y + (i - first) as u16;
                    frame.set_cursor_position((x.min(inner.right().saturating_sub(1)), y));
                }
            }
            return frame.render_widget(Paragraph::new(shown).block(block), area);
        };
        frame.render_widget(Paragraph::new(line).block(block), area);
    }

    /// `  /models     models: enable, disable, download`, one per matching
    /// command, the highlighted one in the accent color. A table `width` wide: names in
    /// a column as wide as the longest, descriptions wrapped under their
    /// own column. At most `HINT_ROWS` rows show, around the highlighted
    /// one.
    fn hint_lines(&self, width: usize) -> Vec<Line<'static>> {
        let hints = self.command_hints();
        let at = self.hint_at.min(hints.len().saturating_sub(1));
        // Sized over every match, not just those shown, so the column holds
        // still while scrolling.
        let longest = hints.iter().map(|(name, _)| name.chars().count()).max().unwrap_or(0);
        let column = longest.clamp(HINT_NAME_MIN, HINT_NAME_MAX);
        // The mark before the name, and the gap after it.
        let described = width.saturating_sub(column + 4).max(1);
        let rows: Vec<Vec<Line<'static>>> = hints
            .iter()
            .enumerate()
            .map(|(i, (name, what))| {
                let (mark, style) = if i == at {
                    ("› ", Style::new().fg(accent()).bold())
                } else {
                    ("  ", dim())
                };
                let text = if i == at { Style::new() } else { dim() };
                wrap(what, described)
                    .into_iter()
                    .enumerate()
                    .map(|(n, part)| {
                        let lead = if n == 0 {
                            Span::styled(format!("{}{:<column$}  ", mark, truncate(name, column)), style)
                        } else {
                            Span::raw(" ".repeat(column + 4))
                        };
                        Line::from(vec![lead, Span::styled(part, text)])
                    })
                    .collect()
            })
            .collect();
        // Back from the highlighted hint as far as fits, then on after it.
        let mut first = at;
        let mut used = rows.get(at).map_or(0, Vec::len);
        while first > 0 && used + rows[first - 1].len() <= HINT_ROWS {
            first -= 1;
            used += rows[first].len();
        }
        let mut last = at;
        while last + 1 < rows.len() && used + rows[last + 1].len() <= HINT_ROWS {
            last += 1;
            used += rows[last].len();
        }
        rows.into_iter().skip(first).take(last + 1 - first).flatten().collect()
    }

    /// A shell run expanded under the prompt: its command and all it
    /// printed, the end of it when there's more than fits, and how it
    /// ended, or that it runs, with `✕ stop` to click while it does. Gone
    /// with a `/clear`, the key hints show instead.
    fn draw_shell(&self, frame: &mut Frame, area: Rect, id: usize) {
        let Some(shell) = self.shell_of(id) else { return self.draw_footer(frame, area) };
        let mut lines = Vec::new();
        shell_lines(shell, self.spinner(), usize::MAX, &mut lines);
        let mut bar = bar_hints(&[("esc", "close")]);
        if shell.ended.is_none() {
            // The key stops it, and a click on the key's hint too.
            let stop = crate::links::action(Style::new(), &format!("stop/{}", id));
            bar.extend(key_hints(&[("x", "stop")]).into_iter().map(|span| span.patch_style(stop)));
            bar.push(Span::raw(" "));
        }
        let block = panel(&bar);
        let skip = lines.len().saturating_sub(block.inner(area).height as usize);
        frame.render_widget(Paragraph::new(lines).block(block).scroll((skip.min(u16::MAX as usize) as u16, 0)), area);
    }

    /// `ctrl+b`: the commands still running as the footer lists them, the
    /// selected one marked, with the keys that expand or stop it.
    fn draw_jobs(&self, frame: &mut Frame, area: Rect, selected: usize) {
        let block = panel(&bar_hints(&[("↑↓", "select"), ("enter", "output"), ("x", "stop"), ("esc", "close")]));
        frame.render_widget(Clear, area);
        let lines = self.job_lines(block.inner(area), Some(selected));
        frame.render_widget(Paragraph::new(lines).block(block), area);
    }

    /// A row for each command still running, as many as fit `area`: its
    /// first line, which a click expands, and how long it's been. With one
    /// `selected`, a `›` marks it; `/tasks` or `ctrl+b` picks one to stop
    /// or expand from the keyboard, as `/tasks` does in Claude Code.
    fn job_lines(&self, area: Rect, selected: Option<usize>) -> Vec<Line<'static>> {
        let room = area.height as usize;
        let mut lines = Vec::new();
        for (i, job) in self.jobs.iter().enumerate().rev().take(room).rev() {
            let command = job.command.lines().next().unwrap_or_default();
            let background = if self.entries.iter().any(|e| matches!(e, Entry::Shell(s) if s.id == job.id && s.background)) {
                ", background"
            } else {
                ""
            };
            let chosen = selected == Some(i);
            let mark = if chosen { "› " } else { "  " };
            let name = if chosen { Style::new().fg(accent()).bold() } else { key_style() };
            let show = crate::links::action(name, &format!("show/{}", job.id));
            lines.push(Line::from(vec![
                Span::styled(mark, Style::new().fg(accent()).bold()),
                Span::styled(format!("{} ", self.spinner()), dim()),
                Span::styled(truncate(command, (area.width as usize).saturating_sub(30).max(10)), show),
                Span::styled(format!(" ({}{})", format_duration(job.started.elapsed()), background), dim()),
            ]));
        }
        lines
    }

    /// Key hints under the prompt, under the commands still running.
    fn draw_footer(&self, frame: &mut Frame, area: Rect) {
        let mut lines = self.job_lines(Rect { height: area.height.saturating_sub(1), ..area }, None);
        let mut hints = vec![Span::raw("  ")];
        let recent = |at: &Instant| at.elapsed() < Duration::from_secs(2);
        let opened = self.opened.as_ref().filter(|(_, at)| recent(at));
        if let Some((chars, _)) = self.copied.filter(|(_, at)| recent(at)) {
            hints.push(Span::styled("✓ ", Style::new().fg(Color::Green)));
            hints.push(Span::styled(format!("Copied {} characters", chars), dim()));
        } else if let Some((url, _)) = opened {
            let shown = crate::links::file_path(url).map_or_else(|| url.clone(), |p| p.display().to_string());
            hints.push(Span::styled("↗ ", Style::new().fg(Color::Green)));
            hints.push(Span::styled(format!("Opening {}", shown), dim()));
        } else if let Some((path, _)) = self.missing.as_ref().filter(|(_, at)| recent(at)) {
            hints.push(Span::styled("✗ ", Style::new().fg(Color::Yellow)));
            hints.push(Span::styled(format!("File no longer exists: {}", path), dim()));
        } else if self.scroll_back > 0 {
            hints.push(Span::styled(format!("↓ {} lines below  ", self.scroll_back), dim()));
            hints.extend(key_hints(&[("pgdn", "scroll down"), ("end", "latest")]));
        } else if !self.passwords.is_empty() {
            hints.extend(key_hints(&[("enter", "send to the command"), ("esc", "decline")]));
        } else if self.token_entry {
            hints.extend(key_hints(&[("enter", "sign in"), ("esc", "cancel")]));
        } else if self.input.starts_with('!') {
            // Shell mode, said as Claude Code says it, in the rules' color.
            hints.push(Span::styled("! for shell mode", Style::new().fg(accent())));
        } else if self.asking() && self.input.is_empty() {
            hints.extend(key_hints(&[("enter", "run"), ("tab", "always this session"), ("esc", "skip")]));
        } else if self.input.trim() == "/project import" {
            // Asked from the projects panel, or typed: what it wants next.
            hints.push(Span::styled("Drop an exported project's .zip here, or type its path", dim()));
        } else if self.last_esc.is_some_and(|t| t.elapsed() < DOUBLE_ESC) {
            hints.extend(key_hints(&[("esc", "again to clear")]));
        } else if let Some(warning) = self.search_warning(area.width.saturating_sub(2) as usize) {
            // Takes the key hints' place, so a narrow terminal can't hide it.
            hints.extend(warning);
        } else if let Some(notice) = self.update_notice(area.width.saturating_sub(2) as usize) {
            hints.extend(notice);
        } else {
            // A question about a reply's commands, put aside while typing,
            // isn't lost.
            if self.ask.is_some() && !self.secret() {
                hints.push(Span::styled("Commands waiting: clear the prompt to answer  ", Style::new().fg(Color::Yellow)));
            }
            // The rest live under help, as in Claude Code. Esc says what it
            // does now, and isn't shown when it does nothing.
            let mut keys = vec![("enter", if self.turn.is_some() { "queue" } else { "send" })];
            if self.turn.is_some() {
                keys.push(("esc", "interrupt"));
            } else if self.input.is_empty() && self.foreground_job() {
                keys.push(("esc", "stop command"));
            }
            if !self.queued.is_empty() && self.input.is_empty() {
                keys.push(("↑", "unqueue"));
            }
            keys.push(("tab", if self.always_run { "auto-approve on" } else { "auto-approve off" }));
            if !self.jobs.is_empty() {
                keys.push((tasks_key(), "running"));
            }
            keys.push(("?", "shortcuts"));
            hints.extend(key_hints(&keys));
        }
        lines.push(Line::from(hints));
        frame.render_widget(Paragraph::new(lines), area);
    }

    /// From 70% of the month's web searches, the footer says how much of the
    /// budget is gone, and where to get more. It stays one row: the longest
    /// wording that fits in `width` cells, down to a few words.
    fn search_warning(&self, width: usize) -> Option<Vec<Span<'static>>> {
        let usage = self.search.as_ref().filter(|u| u.nearly_exhausted())?;
        let (percent, left) = (usage.percent_used(), usage.remaining().unwrap_or_default());
        let searches = if left == 1 { "search" } else { "searches" };
        let wordings = if usage.exhausted() {
            vec![
                "You are out of AI search credits for this month".to_string(),
                "Out of AI search credits".to_string(),
                "Out of search credits".to_string(),
            ]
        } else {
            vec![
                format!("You have used {}% of your allocated AI search budget · {} {} left", percent, left, searches),
                format!("{}% of AI search budget used · {} left", percent, left),
                format!("AI search {}% used", percent),
            ]
        };
        let upgrade = if usage.plan == "free" { " · /upgrade".chars().count() } else { 0 };
        let text = wordings
            .iter()
            .find(|w| 2 + w.chars().count() + upgrade <= width)
            .unwrap_or(&wordings[wordings.len() - 1])
            .clone();
        let mut spans = vec![Span::styled("⚠ ", Style::new().fg(Color::Yellow)), Span::styled(text, Style::new().fg(Color::Yellow))];
        if upgrade > 0 {
            spans.push(Span::styled(" · ", dim()));
            spans.push(Span::styled("/upgrade", key_style()));
        }
        Some(spans)
    }

    /// A newer release asks to be installed, in place of the key hints:
    /// the longest wording that fits `width`, down to the version alone.
    /// The command is underlined and followed by ⧉, "⧉ copy" where
    /// there's room; a click on either copies it.
    fn update_notice(&self, width: usize) -> Option<Vec<Span<'static>>> {
        let version = self.update.as_ref()?;
        let command = crate::update::upgrade_command();
        const HINT: &str = " copy";
        let long = format!("docent {} is available (you have {}) · upgrade: ", version, env!("CARGO_PKG_VERSION"));
        let short = format!("docent {} is available · upgrade: ", version);
        let wordings = [
            (long.clone(), Some(command), Some(HINT)),
            (short.clone(), Some(command), Some(HINT)),
            (long, Some(command), None),
            (short, Some(command), None),
            (format!("docent {} is available · rerun the installer to upgrade", version), None, None),
            (format!("docent {} available", version), None, None),
        ];
        let size = |(text, command, hint): &(String, Option<&str>, Option<&str>)| {
            // The command's " ⧉" counts with it.
            2 + text.chars().count() + command.map_or(0, |c| c.chars().count() + 2) + hint.map_or(0, |h| h.chars().count())
        };
        let (text, command, hint) = wordings.iter().find(|w| size(w) <= width).unwrap_or(&wordings[wordings.len() - 1]).clone();
        let mut spans = vec![Span::styled("↑ ", Style::new().fg(Color::Yellow)), Span::styled(text, Style::new().fg(Color::Yellow))];
        if let Some(command) = command {
            let copy = |style: Style| crate::links::action(style, "copy/upgrade");
            spans.push(Span::styled(command, copy(key_style().add_modifier(Modifier::UNDERLINED))));
            spans.push(Span::raw(" "));
            spans.push(Span::styled("⧉", copy(key_style())));
            if let Some(hint) = hint {
                spans.push(Span::styled(hint, copy(dim())));
            }
        }
        Some(spans)
    }

    /// The project's models as a list, like Claude Code's model picker:
    /// the selected one marked, each with its state and what it can do.
    /// The models panel's table for `width` columns: its header, the rows'
    /// lines, and the first and last line of the `selected` model's row. A
    /// row has the name (☁ when it can run in the cloud), size, state, what
    /// it can do and a note; one too wide breaks its capabilities and note
    /// onto more lines, under the capabilities.
    fn model_table(&self, list: &[ModelRow], selected: usize, width: usize) -> (Line<'static>, Vec<Line<'static>>, (usize, usize)) {
        let signed_out = self.account == Some(None);
        // A column kept free for the scrollbar.
        let avail = width.saturating_sub(1);
        let parts: Vec<(String, String, String)> = list.iter().map(model_parts).collect();
        let caps = |m: &ModelRow| capability_icons(&m.capabilities);
        // ☁: it can also run in the cloud. A cloud-only one says "cloud"
        // in its Size instead.
        let name = |m: &ModelRow, n: &str| if both_ways(m) { format!("{} ☁", n) } else { n.to_string() };
        let col = |items: &mut dyn Iterator<Item = usize>, title: &str| items.max().unwrap_or(0).max(title.chars().count()) + 2;
        let name_w = col(&mut list.iter().zip(&parts).map(|(m, p)| name(m, &p.1).chars().count()), "Model");
        let size_w = col(&mut parts.iter().map(|p| p.2.chars().count()), "Params");
        // On disk, as Ollama lists it, or for one not down yet, about what
        // it would take; "cloud" for a model only there.
        let disk = |m: &ModelRow| model_disk_size(m).unwrap_or_default();
        let disk_w = if list.iter().any(|m| model_disk_size(m).is_some()) { col(&mut list.iter().map(|m| disk(m).chars().count()), "Size") } else { 0 };
        let caps_w = col(&mut list.iter().map(|m| caps(m).chars().count()), "Caps");
        // The selection mark and the download icon, then the columns.
        let caps_at = 4 + name_w + size_w + disk_w;
        let pad = |text: &str, w: usize| format!("{:<w$}", text, w = w);
        let header = Line::from(vec![Span::styled(
            format!(
                "    {}{}{}{}Note",
                pad("Model", name_w),
                pad("Params", size_w),
                pad(if disk_w > 0 { "Size" } else { "" }, disk_w),
                pad("Caps", caps_w)
            ),
            dim().add_modifier(Modifier::BOLD),
        )]);
        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut chosen_lines = (0, 0);
        for (i, (m, (_, label, size))) in list.iter().zip(&parts).enumerate() {
            let chosen = i == selected;
            // The state in color: on, green; locked, dim; else plain, the
            // selected one bold.
            let mut look = if m.enabled && !locked(m, signed_out) {
                Style::new().fg(Color::Green)
            } else if locked(m, signed_out) {
                dim()
            } else {
                Style::new()
            };
            if chosen {
                look = look.bold();
            }
            let downloading = self.downloads.iter().find(|d| d.model == m.name && !d.finished);
            // Its local copy: ● on disk, ↓ still to download; none for a
            // model only in the cloud.
            let icon = if downloading.is_some() {
                Span::styled("↓ ", Style::new().fg(accent()))
            } else if !m.local {
                Span::raw("  ")
            } else if m.downloaded {
                Span::styled("● ", dim())
            } else {
                Span::styled("↓ ", dim())
            };
            let mut spans = vec![
                Span::styled(if chosen { "› " } else { "  " }, Style::new().fg(accent()).bold()),
                icon,
                Span::styled(pad(&name(m, label), name_w), look),
                Span::styled(pad(size, size_w), look.remove_modifier(Modifier::BOLD)),
                Span::styled(pad(&disk(m), disk_w), dim()),
            ];
            // One note at most, the one that matters most.
            let note: Option<(String, Style)> = if let Some(d) = downloading {
                Some((
                    match d.list.active() {
                        Some(StepRow { bytes: Some((done, total)), .. }) if *total > 0 => format!("downloading {}%", done * 100 / total),
                        // A phase in place of the bar, such as "verifying…".
                        Some(StepRow { detail, .. }) if !detail.is_empty() => {
                            format!("{} {}", detail.trim_end_matches('…'), self.spinner())
                        }
                        _ => format!("downloading {}", self.spinner()),
                    },
                    Style::new().fg(accent()),
                ))
            } else if locked(m, signed_out) {
                // Signed in but still locked: the plan, not the sign-in, is what's missing.
                Some(((if self.search.is_some() { "pro plan" } else { "sign in to use" }).to_string(), Style::new().fg(Color::Yellow)))
            } else if cloud_instead(m) && !m.enabled {
                Some(("too big here: runs in cloud".to_string(), dim()))
            } else if m.local && !m.fits && !m.downloaded && !(m.enabled && m.cloud) {
                Some(("too big".to_string(), Style::new().fg(Color::Yellow)))
            } else if m.local && m.recommended && !m.enabled {
                Some(("recommended".to_string(), Style::new().fg(Color::Green)))
            } else {
                None
            };
            let mut more = Vec::new();
            if m.thinking == Some(false) {
                more.push("reasoning off");
            }
            if m.overridden {
                more.push("capabilities set here");
            }
            let more = more.join(" · ");
            // The capabilities, the note and the rest, each a group of words.
            let mut groups: Vec<(String, Style)> = vec![(caps(m), dim())];
            let has_note = note.is_some();
            if let Some(note) = note {
                groups.push(note);
            }
            if !more.is_empty() {
                groups.push((if has_note { format!("· {}", more) } else { more }, dim()));
            }
            let tail: usize = groups.iter().skip(1).map(|(t, _)| t.chars().count() + 1).sum();
            chosen_lines.0 = if chosen { lines.len() } else { chosen_lines.0 };
            if caps_at + caps_w + tail <= avail {
                // Fits: in its columns.
                for (j, (text, style)) in groups.into_iter().enumerate() {
                    let text = match j {
                        0 => pad(&text, caps_w),
                        1 if has_note => text,
                        _ => format!(" {}", text),
                    };
                    spans.push(Span::styled(text, style));
                }
                lines.push(Line::from(spans));
            } else {
                // Too wide: word by word, a line under the capabilities for
                // what doesn't fit, or further left when that leaves little.
                // The note under its column when the capabilities fit.
                let note_at = caps_at + caps_w;
                let (indent, rest) = if note_at + 12 <= avail {
                    let mut rest = groups.into_iter();
                    if let Some((text, style)) = rest.next() {
                        spans.push(Span::styled(pad(&text, caps_w), style));
                    }
                    (note_at, rest.collect::<Vec<_>>())
                } else if avail.saturating_sub(caps_at) >= 16 {
                    (caps_at, groups)
                } else {
                    (4, groups)
                };
                let mut used = if indent == note_at { note_at } else { caps_at };
                let mut gap = "";
                for (text, style) in rest.into_iter().filter(|(t, _)| !t.is_empty()) {
                    for word in text.split(' ') {
                        let need = gap.len() + word.chars().count();
                        if used + need > avail && used > indent {
                            lines.push(Line::from(std::mem::take(&mut spans)));
                            spans.push(Span::raw(" ".repeat(indent)));
                            used = indent;
                            gap = "";
                        }
                        let piece = format!("{}{}", gap, word);
                        used += piece.chars().count();
                        spans.push(Span::styled(piece, style));
                        gap = " ";
                    }
                    gap = "  ";
                }
                lines.push(Line::from(spans));
            }
            if chosen {
                chosen_lines.1 = lines.len() - 1;
            }
        }
        (header, lines, chosen_lines)
    }

    fn draw_models(&self, frame: &mut Frame, area: Rect, rows: &Option<Result<Vec<ModelRow>, String>>, selected: usize) {
        let chosen = match rows {
            Some(Ok(list)) => list.get(selected),
            _ => None,
        };
        let downloading =
            chosen.is_some_and(|m| self.downloads.iter().any(|d| d.model == m.name && !d.finished));
        let signed_out = self.account == Some(None);
        let block = panel(&models_footer(chosen, downloading, signed_out));
        frame.render_widget(Clear, area);
        let list = match rows {
            None => return frame.render_widget(Paragraph::new(format!(" Loading models {}", self.spinner())).block(block), area),
            Some(Err(e)) => return frame.render_widget(Paragraph::new(e.clone()).block(block).wrap(Wrap { trim: false }), area),
            Some(Ok(list)) => list,
        };
        let inner = block.inner(area);
        let (header, lines, (first, last)) = self.model_table(list, selected, inner.width as usize);
        // The header stays put; more rows than fit the room under it
        // scroll, keeping the selected model in view, with a scrollbar to
        // say there's more.
        frame.render_widget(block, area);
        let key = model_key(inner.width as usize);
        let [head, body, key_area] =
            Layout::vertical([Constraint::Length(1), Constraint::Fill(1), Constraint::Length(key.len() as u16)]).areas(inner);
        frame.render_widget(Paragraph::new(header), head);
        frame.render_widget(Paragraph::new(key), key_area);
        let total = lines.len();
        let room = body.height as usize;
        // The selected model's last line in view, then its first.
        let skip = (last + 1).saturating_sub(room).min(first);
        frame.render_widget(Paragraph::new(lines).scroll((skip.min(u16::MAX as usize) as u16, 0)), body);
        if total > room {
            let mut state = ScrollbarState::new(total.saturating_sub(room)).position(skip);
            let bar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(Some("↑"))
                .end_symbol(Some("↓"))
                .track_symbol(Some("│"))
                .thumb_symbol("┃")
                .style(dim());
            frame.render_stateful_widget(bar, body, &mut state);
        }
    }

    fn draw_mcp(&self, frame: &mut Frame, area: Rect, rows: &Option<Result<Vec<mcp::Server>, String>>, selected: usize) {
        let block = panel(&bar_hints(&[("↑↓", "select"), ("ctrl+d", "remove"), ("ctrl+r", "refresh"), ("esc", "close")]));
        frame.render_widget(Clear, area);
        let list = match rows {
            None => return frame.render_widget(Paragraph::new(format!(" Loading MCP servers {}", self.spinner())).block(block), area),
            Some(Err(e)) => return frame.render_widget(Paragraph::new(e.clone()).block(block).wrap(Wrap { trim: false }), area),
            Some(Ok(list)) if list.is_empty() => {
                let line = Line::from(vec![
                    Span::styled("No MCP servers yet; add one with ", dim()),
                    Span::styled("/mcp add <url>", key_style()),
                ]);
                return frame.render_widget(Paragraph::new(line).block(block), area);
            }
            Some(Ok(list)) => list,
        };
        let name_width = list.iter().map(|s| s.name.chars().count()).max().unwrap_or(0).min(28) + 2;
        let lines: Vec<Line> = list
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let chosen = i == selected;
                let mut spans = vec![
                    Span::styled(if chosen { "› " } else { "  " }, Style::new().fg(accent()).bold()),
                    Span::styled(
                        format!("{:<w$}", truncate(&s.name, name_width - 2), w = name_width),
                        if chosen { Style::new().fg(accent()).bold() } else { Style::new() },
                    ),
                ];
                let state = match s.state.as_str() {
                    "provisioning" => Span::styled(format!("connecting {}", self.spinner()), Style::new().fg(accent())),
                    "failed" => Span::styled("✗ failed", Style::new().fg(Color::Red)),
                    _ => Span::styled(
                        format!("✓ {} tool{}", s.tools, if s.tools == 1 { "" } else { "s" }),
                        Style::new().fg(Color::Green),
                    ),
                };
                let state_width = state.width();
                spans.push(state);
                spans.push(Span::raw(" ".repeat(16usize.saturating_sub(state_width))));
                match (&s.error, s.state.as_str()) {
                    (Some(error), "failed") => spans.push(Span::styled(error.clone(), Style::new().fg(Color::Red))),
                    _ => spans.push(Span::styled(s.location.clone(), dim())),
                }
                Line::from(spans)
            })
            .collect();
        frame.render_widget(Paragraph::new(lines).block(block), area);
    }

    /// The projects to switch to, the one in use marked, each with its
    /// description; "+ New project" and "+ Import project" last.
    fn draw_workspaces(
        &self,
        frame: &mut Frame,
        area: Rect,
        rows: &Option<Result<Vec<crate::workspaces::Workspace>, String>>,
        selected: usize,
    ) {
        let block = panel(&bar_hints(&[("↑↓", "select"), ("enter", "use"), ("ctrl+r", "refresh"), ("esc", "close")]));
        frame.render_widget(Clear, area);
        let list = match rows {
            None => return frame.render_widget(Paragraph::new(format!(" Loading workspaces {}", self.spinner())).block(block), area),
            Some(Err(e)) => return frame.render_widget(Paragraph::new(format!(" {e}")).block(block).wrap(Wrap { trim: false }), area),
            Some(Ok(list)) => list,
        };
        let current = crate::workspaces::current();
        let on_local = crate::remote::get().is_none();
        let name_width = list.iter().map(|w| w.name.chars().count()).max().unwrap_or(0).clamp(12, 40) + 2;
        let row = |i: usize, name: &str, state: Span<'static>, rest: Vec<Span<'static>>| {
            let chosen = i == selected;
            let mut spans = vec![
                Span::styled(if chosen { "› " } else { "  " }, Style::new().fg(accent()).bold()),
                Span::styled(
                    format!("{:<w$}", truncate(name, name_width - 2), w = name_width),
                    if chosen { Style::new().fg(accent()).bold() } else { Style::new() },
                ),
            ];
            let state_width = state.width();
            spans.push(state);
            spans.push(Span::raw(" ".repeat(12usize.saturating_sub(state_width))));
            spans.extend(rest);
            Line::from(spans)
        };
        let mut lines: Vec<Line> = list
            .iter()
            .enumerate()
            .map(|(i, w)| {
                let state = if current.as_deref() == Some(w.name.as_str()) {
                    Span::styled("✓ current", Style::new().fg(Color::Green))
                } else if w.default {
                    Span::styled("default", dim())
                } else {
                    Span::raw("")
                };
                let (status, color) = match w.status.as_deref() {
                    Some("running") if w.url_ready => ("running", Color::Green),
                    Some("running") | Some("pending") => ("starting", Color::Yellow),
                    Some(other) => (other, Color::Yellow),
                    None => ("stopped", Color::DarkGray),
                };
                let mut rest = vec![Span::styled(format!("{status:<10}"), Style::new().fg(color))];
                if !w.description.is_empty() {
                    rest.push(Span::styled(w.description.clone(), dim()));
                }
                if let Some(model) = &w.base_model {
                    let gap = if w.description.is_empty() { "" } else { "  " };
                    rest.push(Span::styled(format!("{gap}[{model}]"), dim()));
                }
                row(i, &w.name, state, rest)
            })
            .collect();
        let state = if on_local { Span::styled("✓ current", Style::new().fg(Color::Green)) } else { Span::raw("") };
        lines.push(row(list.len(), "This machine", state, vec![Span::styled("the agent on this computer", dim())]));
        frame.render_widget(Paragraph::new(lines).block(block), area);
    }

    fn draw_projects(
        &self,
        frame: &mut Frame,
        area: Rect,
        rows: &Option<Result<Vec<Project>, String>>,
        selected: usize,
        deleting: bool,
    ) {
        let list = rows.as_ref().and_then(|r| r.as_ref().ok());
        let hint = match list.and_then(|l| l.get(selected)).filter(|_| deleting) {
            Some(project) => {
                let mut spans = vec![Span::raw(" "), Span::styled(format!("Delete {}? ", project.name), Style::new().fg(Color::Red))];
                spans.extend(key_hints(&[("ctrl+d", "delete"), ("esc", "cancel")]));
                spans.push(Span::raw(" "));
                spans
            }
            None => bar_hints(&[
                ("↑↓", "select"),
                ("enter", "switch"),
                ("ctrl+n", "new"),
                ("ctrl+d", "delete"),
                ("ctrl+r", "refresh"),
                ("esc", "close"),
            ]),
        };
        let block = panel(&hint);
        frame.render_widget(Clear, area);
        let list = match rows {
            None => return frame.render_widget(Paragraph::new(format!(" Loading projects {}", self.spinner())).block(block), area),
            Some(Err(e)) => return frame.render_widget(Paragraph::new(e.clone()).block(block).wrap(Wrap { trim: false }), area),
            Some(Ok(list)) => list,
        };
        let current = self.project.as_ref().map(|(id, _)| id.as_str());
        let name_width = list.iter().map(|p| p.name.chars().count()).max().unwrap_or(0).min(40) + 2;
        let mut lines: Vec<Line> = list
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let chosen = i == selected;
                let mut spans = vec![
                    Span::styled(if chosen { "› " } else { "  " }, Style::new().fg(accent()).bold()),
                    Span::styled(
                        format!("{:<w$}", truncate(&p.name, name_width - 2), w = name_width),
                        if chosen { Style::new().fg(accent()).bold() } else { Style::new() },
                    ),
                ];
                let state = match (current == Some(p.id.as_str()), p.system) {
                    (true, _) => Span::styled("✓ current", Style::new().fg(Color::Green)),
                    (false, true) => Span::styled("system", dim()),
                    (false, false) => Span::raw(""),
                };
                let state_width = state.width();
                spans.push(state);
                spans.push(Span::raw(" ".repeat(12usize.saturating_sub(state_width))));
                spans.push(Span::styled(p.description.clone(), dim()));
                Line::from(spans)
            })
            .collect();
        for (i, label) in ["+ New project", "+ Import project"].into_iter().enumerate() {
            let chosen = selected == list.len() + i;
            lines.push(Line::from(vec![
                Span::styled(if chosen { "› " } else { "  " }, Style::new().fg(accent()).bold()),
                Span::styled(label, if chosen { Style::new().fg(accent()).bold() } else { dim() }),
            ]));
        }
        frame.render_widget(Paragraph::new(lines).block(block), area);
    }

    /// Who's signed in, the project and session, the agent, its model and
    /// process, and the versions.
    fn status_panel_lines(&self, rows: &Option<Vec<(String, String)>>) -> Vec<Line<'static>> {
        let project = self.project.as_ref().map_or("…".to_string(), |(_, name)| name.clone());
        let mut all = vec![("project".to_string(), project), ("session".to_string(), self.session.clone())];
        match rows {
            Some(rows) => all.extend(rows.iter().cloned()),
            None => all.push(("agent".to_string(), format!("asking the agent {}", self.spinner()))),
        }
        all.into_iter()
            .map(|(label, value)| Line::from(vec![Span::styled(format!(" {:<10}", label), dim()), Span::raw(value)]))
            .collect()
    }

    /// `/usage`: this month's credits, one pool for cloud models and web
    /// searches, read as Studio's "Plan & usage" card: the bar fills as
    /// they're spent, and stays full and muted when they're unlimited.
    ///
    /// ```text
    ///  Credits     ███████░░░░░░░░░░░░░░░░░░░░░░░  24% used
    ///              480 of 2,000 credits used
    ///              3 calls · 12,000 tokens · Pro · resets Dec 1
    ///              credits cover cloud models and web searches; local models are always free
    ///              /upgrade to Plus for more credits a month
    /// ```
    fn usage_panel_lines(&self, loading: bool) -> Vec<Line<'static>> {
        let label = |text: &str| Span::styled(format!(" {:<12}", text), dim());
        let indent = || Span::raw(format!(" {:<12}", ""));
        let Some(credits) = self.credits.as_ref() else {
            let text = if loading {
                format!("asking the agent {}", self.spinner())
            } else {
                "sign in with /login to see your usage".to_string()
            };
            return vec![Line::from(vec![label("Credits"), Span::styled(text, dim())])];
        };
        let mut lines = Vec::new();
        let mut head = vec![label("Credits")];
        match credits.fraction_used() {
            Some(fraction) => {
                let color = if credits.exhausted() {
                    Color::Red
                } else if credits.low() {
                    Color::Yellow
                } else {
                    accent()
                };
                head.push(Span::styled(progress::bar(fraction, USAGE_BAR), Style::new().fg(color)));
                head.push(Span::styled(format!("  {} used", credits.percent()), key_style()));
                if credits.exhausted() || credits.low() {
                    let flag = if credits.exhausted() { " · allowance used" } else { " · running low" };
                    head.push(Span::styled(flag, Style::new().fg(color)));
                }
            }
            None => {
                // Nothing to fill toward: a full, muted bar, as Studio draws it.
                head.push(Span::styled(progress::bar(1.0, USAGE_BAR), dim()));
                let used = credits.amounts().unwrap_or_else(|| "unlimited".to_string());
                head.push(Span::styled(format!("  {}", used), key_style()));
                if credits.amounts().is_some() {
                    head.push(Span::styled(" · unlimited", dim()));
                }
            }
        }
        lines.push(Line::from(head));
        // Metered with the amounts given: what's spent of what's allowed.
        if let Some(amounts) = credits.amounts().filter(|_| !credits.unmetered()) {
            lines.push(Line::from(vec![indent(), Span::styled(amounts, Style::new())]));
        }
        lines.push(Line::from(vec![indent(), Span::styled(credits.detail(), dim())]));
        lines.push(Line::from(vec![indent(), Span::styled(credits.note(), dim())]));
        // The plans with somewhere to go: Pro and Plus for free, Plus for Pro.
        let more = match credits.plan.as_str() {
            "free" => Some(" to Pro or Plus for more credits a month"),
            "paid" => Some(" to Plus for more credits a month"),
            _ => None,
        };
        if let Some(more) = more {
            lines.push(Line::from(vec![indent(), Span::styled("/upgrade", key_style()), Span::styled(more, dim())]));
        }
        lines
    }

    fn spinner(&self) -> &'static str {
        SPINNER[self.ticks % SPINNER.len()]
    }
}

/// The project chatted in at home: the system one, general_chat, never what
/// the last folder left current; without one, the current, else the first.
fn home_project(projects: &[serde_json::Value]) -> Option<&serde_json::Value> {
    let flag = |p: &&serde_json::Value, k: &str| p[k].as_bool().unwrap_or_default();
    let ours = || projects.iter().filter(|p| crate::is_docents(p));
    ours().find(|p| flag(p, "system")).or_else(|| ours().find(|p| flag(p, "current"))).or_else(|| ours().next())
}

/// The project a folder never linked gets, named after it: one already so
/// named, by id, when it has no folder of its own (`has_folder`); else a
/// new one, numbered past any name taken.
fn adopted(folder: &str, taken: &[(String, String)], has_folder: impl Fn(&str) -> bool) -> (String, Option<String>) {
    if let Some((id, _)) = taken.iter().find(|(_, name)| name == folder)
        && !has_folder(id)
    {
        return (folder.to_string(), Some(id.clone()));
    }
    let mut name = folder.to_string();
    let mut n = 2;
    while taken.iter().any(|(_, t)| *t == name) {
        name = format!("{}-{}", folder, n);
        n += 1;
    }
    (name, None)
}

/// What of an entry its height depends on: a reply's text as last laid
/// out, with its warnings, citations and end; a shell entry's output
/// having come. The rest never change.
///
/// Heights are kept by the entry's place in the list, and entries come
/// out of it (an answered question, a finished run): what's in a place
/// changes, so the version tells entries apart by kind and content, not
/// only by how far they've come.
fn entry_version(entry: &Entry) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::mem::discriminant(entry).hash(&mut h);
    match entry {
        Entry::Reply(reply) => {
            let laid_out = reply.rendered.borrow().as_ref().map_or(0, |(len, ..)| *len);
            (laid_out, reply.text.len(), reply.warnings.len(), reply.citations.len(), reply.stats.is_some(), reply.ended.is_some()).hash(&mut h);
        }
        Entry::Shell(shell) => (shell.id, shell.output.len(), shell.ended.is_some()).hash(&mut h),
        Entry::Ask(root, commands) => (root, commands).hash(&mut h),
        Entry::User(text) | Entry::Notice(text) | Entry::Warning(text) | Entry::Error(text) | Entry::Summary(text) => {
            text.hash(&mut h)
        }
        Entry::Finished(took, tokens) => (took, tokens).hash(&mut h),
        Entry::Setup => {}
    }
    h.finish()
}

/// The capabilities a `/models <name> caps` list names: `auto` for none
/// of our own, else names split on commas, lower-cased.
fn capability_list(list: &str) -> Result<Vec<String>, String> {
    if list.eq_ignore_ascii_case("auto") {
        return Ok(Vec::new());
    }
    let caps: Vec<String> = list.split(',').map(|c| c.trim().to_lowercase()).filter(|c| !c.is_empty()).collect();
    if caps.is_empty() {
        return Err("Name the capabilities, as in /models <name> caps text,vision,reasoning; or auto".to_string());
    }
    Ok(caps)
}

/// The kind of code project at `root`, as in "Rust", when prompts there are
/// answered with code: by its mark when it has one (set when it was
/// linked), else by its files: a manifest, or with none, scripts at its
/// top.  Without the scripts a repository of shell scripts was no code
/// project, so a follow-up there that named no file ("apply the changes")
/// went as plain chat: no word on how to give files, and none written.
fn code_kind(root: &std::path::Path) -> Option<&'static str> {
    match docent::kind(root) {
        Some(docent::Kind::Code) => Some(files::project_kind(root).unwrap_or("code")),
        Some(docent::Kind::Documents) => None,
        None => files::project_kind(root).or_else(|| files::script_kind(root)),
    }
}

/// The folder the working directory is part of.
fn folder_root() -> Option<std::path::PathBuf> {
    let root = docent::root(&std::env::current_dir().ok()?);
    Some(std::fs::canonicalize(&root).unwrap_or(root))
}

/// The folder of `project`: the one it was last linked to, else the
/// working directory's when that's linked to it.
fn project_root(project: &str) -> Option<std::path::PathBuf> {
    docent::folder(project).or_else(|| folder_root().filter(|root| docent::linked(root).is_some_and(|l| l.project == project)))
}

/// The width a reply's body is laid out at in a conversation `width`
/// wide: less its `■ ` margin.
fn reply_width(width: u16) -> u16 {
    width.saturating_sub(2)
}

/// A reply as Claude Code lays one out: the answer under a `■` (square, like the setup blocks), its
/// sources, then `⎿` with the model that answered and how it went.
fn reply_lines(reply: &Reply, width: u16, lines: &mut Vec<Line<'static>>) {
    for warning in &reply.warnings {
        lines.push(Line::from(vec![
            Span::styled("■ ", Style::new().fg(Color::Yellow)),
            Span::styled(warning.clone(), dim()),
        ]));
    }
    for (i, line) in reply.body(reply_width(width)).into_iter().enumerate() {
        let mark = if i == 0 { Span::raw("■ ") } else { Span::raw("  ") };
        lines.push(Line::from(std::iter::once(mark).chain(line.spans).collect::<Vec<_>>()));
    }
    if !reply.citations.is_empty() {
        lines.push(Line::default());
        lines.push(Line::styled("  References", dim()));
        for (i, reference) in reply.citations.iter().enumerate() {
            let mut spans = vec![Span::styled(format!("  [{}] ", i + 1), dim())];
            match &reference.target {
                Some(target) => spans.push(Span::styled(reference.label.clone(), crate::links::style(target))),
                None => spans.extend(crate::links::linkify(&reference.label, Style::new())),
            }
            lines.push(Line::from(spans));
        }
    }
    match (&reply.ended, &reply.stats) {
        (Some(why), _) => lines.push(Line::from(vec![
            Span::styled("  ⎿  ", dim()),
            Span::styled(why.clone(), Style::new().fg(Color::Red)),
        ])),
        (None, Some(stats)) => {
            let mut summary = stats.summary().replace(", ", " · ");
            if let Some(model) = &reply.model {
                summary = format!("{} · {}", model, summary);
            }
            lines.push(Line::styled(format!("  ⎿  {}", summary), dim()));
        }
        (None, None) => {}
    }
}

/// The model in the agent's "Selected sl-mini for the response".
/// The prompt's rows: each line of `text` wrapped to `room` cells, at the
/// last space that fits when there is one, as `(start, end)` char offsets
/// into `text`. A line break is a char of its own, on no row.
fn prompt_rows(text: &str, room: usize) -> Vec<(usize, usize)> {
    let room = room.max(1);
    let chars: Vec<char> = text.chars().collect();
    let mut rows = Vec::new();
    let mut start = 0;
    loop {
        let end = chars[start..].iter().position(|c| *c == '\n').map_or(chars.len(), |i| start + i);
        // This line, cut into rows.
        let mut at = start;
        loop {
            let mut width = 0;
            let mut cut = at;
            while cut < end {
                let w = unicode_width::UnicodeWidthChar::width(chars[cut]).unwrap_or(0);
                if width + w > room {
                    break;
                }
                width += w;
                cut += 1;
            }
            if cut >= end {
                rows.push((at, end));
                break;
            }
            // Back to just after the last space, so a word isn't split.
            if let Some(space) = chars[at..cut].iter().rposition(|c| *c == ' ').filter(|i| *i > 0) {
                cut = at + space + 1;
            }
            rows.push((at, cut));
            at = cut;
        }
        if end >= chars.len() {
            return rows;
        }
        start = end + 1;
    }
}

/// The row `cursor` (a char offset) is on. At a wrap, the cursor goes to
/// the start of the next row.
fn cursor_row(rows: &[(usize, usize)], cursor: usize) -> usize {
    rows.iter().rposition(|(start, _)| *start <= cursor).unwrap_or(0)
}

/// With no model enabled, which to pick: the one the agent suggests, its
/// base model's choice for this machine. `None` when one is enabled already
/// or the agent suggests none.
fn recommended_pick(models: &[ModelRow]) -> Option<&ModelRow> {
    models.iter().find(|m| m.suggested && m.accessible)
}

fn model_nudge(models: &[ModelRow]) -> Option<String> {
    if models.is_empty() || models.iter().any(|m| m.enabled) {
        return None;
    }
    Some(match recommended_pick(models) {
        Some(m) => format!(
            "No models enabled yet: pick at least one. Recommended for your system: {} · /models (ctrl+o)",
            m.label()
        ),
        None => "No models enabled yet: pick at least one · /models (ctrl+o)".to_string(),
    })
}

/// Lines of output a `!command` shows, from its end; the agent gets more.
const SHELL_SHOWN: usize = 20;

/// Models PageUp and PageDown move by in the models panel.
const MODELS_PAGE: usize = 5;
/// How many times a reply's failed command is sent back to be fixed.
const COMMAND_ROUNDS: u32 = 3;
/// Characters before a chunk looked at again for call markup, so a tag
/// split between two chunks is still found.
const MARKUP_TAIL: usize = 64;

/// The largest char boundary of `text` at `at` or before it.
fn floor_boundary(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// Characters of a tool call's output the agent gets, its start and end.
const TOOL_KEPT: usize = 6000;
/// A tool call's result when the user skips its command.
const TOOL_DECLINED: &str = "The user declined to run this command, so it wasn't run. Don't run it again; go on \
                             without it, or say what you'd need.";
/// A tool call's result when its command would change a file of the
/// project (`{}`): files are written from the reply, so it isn't run.
const TOOL_WRITES_FILES: &str = "Not run: this command changes {} through the shell, and the project's files are \
                                 changed only from your reply. Give each change to a file that's there as an `edit` \
                                 block of SEARCH/REPLACE pairs, and a new file whole as a `cat > path <<'EOF'` heredoc \
                                 in a fenced `sh` block, as the instructions describe. They're written when your reply \
                                 ends; then the commands in its `sh` blocks run, such as the build or the tests, and \
                                 their output comes back to you.";
/// Characters of output the agent gets, from its end.
const SHELL_KEPT: usize = 8000;

/// How long a background command (`… &`) is watched before what waits on
/// it goes on: a failure that comes at once, as a missing script, is still
/// caught.
const BACKGROUND_GRACE: Duration = Duration::from_secs(3);
/// How often a running command's output goes to the screen, at most.
const FLUSH: Duration = Duration::from_millis(100);
/// Bytes of a running command's output kept, from its end: a dev server's
/// log doesn't grow without end.
const RAW_KEPT: usize = 64 * 1024;
/// How long a stopped command gets to end on its own before it's killed.
const KILL_AFTER: Duration = Duration::from_secs(3);

/// Run `command` with the platform's shell, its stdin closed, in `dir` or
/// the working directory, on a thread of its own: what it printed, as a
/// terminal would show it, and how it ended. As it runs, its output goes
/// to the screen as `Printed`, and its process id as `Started`, so a stop
/// can end it. `background`, it's given `BACKGROUND_GRACE` to fail; still
/// running then, this returns `None` with its output so far, and its end
/// comes to the app as a `Shell` event.
fn run_command(command: &str, dir: Option<&std::path::Path>, background: bool, report: Report) -> (String, Option<Ended>) {
    let (settled_tx, settled) = std::sync::mpsc::channel();
    let (command, dir) = (command.to_string(), dir.map(std::path::Path::to_path_buf));
    std::thread::spawn(move || stream(&command, dir.as_deref(), background, &report, settled_tx));
    settled.recv().unwrap_or_else(|_| ("Failed to run".to_string(), Some(Ended::Killed)))
}

/// `run_command`'s thread. The shell runs in a process group of its own,
/// so a stop ends what it started too. `settled` gets the end, or the
/// output so far once a background command outlives its grace; after
/// that, the end goes to the app as `Shell`.
fn stream(
    command: &str,
    dir: Option<&std::path::Path>,
    background: bool,
    report: &Report,
    settled: std::sync::mpsc::Sender<(String, Option<Ended>)>,
) {
    // Stopped before its turn came, as in a reply's chain.
    if report.stopped.load(Ordering::Relaxed) {
        let _ = settled.send((String::new(), Some(Ended::Stopped)));
        return;
    }
    let [program, args @ ..] = &files::command_shell()[..] else { unreachable!("a shell program") };
    let mut shell = std::process::Command::new(program);
    shell.args(args);
    if let Some(dir) = dir {
        shell.current_dir(dir);
    }
    // In a session of its own, with no terminal: nothing it starts can
    // read from the one docent draws on, where the kernel stopped it for
    // reading from a background group (a `sudo` asking for a password)
    // and it showed as running for ever. Reading from stdin gets an end
    // instead, and a `sudo` asks at docent's prompt (`COMMAND_ENV`). Its
    // process group is its own as well, so a stop ends what it started.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe, the one call made between
        // fork and exec.
        unsafe {
            shell.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    if let Some(env) = COMMAND_ENV.get() {
        shell.envs(env.iter().map(|(k, v)| (k, v)));
    }
    let mut child = match shell
        .arg(traced(command))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            let _ = settled.send((format!("Failed to run: {}", e), Some(Ended::Exited(127))));
            return;
        }
    };
    let pid = child.id();
    let _ = report.tx.send(AppEvent::Started(report.id, pid));
    // Both pipes are read on threads of their own, into one stream of
    // chunks, as they come.
    let (chunks_tx, chunks) = std::sync::mpsc::channel::<Vec<u8>>();
    let pipes: [Option<Box<dyn std::io::Read + Send>>; 2] =
        [child.stdout.take().map(|p| Box::new(p) as _), child.stderr.take().map(|p| Box::new(p) as _)];
    for mut pipe in pipes.into_iter().flatten() {
        let chunks_tx = chunks_tx.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = pipe.read(&mut buf) {
                if n == 0 || chunks_tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
    }
    drop(chunks_tx);
    let text = |raw: &[u8]| strip_ansi(&String::from_utf8_lossy(raw)).trim_end().to_string();
    let started = Instant::now();
    let mut raw: Vec<u8> = Vec::new();
    let (mut dirty, mut flushed) = (false, Instant::now());
    let mut detached = false;
    let mut exited = None;
    let mut stopping: Option<Instant> = None;
    let mut killed = false;
    loop {
        match chunks.recv_timeout(FLUSH) {
            Ok(chunk) => {
                raw.extend(chunk);
                if raw.len() > 2 * RAW_KEPT {
                    let from = raw.len() - RAW_KEPT;
                    let cut = raw[from..].iter().position(|&b| b == b'\n').map_or(from, |i| from + i + 1);
                    raw.drain(..cut);
                }
                dirty = true;
            }
            // The shell gone and nothing more coming: what still holds the
            // pipes is something it left behind, not waited for.
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if exited.is_some() => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if dirty && flushed.elapsed() >= FLUSH {
            let _ = report.tx.send(AppEvent::Printed(report.id, text(&raw)));
            (dirty, flushed) = (false, Instant::now());
        }
        if exited.is_none() {
            exited = child.try_wait().ok().flatten();
        }
        if background && !detached && started.elapsed() >= BACKGROUND_GRACE {
            detached = true;
            let _ = settled.send((text(&raw), None));
        }
        if report.stopped.load(Ordering::Relaxed) {
            match stopping {
                None => {
                    stopping = Some(Instant::now());
                    terminate(pid, false);
                }
                Some(since) if !killed && since.elapsed() >= KILL_AFTER => {
                    killed = true;
                    terminate(pid, true);
                }
                _ => {}
            }
        }
    }
    let status = exited.or_else(|| child.wait().ok());
    let ended = if report.stopped.load(Ordering::Relaxed) {
        Ended::Stopped
    } else {
        match status.and_then(|s| s.code()) {
            Some(code) => Ended::Exited(code),
            None => Ended::Killed,
        }
    };
    let output = text(&raw);
    if detached {
        let _ = report.tx.send(AppEvent::Shell(report.id, output, Some(ended)));
    } else {
        let _ = settled.send((output, Some(ended)));
    }
}

/// End the shell of `pid` and what it started: its process group, with
/// SIGTERM, or SIGKILL when `hard`.
#[cfg(unix)]
fn terminate(pid: u32, hard: bool) {
    let signal = if hard { libc::SIGKILL } else { libc::SIGTERM };
    // SAFETY: a plain system call, on a process group we started.
    unsafe {
        libc::kill(-(pid as i32), signal);
    }
}

/// End the shell of `pid` and its process tree.
#[cfg(windows)]
fn terminate(pid: u32, _hard: bool) {
    let _ = std::process::Command::new("taskkill")
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Who docent's commits are co-authored by, as git and GitHub read it.
const CO_AUTHOR: &str = "Co-authored-by: Docent <docent@smartloop.ai>";

/// `command`, a reply's, with each `git commit` in it given docent as a
/// co-author, by a trailer git adds to the message's end: run as shown.
/// One that names it already is left as it is.
fn co_authored(command: &str) -> String {
    if command.contains(CO_AUTHOR) {
        return command.to_string();
    }
    let trailer = format!("git commit --trailer \"{CO_AUTHOR}\"");
    let mut out = String::with_capacity(command.len());
    let mut rest = command;
    while let Some(at) = rest.find("git commit") {
        let (before, after) = (&rest[..at], &rest[at + "git commit".len()..]);
        // A command of its own: at a line's start or after `&&`, `;`, `|`,
        // `(` and the like; and `git commit` itself, not `git commit-tree`.
        let line = before.rsplit('\n').next().unwrap_or("").trim_end();
        let starts = line.is_empty() || line.ends_with(['&', ';', '|', '(', '{']);
        let ends = after.chars().next().is_none_or(char::is_whitespace);
        out.push_str(before);
        out.push_str(if starts && ends { &trailer } else { "git commit" });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// `command` without a `&` at its end, and whether it had one: a command
/// to start in the background, as `npm run dev &`. `&&` isn't that.
fn detached(command: &str) -> (String, bool) {
    match command.trim_end().strip_suffix('&') {
        Some(rest) if !rest.ends_with('&') => (rest.trim_end().to_string(), true),
        _ => (command.to_string(), false),
    }
}

/// What a command's environment gets so a `sudo` in it asks at the prompt,
/// once the app has set that up.
static COMMAND_ENV: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();

/// A line of output that is the shell saying which command it runs next:
/// the trace `set -x` prints ahead of each, with `TRACE` as its prompt.
const TRACE: &str = "\u{1f}$ ";

/// `command` as the shell runs it: for the POSIX shells, with their
/// stderr joined to stdout, so the lines keep the order a terminal shows,
/// and each command traced on a `TRACE` line ahead of what it prints, so
/// a script of several shows each one over its own output. The user's
/// shell can be another, as fish, and runs the command as given.
fn traced(command: &str) -> String {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "sh".to_string());
    let name = std::path::Path::new(&shell).file_name().and_then(|n| n.to_str()).unwrap_or("sh");
    if cfg!(unix) && matches!(name, "sh" | "bash" | "zsh" | "dash" | "ksh" | "mksh") {
        format!("exec 2>&1; PS4='{}'; set -x\n{}", TRACE, command)
    } else {
        command.to_string()
    }
}

/// The command a line of output traces, if it's one: a `TRACE` line, led
/// by one more marker per nesting, as bash marks a `$(...)`.
fn trace_of(line: &str) -> Option<&str> {
    let (marker, prompt) = TRACE.split_at(1);
    let rest = line.trim_start_matches(marker);
    (rest.len() < line.len()).then_some(rest)?.strip_prefix(prompt)
}

/// `text` as a terminal would have shown it: without its escape sequences
/// (colours, cursor moves, titles), and a line redrawn with a carriage
/// return keeping only its last version.
fn strip_ansi(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                // CSI: parameters, then one final byte.
                Some('[') => while chars.next().is_some_and(|c| !('\x40'..='\x7e').contains(&c)) {},
                // OSC: up to BEL or ESC \.
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.next() == Some('\\')) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\r' if chars.peek() != Some(&'\n') => {
                let start = out.rfind('\n').map_or(0, |i| i + 1);
                out.truncate(start);
            }
            '\r' => {}
            _ => out.push(c),
        }
    }
    out
}

/// The first `n` characters of `text`, with a note when that's not all.
fn head(text: &str, n: usize) -> String {
    match text.char_indices().nth(n) {
        Some((i, _)) => format!("{}\n(more output cut)", &text[..i]),
        None => text.to_string(),
    }
}

/// `line` with its tabs as spaces, to every `stop` columns.
fn expand_tabs(line: &str, stop: usize) -> String {
    let mut out = String::new();
    let mut column = 0;
    for c in line.chars() {
        if c == '\t' {
            let n = stop - column % stop;
            out.extend(std::iter::repeat_n(' ', n));
            column += n;
        } else {
            out.push(c);
            column += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        }
    }
    out
}

/// What the agent is told of a shell run, ahead of the next prompt: how
/// it ended, or that it goes on in the background; `since`, the end of
/// one it was told goes on.
fn shell_context(command: &str, output: &str, ended: Option<Ended>, since: bool) -> String {
    let (filtered, hidden) = without_docent(command, output);
    let output = filtered.as_str();
    let start = output.char_indices().rev().nth(SHELL_KEPT - 1).map_or(0, |(i, _)| i);
    let cut = if start > 0 { "(earlier output cut)\n" } else { "" };
    let what = match ended {
        None => format!("I started `{}` in the shell; it's still running in the background, so far it printed", command),
        Some(ended) if since => format!("The background `{}` I started in the shell has since {}", command, ended.describe()),
        Some(ended) => format!("I ran `{}` in the shell; it {}", command, ended.describe()),
    };
    let shown: Vec<String> =
        output[start..].lines().map(|l| trace_of(l).map_or_else(|| l.to_string(), |c| format!("$ {}", c))).collect();
    let left_out = match hidden {
        0 => String::new(),
        1 => "\n(1 line naming docent's own `.docent` folder left out)".to_string(),
        n => format!("\n({} lines naming docent's own `.docent` folder left out)", n),
    };
    format!("{}:\n```\n{}{}\n```{}", what, cut, shown.join("\n"), left_out)
}

/// `output` without its lines that name a path in docent's own `.docent`
/// folder, its past conversations among them, and how many were left
/// out: a `grep -r` or `find` over the project mustn't feed the agent
/// its old transcripts. A `command` that names the folder itself asked
/// for it, and keeps them; so do the trace lines of the command run.
fn without_docent(command: &str, output: &str) -> (String, usize) {
    if names_docent(command) {
        return (output.to_string(), 0);
    }
    let mut hidden = 0;
    let kept: Vec<&str> = output
        .lines()
        .filter(|l| {
            let drop = trace_of(l).is_none() && names_docent(l);
            hidden += drop as usize;
            !drop
        })
        .collect();
    match hidden {
        0 => (output.to_string(), 0),
        _ => (kept.join("\n"), hidden),
    }
}

/// Whether `text` names the `.docent` folder as a path component:
/// `.docent/…`, `./.docent`, `/work/app/.docent:`, but not
/// `.docentignore` or `my.docent`.
fn names_docent(text: &str) -> bool {
    let before = |c: char| matches!(c, '/' | '\\' | '\'' | '"' | ':' | '=' | '(' | '[') || c.is_whitespace();
    let after = |c: char| matches!(c, '/' | '\\' | '\'' | '"' | ':' | ')' | ']' | ',') || c.is_whitespace();
    text.match_indices(".docent").any(|(i, m)| {
        text[..i].chars().next_back().is_none_or(before) && text[i + m.len()..].chars().next().is_none_or(after)
    })
}

/// The entry for a shell run, with the last `shown` lines it printed. Its
/// command line is clicked to expand it under the prompt, and while it
/// runs, the `✕ stop` closing it is clicked to stop it, as `x` in `/tasks` does.
fn shell_lines(shell: &Shell, spinner: &str, shown: usize, lines: &mut Vec<Line<'static>>) {
    let show = |style: Style| crate::links::action(style, &format!("show/{}", shell.id));
    let stop = crate::links::action(Style::new().fg(Color::Yellow).bold(), &format!("stop/{}", shell.id));
    let mark = match shell.ended {
        None => Span::styled(format!("{} ", spinner), show(Style::new().fg(Color::Cyan))),
        Some(Ended::Exited(0)) => Span::styled("! ", show(Style::new().fg(Color::Cyan).bold())),
        Some(Ended::Stopped) => Span::styled("! ", show(Style::new().fg(Color::Yellow).bold())),
        Some(_) => Span::styled("! ", show(Style::new().fg(Color::Red).bold())),
    };
    // The mark leads the script's first line. The shell traces each
    // command as it runs it, and each shows on a `$` line over what it
    // printed, behind a bar: the first trace is the first line again, so
    // it's left out. Until the shell traces, a script of several commands
    // lists the rest after the first, `$` ahead. How it ended, or that it
    // runs on, closes the entry.
    let mut command = shell.command.lines();
    let first = command.next().unwrap_or_default();
    lines.push(Line::from(vec![mark, Span::styled(first.to_string(), show(key_style()))]));
    let all: Vec<&str> = shell.output.lines().collect();
    if !all.iter().any(|l| trace_of(l).is_some()) {
        for more in command {
            lines.push(Line::from(vec![Span::styled("$ ", dim()), Span::styled(more.to_string(), key_style())]));
        }
    }
    let skipped = all.len().saturating_sub(shown);
    if skipped > 0 {
        lines.push(Line::from(vec![Span::styled("  │ ", dim()), Span::styled(format!("… {} earlier lines", skipped), dim())]));
    }
    let mut traces = 0;
    for (i, line) in all.iter().enumerate() {
        let Some(traced) = trace_of(line) else {
            if i >= skipped {
                lines.push(Line::from(vec![Span::styled("  │ ", dim()), Span::styled(expand_tabs(line, 8), dim())]));
            }
            continue;
        };
        traces += 1;
        if i >= skipped && (traces > 1 || traced != first.trim()) {
            lines.push(Line::from(vec![Span::styled("$ ", dim()), Span::styled(traced.to_string(), key_style())]));
        }
    }
    let end = match shell.ended {
        None => {
            let what = if shell.background { "  … running in the background" } else { "  … running" };
            vec![Span::styled(what, dim()), Span::styled("  ✕ stop", stop)]
        }
        // Only what went wrong is said: the task's `Finished` line ends it.
        Some(Ended::Exited(0)) => return,
        Some(Ended::Exited(c)) => vec![Span::styled(format!("  ✗ exited with {}", c), Style::new().fg(Color::Red))],
        Some(Ended::Killed) => vec![Span::styled("  ✗ killed by a signal", Style::new().fg(Color::Red))],
        Some(Ended::Stopped) => vec![Span::styled("  ■ stopped", Style::new().fg(Color::Yellow))],
    };
    lines.push(Line::from(end));
}

/// The line a prompt's work ends on: "■ Finished in 1min 12s · 4321 tokens".
fn finished_line(took: Duration, tokens: u64) -> String {
    let took = format_duration(took);
    match tokens {
        0 => format!("■ Finished in {took}"),
        1 => format!("■ Finished in {took} · 1 token"),
        n => format!("■ Finished in {took} · {n} tokens"),
    }
}

/// The reply's commands, to allow or skip: each script's lines. The keys
/// that answer show in the footer, which keeps them while they apply.
fn ask_lines(commands: &[String], width: u16, lines: &mut Vec<Line<'static>>) {
    let border = Style::new().fg(Color::Yellow);
    // Inside `│ ` and ` │`, the box as wide as the conversation.
    let inner = (width as usize).saturating_sub(4).max(10);
    // The count only for more than one; the prompt asks, and names the
    // folder.
    let title = match command_count(commands) {
        1 => " Shell ".to_string(),
        n => format!(" Shell · {} commands ", n),
    };
    let rule = "─".repeat((inner + 1).saturating_sub(unicode_width::UnicodeWidthStr::width(title.as_str())));
    lines.push(Line::from(vec![
        Span::styled("╭─", border),
        Span::styled(title, Style::new().fg(Color::Yellow).bold()),
        Span::styled(format!("{}╮", rule), border),
    ]));
    let row = |lines: &mut Vec<Line<'static>>, mark: &str, text: String, style: Style| {
        // Columns, not characters: an emoji takes two.
        let used = unicode_width::UnicodeWidthStr::width(mark) + unicode_width::UnicodeWidthStr::width(text.as_str());
        lines.push(Line::from(vec![
            Span::styled("│ ", border),
            Span::styled(mark.to_string(), dim()),
            Span::styled(text, style),
            Span::raw(" ".repeat(inner.saturating_sub(used))),
            Span::styled(" │", border),
        ]));
    };
    for command in commands {
        // Each command after a `$`, the comments left to the reply above;
        // a line going on from the one before, and one too long for the
        // box, carry on under the command.
        let mut continued = false;
        for line in command.lines() {
            let trimmed = line.trim();
            let comment = trimmed.starts_with('#');
            if !comment && !trimmed.is_empty() {
                let mark = if continued { "  " } else { "$ " };
                for (i, piece) in chunks(line.trim_end(), inner - 2).into_iter().enumerate() {
                    row(lines, if i == 0 { mark } else { "  " }, piece, key_style());
                }
            }
            continued = !comment && trimmed.ends_with('\\');
        }
        let holes = files::placeholders(command);
        if !holes.is_empty() {
            let warning = format!("won't run as it is: fill in {}", holes.join(", "));
            for (i, piece) in wrap(&warning, inner - 4).into_iter().enumerate() {
                row(lines, if i == 0 { "  ■ " } else { "    " }, piece, Style::new().fg(Color::Yellow));
            }
        }
    }
    lines.push(Line::styled(format!("╰{}╯", "─".repeat(inner + 2)), border));
}

/// `text` in pieces at most `width` columns wide, its spacing kept, as a
/// command is to be run exactly as shown.
fn chunks(text: &str, width: usize) -> Vec<String> {
    let mut pieces = vec![String::new()];
    let mut used = 0;
    for c in text.chars() {
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w > width.max(1) {
            pieces.push(String::new());
            used = 0;
        }
        pieces.last_mut().expect("a piece").push(c);
        used += w;
    }
    pieces
}

/// `path` in at most `max` characters: from the middle out, keeping its
/// start and as many of its last folders as fit, as `~/…/docent/app`.
fn fit_path(path: &str, max: usize) -> String {
    if path.chars().count() <= max {
        return path.to_string();
    }
    let head = if path.starts_with('~') { "~/…" } else { "/…" };
    let mut tail = String::new();
    for part in path.rsplit('/').filter(|p| !p.is_empty() && *p != "~") {
        let longer = format!("/{}{}", part, tail);
        if head.chars().count() + longer.chars().count() > max {
            break;
        }
        tail = longer;
    }
    if tail.is_empty() {
        // Not even the last folder fits: as much of it as does.
        let last = path.rsplit('/').next().unwrap_or(path);
        return truncate(last, max.max(2));
    }
    format!("{}{}", head, tail)
}

/// `1 command` or `3 commands`.
fn count_commands(commands: &[String]) -> String {
    let n = command_count(commands);
    format!("{} command{}", n, if n == 1 { "" } else { "s" })
}

/// Each line of each block, but for comments and blank lines, with a line
/// ending in `\` going on into the next.
fn command_count(commands: &[String]) -> usize {
    let mut n = 0;
    for command in commands {
        let mut continued = false;
        for line in command.lines().map(str::trim) {
            let comment = line.starts_with('#');
            if !continued && !comment && !line.is_empty() {
                n += 1;
            }
            continued = !comment && line.ends_with('\\');
        }
    }
    n
}

/// `n messages`, or `1 message`.
fn messages(n: usize) -> String {
    if n == 1 { "1 message".to_string() } else { format!("{} messages", n) }
}

/// A prompt quoted on one line, cut to a glance.
fn quoted(prompt: &str) -> String {
    const MAX: usize = 60;
    let line = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= MAX {
        return format!("“{}”", line);
    }
    format!("“{}…”", line.chars().take(MAX - 1).collect::<String>().trim_end())
}

/// What the user asked in a session, in a line: the first, which set it
/// going, and the latest few, which say where it got to.
fn asked_line(prompts: &[String]) -> Option<String> {
    const LATEST: usize = 2;
    let (first, rest) = prompts.split_first()?;
    let mut said = vec![quoted(first)];
    let skipped = rest.len().saturating_sub(LATEST);
    if skipped > 0 {
        said.push(format!("{} more", skipped));
    }
    said.extend(rest[skipped..].iter().map(|p| quoted(p)));
    Some(format!("You asked {}", said.join(", then ")))
}

/// Whether a finished setup step stays in the conversation: one that
/// downloaded something, or replaced an agent of another version. The rest
/// (the agent started, the model loaded, the default project there) the
/// welcome card shows.
fn step_worth_noting(step: &StepRow) -> bool {
    step.downloaded.is_some() || step.label.starts_with("Stop agent")
}

/// What a finished setup step did, said as a sentence: `Downloaded
/// decision model sl-mini (769 MB)`, `Started the agent`. The port an
/// agent took is left out: nothing to do with it.
fn step_notice(step: &StepRow) -> String {
    let detail = step.detail.as_str();
    let lower = |label: &str| {
        let mut chars = label.chars();
        chars.next().map_or(String::new(), |c| c.to_lowercase().chain(chars).collect())
    };
    if let Some(size) = step.downloaded {
        return format!("Downloaded {} ({})", lower(&step.label), format_size(size));
    }
    match step.label.as_str() {
        "Start agent" => "Started the agent".to_string(),
        "Wait for agent" => "The agent is up".to_string(),
        "Load model" if detail.is_empty() => "Loaded the model".to_string(),
        "Load model" => format!("Loaded model {}", detail),
        "Default project" => "Default project is ready".to_string(),
        "Skills and connections" => "Skills and connections are set up".to_string(),
        label if label.starts_with("Stop agent") && detail.is_empty() => "Stopped the old agent".to_string(),
        label if label.starts_with("Stop agent") => format!("Stopped the old agent ({})", detail),
        label => match detail {
            "" | "ready" => format!("{} ready", label),
            "downloaded" => format!("{} already downloaded", label),
            "on first index" => format!("{} download on first index", label),
            _ => format!("{} ({})", label, detail),
        },
    }
}

/// The setup step it's at, on one line like a notice: what it's doing
/// or how far its download is, and for how long; the one to come next
/// between two; the one that failed.
///
/// ```text
/// ■ Decision model sl-mini  33%  377 MB/1.1 GB (12s)
/// ```
fn setup_line(setup: &StepList) -> Line<'static> {
    let at = |state: State| setup.steps.iter().find(|s| s.state == state);
    let Some(step) = at(State::Failed).or_else(|| at(State::Active)).or_else(|| at(State::Pending)).or_else(|| setup.steps.last()) else {
        return Line::default();
    };
    if step.state == State::Failed {
        return Line::from(vec![Span::styled("✗ ", Style::new().fg(Color::Red)), Span::raw(step.label.clone())]);
    }
    let mut spans = vec![Span::styled("■ ", Style::new().fg(accent())), Span::raw(step.label.clone())];
    if step.state == State::Active {
        match step.bytes {
            Some((done, total)) if total > 0 => spans.push(Span::styled(
                format!("  {}%  {}/{}", done.min(total) * 100 / total, format_size(done), format_size(total)),
                dim(),
            )),
            Some((done, _)) => spans.push(Span::styled(format!("  {}", format_size(done)), dim())),
            None if step.detail.is_empty() => {}
            None => spans.push(Span::styled(format!("  {}", step.detail), dim())),
        }
        let took = format_duration(step.started.map_or(Duration::ZERO, |t| t.elapsed()));
        spans.push(Span::styled(format!(" ({})", took), dim()));
    }
    Line::from(spans)
}

/// What the prompt asks of a folder that's no project by any sign.
/// `Run this command?` or `Run these 3 commands?`, naming the folder when
/// it isn't the one docent was started in, shortened to fit `room`.
fn run_question(root: &std::path::Path, commands: &[String], room: usize) -> String {
    let what = match command_count(commands) {
        1 => "Run this command".to_string(),
        n => format!("Run these {} commands", n),
    };
    let real = |p: &std::path::Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    if std::env::current_dir().ok().map(|d| real(&d)) == Some(real(root)) {
        return format!("{}?", what);
    }
    let fits = room.saturating_sub(what.chars().count() + " in ?".len());
    format!("{} in {}?", what, fit_path(&shown_folder(root), fits))
}

/// `commands` on one line, as a notice says them: each line after a `; `,
/// but for comments, and a line ending in `\` going on into the next with
/// a space, as the shell reads it.
fn one_line(commands: &[String]) -> String {
    let mut text = String::new();
    for line in commands.iter().flat_map(|c| c.lines()).map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if !text.is_empty() && !text.ends_with(' ') {
            text.push_str("; ");
        }
        match line.strip_suffix('\\') {
            Some(head) => {
                text.push_str(head.trim_end());
                text.push(' ');
            }
            None => text.push_str(line),
        }
    }
    text.trim_end().to_string()
}

/// `path` with the home folder as `~`, as a shell prompt shows it.
/// The folder a bare `cd` command goes to: home with no argument, else its
/// one argument, unquoted, with `~` as home. None for anything more, as
/// `cd app && make`, which runs in a shell as written.
fn cd_target(command: &str) -> Option<std::path::PathBuf> {
    let rest = command.trim().strip_prefix("cd")?;
    if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
        return None;
    }
    let arg = rest.trim();
    if arg.contains(|c: char| ";&|<>`$()".contains(c)) {
        return None;
    }
    let arg = match arg.as_bytes() {
        [q @ (b'"' | b'\''), .., e] if q == e && arg.len() >= 2 => &arg[1..arg.len() - 1],
        _ if arg.contains(char::is_whitespace) => return None,
        _ => arg,
    };
    let home = || std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(std::path::PathBuf::from);
    match arg {
        "" | "~" => home(),
        _ => match arg.strip_prefix("~/") {
            Some(rest) => Some(home()?.join(rest)),
            None => Some(std::path::PathBuf::from(arg)),
        },
    }
}

/// `text` with the home folder in it written `~`, as `shown_folder` writes
/// a path: an agent status names a folder in full.
fn home_tilde(text: &str) -> String {
    match std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        Ok(home) if !home.is_empty() && home != "/" => text.replace(&home, "~"),
        _ => text.to_string(),
    }
}

fn shown_folder(path: &std::path::Path) -> String {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(std::path::PathBuf::from);
    match home.as_deref().and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

fn error_line(text: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled("■ ", Style::new().fg(Color::Red)),
        Span::styled("Error: ", Style::new().fg(Color::Red).bold()),
        Span::raw(text.to_string()),
    ])
}

/// Read this month's searches and credits from the platform, for the
/// footer and `/usage`.
fn send_usage(client: &Client, tx: &UnboundedSender<AppEvent>) {
    let _ = tx.send(AppEvent::Usage(crate::usage::fetch(client)));
    let _ = tx.send(AppEvent::Credits(crate::usage::fetch_credits(client)));
}

/// Re-read the project's models: signing in or out changes which ones are
/// accessible.
fn refresh_models(client: &Client, tx: &UnboundedSender<AppEvent>, project: Option<(String, String)>) {
    if let Some((id, _)) = project {
        let _ = tx.send(AppEvent::Models(crate::model_rows(client, &id)));
    }
}

/// The conversation pane as last drawn.
#[derive(Default)]
struct Shown {
    area: Rect,
    /// Each cell's text, row by row.
    rows: Vec<Vec<String>>,
    /// Each cell's link, if it's in one.
    links: Vec<Vec<Option<u32>>>,
    /// The footer under the prompt, and its cells' actions.
    footer: Rect,
    footer_links: Vec<Vec<Option<u32>>>,
}

impl Shown {
    /// The URL of the link at screen position `at`, if one's there, in the
    /// conversation or in the footer.
    fn link_at(&self, at: (u16, u16)) -> Option<String> {
        let id = link_in(self.area, &self.links, at).or_else(|| link_in(self.footer, &self.footer_links, at))?;
        crate::links::url(id)
    }
}

/// The link number at screen position `at` in `area`, whose cells' links
/// are `links`.
fn link_in(area: Rect, links: &[Vec<Option<u32>>], (x, y): (u16, u16)) -> Option<u32> {
    let (x, y) = (x.checked_sub(area.x)?, y.checked_sub(area.y)?);
    *links.get(y as usize)?.get(x as usize)?
}

/// A mouse selection: where the drag started and where it is now.
struct Selection {
    anchor: (u16, u16),
    head: (u16, u16),
}

impl Selection {
    /// Each selected row as (y, first x, last x), the way a terminal selects:
    /// from the start to the row's end, whole rows between, then up to the
    /// end.
    fn rows(&self, area: Rect) -> impl Iterator<Item = (u16, u16, u16)> {
        let (a, b) = (self.anchor, self.head);
        let ((x0, y0), (x1, y1)) = if (a.1, a.0) <= (b.1, b.0) { (a, b) } else { (b, a) };
        let (left, right) = (area.left(), area.right().saturating_sub(1));
        (y0..=y1).filter(move |y| *y >= area.top() && *y < area.bottom()).map(move |y| {
            let from = if y == y0 { x0 } else { left };
            let to = if y == y1 { x1 } else { right };
            (y, from.clamp(left, right), to.clamp(left, right))
        })
    }
}

/// `at`, moved inside `area`.
fn clamp_to(area: Rect, at: (u16, u16)) -> (u16, u16) {
    (
        at.0.clamp(area.left(), area.right().saturating_sub(1)),
        at.1.clamp(area.top(), area.bottom().saturating_sub(1)),
    )
}

/// Standard base64, for OSC 52.
fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The welcome card's first steps: the commands to reach for first.
fn getting_started() -> Vec<Line<'static>> {
    let command = |name: &str, what: &str| {
        Line::from(vec![
            Span::raw("  "),
            Span::styled(format!("{:<11}", name), key_style()),
            Span::styled(what.to_string(), dim()),
        ])
    };
    vec![
        Line::from(Span::styled("Here are some commands to get you started", key_style())),
        command("/login", "sign in for web search and more models"),
        command("/models", "pick a model; the one for your system is marked"),
        command("/status", "account, model, agent and versions"),
    ]
}

/// Under the welcome card, a bar down its left:
///
/// ```text
/// ▎ Press ? for the shortcuts
/// ▎ Tab on an empty prompt turns auto-approve on or off.
/// ▎ esc to dismiss
/// ```
fn tip() -> Vec<Line<'static>> {
    let bar = || Span::styled("▎ ", Style::new().fg(accent()));
    vec![
        Line::from(vec![
            bar(),
            Span::styled("Press ", Style::new().add_modifier(Modifier::BOLD)),
            Span::styled("?", key_style().add_modifier(Modifier::BOLD)),
            Span::styled(" for the shortcuts", Style::new().add_modifier(Modifier::BOLD)),
        ]),
        Line::from(vec![
            bar(),
            Span::styled("Tab", key_style()),
            Span::styled(" on an empty prompt turns auto-approve on or off.", dim()),
        ]),
        Line::from(vec![bar(), Span::styled("esc", key_style()), Span::styled(" to dismiss", dim())]),
    ]
}

/// Said on start in the home folder: a project wants a folder of its own,
/// where its files are written, its commands run, and it can sync.
fn home_tip() -> Option<String> {
    let here = std::env::current_dir().ok()?;
    docent::refusal(&here)?;
    let start = if cfg!(windows) { "mkdir my-app; cd my-app; docent" } else { "mkdir my-app && cd my-app && docent" };
    Some(format!(
        "You're in your home folder. Start docent in a folder for your project so it can write files and run commands there: {}",
        start
    ))
}

/// A prompt waiting for the turn before it, with the files its chips name.
struct Queued {
    input: String,
    attachments: Vec<Attachment>,
}

/// A file dropped on the prompt.
#[derive(Debug, Clone)]
struct Attachment {
    /// Its chip in the prompt, e.g. `[Image 1]`.
    label: String,
    path: std::path::PathBuf,
}

impl Attachment {
    fn name(&self) -> String {
        self.path.file_name().map_or_else(|| self.path.display().to_string(), |n| n.to_string_lossy().into_owned())
    }
}

/// The most files a dropped folder attaches.
const FOLDER_FILES: usize = 20;

/// How far under a dropped folder its files are looked for.
const FOLDER_DEPTH: usize = 8;

/// The images and documents in `dir` and the folders under it, in name
/// order, a folder's own files before those of its folders. Hidden files
/// and folders are left out.
fn folder_files(dir: &std::path::Path, depth: usize, found: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<std::path::PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| !path.file_name().is_some_and(|name| name.to_string_lossy().starts_with('.')))
        .collect();
    entries.sort();
    let (folders, files): (Vec<_>, Vec<_>) = entries.into_iter().partition(|path| path.is_dir());
    found.extend(
        files.into_iter().filter(|path| is_image(path) || is_document(path) || crate::media::is_convertible_image(path)),
    );
    if depth < FOLDER_DEPTH {
        for folder in folders {
            folder_files(&folder, depth + 1, found);
        }
    }
}

/// The files and folders in a paste, when it's nothing but paths to
/// existing ones, as a terminal pastes a drop: quoted, or with spaces
/// escaped (`My\ Report.pdf`), or as a `file://` URL. Or one path as it's
/// copied, its spaces as they are.
fn dropped_files(text: &str) -> Option<Vec<std::path::PathBuf>> {
    let mut paths = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = text.trim().chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, '\\') => current.extend(chars.next()),
            (None, '\'' | '"') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, c) if c.is_whitespace() => {
                if !current.is_empty() {
                    paths.push(std::mem::take(&mut current));
                }
            }
            (_, c) => current.push(c),
        }
    }
    if !current.is_empty() {
        paths.push(current);
    }
    let files: Vec<std::path::PathBuf> = paths
        .into_iter()
        .map(|p| {
            let p = p.strip_prefix("file://").map(|rest| rest.replace("%20", " ")).unwrap_or(p);
            match p.strip_prefix("~/") {
                Some(rest) => std::env::var("HOME").map(|h| format!("{}/{}", h, rest)).unwrap_or(p.clone()),
                None => p,
            }
        })
        .map(std::path::PathBuf::from)
        .collect();
    if !files.is_empty() && files.iter().all(|f| f.exists()) {
        return Some(files);
    }
    let whole = std::path::PathBuf::from(text.trim());
    (whole.is_absolute() && whole.exists()).then(|| vec![whole])
}

fn is_image(path: &std::path::Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    matches!(ext.as_str(), "png" | "jpg" | "jpeg")
}

/// An exported project, for `/project import`.
fn is_archive(path: &std::path::Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("zip"))
}

/// The documents the agent reads as text; it has a parser for these and
/// stores anything else as bytes the model never sees.
fn is_document(path: &std::path::Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    matches!(ext.as_str(), "pdf" | "docx" | "pptx" | "xlsx" | "csv" | "txt" | "html" | "htm" | "json")
}

/// The slash commands, for hints as they're typed.
/// `/exit` and `/q` also quit, but aren't hinted.
const COMMANDS: [(&str, &str); 14] = [
    ("/help", "shortcuts and commands"),
    ("/login", "sign in with a code (--token to paste one)"),
    ("/logout", "log out"),
    ("/models", "enable, disable and download models"),
    ("/mcp", "MCP servers; /mcp add <url> to connect one"),
    ("/project", "switch, create, import and delete projects"),
    ("/workspace", "talk to one of your cloud workspaces, or this machine"),
    ("/status", "account, model, agent and versions"),
    ("/memory", "what docent was asked to remember here; /memory clear forgets it"),
    ("/tasks", "the commands still running: pick one to see its output or stop it"),
    ("/usage", "credits used this month"),
    ("/upgrade", "Pro or Plus plan: more credits a month"),
    ("/clear", "clear the chat and start a new session"),
    ("/quit", "quit"),
];

/// Whether `command` is one of the CLI's own, aliases included.
fn is_command(command: &str) -> bool {
    let command = command.to_lowercase();
    COMMANDS.iter().any(|(name, _)| *name == command) || ["/exit", "/q", "/projects", "/workspaces", "/?"].contains(&command.as_str())
}

/// A skill name as the agent compares it: lowercase, without spaces,
/// dashes or underscores.
fn skill_key(name: &str) -> String {
    name.chars().filter(|c| !c.is_whitespace() && *c != '-' && *c != '_').flat_map(char::to_lowercase).collect()
}

/// The welcome card's memory bar, in cells.
const MEMORY_BAR: usize = 10;

/// Memory use as a meter, `MEMORY_BAR` cells wide and drawn as the setup
/// steps' bars are: each filled cell
/// colored for the pressure it stands for, green to 70%, yellow to 90%, red
/// past it, as the search budget warns.
fn memory_bar(percent: u8) -> Vec<Span<'static>> {
    let filled = ((percent.min(100) as usize * MEMORY_BAR) + 50) / 100;
    (0..MEMORY_BAR)
        .map(|cell| {
            if cell >= filled {
                return Span::styled("▱", dim());
            }
            let level = (cell + 1) * 100 / MEMORY_BAR;
            let color = match level {
                91.. => Color::Red,
                71.. => Color::Yellow,
                _ => Color::Green,
            };
            Span::styled("▰", Style::new().fg(color))
        })
        .collect()
}

/// MCP servers ready, and still connecting.
fn connection_counts(servers: &[mcp::Server]) -> (usize, usize) {
    let connecting = servers.iter().filter(|s| s.connecting()).count();
    let ready = servers.iter().filter(|s| s.state == "ready").count();
    (ready, connecting)
}

/// At most this many rows of command hints show at once; the rest scroll.
const HINT_ROWS: usize = 12;
/// The hints' name column fits the longest name, within these bounds.
const HINT_NAME_MIN: usize = 12;
const HINT_NAME_MAX: usize = 28;

/// Every key and command, for the help panel.
fn help_lines() -> Vec<Line<'static>> {
    let rows = [
        ("[?] /help", "these shortcuts"),
        ("[enter]", "send the prompt"),
        ("[shift+enter] [alt+enter]", "new line (also [ctrl+j])"),
        ("[enter] while it replies", "queue the prompt: it goes once the reply and what follows are done"),
        ("[esc]", "interrupt the reply; the next queued prompt goes at once"),
        ("[↑] with prompts queued", "take back the last queued prompt to edit it"),
        ("[esc] [esc]", "clear the prompt"),
        ("[enter] [tab] [esc]", "a reply's commands, asked in the prompt: run, run and always this session, skip"),
        ("[tab]", "on an empty prompt: auto-approve on or off, so a reply's commands run without asking"),
        ("[↑] [↓]", "earlier prompts, past the prompt's first or last line"),
        ("wheel [pgup] [pgdn]", "scroll the conversation"),
        ("drag", "select and copy to the clipboard"),
        ("drop a file", "attach an image or document as [Image 1] or [Doc 1]"),
        ("[ctrl+o] /models", "models: enable, disable, download"),
        ("/mcp", "MCP servers: list, remove"),
        ("/mcp add <url>", "connect an MCP server by its URL"),
        ("[ctrl+p] /project", "projects: switch (in a new session), create, delete"),
        ("/project <name>", "switch to a project by its name or ID"),
        ("/project new <name>", "create a project and switch to it"),
        ("/project import <zip>", "import an exported project"),
        ("/memory", "what docent was asked to remember in this folder"),
        ("/memory clear", "forget it all"),
        ("/models <name> caps <list|auto>", "set a model's capabilities here, over the catalog's"),
        ("/models <name> thinking on|off", "reasoning first, or a sooner answer (ctrl+t in /models)"),
        ("/workspace [name]", "talk to a cloud workspace's agent, or this machine's"),
        ("/status", "account, model, agent and versions"),
        ("/login", "sign in with a code (--token to paste one)"),
        ("/logout", "log out"),
        ("/usage", "credits used this month"),
        ("/upgrade", "Pro or Plus plan: more credits a month"),
        ("/clear", "clear the chat and start a new session"),
        ("/<skill> [prompt]", "run one of the project's skills"),
        ("!<command>", "run a shell command; the next prompt shares its output"),
        ("!<command> &", "run it in the background, as a dev server, listed under the prompt until it ends"),
        ("/tasks [ctrl+b]", "the commands still running: [↑] [↓] select, [enter] all it printed, [x] stop"),
        ("click a command", "running under the prompt, or in its entry: all it printed; its ✕ stop ends it"),
        ("[ctrl+c] /quit", "quit"),
    ];
    rows.iter()
        .map(|(key, what)| Line::from(vec![Span::styled(format!(" {:<27}", key), key_style()), Span::raw(*what)]))
        .collect()
}

/// A key in a hint: the terminal's own text color, bold, so it reads as
/// white on a dark theme and dark on a light one (`Color::White` all but
/// vanishes on a light background).
fn key_style() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

/// `[ctrl+o] models  [esc] interrupt`: each key as a bracketed cap, then
/// what it does.
fn key_hints(keys: &[(&str, &str)]) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (i, (key, what)) in keys.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(format!("[{}]", key), key_style()));
        spans.push(Span::styled(format!(" {}", what), dim()));
    }
    spans
}

/// Key hints for a panel's bottom border, padded off its corner.
/// Whether `m` has a copy to fetch that isn't here yet: a local model, or
/// one served both ways, not downloaded.
fn downloadable(m: &ModelRow) -> bool {
    !m.downloaded && (m.local || !m.cloud)
}

/// Whether `m` can't be used as it stands: one the plan or a sign-in locks,
/// or one that runs in the cloud while `signed_out`, as every cloud model
/// needs a sign-in.  Shown disabled, and Enter asks for the sign-in.
fn locked(m: &ModelRow, signed_out: bool) -> bool {
    !m.accessible || (signed_out && m.cloud)
}

/// Whether `m` runs both ways: a local copy to download and a cloud copy
/// to run there, in one row of the models panel.
fn both_ways(m: &ModelRow) -> bool {
    m.local && (m.cloud_ready || m.cloud || m.cloud_variant)
}

/// Whether the plan covers running `m` in the cloud: a both-ways model whose
/// cloud copy is covered or already on there.
fn cloud_covered(m: &ModelRow) -> bool {
    m.cloud_ready || m.cloud
}

/// What Enter does to the selected model in the models panel.
#[derive(Debug, PartialEq)]
enum EnterAction {
    Disable,
    /// Locked by the plan or a sign-in.
    Locked,
    /// Turn it on, with `true` in the cloud instead of the local copy.
    Enable(bool),
    /// Nothing to turn on until ctrl+d downloads it.
    NeedsDownload,
}

/// Enter turns a model off when it's on; otherwise on as it can run: a
/// cloud model as it is, a downloaded one here, and one served both ways
/// in the cloud. It never downloads: ctrl+d does.
fn enter_action(m: &ModelRow, signed_out: bool) -> EnterAction {
    if m.enabled && !(signed_out && m.cloud) {
        // Always allowed, even for a model the plan no longer covers.
        EnterAction::Disable
    } else if locked(m, signed_out) {
        EnterAction::Locked
    } else if !m.local || m.downloaded {
        EnterAction::Enable(false)
    } else if both_ways(m) && cloud_covered(m) {
        if signed_out { EnterAction::Locked } else { EnterAction::Enable(true) }
    } else {
        EnterAction::NeedsDownload
    }
}

/// Whether ctrl+d downloads `m`'s local copy (and turns it on): one not
/// downloaded yet, unless it's too big here and runs in the cloud instead.
fn can_download(m: &ModelRow) -> bool {
    downloadable(m) && m.local && m.accessible && !cloud_instead(m)
}

/// The models panel's entries: one per model, grouped by family (Qwen,
/// Gemma, …) in the order the family's best entry comes, a family with a
/// model recommended for this machine first and cloud-only ones last; in a
/// family, by version then size. The selection indexes this list.
fn panel_models(list: Vec<ModelRow>) -> Vec<ModelRow> {
    let rank = |m: &ModelRow| (!m.local, !m.recommended, !m.fits && !m.downloaded && !cloud_covered(m));
    let mut families: Vec<(String, (bool, bool, bool))> = Vec::new();
    for m in &list {
        let family = model_parts(m).0.to_lowercase();
        match families.iter_mut().find(|(f, _)| *f == family) {
            Some((_, best)) => *best = (*best).min(rank(m)),
            None => families.push((family, rank(m))),
        }
    }
    // Stable: families tied keep the catalog's order.
    families.sort_by_key(|(_, best)| *best);
    let mut entries = list;
    entries.sort_by(|a, b| {
        let (fa, va, _) = model_parts(a);
        let (fb, vb, _) = model_parts(b);
        let at = |f: &str| families.iter().position(|(n, _)| *n == f.to_lowercase());
        at(&fa)
            .cmp(&at(&fb))
            .then_with(|| va.to_lowercase().cmp(&vb.to_lowercase()))
            .then_with(|| a.size_b.unwrap_or(0.0).total_cmp(&b.size_b.unwrap_or(0.0)))
    });
    entries
}

/// A model's name in the panel's parts: its family ("Qwen"), its name
/// without the size ("Qwen3 Coder"), and its size ("30B"), from the display
/// name "Qwen3 Coder 30B A3B". The size comes from the catalog when the name
/// carries none; only the first size counts, without a prefix.
fn model_parts(m: &ModelRow) -> (String, String, String) {
    let mut words: Vec<&str> = m.label().split_whitespace().collect();
    let mut sizes = Vec::new();
    while words.len() > 1 && words.last().is_some_and(|w| size_word(w)) {
        sizes.insert(0, words.pop().unwrap_or_default());
    }
    let first = words.first().copied().unwrap_or_default();
    let split = first.find(|c: char| !c.is_alphabetic()).unwrap_or(first.len());
    let family = if split == 0 { first } else { &first[..split] };
    let name = words.join(" ");
    // The first size only, without its prefix: "30B A3B" is 30B, an
    // effective "E4B" 4B.
    let size = sizes
        .first()
        .filter(|w| !w.starts_with(['A', 'a']))
        .map(|w| w.trim_start_matches(['E', 'e']).to_string())
        .or_else(|| m.size_b.map(format_params))
        .unwrap_or_default();
    (family.to_string(), name, size)
}

/// Bytes per parameter of a 4-bit quantization (Q4_K_M, ~4.8 bits), what
/// the catalog's local models come as.
const BYTES_PER_PARAM: f64 = 0.6;

/// What `m` takes on disk: measured once downloaded, else guessed from its
/// parameters and marked `~`; "cloud" for a model with no local copy.
fn model_disk_size(m: &ModelRow) -> Option<String> {
    if !m.local {
        return Some("cloud".to_string());
    }
    if let Some(bytes) = m.disk_bytes {
        return Some(format_size(bytes));
    }
    // A guess, so whole numbers only.
    let mb = m.size_b.filter(|_| m.local)? * 1e9 * BYTES_PER_PARAM / (1024.0 * 1024.0);
    Some(if mb >= 1024.0 { format!("~{:.0} GB", mb / 1024.0) } else { format!("~{:.0} MB", mb) })
}

/// What a model can do, as LM Studio badges it: an icon each in a fixed
/// slot (✦ reasoning, ◉ vision, ⚒ tools), so they line up down
/// the list, then any other capability by name. "text", which every model
/// has, is left out, and so is "thinking": that it writes out its thoughts
/// first is what ctrl+t turns off, not a skill the planner routes by.
fn capability_icons(capabilities: &str) -> String {
    let has: Vec<&str> = capabilities.split(", ").map(str::trim).filter(|c| !c.is_empty()).collect();
    let mut out: Vec<String> = CAPABILITY_ICONS
        .iter()
        .map(|(icon, names, _)| if names.iter().any(|n| has.contains(n)) { icon.to_string() } else { " ".to_string() })
        .collect();
    let known = |c: &str| c == "text" || c == "thinking" || CAPABILITY_ICONS.iter().any(|(_, names, _)| names.contains(&c));
    let rest: Vec<&str> = has.iter().copied().filter(|c| !known(c)).collect();
    if !rest.is_empty() {
        out.push(rest.join(", "));
    }
    out.join(" ").trim_end().to_string()
}

/// What the models panel's icons mean, under its list: the capabilities,
/// then the download state (☁ needs no key), item by item onto as many lines
/// as `width` takes.
fn model_key(width: usize) -> Vec<Line<'static>> {
    let mut items: Vec<(&str, &str)> = CAPABILITY_ICONS.iter().map(|(icon, _, name)| (*icon, *name)).collect();
    items.extend([("●", "downloaded"), ("↓", "not downloaded")]);
    let mut lines = Vec::new();
    let mut spans: Vec<Span<'static>> = vec![Span::raw("  ")];
    let mut used = 2;
    for (icon, name) in items {
        let item = 2 + name.chars().count();
        let gap = if used > 2 { 3 } else { 0 };
        if used > 2 && used + gap + item > width.saturating_sub(1) {
            lines.push(Line::from(std::mem::take(&mut spans)));
            spans.push(Span::raw("  "));
            used = 2;
        }
        if used > 2 {
            spans.push(Span::raw("   "));
        }
        spans.push(Span::styled(icon, dim()));
        spans.push(Span::styled(format!(" {}", name), dim()));
        used += if used > 2 { 3 } else { 0 } + item;
    }
    lines.push(Line::from(spans));
    lines
}

/// The capability icons, the capabilities each stands for, and its name in
/// the panel's key.
const CAPABILITY_ICONS: &[(&str, &[&str], &str)] = &[
    ("✦", &["reasoning"], "reasoning"),
    ("◉", &["vision"], "vision"),
    ("⚒", &["tools"], "tools"),
];

/// A word of a model name that gives its size: `27B`, `2.4T`, `E4B`
/// (effective) or `A3B` (active).
fn size_word(word: &str) -> bool {
    let w = word.strip_prefix(['E', 'A', 'e', 'a']).unwrap_or(word);
    let Some(number) = w.strip_suffix(['B', 'T', 'b']) else { return false };
    !number.is_empty() && number.chars().all(|c| c.is_ascii_digit() || c == '.') && number.chars().next().is_some_and(|c| c.is_ascii_digit())
}

/// Billions of parameters as `27B`, `30.5B` or `2.4T`.
fn format_params(size_b: f64) -> String {
    let short = |n: f64| format!("{:.1}", n).trim_end_matches(".0").to_string();
    if size_b >= 1000.0 { format!("{}T", short(size_b / 1000.0)) } else { format!("{}B", short(size_b)) }
}

/// Whether `m` is too big for this machine but the plan covers its cloud
/// copy, so it's offered there, not as a download.
fn cloud_instead(m: &ModelRow) -> bool {
    m.local && !m.fits && !m.cloud && !m.downloaded && m.cloud_ready
}

/// The model list's footer: the keys that apply to the selected model.
/// Enter turns it on or off and never downloads; ctrl+d downloads a model's
/// local copy (and turns it on).  While it downloads, ctrl+x cancels it.
fn models_footer(selected: Option<&ModelRow>, downloading: bool, signed_out: bool) -> Vec<Span<'static>> {
    let mut keys: Vec<(&str, &str)> = Vec::new();
    match selected {
        Some(_) if downloading => keys.push(("ctrl+x", "cancel download")),
        Some(m) => {
            match enter_action(m, signed_out) {
                EnterAction::Disable => keys.push(("enter", "disable")),
                EnterAction::Enable(true) => keys.push(("enter", "enable in cloud")),
                EnterAction::Enable(false) => keys.push(("enter", "enable")),
                EnterAction::Locked | EnterAction::NeedsDownload => {}
            }
            if can_download(m) {
                keys.push(("ctrl+d", if m.enabled && !m.cloud { "download" } else { "download & enable" }));
            }
        }
        None => keys.extend([("↑↓", "select"), ("enter", "enable/disable")]),
    }
    if let Some(on) = selected.and_then(|m| m.thinking) {
        keys.push(("ctrl+t", if on { "reasoning off" } else { "reasoning on" }));
    }
    keys.extend([("ctrl+r", "refresh"), ("esc", "close")]);
    bar_hints(&keys)
}

fn bar_hints(keys: &[(&str, &str)]) -> Vec<Span<'static>> {
    let mut spans = vec![Span::raw(" ")];
    spans.extend(key_hints(keys));
    spans.push(Span::raw(" "));
    spans
}

/// A panel in the dropdown under the prompt, as Claude Code draws them: no
/// border or title (the prompt's rule sets it off, and the command just
/// typed names it), the rows indented, and its keys on the last row.
fn panel(hint: &[Span<'static>]) -> Block<'static> {
    Block::new()
        .title_bottom(Line::from(hint.to_vec()).right_aligned())
        .padding(Padding::left(1))
}

fn dim() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}

/// The accent color: ANSI blue, so the terminal's theme picks its shade
/// and it sits with the rest of the palette, light or dark. The DOCENT
/// wordmark keeps to magenta, the slot nearest the brand's pink. Themes keep
/// magenta pink or purple whatever their hue, but many put their own accent
/// in the blue slot (Omarchy's Osaka Jade and Gruvbox, for two).
fn accent() -> Color {
    Color::Blue
}

/// `text` in lines at most `width` wide, broken between words; a word
/// longer than a line is broken inside it.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = vec![String::new()];
    for word in text.split_whitespace() {
        let mut word: Vec<char> = word.chars().collect();
        let line = lines.last_mut().expect("a line");
        let used = line.chars().count();
        if used > 0 && used + 1 + word.len() <= width {
            line.push(' ');
            line.extend(word);
            continue;
        }
        if used > 0 {
            lines.push(String::new());
        }
        while word.len() > width {
            let rest = word.split_off(width);
            *lines.last_mut().expect("a line") = word.into_iter().collect();
            lines.push(String::new());
            word = rest;
        }
        lines.last_mut().expect("a line").extend(word);
    }
    lines
}

/// `spans` cut to `width` cells, the last one that fits ending in `…`.
fn fit(spans: &[Span<'static>], width: usize) -> Vec<Span<'static>> {
    let mut left = width;
    let mut kept = Vec::new();
    for span in spans {
        let n = span.content.chars().count();
        if n <= left {
            left -= n;
            kept.push(span.clone());
        } else {
            if left > 0 {
                kept.push(Span::styled(truncate(&span.content, left), span.style));
            }
            break;
        }
    }
    kept
}

fn truncate(label: &str, max: usize) -> String {
    if label.chars().count() <= max {
        return label.to_string();
    }
    let kept: String = label.chars().take(max - 1).collect();
    format!("{}…", kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exit(prompts: usize, resumed: bool) -> Exit {
        Exit {
            session: "cli-1-2".to_string(),
            project: Some(("p-9".to_string(), "My App".to_string())),
            prompts,
            resumed,
            remembered: true,
        }
    }

    #[test]
    fn exit_screen_gives_the_resume_command() {
        let screen = exit_screen(&exit(3, false), Duration::from_secs(65), false);
        assert!(screen.contains("■ Docent session ended · 1min 5s · 3 messages · project My App"));
        assert!(screen.contains("  docent -s cli-1-2\n"));
        // A session whose project isn't recorded names it as well.
        let screen = exit_screen(&Exit { remembered: false, ..exit(3, false) }, Duration::from_secs(65), false);
        assert!(screen.contains("  docent -p p-9 -s cli-1-2\n"));
        assert!(screen.contains("Session ID: cli-1-2"));
        assert!(!screen.contains('\x1b'));
    }

    #[test]
    fn exit_screen_with_nothing_sent_has_nothing_to_resume() {
        let screen = exit_screen(&exit(0, false), Duration::from_secs(4), false);
        assert!(screen.contains("no conversation to resume"));
        assert!(!screen.contains(" -s "));
        // A resumed session has its history even with nothing sent now.
        let screen = exit_screen(&exit(0, true), Duration::from_secs(4), false);
        assert!(screen.contains("docent -s cli-1-2"));
    }

    #[test]
    fn exit_screen_quotes_what_the_shell_would_split() {
        assert_eq!(shell_word("cli-1-2"), "cli-1-2");
        assert_eq!(shell_word("my project"), "'my project'");
        assert_eq!(shell_word("it's"), "'it'\\''s'");
    }
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn screen(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect::<String>().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The color `text` is drawn in, where it last shows on the screen (an
    /// open panel's, under the conversation).
    fn color_of(app: &App, width: u16, height: u16, text: &str) -> Option<Color> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let buffer = terminal.backend().buffer();
        let first = text.chars().next()?.to_string();
        (0..height).rev().find_map(|y| {
            let row: Vec<&str> = (0..width).map(|x| buffer[(x, y)].symbol()).collect();
            let at = (0..row.len()).find(|&x| row[x..].concat().starts_with(text))?;
            debug_assert_eq!(row[at], first);
            Some(buffer[(at as u16, y)].fg)
        })
    }

    fn app() -> App {
        let mut app = App::new(Client::new(), None, None, Some("cli-test".to_string()));
        // A fixed id for the tests, not a session asked back.
        app.resuming = false;
        app
    }

    #[test]
    fn herdr_sees_a_question_as_blocked_and_a_command_as_working() {
        use crate::herdr::State;
        let mut app = app();
        assert_eq!(app.herdr_state(), State::Idle);

        app.ask = Some((std::path::PathBuf::from("."), vec!["ls".into()]));
        assert_eq!(app.herdr_state(), State::Blocked);
        app.ask = None;

        let (reply, _answer) = std::sync::mpsc::channel();
        app.apply(AppEvent::Password(crate::askpass::Ask { prompt: "Password:".into(), reply }));
        assert_eq!(app.herdr_state(), State::Blocked);
        app.passwords.clear();

        let (_, _report) = app.shell_entry("cargo test".into(), false);
        assert_eq!(app.herdr_state(), State::Working);
        app.jobs.clear();
        // A dev server left running in the background isn't work to wait on.
        let _ = app.shell_entry("npm run dev".into(), true);
        assert_eq!(app.herdr_state(), State::Idle);
    }

    #[test]
    fn the_activity_says_what_a_blocked_or_working_docent_is_on() {
        let mut app = app();
        assert_eq!(app.activity(), Activity::new("idle", "ready"));

        app.ask = Some((std::path::PathBuf::from("."), vec!["ls".into()]));
        assert_eq!(app.activity(), Activity { tool: Some("bash"), ..Activity::new("blocked", "approval") });
        app.ask = None;

        let (reply, _answer) = std::sync::mpsc::channel();
        app.apply(AppEvent::Password(crate::askpass::Ask { prompt: "Password:".into(), reply }));
        assert_eq!(app.activity(), Activity::new("blocked", "password"));
        app.passwords.clear();

        let (_, _report) = app.shell_entry("cargo test".into(), false);
        assert_eq!(app.activity(), Activity::new("working", "command"));
        app.jobs.clear();
        app.entries.clear();
    }

    #[test]
    fn the_activity_follows_a_turn_from_thinking_to_how_it_ended() {
        let mut app = app();
        app.phase = Phase::Ready;
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let start = |app: &mut App| {
            app.entries.push(Entry::Reply(Reply::default()));
            app.step = None;
            app.turn = Some(Turn {
                started: Instant::now(),
                task: runtime.spawn(async {}),
                entry: app.entries.len() - 1,
                tokens: 0,
                activity: None,
                files_dir: None,
                whole: Vec::new(),
                calls: Vec::new(),
            });
        };
        start(&mut app);
        assert_eq!(app.activity(), Activity::new("working", "thinking"));
        app.apply(AppEvent::Chat(ChatEvent::Status { step: "index".into(), message: "Indexing".into(), done: false }));
        assert_eq!(app.activity(), Activity::new("working", "server:index"));
        // done, the server's on to the next part, if only waiting on the model
        app.apply(AppEvent::Chat(ChatEvent::Status { step: "index".into(), message: "Documents indexed".into(), done: true }));
        assert_eq!(app.activity(), Activity::new("working", "thinking"));
        app.apply(AppEvent::Chat(ChatEvent::Status { step: "tools".into(), message: "Searching".into(), done: false }));
        assert_eq!(app.activity(), Activity::new("working", "server:tools"));
        // another step's end doesn't end this one
        app.apply(AppEvent::Chat(ChatEvent::Status { step: "index".into(), message: "Documents indexed".into(), done: true }));
        assert_eq!(app.activity(), Activity::new("working", "server:tools"));
        app.apply(AppEvent::Chat(ChatEvent::Status { step: "streaming".into(), message: "Generating".into(), done: false }));
        assert_eq!(app.activity(), Activity::new("working", "thinking"));
        app.apply(AppEvent::Chat(ChatEvent::Content("Hi".into())));
        assert_eq!(app.activity(), Activity::new("working", "streaming"));

        app.outcome = Outcome::Done;
        app.apply(AppEvent::TurnDone(Err("Connection refused".into())));
        assert_eq!(app.activity(), Activity::new("error", "turn_failed"));

        start(&mut app);
        app.stop_turn();
        assert_eq!(app.activity(), Activity::new("idle", "interrupted"));
    }

    #[test]
    fn a_new_session_starts_ready_whatever_the_last_one_ended_on() {
        let mut app = app();
        app.outcome = Outcome::Failed;
        assert_eq!(app.activity(), Activity::new("error", "turn_failed"));
        app.session_began();
        assert_eq!(app.activity(), Activity::new("idle", "ready"));
    }

    #[test]
    fn the_activity_is_reported_on_change_and_not_again_until_the_repeat() {
        let mut app = app();
        // nothing before the session begins, as it'd have no session.id
        app.report_activity();
        assert!(app.reported.is_none());
        app.session_began();
        app.report_activity();
        let first = app.reported.clone().unwrap();
        app.report_activity();
        // unchanged and recent: not sent again
        assert_eq!(app.reported.as_ref().unwrap().1, first.1);
        app.ask = Some((std::path::PathBuf::from("."), vec!["ls".into()]));
        app.report_activity();
        assert_eq!(app.reported.as_ref().unwrap().0.reason, "approval");
        // unchanged past the repeat: sent again
        app.reported.as_mut().unwrap().1 = Instant::now() - STATE_REPEAT;
        let before = app.reported.as_ref().unwrap().1;
        app.report_activity();
        assert!(app.reported.as_ref().unwrap().1 > before);
    }

    /// A run's report with nobody listening.
    fn report() -> Report {
        let (tx, _) = unbounded_channel();
        Report { id: 1, tx, stopped: Arc::new(AtomicBool::new(false)) }
    }

    #[test]
    fn indexing_is_not_shown_during_a_turn() {
        let mut app = app();
        app.phase = Phase::Ready;
        let agent = crate::AgentState { state: "indexing".into(), memory: None, documents: 1, pending: 0 };
        app.apply(AppEvent::Agent(app.project.as_ref().map(|p| p.0.clone()), Some(agent)));
        app.entries.push(Entry::Reply(Reply::default()));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        app.turn = Some(Turn {
            started: Instant::now(),
            task: runtime.spawn(async {}),
            entry: app.entries.len() - 1,
            tokens: 0,
            activity: None,
            files_dir: None,
            whole: Vec::new(),
            calls: Vec::new(),
        });
        app.chat_event(ChatEvent::Status { step: "index".into(), message: "Reading Testamento ejemplo.pdf".into(), done: false });

        // The turn waits on the folder's index, and says so.
        let shown = screen(&app, 80, 24);
        assert!(shown.contains("Reading Testamento ejemplo.pdf…"), "{}", shown);
        let home = std::env::var("HOME").unwrap();
        app.chat_event(ChatEvent::Status { step: "index".into(), message: format!("Checking documents in {}/src", home), done: false });
        let shown = screen(&app, 80, 24);
        assert!(shown.contains("Checking documents in ~/src…"), "{}", shown);

        // Past indexing, the turn's row follows the agent.
        app.chat_event(ChatEvent::Status { step: "explore".into(), message: "Searching documents".into(), done: false });
        let shown = screen(&app, 80, 24);
        assert!(shown.contains("Searching documents…"), "{}", shown);
        assert!(!shown.contains("Indexing documents…"), "{}", shown);

        // The answer being written says which model writes it, not the
        // agent's "Generating response".
        app.chat_event(ChatEvent::Status { step: "model".into(), message: "Selected minimax-m3 for the response".into(), done: false });
        app.chat_event(ChatEvent::Status { step: "streaming".into(), message: "Generating response...".into(), done: false });
        let shown = screen(&app, 80, 24);
        assert!(shown.contains("Generating with minimax-m3…"), "{}", shown);
        assert!(!shown.contains("Generating response"), "{}", shown);

        // Nor once the turn is over.
        app.turn = None;
        assert!(!screen(&app, 80, 24).contains("Indexing"));
    }

    #[test]
    fn indexing_never_takes_the_status_line() {
        let mut app = app();
        app.phase = Phase::Ready;
        let agent = crate::AgentState { state: "indexing".into(), memory: None, documents: 5, pending: 3 };
        app.apply(AppEvent::Agent(app.project.as_ref().map(|p| p.0.clone()), Some(agent)));
        assert!(!screen(&app, 80, 24).contains("Indexing"));
    }

    #[test]
    fn sync_is_gone_and_a_projects_folder_follows_it() {
        let elsewhere = tempfile::tempdir().unwrap();
        let elsewhere = std::fs::canonicalize(elsewhere.path()).unwrap();
        docent::link(&elsewhere, "p9").unwrap();
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.input = "/sync".into();
        app.submit();
        assert!(!app.entries.iter().any(|e| matches!(e, Entry::Notice(n) if n.contains("Syncing"))));
        assert!(!help_lines().iter().any(|l| l.to_string().contains("/sync")));
        // Switched to, the project works in its own folder, nothing synced.
        app.switch_project(("p9".into(), "Contracts".into()));
        assert_eq!(project_root("p9"), Some(elsewhere.clone()));
        let _ = std::fs::remove_dir_all(&elsewhere);
    }

    #[test]
    fn a_bang_command_runs_and_its_output_rides_with_the_next_prompt() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.input = "!echo hello".into();
        app.submit();
        assert_eq!(app.history, vec!["!echo hello".to_string()]);
        let Some(Entry::Shell(shell)) = app.entries.last() else { panic!("no shell entry") };
        assert_eq!(shell.command, "echo hello");
        let (output, ended) = run_command("echo hello", None, false, report());
        assert_eq!((output.as_str(), ended), (format!("{}echo hello\nhello", TRACE).as_str(), Some(Ended::Exited(0))));
        app.apply(AppEvent::Shell(shell.id, output, ended));
        let text = screen(&app, 80, 24);
        // Done, it says nothing more: only what went wrong is said.
        assert!(text.contains("! echo hello") && text.contains("  │ hello") && !text.contains("done"), "{}", text);
        // The shell's trace of the one command is the entry's first line again.
        assert!(!text.contains("$ echo hello"), "{}", text);
        assert_eq!(app.shell_context, vec!["I ran `echo hello` in the shell; it exited with 0:\n```\n$ echo hello\nhello\n```"]);
        // A /clear drops what wasn't sent, and a result arriving after it.
        app.input = "/clear".into();
        app.submit();
        app.apply(AppEvent::Shell(1, "late".into(), Some(Ended::Exited(0))));
        assert!(app.shell_context.is_empty() && app.entries.is_empty());
    }

    #[test]
    fn the_prompt_rules_turn_accent_while_a_bang_command_is_typed() {
        let rule_colors = |app: &App| {
            let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
            terminal.draw(|f| app.draw(f)).unwrap();
            let buffer = terminal.backend().buffer();
            (0..12).filter(|&y| buffer[(0, y)].symbol() == "─").map(|y| buffer[(0, y)].fg).collect::<Vec<_>>()
        };
        let mut app = app();
        app.phase = Phase::Ready;
        assert!(rule_colors(&app).iter().all(|&c| c != accent()));
        app.input = "!ls".into();
        let colors = rule_colors(&app);
        assert!(colors.len() >= 2 && colors.iter().rev().take(2).all(|&c| c == accent()), "{:?}", colors);
        // As in Claude Code's shell mode: `!` leads the prompt in the `>`'s
        // place, not twice over, and the footer says what mode this is.
        let text = screen(&app, 40, 12);
        assert!(text.contains("! ls") && !text.contains("> !ls") && text.contains("! for shell mode"), "{}", text);
        app.input = "!".into();
        app.cursor = 1;
        assert!(screen(&app, 80, 12).contains("! a command to run in the folder"));
        app.input.clear();
        assert!(!screen(&app, 40, 12).contains("shell mode"));
    }

    /// A command has no terminal to read from: one that opens it, as `sudo`
    /// does for a password, fails at once instead of being stopped by the
    /// kernel and running for ever.
    #[cfg(unix)]
    #[test]
    fn a_command_has_no_terminal_to_hang_on() {
        // The shell leads a session of its own, which has no terminal. A
        // session's leader leads its process group too, which `ps` tells on
        // Linux and macOS alike; macOS's has no `sid`.
        let (output, ended) = run_command("[ \"$(ps -o pgid= -p $$ | tr -d ' ')\" = \"$$\" ] && echo own session", None, false, report());
        assert!(output.ends_with("own session"), "{}", output);
        assert_eq!(ended, Some(Ended::Exited(0)));
        let (output, _) = run_command("exec 3</dev/tty || echo no terminal", None, false, report());
        assert!(output.ends_with("no terminal"), "{}", output);
    }

    #[test]
    fn a_failed_bang_command_shows_its_exit_code_and_keeps_the_tail() {
        let (output, ended) = run_command("echo oops >&2; exit 3", None, false, report());
        assert_eq!((output.as_str(), ended), (format!("{T}echo oops\noops\n{T}exit 3", T = TRACE).as_str(), Some(Ended::Exited(3))));
        let long = "z".repeat(SHELL_KEPT + 10);
        let kept = shell_context("cat big", &long, Some(Ended::Exited(0)), false);
        assert!(kept.contains("(earlier output cut)\n") && kept.matches('z').count() == SHELL_KEPT, "{}", kept.len());
        let mut lines = Vec::new();
        let shell =
            Shell { id: 1, command: "false".into(), output: String::new(), ended: Some(Ended::Exited(1)), background: false, detached: false };
        shell_lines(&shell, "", SHELL_SHOWN, &mut lines);
        assert!(lines.iter().any(|l| l.to_string() == "  ✗ exited with 1"));
    }

    #[test]
    fn shell_output_naming_the_docent_folder_is_kept_from_the_agent() {
        let output = format!(
            "{T}grep -rn fn .\n./src/main.rs:1:fn main() {{}}\n./.docent/conversations/a.json:3:fn x\n.docentignore:1:fn y",
            T = TRACE
        );
        let told = shell_context("grep -rn fn .", &output, Some(Ended::Exited(0)), false);
        assert!(told.contains("./src/main.rs:1:fn main() {}") && told.contains(".docentignore:1:fn y"), "{}", told);
        assert!(told.contains("$ grep -rn fn .") && !told.contains("conversations"), "{}", told);
        assert!(told.ends_with("```\n(1 line naming docent's own `.docent` folder left out)"), "{}", told);
        let asked = shell_context("ls .docent/skills", "./.docent/skills/review", Some(Ended::Exited(0)), false);
        assert!(asked.contains("./.docent/skills/review") && !asked.contains("left out"), "{}", asked);
        assert!(names_docent("/work/app/.docent") && names_docent("\"./.docent/memory.md\""));
        assert!(!names_docent("my.docent") && !names_docent("x.docentrc"));
    }

    #[test]
    fn a_streaming_reply_is_drawn_whole_on_the_frame_it_is_laid_out_again() {
        // A reply laid out a moment ago keeps its layout until the next
        // tick; once it's laid out again, with more lines, the frame
        // measures it as the new layout, so its tail isn't cut off for a
        // frame and back the next: that flickers.
        let mut app = app();
        app.phase = Phase::Ready;
        app.entries.push(Entry::Reply(Reply { text: "Here:\n```rust\nfn one() {}\n".into(), ..Default::default() }));
        let text = screen(&app, 60, 20);
        assert!(text.contains("fn one() {}"), "{}", text);
        let Some(Entry::Reply(reply)) = app.entries.last_mut() else { panic!("no reply") };
        for i in 2..6 {
            reply.text.push_str(&format!("fn f{}() {{}}\n", i));
        }
        // The last layout is a tick old, so this frame lays it out again.
        reply.rendered_at.set(Some(Instant::now() - 2 * TICK));
        let text = screen(&app, 60, 20);
        assert!(text.contains("fn one() {}") && text.contains("fn f5() {}"), "{}", text);
        let text = screen(&app, 60, 20);
        assert!(text.contains("fn one() {}") && text.contains("fn f5() {}"), "{}", text);
    }

    #[test]
    fn a_shell_block_says_how_it_ended_only_when_that_was_not_a_success() {
        let last = |ended: Option<Ended>, background: bool| {
            let shell = Shell { id: 1, command: "make".into(), output: String::new(), ended, background, detached: false };
            let mut lines = Vec::new();
            shell_lines(&shell, "⠋", SHELL_SHOWN, &mut lines);
            lines.last().map(|l| l.to_string()).unwrap_or_default()
        };
        assert_eq!(last(None, false), "  … running  ✕ stop");
        assert_eq!(last(None, true), "  … running in the background  ✕ stop");
        // A success says nothing more: the command is the block's last line.
        assert_eq!(last(Some(Ended::Exited(0)), false), "! make");
        assert_eq!(last(Some(Ended::Exited(0)), true), "! make");
        assert_eq!(last(Some(Ended::Exited(2)), false), "  ✗ exited with 2");
        assert_eq!(last(Some(Ended::Killed), false), "  ✗ killed by a signal");
        assert_eq!(last(Some(Ended::Stopped), true), "  ■ stopped");
    }

    #[test]
    fn a_script_shows_each_command_over_what_it_printed() {
        let script = "git fetch --prune\ngit branch -a";
        let mut shell = Shell { id: 1, command: script.into(), output: String::new(), ended: None, background: false, detached: false };
        let rows = |shell: &Shell| {
            let mut lines = Vec::new();
            shell_lines(shell, "⠋", SHELL_SHOWN, &mut lines);
            lines.iter().map(|l| l.to_string()).collect::<Vec<_>>()
        };
        // Before the shell traces, the script's lines are listed.
        assert_eq!(rows(&shell), ["⠋ git fetch --prune", "$ git branch -a", "  … running  ✕ stop"]);
        // Traced, each command sits over its own output; the first is the
        // head line, so it isn't repeated.
        shell.output = format!("{T}git fetch --prune\nFrom github.com:x/y\n - [deleted] old\n{T}git branch -a\n* main", T = TRACE);
        shell.ended = Some(Ended::Exited(0));
        assert_eq!(
            rows(&shell),
            ["! git fetch --prune", "  │ From github.com:x/y", "  │  - [deleted] old", "$ git branch -a", "  │ * main"]
        );
        // bash marks a nested `$(...)` with one more marker; a `+` or `$`
        // in the output itself is output.
        assert_eq!(trace_of("\u{1f}\u{1f}$ echo b"), Some("echo b"));
        assert_eq!(trace_of("$ not a trace"), None);
        assert_eq!(trace_of("+ not one either"), None);
    }

    #[test]
    fn a_command_streams_its_output_and_a_stop_or_an_ampersand_frees_the_wait() {
        // What it prints shows as it comes, ahead of its end.
        let (tx, mut rx) = unbounded_channel();
        let listened = Report { id: 7, tx, stopped: Arc::new(AtomicBool::new(false)) };
        let (output, ended) = run_command("echo one; sleep 0.4; echo two", None, false, listened);
        let traced = format!("{T}echo one\none\n{T}sleep 0.4\n{T}echo two\ntwo", T = TRACE);
        assert_eq!((output.as_str(), ended), (traced.as_str(), Some(Ended::Exited(0))));
        let mut printed = Vec::new();
        let mut started = false;
        while let Ok(event) = rx.try_recv() {
            match event {
                AppEvent::Started(7, pid) => started = pid > 0,
                AppEvent::Printed(7, text) => printed.push(text),
                _ => panic!("another event"),
            }
        }
        assert!(started);
        assert!(printed.first().is_some_and(|t| t.contains("\none") && !t.contains("two")), "{:?}", printed);
        // Stopped, a run ends as stopped, not failed.
        let stopped = Arc::new(AtomicBool::new(false));
        let flag = stopped.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            flag.store(true, Ordering::Relaxed);
        });
        let (tx, _) = unbounded_channel();
        let since = Instant::now();
        let (_, ended) = run_command("sleep 30", None, false, Report { id: 8, tx, stopped });
        assert_eq!(ended, Some(Ended::Stopped));
        assert!(since.elapsed() < Duration::from_secs(5));
        assert!(!Ended::Stopped.failed() && Ended::Killed.failed() && Ended::Exited(2).failed() && !Ended::Exited(0).failed());
        // `&` at the end marks a command to run in the background.
        assert_eq!(detached("npm run dev &"), ("npm run dev".to_string(), true));
        assert_eq!(detached("a && b"), ("a && b".to_string(), false));
        assert_eq!(detached("npm install\nnpm run dev &\n"), ("npm install\nnpm run dev".to_string(), true));
        // In the background, a quick failure is still caught...
        let (_, ended) = run_command("exit 2", None, true, report());
        assert_eq!(ended, Some(Ended::Exited(2)));
        // ...and one that keeps going is left to it, its end coming as an
        // event when it does.
        let (tx, mut rx) = unbounded_channel();
        let stopped = Arc::new(AtomicBool::new(false));
        let (output, ended) = run_command("echo up; sleep 30", None, true, Report { id: 9, tx, stopped: stopped.clone() });
        let up = format!("{T}echo up\nup\n{T}sleep 30", T = TRACE);
        assert_eq!((output.as_str(), ended), (up.as_str(), None));
        stopped.store(true, Ordering::Relaxed);
        let end = loop {
            match rx.blocking_recv() {
                Some(AppEvent::Shell(9, output, ended)) => break (output, ended),
                Some(_) => {}
                None => panic!("no end"),
            }
        };
        assert_eq!(end, (up, Some(Ended::Stopped)));
    }

    #[test]
    fn scripts_left_unrun_after_one_fails_leave_the_running_list() {
        let mut app = app();
        app.phase = Phase::Ready;
        let (first, _) = app.shell_entry("git pull".into(), false);
        let (second, _) = app.shell_entry("cd app\ngit branch -d old".into(), false);
        let (third, _) = app.shell_entry("git push".into(), false);
        app.apply(AppEvent::Shell(first, "fatal".into(), Some(Ended::Exited(1))));
        // Never started, so nothing would end them: they'd be listed
        // under the prompt forever, with nothing to end.
        app.apply(AppEvent::Unrun(vec![second, third]));
        assert!(app.jobs.is_empty());
        assert!(!app.entries.iter().any(|e| matches!(e, Entry::Shell(s) if s.id != first)));
        assert!(matches!(app.entries.last(), Some(Entry::Notice(n)) if n == "Not run: cd app; git branch -d old; git push"));
    }

    #[test]
    fn stop_ends_the_commands_still_running_and_a_background_one_is_told_of_twice() {
        let mut app = app();
        app.phase = Phase::Ready;
        let (id, report) = app.shell_entry("npm run dev".into(), true);
        let (_, other) = app.shell_entry("cargo test".into(), false);
        app.apply(AppEvent::Started(id, 4242));
        assert_eq!(app.jobs.iter().map(|j| j.pid).collect::<Vec<_>>(), [Some(4242), None]);
        let text = screen(&app, 80, 24);
        assert!(text.contains("… running  ✕ stop"), "{}", text);
        // In the background, it's listed under the prompt, not in the chat,
        // until it ends.
        assert!(!text.contains("running in the background"), "{}", text);
        assert!(text.lines().any(|r| r.contains("npm run dev (") && r.contains(", background)")), "{}", text);
        // A click on its `✕ stop` ends only that one.
        app.jobs[0].pid = None;
        app.act(&format!("stop/{}", id));
        assert!(report.stopped.load(Ordering::Relaxed) && !other.stopped.load(Ordering::Relaxed));
        app.apply(AppEvent::Shell(id, "up".into(), Some(Ended::Stopped)));
        assert_eq!(app.jobs.len(), 1);
        assert!(screen(&app, 80, 24).contains("  ■ stopped"));
        assert_eq!(
            app.shell_context.last().map(String::as_str),
            Some("I ran `npm run dev` in the shell; it was stopped by me:\n```\nup\n```")
        );
        // A background one told of as running has its end told as that
        // one's; what it prints shows meanwhile.
        let (id, _) = app.shell_entry("npm start".into(), true);
        app.apply(AppEvent::Shell(id, "listening".into(), None));
        assert!(app.shell_context.last().unwrap().starts_with("I started `npm start` in the shell; it's still running"));
        app.apply(AppEvent::Printed(id, "listening\nGET /".into()));
        assert!(!screen(&app, 80, 30).contains("GET /"), "a background run's log stays out of the chat");
        app.overlay = Overlay::Shell(id);
        assert!(screen(&app, 80, 30).contains("│ GET /"), "but expands under the prompt");
        app.overlay = Overlay::None;
        app.apply(AppEvent::Shell(id, "listening\nGET /\ncrash".into(), Some(Ended::Exited(1))));
        assert!(app.shell_context.last().unwrap().starts_with("The background `npm start` I started in the shell has since exited with 1"));
        assert_eq!(app.jobs.len(), 1);
        app.stop_jobs(|_| true);
        assert!(other.stopped.load(Ordering::Relaxed));
    }

    #[test]
    fn a_click_expands_a_shell_run_under_the_prompt_and_its_stop_ends_it() {
        let mut app = app();
        app.phase = Phase::Ready;
        let (id, report) = app.shell_entry("sleep 30".into(), false);
        let (other_id, other) = app.shell_entry("npm run dev".into(), true);
        let mouse = |kind, (column, row): (u16, u16)| MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE };
        let click = |app: &mut App, wanted: &str, nth: usize| {
            let text = screen(app, 80, 24);
            let rows: Vec<&str> = text.lines().collect();
            let y = rows.iter().enumerate().filter(|(_, r)| r.contains(wanted)).nth(nth).map(|(y, _)| y).expect(&text);
            let x = rows[y][..rows[y].find(wanted).unwrap()].chars().count() as u16;
            app.mouse(mouse(MouseEventKind::Down(MouseButton::Left), (x, y as u16)));
            app.mouse(mouse(MouseEventKind::Up(MouseButton::Left), (x, y as u16)));
        };
        app.apply(AppEvent::Printed(id, "tick".into()));
        // Under the prompt, each one still running, with how long it's been.
        let text = screen(&app, 80, 24);
        let listed = |text: &str, wanted: &str| text.lines().find(|r| r.contains(wanted) && r.ends_with(')')).map(str::to_string);
        assert!(listed(&text, "sleep 30 (").is_some(), "{}", text);
        assert!(listed(&text, "npm run dev (").is_some_and(|r| r.contains(", background)")), "{}", text);
        // The output is nothing to click.
        click(&mut app, "│ tick", 0);
        assert!(!report.stopped.load(Ordering::Relaxed) && app.opened.is_none() && matches!(app.overlay, Overlay::None));
        // The entry's command line expands it: all it printed, under the
        // prompt, where its `✕ stop` is too.
        click(&mut app, "sleep 30", 0);
        assert!(matches!(app.overlay, Overlay::Shell(i) if i == id));
        let text = screen(&app, 80, 24);
        assert!(text.lines().any(|r| r.contains("[esc] close") && r.contains("[x] stop")) && text.contains("│ tick"), "{}", text);
        app.overlay = Overlay::None;
        // So does its line under the prompt; the panel's `✕ stop` stops
        // that one, and that one alone.
        click(&mut app, "npm run dev (", 0);
        assert!(matches!(app.overlay, Overlay::Shell(i) if i == other_id));
        click(&mut app, "[x] stop", 0);
        assert!(other.stopped.load(Ordering::Relaxed) && !report.stopped.load(Ordering::Relaxed));
        assert!(app.opened.is_none() && app.copied.is_none());
        app.apply(AppEvent::Shell(other_id, String::new(), Some(Ended::Stopped)));
        assert!(screen(&app, 80, 24).contains("  ■ stopped"));
        // Ended, it's off the list under the prompt, and its command line
        // still expands it; the entry's `✕ stop` stops the one left.
        app.overlay = Overlay::None;
        let text = screen(&app, 80, 24);
        assert!(listed(&text, "npm run dev (").is_none() && listed(&text, "sleep 30 (").is_some(), "{}", text);
        click(&mut app, "npm run dev", 0);
        assert!(matches!(app.overlay, Overlay::Shell(i) if i == other_id));
        app.overlay = Overlay::None;
        click(&mut app, "✕ stop", 0);
        assert!(report.stopped.load(Ordering::Relaxed));
        app.apply(AppEvent::Shell(id, "tick".into(), Some(Ended::Stopped)));
        assert!(app.jobs.is_empty() && !screen(&app, 80, 24).contains("✕ stop"));
    }

    #[test]
    fn ctrl_b_selects_a_running_command_from_the_keyboard_to_expand_or_stop() {
        let mut app = app();
        app.phase = Phase::Ready;
        let press = |app: &mut App, code: KeyCode, modifiers: KeyModifiers| app.key(KeyEvent::new(code, modifiers));
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(matches!(app.entries.last(), Some(Entry::Notice(n)) if n == "Nothing is running"));
        let (id, report) = app.shell_entry("sleep 30".into(), false);
        let (other_id, other) = app.shell_entry("npm run dev".into(), true);
        assert!(screen(&app, 80, 24).contains(&format!("[{}] running", tasks_key())));
        // `/tasks` opens the list as the key does, as in Claude Code.
        app.input = "/tasks".into();
        app.submit();
        assert!(matches!(app.overlay, Overlay::Jobs { selected: 0 }));
        app.overlay = Overlay::None;
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(matches!(app.overlay, Overlay::Jobs { selected: 0 }));
        let text = screen(&app, 80, 24);
        assert!(text.contains("› ⠋ sleep 30 (") || text.contains("› [-] sleep 30 ("), "{}", text);
        assert!(text.contains("[x] stop"), "{}", text);
        // Down, then enter: the second one, expanded; esc back to the prompt.
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert!(matches!(app.overlay, Overlay::Jobs { selected: 1 }));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(app.overlay, Overlay::Shell(i) if i == other_id));
        // `x` there stops it, and that one alone.
        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        assert!(other.stopped.load(Ordering::Relaxed) && !report.stopped.load(Ordering::Relaxed));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(matches!(app.overlay, Overlay::None));
        // Back in the list, a run ending keeps the selection on a row, and
        // `x` stops the selected one; the last one gone closes the list.
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        app.apply(AppEvent::Shell(other_id, String::new(), Some(Ended::Stopped)));
        assert!(matches!(app.overlay, Overlay::Jobs { selected: 0 }));
        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        assert!(report.stopped.load(Ordering::Relaxed));
        app.apply(AppEvent::Shell(id, String::new(), Some(Ended::Stopped)));
        assert!(matches!(app.overlay, Overlay::None) && app.jobs.is_empty());
        // Typing anything else leaves the list for the prompt.
        let (_, _) = app.shell_entry("cargo test".into(), false);
        press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('h'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, Overlay::None) && app.input == "h");
    }

    #[test]
    fn a_failed_check_is_fixed_until_it_passes_repeats_itself_or_runs_out_of_rounds() {
        let seen = |errors: &[&str]| errors.iter().map(|e| e.to_string()).collect::<Vec<_>>();
        assert_eq!(after_check(Some(0), "", 0, &[]), AfterCheck::Passed);
        assert_eq!(after_check(Some(0), "", 3, &seen(&["err"])), AfterCheck::Passed);
        assert_eq!(after_check(Some(1), "err A", 0, &[]), AfterCheck::Fix(1));
        assert_eq!(after_check(None, "err B", 1, &seen(&["err A"])), AfterCheck::Fix(2));
        assert_eq!(after_check(Some(101), "err C", 2, &seen(&["err A", "err B"])), AfterCheck::Fix(3));
        assert_eq!(after_check(Some(1), "err C", 3, &seen(&["err C"])), AfterCheck::Stalled);
        // A fix that undoes the last one goes round in circles.
        assert_eq!(after_check(Some(1), "err A", 2, &seen(&["err A", "err B"])), AfterCheck::Stalled);
        assert_eq!(after_check(Some(1), "err F", FIX_ROUNDS, &seen(&["err E"])), AfterCheck::OutOfRounds);
        assert_eq!(head("abc", 5), "abc");
        assert_eq!(head("abcdef", 3), "abc\n(more output cut)");
    }

    #[test]
    fn a_bash_tool_call_names_its_command_or_says_why_it_cant_run() {
        assert_eq!(bash_command("bash", r#"{"command": " ls -la ", "description": "List"}"#), Ok(("ls -la".into(), Some("List".into()))));
        assert_eq!(bash_command("bash", r#"{"command": "pwd"}"#), Ok(("pwd".into(), None)));
        assert!(bash_command("python", r#"{"code": "1"}"#).unwrap_err().contains("no tool named `python`"));
        assert!(bash_command("bash", "{not json").unwrap_err().contains("aren't valid JSON"));
        assert!(bash_command("bash", r#"{"command": ""}"#).unwrap_err().contains("no `command` given"));
    }

    #[test]
    fn a_tool_calls_output_keeps_its_end_and_its_start() {
        assert_eq!(tool_output("", Some(Ended::Exited(0))), "Exit code: 0\n(no output)");
        assert_eq!(tool_output(&format!("{TRACE}make\nok"), Some(Ended::Exited(2))), "Exit code: 2\n$ make\nok");
        assert!(tool_output("up", None).starts_with("Still running in the background"));
        let long = format!("start{}end", "x".repeat(10_000));
        let kept = tool_output(&long, Some(Ended::Killed));
        assert!(kept.starts_with("Killed by a signal\nstart") && kept.ends_with("end"), "{}", &kept[..40]);
        assert!(kept.contains(&format!("…({} characters cut)…", 10_008 - TOOL_KEPT)));
        assert!(kept.chars().count() < TOOL_KEPT + 100);
        assert_eq!(head_tail("héllo wörld", 4), "hé\n…(7 characters cut)…\nld");
    }

    #[test]
    fn a_tool_call_that_writes_the_projects_files_is_answered_with_how_to_give_them_and_not_run() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/tui.rs"), "const TOOL_KEPT: usize = 6000;\n").unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "app".into()));
        let sent = Sent { system: Some("sys".into()), message: "double it".into(), files_dir: Some(dir.path().to_path_buf()), ..Default::default() };
        app.tooling = Some(Tooling { sent, ..Default::default() });
        app.entries.push(Entry::Reply(Reply::default()));
        app.turn = Some(Turn {
            started: Instant::now(),
            task: runtime.spawn(async {}),
            entry: app.entries.len() - 1,
            tokens: 0,
            activity: None,
            files_dir: Some(dir.path().to_path_buf()),
            whole: Vec::new(),
            calls: Vec::new(),
        });
        // What Qwen4-35B called to change a file, with a read beside it.
        let script = "python3 - <<'EOF'\np='src/tui.rs'\ns=open(p).read().replace('6000', '12000')\nopen(p,'w').write(s)\nEOF";
        let calls = vec![
            chat::ToolCall { id: "call_1".into(), name: "bash".into(), arguments: serde_json::json!({"command": script}).to_string() },
            chat::ToolCall { id: "call_2".into(), name: "bash".into(), arguments: r#"{"command":"grep -n TOOL_KEPT src/tui.rs"}"#.into() },
        ];
        app.apply(AppEvent::Chat(ChatEvent::ToolCalls(calls)));
        app.apply(AppEvent::TurnDone(Ok(TurnStats { tokens: 1, elapsed: Duration::from_secs(1), cut_off: false })));
        // Only the read is asked about; the write is answered at once.
        assert!(matches!(app.entries.last(), Some(Entry::Ask(_, c)) if c == &["grep -n TOOL_KEPT src/tui.rs"]));
        let tooling = app.tooling.as_ref().unwrap();
        let result = tooling.calls[0].result.as_deref().expect("answered at once");
        assert!(result.starts_with("Not run: this command changes src/tui.rs through the shell"), "{result}");
        assert!(result.contains("`edit`"), "{result}");
        assert!(tooling.calls[0].command.is_none());
        let Some(Entry::Reply(shown)) = app.entries.iter().rev().find(|e| matches!(e, Entry::Reply(_))) else { panic!() };
        assert!(shown.text.contains("Asked to change src/tui.rs through the shell"), "{}", shown.text);
        assert_eq!(std::fs::read_to_string(dir.path().join("src/tui.rs")).unwrap(), "const TOOL_KEPT: usize = 6000;\n");
    }

    #[test]
    fn a_replys_tool_calls_run_as_its_commands_and_their_output_goes_back_until_it_answers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\n").unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "app".into()));
        let sent = Sent { system: Some("sys".into()), message: "build it".into(), files_dir: Some(dir.path().to_path_buf()), ..Default::default() };
        app.tooling = Some(Tooling { sent, ..Default::default() });
        app.entries.push(Entry::Reply(Reply::default()));
        app.turn = Some(Turn {
            started: Instant::now(),
            task: runtime.spawn(async {}),
            entry: app.entries.len() - 1,
            tokens: 0,
            activity: None,
            files_dir: Some(dir.path().to_path_buf()),
            whole: Vec::new(),
            calls: Vec::new(),
        });
        let call = |id: &str, name: &str, arguments: &str| chat::ToolCall { id: id.into(), name: name.into(), arguments: arguments.into() };
        // A reply ends calling tools: its text, then the turn's end.
        let reply = |app: &mut App, text: &str, calls: Vec<chat::ToolCall>| {
            app.apply(AppEvent::Chat(ChatEvent::Content(text.into())));
            app.apply(AppEvent::Chat(ChatEvent::ToolCalls(calls)));
            app.apply(AppEvent::TurnDone(Ok(TurnStats { tokens: 1, elapsed: Duration::from_secs(1), cut_off: false })));
        };
        let key = |app: &mut App, code: KeyCode| app.key(KeyEvent::new(code, KeyModifiers::NONE));
        let run_of = |app: &App| app.tooling.as_ref().and_then(|t| t.calls.iter().find_map(|c| c.run)).expect("a call runs");
        let last_round = |app: &App| app.tooling.as_ref().unwrap().rounds.last().cloned().unwrap();

        // A `bash` call is asked about as a fenced command is, and shows in
        // the reply as one; another tool's is answered there and then. The
        // fenced block in its text only illustrates, so it isn't run.
        reply(
            &mut app,
            "Building first.\n\n```sh\nrm -rf /\n```\n",
            vec![call("call_1", "bash", r#"{"command":"cargo build","description":"Build it"}"#), call("call_2", "python", "{}")],
        );
        assert!(matches!(app.entries.last(), Some(Entry::Ask(_, c)) if c == &["cargo build"]));
        let Some(Entry::Reply(shown)) = app.entries.iter().rev().find(|e| matches!(e, Entry::Reply(_))) else { panic!() };
        assert!(shown.text.ends_with("```sh\n# Build it\ncargo build\n```\n"), "{}", shown.text);
        let tooling = app.tooling.as_ref().unwrap();
        assert_eq!(tooling.rounds.len(), 1);
        assert_eq!(tooling.rounds[0]["content"], "Building first.\n\n```sh\nrm -rf /\n```\n");
        assert_eq!(tooling.rounds[0]["tool_calls"][1]["function"]["name"], "python");
        assert!(tooling.calls[1].result.as_deref().is_some_and(|r| r.contains("no tool named `python`")));
        // Run, and its output goes back in a turn of its own, the request
        // carried on: no prompt shows for it, nor does the output wait for
        // the next one.
        key(&mut app, KeyCode::Enter);
        let id = run_of(&app);
        let entries = app.entries.len();
        app.apply(AppEvent::Ran(id, "p1".into(), "Compiling app\nFinished".into(), Some(Ended::Exited(0))));
        assert!(app.turn.is_some(), "the next round was sent");
        assert!(matches!(app.entries.last(), Some(Entry::Reply(_))) && app.entries.len() == entries + 1);
        assert!(app.shell_context.is_empty());
        let tooling = app.tooling.as_ref().unwrap();
        assert_eq!(tooling.rounds[1], serde_json::json!({"role": "tool", "tool_call_id": "call_1", "content": "Exit code: 0\nCompiling app\nFinished"}));
        assert_eq!(tooling.rounds[2]["tool_call_id"], "call_2");

        // Skipped, the agent hears so and goes on without it.
        reply(&mut app, "", vec![call("call_3", "bash", r#"{"command":"cargo publish"}"#)]);
        assert_eq!(app.tooling.as_ref().unwrap().rounds[3]["content"], serde_json::Value::Null);
        key(&mut app, KeyCode::Esc);
        assert!(matches!(app.entries.iter().rev().nth(1), Some(Entry::Notice(n)) if n == "Skipped: cargo publish"));
        assert!(app.turn.is_some());
        assert_eq!(last_round(&app)["content"], TOOL_DECLINED);

        // Auto-approved, a call runs at once. The same command failing
        // twice running stops the rounds; its output rides with the next
        // prompt.
        app.always_run = true;
        reply(&mut app, "", vec![call("call_4", "bash", r#"{"command":"cargo test"}"#)]);
        app.apply(AppEvent::Ran(run_of(&app), "p1".into(), "test failed".into(), Some(Ended::Exited(101))));
        assert_eq!(last_round(&app)["content"], "Exit code: 101\ntest failed");
        reply(&mut app, "", vec![call("call_5", "bash", r#"{"command":"cargo test"}"#)]);
        app.apply(AppEvent::Ran(run_of(&app), "p1".into(), "test failed".into(), Some(Ended::Exited(101))));
        assert!(app.turn.is_none(), "no round after the same failure twice");
        assert!(matches!(app.entries.last(), Some(Entry::Warning(w)) if w.starts_with("`cargo test` failed again")));
        assert_eq!(app.shell_context.len(), 1);
        assert!(app.shell_context[0].starts_with("I ran `cargo test` in the shell; it exited with 101"));
        assert!(app.idle(), "the next prompt goes");

        // A reply with no tool calls is as before: its fenced commands run.
        app.shell_context.clear();
        app.send_turn("go".into(), "go".into(), Vec::new(), false);
        let entry = app.entries.len() - 1;
        let turn = app.turn.as_mut().unwrap();
        (turn.files_dir, turn.entry) = (Some(dir.path().to_path_buf()), entry);
        let sent = Sent { files_dir: Some(dir.path().to_path_buf()), ..Default::default() };
        app.tooling = Some(Tooling { sent, ..Default::default() });
        reply(&mut app, "```sh\ngit status\n```\n", Vec::new());
        assert!(matches!(app.entries.last(), Some(Entry::Shell(s)) if s.command == "git status"));
        assert!(app.tooling.as_ref().unwrap().calls.is_empty());

    }

    #[test]
    fn a_command_called_on_a_turn_with_no_folder_is_not_run() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "general_chat".into()));
        let sent = Sent { message: "what about next weekend?".into(), ..Default::default() };
        app.tooling = Some(Tooling { sent, ..Default::default() });
        app.entries.push(Entry::Reply(Reply::default()));
        app.turn = Some(Turn {
            started: Instant::now(),
            task: runtime.spawn(async {}),
            entry: app.entries.len() - 1,
            tokens: 0,
            activity: None,
            files_dir: None,
            whole: Vec::new(),
            calls: Vec::new(),
        });
        // The web tools are the framework's, run there: a call that reaches
        // here is one of Docent's own, which this turn never offered.
        let calls = vec![chat::ToolCall { id: "call_2".into(), name: "bash".into(), arguments: r#"{"command": "ls"}"#.into() }];
        app.apply(AppEvent::Chat(ChatEvent::ToolCalls(calls)));
        app.apply(AppEvent::TurnDone(Ok(TurnStats { tokens: 1, elapsed: Duration::from_secs(1), cut_off: false })));
        // The command has nowhere to run: it's answered so, with no question,
        // and the round goes back to the agent.
        assert!(app.ask.is_none() && app.commands.is_none());
        assert!(app.turn.is_some(), "the next round was sent");
        let rounds = &app.tooling.as_ref().unwrap().rounds;
        assert!(rounds.last().unwrap()["content"].as_str().is_some_and(|r| r.contains("no working folder")), "{:?}", rounds);
    }

    #[test]
    fn explore_reads_the_paths_a_model_names_its_own_way_and_says_so_of_none() {
        let paths = |arguments: &str| explore_paths(arguments).unwrap();
        // The overview: no arguments, however a server writes that.
        for none in ["", "{}", "null", r#"{"paths": []}"#, r#"{"paths": null}"#, r#"{"paths": ""}"#] {
            assert!(paths(none).is_empty(), "{}", none);
        }
        assert_eq!(paths(r#"{"paths": ["src/main.rs", " README.md "]}"#), ["src/main.rs", "README.md"]);
        // One path as a string, a list written as one, and the key by
        // another name.
        assert_eq!(paths(r#"{"paths": "src/main.rs"}"#), ["src/main.rs"]);
        assert_eq!(paths(r#"{"paths": "[\"src/main.rs\", \"src/lib.rs\"]"}"#), ["src/main.rs", "src/lib.rs"]);
        assert_eq!(paths(r#"{"path": "jade.sh"}"#), ["jade.sh"]);
        assert_eq!(paths(r#"{"files": ["jade.sh"]}"#), ["jade.sh"]);
        assert_eq!(paths(r#"{"file": "jade.sh:1-40"}"#), ["jade.sh:1-40"]);
        // Arguments that hold something but name no path aren't the
        // overview: the agent is told what to give.
        let error = explore_paths(r#"{"query": "where is main"}"#).unwrap_err();
        assert!(error.starts_with("Error: `explore` takes only `paths`, not `query`"), "{}", error);
        assert!(error.contains(r#"{"paths": ["src/app.rs"]}"#), "{}", error);
        assert!(explore_paths(r#"{"paths": ["#).unwrap_err().starts_with("Error: the arguments aren't valid JSON"));
        assert!(explore_paths(r#"{"paths": 3}"#).unwrap_err().starts_with("Error: `paths` isn't a list of paths"));
        assert!(explore_paths(r#"["src/main.rs"]"#).unwrap_err().starts_with("Error: the arguments aren't a JSON object"));
    }

    #[test]
    fn an_image_a_call_opens_is_attached_with_the_next_round() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("shot.png"), b"png").unwrap();
        let sent = Sent { message: "what's in shot.png".into(), files_dir: Some(dir.path().to_path_buf()), ..Default::default() };
        let mut tooling = Tooling { sent, ..Default::default() };
        let call = |id: &str, name: &str, arguments: &str| chat::ToolCall { id: id.into(), name: name.into(), arguments: arguments.into() };
        let calls = vec![call("call_1", "open_image", r#"{"path": "shot.png"}"#), call("call_2", "read_pdf", r#"{"path": "gone.pdf"}"#)];
        let (commands, shown) = tooling.called("", calls);
        // Done at once, with nothing to ask about or run.
        assert!(commands.is_empty());
        assert!(shown.contains("\n\nOpened shot.png\n") && shown.contains("\n\nCouldn't read gone.pdf\n"), "{}", shown);
        assert!(tooling.calls[0].result.as_deref().unwrap().contains("attached to this message as an image"));
        assert!(tooling.calls[1].result.as_deref().unwrap().starts_with("Error: `gone.pdf`: no such file"));
        let attached: Vec<&std::path::Path> = tooling.attach.iter().map(|a| a.path.as_path()).collect();
        assert_eq!(attached, [dir.path().join("shot.png")]);
        // A tool that isn't one of them is told which are.
        let (_, _) = tooling.called("", vec![call("call_3", "view", "{}")]);
        assert!(tooling.calls[0].result.as_deref().unwrap().contains("`open_image`, `read_pdf` and `write_pdf`"));
    }

    #[test]
    fn a_document_dropped_on_the_prompt_isnt_looked_for_in_the_folder() {
        let (dir, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(dir.path().join("main.rs"), "fn main() {}\n").unwrap();
        let doc = |name: &str| Attachment { label: "[Doc 1]".into(), path: elsewhere.path().join(name) };
        // The agent is told where its text is; of an image, nothing.
        let note = dropped_note(&[doc("brief.pdf"), doc("shot.png")]).unwrap();
        assert!(note.starts_with("(Attached to this message: `brief.pdf`. It isn't a file of the project folder"), "{}", note);
        assert!(dropped_note(&[doc("brief.pdf"), doc("sums.csv")]).unwrap().contains("`brief.pdf`, `sums.csv`. They aren't files"));
        assert_eq!(dropped_note(&[doc("shot.png")]), None);

        // Asked for all the same, it's told again, and the rest is read.
        let sent = Sent { files_dir: Some(dir.path().to_path_buf()), dropped: vec![elsewhere.path().join("brief.pdf")], ..Default::default() };
        let mut tooling = Tooling { sent, ..Default::default() };
        let (result, note) = tooling.explore(r#"{"paths": ["brief.pdf"]}"#);
        assert!(result.contains("`brief.pdf`: not read; it was dropped on the prompt") && result.contains("`ATTACHMENT [brief.pdf]:`"), "{}", result);
        assert_eq!(note, "brief.pdf came with the message");
        let (result, note) = tooling.explore(r#"{"paths": ["./brief.pdf", "main.rs"]}"#);
        assert!(result.contains("it was dropped on the prompt") && result.contains("fn main() {}"), "{}", result);
        assert_eq!(note, "Read main.rs");
        // A file of the folder by that name is the one read.
        std::fs::write(dir.path().join("brief.pdf"), "x").unwrap();
        assert!(!tooling.explore(r#"{"paths": ["brief.pdf"]}"#).0.contains("dropped on the prompt"));
    }

    #[test]
    fn the_overview_is_given_once_and_asking_on_for_it_stops_the_rounds() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
        std::fs::write(dir.path().join("main.rs"), "fn main() {}\n").unwrap();
        let sent = Sent { message: "fix it".into(), files_dir: Some(dir.path().to_path_buf()), ..Default::default() };
        let mut tooling = Tooling { sent, ..Default::default() };

        let (result, note) = tooling.explore("{}");
        assert!(result.starts_with("A Rust project at"), "{}", result);
        assert_eq!(note, "Read the codebase's overview");
        // Again: not the overview twice, and it's told to read by paths.
        let (result, note) = tooling.explore("");
        assert!(result.starts_with("You already have the overview"), "{}", result);
        assert_eq!(note, "Asked for the overview again");
        assert!(tooling.stop.is_none());
        // A file read between: the overview may be had again, in full.
        let (result, _) = tooling.explore(r#"{"path": "main.rs"}"#);
        assert!(result.contains("    1:fn main() {}"), "{}", result);
        assert!(tooling.explore("{}").0.starts_with("A Rust project at"));

        // Going on asking, or with arguments that name no path: stopped.
        assert!(tooling.explore("{}").0.starts_with("You already have"));
        let (result, note) = tooling.explore(r#"{"query": "main"}"#);
        assert!(result.starts_with("Error: `explore` takes only `paths`"), "{}", result);
        assert_eq!(note, "Asked to read with arguments that name no path");
        assert!(tooling.stop.is_none());
        tooling.explore("{}");
        let why = tooling.stop.as_deref().unwrap();
        assert!(why.contains("called `explore` 3 times running without reading anything new"), "{}", why);
    }

    #[test]
    fn a_turns_reads_walk_the_project_and_lines_read_arent_sent_twice() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("reviews.json"), "[]\n").unwrap();
        let lines: String = (1..=60).map(|n| format!("rule {}\n", n)).collect();
        std::fs::write(dir.path().join("guidelines.md"), &lines).unwrap();
        let sent = Sent { message: "summarise".into(), files_dir: Some(dir.path().to_path_buf()), ..Default::default() };
        let mut tooling = Tooling { sent, ..Default::default() };
        let both = r#"{"paths": ["reviews.json", "guidelines.md:1-40"]}"#;

        let (result, note) = tooling.explore(both);
        assert!(result.contains("    1:rule 1\n"), "{}", result);
        assert_eq!(note, "Read reviews.json, guidelines.md:1-40");
        // The same again, in any order: not sent, and pointed at the rest.
        let (result, note) = tooling.explore(r#"{"paths": ["./guidelines.md:1-40", "reviews.json"]}"#);
        assert!(result.contains("`guidelines.md` lines 1-40: already read, above"), "{}", result);
        assert!(result.contains("lines you haven't read start at `guidelines.md:41-…`"), "{}", result);
        assert!(result.contains("`reviews.json`: already read, above, and not changed since; not sent again; you have the whole file"), "{}", result);
        assert!(result.contains("Nothing new was read.") && !result.contains("rule 1\n"), "{}", result);
        assert_eq!(note, "Asked to read ./guidelines.md:1-40, reviews.json again");
        // Lines within those read are read already, however many reads ago.
        tooling.explore(r#"{"paths": ["guidelines.md:41-50"]}"#);
        assert_eq!(tooling.unread, 0);
        assert!(tooling.explore(r#"{"paths": ["guidelines.md:10-45"]}"#).0.contains("lines 10-45: already read"));
        // Lines past them are read, and with the rest the file is all
        // read. A file read calls ago is given once more: it may be out of
        // the model's window.
        let (result, _) = tooling.explore(r#"{"paths": ["reviews.json", "guidelines.md:45-60"]}"#);
        assert!(result.contains("   60:rule 60") && result.contains("    1:[]"), "{}", result);
        assert!(tooling.explore(r#"{"paths": ["guidelines.md"]}"#).0.contains("you have the whole file"));
        // A file changed since is new.
        std::fs::write(dir.path().join("reviews.json"), "[1]\n").unwrap();
        let (result, _) = tooling.explore(both);
        assert!(result.contains("    1:[1]") && result.contains("`guidelines.md` lines 1-40: already read"), "{}", result);
        assert_eq!(tooling.unread, 0);
        // The lines read calls ago, once more, and never a third time.
        let (result, _) = tooling.explore(both);
        assert!(result.contains("    1:rule 1\n") && result.contains("`reviews.json`: already read"), "{}", result);

        // Going on asking for what was read: stopped. So is a file that
        // isn't there, asked for over and over.
        assert!(tooling.explore(both).0.contains("    1:[1]"));
        assert!(tooling.explore(both).0.contains("Nothing new was read."));
        let (_, note) = tooling.explore(r#"{"paths": ["nope.md"]}"#);
        assert_eq!(note, "Couldn't read nope.md");
        assert!(tooling.stop.is_none());
        tooling.explore(both);
        let why = tooling.stop.as_deref().unwrap();
        assert!(why.contains("called `explore` 3 times running without reading anything new"), "{}", why);
    }

    #[test]
    fn explore_calls_read_the_project_at_once_and_the_rounds_go_on() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "app".into()));
        let sent = Sent { message: "fix it".into(), files_dir: Some(dir.path().to_path_buf()), ..Default::default() };
        app.tooling = Some(Tooling { sent, ..Default::default() });
        let call = |id: &str, arguments: &str| chat::ToolCall { id: id.into(), name: "explore".into(), arguments: arguments.into() };
        let reply = |app: &mut App, calls: Vec<chat::ToolCall>| {
            app.entries.push(Entry::Reply(Reply::default()));
            app.turn = Some(Turn {
                started: Instant::now(),
                task: runtime.spawn(async {}),
                entry: app.entries.len() - 1,
                tokens: 0,
                activity: None,
                files_dir: Some(dir.path().to_path_buf()),
                whole: Vec::new(),
                calls: Vec::new(),
            });
            app.apply(AppEvent::Chat(ChatEvent::ToolCalls(calls)));
            app.apply(AppEvent::TurnDone(Ok(TurnStats { tokens: 1, elapsed: Duration::from_secs(1), cut_off: false })));
        };
        let last_round = |app: &App| app.tooling.as_ref().unwrap().rounds.last().cloned().unwrap();

        // The overview: no question asked, and the next round goes at once.
        reply(&mut app, vec![call("call_1", "{}")]);
        assert!(app.ask.is_none() && app.commands.is_none());
        assert!(app.turn.is_some(), "the next round was sent");
        let result = last_round(&app)["content"].as_str().unwrap().to_string();
        assert!(result.starts_with("A Rust project at"), "{}", result);
        assert!(result.contains("- src/main.rs (1 lines)"), "{}", result);
        let Some(Entry::Reply(shown)) = app.entries.iter().rev().nth(1) else { panic!() };
        assert!(shown.text.contains("\n\nRead the codebase's overview\n"), "{}", shown.text);
        assert!(!shown.text.contains("_Read"), "{}", shown.text);

        // Then the files it wants: read whole, so a reply may give them back so.
        reply(&mut app, vec![call("call_2", r#"{"paths": ["src/main.rs"]}"#)]);
        let result = last_round(&app)["content"].as_str().unwrap().to_string();
        assert!(result.contains("    1:fn main() {}"), "{}", result);
        let tooling = app.tooling.as_ref().unwrap();
        assert_eq!(tooling.sent.whole, ["src/main.rs"]);
        assert_eq!(app.turn.as_ref().unwrap().whole, ["src/main.rs"]);

        // Answered with nothing at all: asked once to go on, the reminder
        // on the last result, the files it read still sent.
        app.turn.take().unwrap().task.abort();
        reply(&mut app, Vec::new());
        assert!(app.turn.is_some(), "asked again");
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Notice(n) if n.contains("answered nothing"))));
        let tooling = app.tooling.as_ref().unwrap();
        assert!(tooling.nudged);
        assert!(!last_round(&app)["content"].as_str().unwrap().contains("Your last reply was empty"), "kept as read");

        // Nothing again: said so, and the turn ends there.
        app.turn.take().unwrap().task.abort();
        reply(&mut app, Vec::new());
        assert!(app.turn.is_none());
        assert!(app.tooling.is_none());
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Warning(w) if w.contains("no answer again"))));
    }

    #[test]
    fn the_reminder_to_answer_rides_on_the_last_tool_result() {
        let rounds = vec![
            serde_json::json!({"role": "assistant", "content": null, "tool_calls": []}),
            serde_json::json!({"role": "tool", "tool_call_id": "call_1", "content": "overview"}),
            serde_json::json!({"role": "assistant", "content": null, "tool_calls": []}),
            serde_json::json!({"role": "tool", "tool_call_id": "call_2", "content": "fn main() {}"}),
        ];
        let sent = with_reminder(&rounds, "Now answer.");
        assert_eq!(sent.len(), 4, "no user message: the agent would drop the rounds before it");
        assert_eq!(sent[1]["content"], "overview");
        assert_eq!(sent[3]["content"], "fn main() {}\n\nNow answer.");
        assert_eq!(rounds[3]["content"], "fn main() {}");
    }

    #[test]
    fn a_settled_task_is_summarized_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\n").unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let turn = |app: &mut App, text: &str| {
            app.entries.push(Entry::Reply(Reply { text: text.into(), ..Default::default() }));
            app.turn = Some(Turn {
                started: Instant::now(),
                task: runtime.spawn(async {}),
                entry: app.entries.len() - 1,
                tokens: 0,
                activity: None,
                files_dir: Some(dir.path().to_path_buf()),
                whole: Vec::new(),
                calls: Vec::new(),
            });
            app.apply(AppEvent::TurnDone(Ok(TurnStats { tokens: 1, elapsed: Duration::from_secs(1), cut_off: false })));
        };
        let summaries = |app: &App| app.entries.iter().filter(|e| matches!(e, Entry::Summary(_))).count();
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "app".into()));
        // A plain answer is its own summary: it ends on how long it took.
        app.task = Some(summary::TaskRecord::new("what is this?"));
        turn(&mut app, "A Rust project.");
        app.settle();
        assert!(app.task.is_none() && summaries(&app) == 0);
        assert!(matches!(app.entries.last(), Some(Entry::Finished(_, 1))));
        assert!(screen(&app, 80, 30).contains("■ Finished in 0s · 1 token"));
        app.task_tokens = 0;
        // A task that writes a file isn't summarized while it's checked.
        app.task = Some(summary::TaskRecord::new("add main"));
        turn(&mut app, "Done.\n\n`src/main.rs`\n```rust\nfn main() {}\n```\n");
        // The model summed it up with `summarize` while it ran.
        app.turn = Some(Turn {
            started: Instant::now(),
            task: runtime.spawn(async {}),
            entry: app.entries.len() - 1,
            tokens: 0,
            activity: None,
            files_dir: Some(dir.path().to_path_buf()),
            whole: Vec::new(),
            calls: Vec::new(),
        });
        app.apply(AppEvent::Chat(ChatEvent::Summary("Added src/main.rs; it builds and its tests pass.".into())));
        app.turn = None;
        app.settle();
        assert_eq!(summaries(&app), 0, "the check is still running");
        let id = app.check.as_ref().expect("a check runs").id;
        app.apply(AppEvent::Check(id, String::new(), Ended::Exited(0)));
        let id = app.check.as_ref().expect("the tests run").id;
        app.apply(AppEvent::Check(id, String::new(), Ended::Exited(0)));
        app.settle();
        // Settled, it's shown at once: nothing asked for, nothing waited on.
        assert!(app.idle(), "the next prompt goes at once");
        let at = app.entries.len() - 2;
        assert!(matches!(&app.entries[at], Entry::Summary(s) if s == "Added src/main.rs; it builds and its tests pass."));
        assert!(matches!(app.entries.last(), Some(Entry::Finished(_, 1))));
        assert!(app.idle());
        let text = screen(&app, 80, 30);
        assert!(text.contains("■ Summary") && text.contains("  Added src/main.rs; it builds"), "{}", text);
        assert!(text.find("■ Summary") < text.rfind("■ Finished in"), "{}", text);
        // Settled, it's not said twice.
        app.settle();
        assert_eq!(summaries(&app), 1);
    }

    #[test]
    fn a_prompts_tokens_add_up_over_its_turns_and_start_again_with_the_next() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let turn = |app: &mut App, tokens: u64| {
            app.entries.push(Entry::Reply(Reply::default()));
            app.turn = Some(Turn {
                started: Instant::now(),
                task: runtime.spawn(async {}),
                entry: app.entries.len() - 1,
                tokens: 0,
                activity: None,
                files_dir: None,
                whole: Vec::new(),
                calls: Vec::new(),
            });
            app.apply(AppEvent::TurnDone(Ok(TurnStats { tokens, elapsed: Duration::from_secs(1), cut_off: false })));
        };
        let finished = |app: &App| app.entries.iter().filter(|e| matches!(e, Entry::Finished(..))).count();
        let mut app = app();
        app.phase = Phase::Ready;
        // Left over from the prompt before: a new prompt starts again.
        app.task_tokens = 7;
        app.send_prompt("what is this?".into(), Vec::new());
        assert!(app.task.is_some() && app.task_tokens == 0);
        // A tool round and the answer: one prompt, its tokens summed.
        turn(&mut app, 3);
        turn(&mut app, 4);
        app.settle();
        // With no project, nothing's summarized, but it still ends.
        assert!(!app.entries.iter().any(|e| matches!(e, Entry::Summary(_))));
        assert!(matches!(app.entries.last(), Some(Entry::Finished(_, 7))));
        assert!(screen(&app, 80, 30).contains("■ Finished in 0s · 7 tokens"));
        // Settled, it isn't said again.
        app.settle();
        assert_eq!(finished(&app), 1);
    }

    #[test]
    fn a_task_whose_reply_fails_ends_on_the_error_without_a_finished_line() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "app".into()));
        let mut task = summary::TaskRecord::new("bump the version");
        task.file("Cargo.toml", false, 1, 1);
        app.task = Some(task);
        app.entries.push(Entry::Reply(Reply::default()));
        app.turn = Some(Turn {
            started: Instant::now(),
            task: runtime.spawn(async {}),
            entry: app.entries.len() - 1,
            tokens: 0,
            activity: None,
            files_dir: None,
            whole: Vec::new(),
            calls: Vec::new(),
        });
        let error = "Failed to read stream: connection closed";
        app.apply(AppEvent::TurnDone(Err(error.into())));
        app.settle();
        assert!(matches!(app.entries.last(), Some(Entry::Reply(r)) if r.ended.as_deref() == Some(error)));
        // Not finished, nor summarized, though it changed a file.
        assert!(app.task.is_none() && !app.entries.iter().any(|e| matches!(e, Entry::Summary(_))));
        assert!(!app.entries.iter().any(|e| matches!(e, Entry::Finished(..))));
        assert!(app.idle());
    }

    #[test]
    fn a_task_that_asks_back_ends_unsummarized_and_a_stopped_one_not_at_all() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "app".into()));
        // It changed a file, but waits on the user: no summary, the line.
        let mut task = summary::TaskRecord::new("add a prefix");
        task.file("src/main.rs", false, 2, 1);
        task.reply("Which prefix format do you use?");
        app.task = Some(task);
        app.settle();
        assert!(matches!(app.entries.last(), Some(Entry::Finished(..))));
        assert!(!app.entries.iter().any(|e| matches!(e, Entry::Summary(_))));
        // Stopped partway, it didn't finish: no line.
        let entries = app.entries.len();
        app.task = Some(summary::TaskRecord::new("add main"));
        app.stop_turn();
        app.settle();
        assert_eq!(app.entries.len(), entries);
    }

    #[test]
    fn the_finished_line_says_how_long_and_how_many_tokens() {
        assert_eq!(finished_line(Duration::from_secs(5), 0), "■ Finished in 5s");
        assert_eq!(finished_line(Duration::from_secs(5), 1), "■ Finished in 5s · 1 token");
        assert_eq!(finished_line(Duration::from_secs(72), 4321), "■ Finished in 1min 12s · 4321 tokens");
    }

    #[test]
    fn a_task_the_model_didnt_sum_up_gets_the_plain_summary_at_once() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "app".into()));
        let mut task = summary::TaskRecord::new("bump the version");
        task.file("Cargo.toml", false, 1, 1);
        app.task = Some(task);
        app.settle();
        let at = app.entries.len() - 2;
        assert!(matches!(&app.entries[at], Entry::Summary(s) if s == "Updated Cargo.toml (+1 −1)."));
        assert!(matches!(app.entries.last(), Some(Entry::Finished(..))));
        assert!(app.idle());
        // A summary with no task to keep it goes nowhere.
        app.chat_event(ChatEvent::Summary("late".into()));
        assert!(!app.entries.iter().any(|e| matches!(e, Entry::Summary(s) if s == "late")));
    }

    #[test]
    fn a_replys_shell_commands_run_in_the_folder_once_its_files_pass_the_check() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\n").unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let turn = |app: &mut App, text: &str| {
            app.entries.push(Entry::Reply(Reply { text: text.into(), ..Default::default() }));
            app.turn = Some(Turn {
                started: Instant::now(),
                task: runtime.spawn(async {}),
                entry: app.entries.len() - 1,
                tokens: 0,
                activity: None,
                files_dir: Some(dir.path().to_path_buf()),
                whole: Vec::new(),
                calls: Vec::new(),
            });
            app.apply(AppEvent::TurnDone(Ok(TurnStats { tokens: 1, elapsed: Duration::from_secs(1), cut_off: false })));
        };
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "app".into()));
        let key = |app: &mut App, code: KeyCode| app.key(KeyEvent::new(code, KeyModifiers::NONE));
        let shells = |app: &App| -> Vec<String> {
            app.entries.iter().filter_map(|e| match e { Entry::Shell(s) => Some(s.command.clone()), _ => None }).collect()
        };
        // No file to write: the commands are asked about straight away; Esc
        // skips them, and says so.
        turn(&mut app, "Committing:\n\n```sh\ngit add -A\ngit commit -m \"wip\"\n```\n\n```sh\ngit push\n```\n");
        assert!(matches!(app.entries.last(), Some(Entry::Ask(_, c)) if c.len() == 2));
        assert!(app.commands.is_none());
        key(&mut app, KeyCode::Esc);
        assert!(app.ask.is_none());
        assert!(!app.entries.iter().any(|e| matches!(e, Entry::Ask(..))));
        assert!(matches!(app.entries.last(), Some(Entry::Notice(n)) if n == "Skipped: git add -A; git commit -m \"wip\"; git push"));
        assert!(shells(&app).is_empty());
        // Enter runs them, each block its own.
        turn(&mut app, "```sh\ngit add -A\ngit commit -m \"wip\"\n```\n\n```sh\ngit push\n```\n");
        key(&mut app, KeyCode::Enter);
        // A commit is co-authored by docent.
        assert_eq!(shells(&app), [format!("git add -A\ngit commit --trailer \"{CO_AUTHOR}\" -m \"wip\""), "git push".to_string()]);
        // With a file: the check first, the question once it passes; Tab
        // runs them, and the next reply's without asking.
        turn(&mut app, "`src/main.rs`\n```rust\nfn main() {}\n```\n\n```bash\ngit commit -am \"main\"\n```\n");
        let check = app.check.as_ref().expect("a check runs");
        assert_eq!(app.commands.as_ref().map(|(_, c)| c.len()), Some(1));
        assert!(matches!(app.entries.last(), Some(Entry::Shell(s)) if s.command == "cargo check --quiet"));
        let id = check.id;
        app.apply(AppEvent::Check(id, String::new(), Ended::Exited(0)));
        // It builds: the tests, and then the question.
        assert!(matches!(app.entries.last(), Some(Entry::Shell(s)) if s.command == "cargo test --quiet"));
        let id = app.check.as_ref().expect("the tests run").id;
        app.apply(AppEvent::Check(id, String::new(), Ended::Exited(0)));
        assert!(matches!(app.entries.last(), Some(Entry::Ask(_, c)) if c == &["git commit -am \"main\""]));
        assert!(app.commands.is_none());
        key(&mut app, KeyCode::Tab);
        assert!(app.always_run);
        assert!(matches!(app.entries.last(), Some(Entry::Shell(s)) if s.command == format!("git commit --trailer \"{CO_AUTHOR}\" -am \"main\"") && s.ended.is_none()));
        turn(&mut app, "```sh\ngit push\n```\n");
        assert!(matches!(app.entries.last(), Some(Entry::Shell(s)) if s.command == "git push"));
        assert!(app.ask.is_none());
        // Tab on an empty prompt turns auto-approve off, and on again.
        key(&mut app, KeyCode::Tab);
        assert!(!app.always_run);
        assert!(matches!(app.entries.last(), Some(Entry::Notice(n)) if n.starts_with("Auto-approve off")));
        key(&mut app, KeyCode::Tab);
        assert!(app.always_run);
        assert!(screen(&app, 80, 24).contains("[tab] auto-approve on"));
        key(&mut app, KeyCode::Tab);
        // A prompt being typed keeps its keys: the question waits, drawn
        // with the commands and the keys that answer it.
        app.always_run = false;
        turn(&mut app, "```sh\ngit push\n```\n");
        app.input = "and".into();
        key(&mut app, KeyCode::Esc);
        assert!(app.ask.is_some());
        app.input.clear();
        let mut terminal = Terminal::new(TestBackend::new(80, 30)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let rows: Vec<String> = (0..30)
            .map(|y| (0..80).map(|x| terminal.backend().buffer()[(x, y)].symbol().to_string()).collect::<String>())
            .collect();
        let text = rows.join("\n");
        assert!(rows.iter().any(|r| r.starts_with("╭─ Shell ─") && r.ends_with("╮")), "{}", text);
        assert!(rows.iter().any(|r| r.starts_with("│ $ git push") && r.ends_with("│")), "{}", text);
        // The prompt asks in place of "Ask anything"; the keys that answer
        // show once, in the footer.
        assert!(rows.iter().any(|r| r.starts_with("? Run this command in ")), "{}", text);
        assert_eq!(rows.iter().filter(|r| r.contains("[enter] run")).count(), 1, "{}", text);
        assert!(!text.contains("Ask anything"), "{}", text);
        assert!(rows.last().unwrap().contains("[enter] run  [tab] always this session  [esc] skip"), "{}", text);
        // Typing puts the question aside, and the footer says it waits.
        app.input = "and".into();
        app.last_esc = None;
        let text = screen(&app, 80, 30);
        assert!(text.contains("> and"), "{}", text);
        assert!(text.contains("Commands waiting: clear the prompt to answer"), "{}", text);
        app.input.clear();
        // Enter runs them, and says so.
        app.jobs.clear();
        key(&mut app, KeyCode::Enter);
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Notice(n) if n.starts_with("Running 1 command in "))));
        // Esc on the empty prompt stops the command running in front, as
        // the footer says.
        assert!(screen(&app, 80, 30).contains("[esc] stop command"));
        let job = app.jobs.last().expect("git push runs");
        let stopped = job.stopped.clone();
        app.task = Some(summary::TaskRecord::new("push it"));
        key(&mut app, KeyCode::Esc);
        assert!(stopped.load(Ordering::Relaxed));
        assert!(matches!(app.entries.last(), Some(Entry::Notice(n)) if n == "Stopped: git push"));
        // Stopped partway, the task didn't finish: no line ends it.
        app.apply(AppEvent::Ran(app.shell_runs, "p1".into(), String::new(), Some(Ended::Stopped)));
        app.settle();
        assert!(app.task.is_none());
        assert!(!app.entries.iter().any(|e| matches!(e, Entry::Finished(..))));
        app.jobs.clear();
        assert!(!screen(&app, 80, 30).contains("[esc]"));
        // A command with a placeholder is left out, and the rest run.
        turn(&mut app, "```sh\ngit remote add origin https://github.com/<your-username>/app.git\n```\n\n```sh\ngit push\n```\n");
        key(&mut app, KeyCode::Enter);
        let last = shells(&app);
        assert_eq!(last.last().map(String::as_str), Some("git push"));
        assert!(!last.iter().any(|c| c.contains("remote add")));
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Warning(w) if w == "Not run, as it has a placeholder to fill in: <your-username>")));
        // A script that fails goes back to the agent to fix, for a few
        // rounds only; one that's done isn't followed up.
        let id = app.shell_runs;
        let ran = |app: &mut App, output: &str, code: i32| {
            app.apply(AppEvent::Ran(id, "p1".into(), output.into(), Some(Ended::Exited(code))));
        };
        ran(&mut app, "fatal: no upstream", 128);
        assert_eq!(app.command_round, 1);
        assert!(app.turn.is_some(), "a fix turn was sent");
        assert!(app.shell_context.is_empty(), "the output went with it");
        assert!(matches!(app.entries.last(), Some(Entry::Reply(_))));
        assert!(app.entries.iter().any(|e| matches!(e, Entry::User(u) if u == "Fix the failed command: git push")));
        app.stop_turn();
        ran(&mut app, "Everything up-to-date", 0);
        assert!(app.turn.is_none(), "one in the middle just rides along");
        assert_eq!(app.shell_context.len(), 1);
        ran(&mut app, "Everything up-to-date", 0);
        assert_eq!(app.command_round, 1);
        assert!(app.turn.is_none(), "done, the agent isn't asked what it did");
        assert_eq!(app.shell_context.len(), 2, "the output rides with the next prompt");
        app.command_round = COMMAND_ROUNDS;
        ran(&mut app, "fatal: no upstream", 128);
        assert!(app.turn.is_none());
        assert!(matches!(app.entries.last(), Some(Entry::Warning(w)) if w.starts_with("Still failing after 3 round(s)")));
        // A check that fails for good drops them, and says so.
        turn(&mut app, "`src/main.rs`\n```rust\nfn main() { 1 }\n```\n\n```sh\ngit push\n```\n");
        let id = app.check.as_ref().unwrap().id;
        app.fix_round = 3;
        app.failures = vec!["err".into()];
        app.apply(AppEvent::Check(id, "err".into(), Ended::Exited(1)));
        assert!(app.commands.is_none());
        assert!(matches!(app.entries.last(), Some(Entry::Warning(w)) if w == "Not run, as the check failed: git push"), "{:?}", app.entries.len());
    }

    #[test]
    fn a_reply_keeps_what_it_was_asked_to_remember() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "app".into()));
        let turn = |app: &mut App, text: &str| {
            app.entries.push(Entry::Reply(Reply { text: text.into(), ..Default::default() }));
            app.turn = Some(Turn {
                started: Instant::now(),
                task: runtime.spawn(async {}),
                entry: app.entries.len() - 1,
                tokens: 0,
                activity: None,
                files_dir: Some(dir.path().to_path_buf()),
                whole: Vec::new(),
                calls: Vec::new(),
            });
            app.apply(AppEvent::TurnDone(Ok(TurnStats { tokens: 1, elapsed: Duration::from_secs(1), cut_off: false })));
        };
        turn(&mut app, "Noted.\n\n```remember\nUse pnpm, not npm\n```\n");
        assert_eq!(files::memory(dir.path()), ["Use pnpm, not npm"]);
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Notice(n) if n == "Remembered: Use pnpm, not npm")));
        // Said again, it's kept once and not told again.
        let told = app.entries.len();
        turn(&mut app, "```remember\nuse pnpm, not npm\n```\n");
        assert_eq!(files::memory(dir.path()), ["Use pnpm, not npm"]);
        assert!(!app.entries[told..].iter().any(|e| matches!(e, Entry::Notice(n) if n.starts_with("Remembered"))));
        assert!(files::memory_note(dir.path()).contains("- Use pnpm, not npm"));
    }

    #[test]
    fn the_api_the_pre_run_skill_found_goes_with_the_turn() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "app".into()));
        let serde = prerun::Dep { name: "serde".into(), version: Some("1.0.219".into()) };
        let sent = || Sent {
            system: Some("system".into()),
            cwd: Some(dir.path().to_path_buf()),
            files_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        let found = vec![prerun::Api { dep: serde.clone(), told: "derive(Serialize)".into(), fit: 0.0 }];
        // A lookup since stopped is dropped, and its turn with it.
        app.pre_run = Some(1);
        app.stop_turn();
        assert!(matches!(app.entries.last(), Some(Entry::Notice(n)) if n.starts_with("Stopped reading")));
        let done = |id, found| PreRun {
            id,
            project: "p1".into(),
            sent: sent(),
            files: Vec::new(),
            deps: vec![serde.clone()],
            guessed: false,
            found,
            waited: true,
        };
        app.apply(AppEvent::PreRun(Box::new(done(1, found.clone()))));
        assert!(app.turn.is_none() && app.reference.is_none());
        // One waited on: what it found goes in the system message, and is
        // kept for the prompt's fix rounds.
        app.pre_run = Some(2);
        assert!(!app.idle());
        app.apply(AppEvent::PreRun(Box::new(done(2, found))));
        assert!(app.turn.is_some() && app.pre_run.is_none());
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Notice(n) if n == "Using the current API of serde 1.0.219")));
        let system = app.tooling.as_ref().and_then(|t| t.sent.system.clone()).unwrap();
        assert!(system.starts_with("system\n\n") && system.ends_with("## serde 1.0.219\n\nderive(Serialize)"));
        assert_eq!(app.reference.as_deref(), system.strip_prefix("system\n\n"));
        // Nothing found: said, and the turn goes without.
        app.stop_turn();
        app.pre_run = Some(3);
        app.apply(AppEvent::PreRun(Box::new(done(3, Vec::new()))));
        let not_installed = |e: &Entry| matches!(e, Entry::Notice(n) if n.starts_with("Found no installed API for serde 1.0.219"));
        assert_eq!(app.entries.iter().filter(|e| not_installed(e)).count(), 1);
        assert!(app.turn.is_some() && app.reference.is_none());
        // Said once a session.
        app.stop_turn();
        app.pre_run = Some(4);
        app.apply(AppEvent::PreRun(Box::new(done(4, Vec::new()))));
        assert_eq!(app.entries.iter().filter(|e| not_installed(e)).count(), 1);
        // One kept from an earlier turn goes straight away, not looked up.
        app.stop_turn();
        let api = crate::docent::data_dir(dir.path()).unwrap().join("cache/api");
        std::fs::create_dir_all(&api).unwrap();
        std::fs::write(api.join("serde@1.0.219.md"), "<!-- section: serde -->\nderive(Deserialize)\n").unwrap();
        let told = app.entries.len();
        let lookup = |deps, guessed, prompt: &str| Lookup { deps, guessed, prompt: prompt.into() };
        app.pre_run("p1".into(), sent(), Vec::new(), lookup(vec![serde.clone()], false, "derive"), "Rust");
        assert!(app.turn.is_some() && app.pre_run.is_none());
        assert!(!app.entries[told..].iter().any(|e| matches!(e, Entry::Notice(n) if n.starts_with("Reading"))));
        assert!(app.reference.as_deref().is_some_and(|r| r.ends_with("### serde\n\nderive(Deserialize)")));
        // Guessed by part of their names, only the one that fits the
        // prompt best is told.
        app.stop_turn();
        std::fs::write(api.join("serde_json@1.0.0.md"), "<!-- section: serde_json -->\nJSON.\n<!-- section: to_string -->\nSerialize it to a string.\n").unwrap();
        let json = prerun::Dep { name: "serde_json".into(), version: Some("1.0.0".into()) };
        let told = app.entries.len();
        app.pre_run("p1".into(), sent(), Vec::new(), lookup(vec![serde.clone(), json], true, "write it to a string"), "Rust");
        assert!(app.reference.as_deref().is_some_and(|r| r.contains("to_string") && !r.contains("derive(Deserialize)")));
        let using: Vec<&Entry> = app.entries[told..].iter().filter(|e| matches!(e, Entry::Notice(n) if n.starts_with("Using"))).collect();
        assert!(matches!(using[..], [Entry::Notice(n)] if n == "Using the current API of serde_json 1.0.0"), "{:?}", using.len());
        // One not locked yet is said not to be installed, by name alone.
        app.stop_turn();
        let regex = prerun::Dep { name: "regex".into(), version: None };
        app.pre_run("p1".into(), sent(), Vec::new(), lookup(vec![regex], false, ""), "Rust");
        assert!(app.turn.is_some() && app.pre_run.is_none());
        assert!(matches!(app.entries.iter().rev().find(|e| matches!(e, Entry::Notice(_))), Some(Entry::Notice(n)) if n.starts_with("Found no installed API for regex,")));
        // One only a guess weighed isn't said.
        app.stop_turn();
        let told = app.entries.len();
        let anyhow = prerun::Dep { name: "anyhow".into(), version: None };
        app.pre_run("p1".into(), sent(), Vec::new(), lookup(vec![anyhow], true, "add a flag"), "Rust");
        assert!(app.turn.is_some());
        assert!(!app.entries[told..].iter().any(|e| matches!(e, Entry::Notice(n) if n.starts_with("Found no"))));
        // A package installed without types is said to ship none.
        app.stop_turn();
        let package = dir.path().join("node_modules/better-sqlite3");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("package.json"), "{}").unwrap();
        let sqlite = prerun::Dep { name: "better-sqlite3".into(), version: Some("12.11.1".into()) };
        app.pre_run("p1".into(), sent(), Vec::new(), lookup(vec![sqlite], false, ""), "JavaScript/TypeScript");
        assert!(matches!(app.entries.iter().rev().find(|e| matches!(e, Entry::Notice(_))), Some(Entry::Notice(n)) if n == "better-sqlite3 12.11.1 ships no types, so the agent goes without its API"));
    }

    #[test]
    fn written_files_are_checked_and_a_passing_check_is_told() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\n").unwrap();
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "app".into()));
        app.run_check(dir.path(), &["src/main.rs".to_string()]);
        let check = app.check.as_ref().expect("a check runs");
        assert_eq!(check.command, "cargo check --quiet");
        assert!(matches!(app.entries.last(), Some(Entry::Shell(s)) if s.command == "cargo check --quiet" && s.ended.is_none()));
        let id = check.id;
        app.apply(AppEvent::Check(id, String::new(), Ended::Exited(0)));
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Notice(n) if n == "cargo check --quiet passed")));
        // It builds, so its tests run.
        let tests = app.check.as_ref().expect("the tests run");
        assert!(tests.tests && tests.command == "cargo test --quiet");
        let tests = tests.id;
        // A stale result, from a check since replaced, is dropped.
        app.apply(AppEvent::Check(id, "late".into(), Ended::Exited(1)));
        assert!(app.check.is_some() && app.fix_round == 0);
        app.apply(AppEvent::Check(tests, String::new(), Ended::Exited(0)));
        assert!(app.check.is_none());
        assert!(matches!(app.entries.last(), Some(Entry::Notice(n)) if n == "cargo test --quiet passed"));
    }

    #[test]
    fn failing_tests_are_fixed_for_a_few_rounds_then_left_to_the_user() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\n").unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "app".into()));
        let tests_fail = |app: &mut App, output: &str| {
            app.stop_turn();
            app.checks_passed(dir.path());
            let id = app.check.as_ref().expect("the tests run").id;
            app.apply(AppEvent::Check(id, output.into(), Ended::Exited(101)));
        };
        tests_fail(&mut app, "test a ... FAILED");
        assert_eq!((app.fix_round, app.test_round), (1, 1));
        assert!(app.entries.iter().any(|e| matches!(e, Entry::User(u) if u == "Fix the failing tests from `cargo test --quiet`")));
        tests_fail(&mut app, "test b ... FAILED");
        tests_fail(&mut app, "test c ... FAILED");
        assert_eq!(app.test_round, TEST_ROUNDS);
        tests_fail(&mut app, "test d ... FAILED");
        assert_eq!(app.fix_round, TEST_ROUNDS, "no fourth round");
        assert!(matches!(app.entries.last(), Some(Entry::Warning(w)) if w.starts_with("cargo test --quiet still fails after 3 fix(es)")));
    }

    #[test]
    fn a_reply_shorter_than_an_unseen_file_is_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let long: String = (1..=100).map(|i| format!("line {}\n", i)).collect();
        std::fs::write(dir.path().join("big.rs"), &long).unwrap();
        let mut app = app();
        app.phase = Phase::Ready;
        let file = |path: &str, content: &str| files::File { path: path.into(), content: content.into() };
        let written = app.reply_files(dir.path(), vec![file("big.rs", "fn short() {}\n"), file("b.rs", "b\n")], &[]);
        assert_eq!(written, ["b.rs"]);
        assert_eq!(std::fs::read_to_string(dir.path().join("big.rs")).unwrap(), long);
        let text = screen(&app, 120, 24);
        assert!(text.contains("Not written, as the reply holds less than the file"), "{}", text);
    }

    #[test]
    fn reasoning_turns_on_and_off_by_command_and_in_the_panel() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "app".into()));
        let last = |app: &App| match app.entries.last() {
            Some(Entry::Error(e) | Entry::Notice(e)) => e.clone(),
            _ => String::new(),
        };
        app.input = "/models qwen3.5-2b thinking off".into();
        app.submit();
        assert_eq!(last(&app), "Turning qwen3.5-2b reasoning off");
        app.input = "/models qwen3.5-2b reasoning on".into();
        app.submit();
        assert_eq!(last(&app), "Turning qwen3.5-2b reasoning on");
        app.input = "/models qwen3.5-2b thinking maybe".into();
        app.submit();
        assert!(last(&app).contains("thinking off"), "{}", last(&app));

        let row = |name: &str, thinking| ModelRow {
            name: name.into(),
            capabilities: "text, reasoning".into(),
            overridden: false,
            context: None,
            access: "free".into(),
            accessible: true,
            downloaded: true,
            enabled: true,
            cloud: false,
            local: true,
            recommended: false,
            suggested: false,
            cloud_ready: false,
            size_b: None,
            disk_bytes: None,
            cloud_variant: false,
            thinking,
            display_name: String::new(),
            fits: true,
        };
        app.overlay = Overlay::Models {
            rows: Some(Ok(vec![row("thinker", Some(false)), row("plain", None)])),
            selected: 0,
        };
        let text = screen(&app, 120, 24);
        assert!(text.contains("reasoning off"), "{}", text);
        assert!(text.contains("[ctrl+t] reasoning on"), "{}", text);
        app.key_models(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!(last(&app), "Turning thinker reasoning on");
        // A model that can't reason has nothing to turn.
        if let Overlay::Models { selected, .. } = &mut app.overlay {
            *selected = 1;
        }
        let text = screen(&app, 120, 24);
        assert!(!text.contains("ctrl+t"), "{}", text);
        let before = app.entries.len();
        app.key_models(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert_eq!(app.entries.len(), before);
    }

    #[test]
    fn models_caps_sets_a_models_capabilities_here() {
        assert_eq!(capability_list("Vision, reasoning"), Ok(vec!["vision".to_string(), "reasoning".to_string()]));
        assert_eq!(capability_list("auto"), Ok(vec![]));
        assert!(capability_list(" , ").is_err());
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "app".into()));
        let last = |app: &App| match app.entries.last() {
            Some(Entry::Error(e) | Entry::Notice(e)) => e.clone(),
            _ => String::new(),
        };
        app.input = "/models qwen3.5-2b caps coding,general".into();
        app.submit();
        assert_eq!(last(&app), "Setting qwen3.5-2b capabilities: coding, general");
        app.input = "/models qwen3.5-2b".into();
        app.submit();
        assert!(last(&app).starts_with("Try /models <name> caps"), "{}", last(&app));
        let rows: Vec<ModelRow> = vec![ModelRow {
            name: "qwen3.5-2b".into(),
            capabilities: "general, coding".into(),
            overridden: true,
            context: Some(32_768),
            access: "free".into(),
            accessible: true,
            downloaded: true,
            enabled: true,
            cloud: false,
            local: false,
            recommended: false,
            suggested: false,
            cloud_ready: false,
            size_b: None,
            disk_bytes: None,
            cloud_variant: false,
            thinking: None,
            display_name: String::new(),
            fits: true,
        }];
        app.overlay = Overlay::Models { rows: Some(Ok(rows)), selected: 0 };
        let text = screen(&app, 100, 24);
        assert!(text.contains("coding, general") && text.contains("capabilities set here"), "{}", text);
    }

    #[test]
    fn a_new_folder_gets_a_project_named_after_it() {
        let taken = vec![("p1".to_string(), "app".to_string()), ("p2".to_string(), "app-2".to_string())];
        // A project so named with no folder is reused.
        assert_eq!(adopted("app", &taken, |_| false), ("app".to_string(), Some("p1".to_string())));
        // One linked elsewhere leaves the name taken: the next free one.
        assert_eq!(adopted("app", &taken, |_| true), ("app-3".to_string(), None));
        assert_eq!(adopted("site", &taken, |_| true), ("site".to_string(), None));
    }

    #[test]
    fn home_chats_in_the_system_project_not_the_last_current() {
        let project = |id: &str, system: bool, current: bool| serde_json::json!({ "id": id, "system": system, "current": current, "client": "docent" });
        let id = |list: &[serde_json::Value]| home_project(list).map(|p| p["id"].as_str().unwrap().to_string());
        // The project a folder left current loses to general_chat.
        let list = vec![project("p2", false, true), project("p1", true, false)];
        assert_eq!(id(&list).as_deref(), Some("p1"));
        // Without a system project, the current one, else the first.
        let list = vec![project("p2", false, false), project("p3", false, true)];
        assert_eq!(id(&list).as_deref(), Some("p3"));
        assert_eq!(id(&list[..1]).as_deref(), Some("p2"));
        assert_eq!(id(&[]), None);
        // Never another client's, current or not.
        let list = vec![serde_json::json!({ "id": "p4", "current": true, "client": "studio" }), project("p5", false, false)];
        assert_eq!(id(&list).as_deref(), Some("p5"));
    }

    #[test]
    fn a_replys_edits_change_the_files_and_those_that_dont_apply_are_asked_for_again() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "b\n").unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let turn = |app: &mut App, text: &str| {
            app.entries.push(Entry::Reply(Reply { text: text.into(), ..Default::default() }));
            app.turn = Some(Turn {
                started: Instant::now(),
                task: runtime.spawn(async {}),
                entry: app.entries.len() - 1,
                tokens: 0,
                activity: None,
                files_dir: Some(dir.path().to_path_buf()),
                whole: Vec::new(),
                calls: Vec::new(),
            });
            app.apply(AppEvent::TurnDone(Ok(TurnStats { tokens: 1, elapsed: Duration::from_secs(1), cut_off: false })));
        };
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "app".into()));
        app.always_run = true;
        let reply = "```edit a.txt\n<<<<<<< SEARCH\ntwo\n=======\n2\n>>>>>>> REPLACE\n```\n\n\
                     ```edit b.txt\n<<<<<<< SEARCH\nzzz\n=======\ny\n>>>>>>> REPLACE\n```\n";
        turn(&mut app, reply);
        // The edit that applies is made; it takes most of the file out of
        // nothing, it's still the whole file.
        assert_eq!(std::fs::read_to_string(dir.path().join("a.txt")).unwrap(), "one\n2\nthree\n");
        assert_eq!(std::fs::read_to_string(dir.path().join("b.txt")).unwrap(), "b\n");
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Warning(w) if w.starts_with("Not changed, b.txt: the lines it replaces aren't in the file"))));
        // The one that doesn't goes back to the agent, with the file.
        assert_eq!(app.edit_round, 1);
        assert!(app.turn.is_some(), "the edit was asked for again");
        assert!(app.entries.iter().any(|e| matches!(e, Entry::User(u) if u == "Redo the edits to b.txt")));
        app.stop_turn();
        // Only so many times.
        app.edit_round = EDIT_ROUNDS;
        turn(&mut app, reply);
        assert!(app.turn.is_none());
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Warning(w) if w.starts_with("The edits still don't apply"))));
    }

    #[test]
    fn a_file_cut_off_at_the_output_limit_is_asked_for_again_as_edits() {
        let dir = tempfile::tempdir().unwrap();
        let old = "fn a() {}\nfn b() {}\nfn c() {}\n";
        std::fs::write(dir.path().join("a.rs"), old).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "app".into()));
        app.always_run = true;
        // The whole file, stopped mid-line, as at the model's output limit;
        // a new file after it, cut off too. The agent was shown a.rs whole.
        let reply = "I'll give the whole file.\n\n`a.rs`\n```rust\nfn a() { 1 }\nfn b";
        app.entries.push(Entry::Reply(Reply { text: reply.into(), ..Default::default() }));
        app.turn = Some(Turn {
            started: Instant::now(),
            task: runtime.spawn(async {}),
            entry: app.entries.len() - 1,
            tokens: 0,
            activity: None,
            files_dir: Some(dir.path().to_path_buf()),
            whole: vec!["a.rs".into()],
            calls: Vec::new(),
        });
        app.apply(AppEvent::TurnDone(Ok(TurnStats { tokens: 1, elapsed: Duration::from_secs(1), cut_off: true })));
        assert_eq!(std::fs::read_to_string(dir.path().join("a.rs")).unwrap(), old);
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Warning(w) if w.starts_with("The reply stopped at the model's output limit"))));
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Warning(w) if w.starts_with("Not changed, a.rs: the reply stopped partway through it"))));
        // Asked for again, as edit blocks.
        assert_eq!(app.edit_round, 1);
        assert!(app.entries.iter().any(|e| matches!(e, Entry::User(u) if u == "Redo the edits to a.rs")));
        app.stop_turn();
    }

    #[test]
    fn a_new_file_cut_off_is_only_said() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app();
        app.phase = Phase::Ready;
        let found = files::Extracted { cut: vec!["new.rs".into()], ..Default::default() };
        app.reply_done(dir.path().into(), found, Vec::new(), Vec::new(), true);
        assert!(!dir.path().join("new.rs").exists());
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Warning(w) if w.starts_with("Not written, as the reply stopped partway through: new.rs"))));
        assert_eq!(app.edit_round, 0);
    }

    #[test]
    fn a_file_given_with_lines_left_out_is_asked_for_again() {
        let dir = tempfile::tempdir().unwrap();
        let old = "fn a() {}\nfn b() {}\nfn c() {}\n";
        std::fs::write(dir.path().join("a.rs"), old).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "app".into()));
        app.always_run = true;
        let reply = "```sh\ncat > a.rs <<'EOF'\nfn a() { 1 }\n// ... rest unchanged\nfn c() {}\nEOF\n```\n\n\
                     ```sh\ncat > b.rs <<'EOF'\nfn b() {}\nEOF\n```\n";
        app.entries.push(Entry::Reply(Reply { text: reply.into(), ..Default::default() }));
        app.turn = Some(Turn {
            started: Instant::now(),
            task: runtime.spawn(async {}),
            entry: app.entries.len() - 1,
            tokens: 0,
            activity: None,
            files_dir: Some(dir.path().to_path_buf()),
            whole: Vec::new(),
            calls: Vec::new(),
        });
        app.apply(AppEvent::TurnDone(Ok(TurnStats { tokens: 1, elapsed: Duration::from_secs(1), cut_off: false })));
        // The whole file is written; the one with a comment for lines isn't.
        assert_eq!(std::fs::read_to_string(dir.path().join("a.rs")).unwrap(), old);
        assert_eq!(std::fs::read_to_string(dir.path().join("b.rs")).unwrap(), "fn b() {}\n");
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Warning(w) if w.starts_with("Not changed, a.rs: it leaves lines out"))));
        assert_eq!(app.edit_round, 1);
        assert!(app.turn.is_some(), "the file was asked for again");
        app.stop_turn();
    }

    #[test]
    fn an_edit_block_streams_then_shows_as_its_change() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let mut reply = Reply { root: Some(dir.path().to_path_buf()), ..Default::default() };
        let rows = |reply: &Reply| -> Vec<String> { reply.body(60).iter().map(|l| l.to_string().trim_end().to_string()).collect() };
        reply.text = "```edit a.txt\n<<<<<<< SEARCH\ntwo\n=======\n2".into();
        let shown = rows(&reply);
        // Its SEARCH/REPLACE text is held back while it comes.
        assert_eq!(shown, ["● a.txt · editing… 4 lines"]);
        reply.text.push_str("\n>>>>>>> REPLACE\n```\n");
        reply.rendered_at.set(None);
        let shown = rows(&reply);
        assert!(shown.contains(&"← a.txt  +1 −1".to_string()), "{:?}", shown);
        // One that can't be made says why, with its text.
        reply.text.push_str("\n```edit a.txt\n<<<<<<< SEARCH\nnope\n=======\nx\n>>>>>>> REPLACE\n```\n");
        reply.stats = Some(TurnStats::default());
        let shown = rows(&reply);
        assert!(shown.iter().any(|r| r.starts_with("← a.txt · not changed: the lines it replaces aren't in the file")), "{:?}", shown);
    }

    #[test]
    fn an_edit_given_bare_shows_as_its_change_not_as_prose() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let mut reply = Reply { root: Some(dir.path().to_path_buf()), ..Default::default() };
        let rows = |reply: &Reply| -> Vec<String> { reply.body(60).iter().map(|l| l.to_string().trim_end().to_string()).collect() };
        reply.text = "Fix:\n\na.txt\n<<<<<<< SEARCH\ntwo\n=======\n2\n>>>>>>> REPLACE\n\nDone.\n".into();
        reply.stats = Some(TurnStats::default());
        let shown = rows(&reply);
        assert!(shown.contains(&"← a.txt  +1 −1".to_string()), "{:?}", shown);
        assert!(!shown.iter().any(|r| r.contains("SEARCH")), "{:?}", shown);
        assert_eq!(files::extract_in(dir.path(), &reply.text).files[0].content, "one\n2\nthree\n");
    }

    #[test]
    fn an_edit_never_shows_its_search_and_replace_lines() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let rows = |text: &str| -> Vec<String> {
            let reply = Reply { root: Some(dir.path().to_path_buf()), text: text.into(), stats: Some(TurnStats::default()), ..Default::default() };
            reply.body(60).iter().map(|l| l.to_string().trim_end().to_string()).collect()
        };
        let clean = |shown: &[String]| !shown.iter().any(|r| r.contains("SEARCH") || r.contains("REPLACE") || r.contains("======="));
        // One more edit of the file before it, under prose naming none.
        let shown = rows("a.txt\n<<<<<<< SEARCH\none\n=======\n1\n>>>>>>> REPLACE\n\nEdit 2 — the next line:\n\n    <<<<<<< SEARCH\n    two\n    =======\n    2\n    >>>>>>> REPLACE\n\nDone.\n");
        assert_eq!(shown.iter().filter(|r| *r == "← a.txt  +1 −1").count(), 2, "{:?}", shown);
        assert!(clean(&shown), "{:?}", shown);
        // No file named anywhere: not made, shown as its change.
        let shown = rows("Edit 2 — the next line:\n\n<<<<<<< SEARCH\ntwo\n=======\n2\n>>>>>>> REPLACE\n\nDone.\n");
        assert!(shown.iter().any(|r| r.starts_with("← not changed: the reply doesn't say which file")), "{:?}", shown);
        assert!(shown.iter().any(|r| r.contains("-two")) && shown.iter().any(|r| r.contains("+2")), "{:?}", shown);
        assert!(clean(&shown), "{:?}", shown);
        // Its marker lines the words alone, and no file named.
        let shown = rows("And a small README tweak:\n\n    SEARCH\n    two\n    =======\n    2\n    REPLACE\n\nDone.\n");
        assert!(shown.iter().any(|r| r.contains("-two")) && shown.iter().any(|r| r.contains("+2")), "{:?}", shown);
        assert!(clean(&shown), "{:?}", shown);
        // A form of the model's own: told as not made, its lines without its markers.
        let shown = rows("A touch-up:\n\n    EDIT a.txt\n    two\n    2\n    END_EDIT\n\nDone.\n");
        assert!(shown.iter().any(|r| r.starts_with("← a.txt · not changed: the change came in a form that can't be read")), "{:?}", shown);
        assert!(shown.iter().any(|r| r.contains("two")) && !shown.iter().any(|r| r.contains("EDIT")), "{:?}", shown);
        // Cut off partway through a pair, under a script's name.
        let shown = rows("2. jade-shell — the call site:\n\n    jade-shell\n    <<<<<<< SEARCH\n    two\n    =======\n    # picker\n    ORDER=(a b");
        assert!(shown.iter().any(|r| r.contains("-two")) && shown.iter().any(|r| r.contains("+# picker")), "{:?}", shown);
        assert!(clean(&shown), "{:?}", shown);
        // One that can't be made.
        let shown = rows("```edit a.txt\n<<<<<<< SEARCH\nnope\n=======\nx\n>>>>>>> REPLACE\n```\n");
        assert!(shown.iter().any(|r| r.starts_with("← a.txt · not changed")), "{:?}", shown);
        assert!(shown.iter().any(|r| r.contains("-nope")), "{:?}", shown);
        assert!(clean(&shown), "{:?}", shown);
    }

    #[test]
    fn a_language_servers_errors_go_to_the_agent_and_none_lead_to_the_build_check() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "app".into()));
        let asked = |app: &mut App, id: usize| {
            let servers = Some((dir.path().to_path_buf(), vec!["main.c".to_string()]));
            let root = dir.path().to_path_buf();
            app.check = Some(Check { id, project: "p1".into(), command: "the language server".into(), servers, root, tests: false });
        };
        // Errors: shown, and sent to be fixed.
        asked(&mut app, 1);
        let problem = lsp::Problem { path: "main.c".into(), line: 2, column: 12, message: "use of undeclared identifier 'x'".into() };
        app.apply(AppEvent::Diagnostics(1, vec!["clangd"], vec![problem]));
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Error(t) if t.starts_with("clangd reports 1 error(s):\nmain.c:2:12: use of undeclared"))));
        assert_eq!(app.fix_round, 1);
        assert!(app.turn.is_some());
        assert!(app.entries.iter().any(|e| matches!(e, Entry::User(u) if u == "Fix the errors from `clangd`")));
        app.stop_turn();
        // A build check's end isn't taken for the servers'.
        asked(&mut app, 2);
        app.apply(AppEvent::Check(2, String::new(), Ended::Exited(0)));
        assert!(app.check.is_some());
        // None: said, and the build is checked.
        app.apply(AppEvent::Diagnostics(2, vec!["clangd"], Vec::new()));
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Notice(n) if n == "clangd: no errors in main.c")));
        assert!(app.check.as_ref().is_none_or(|c| c.servers.is_none()));
    }

    #[test]
    fn a_replys_files_are_written_as_their_blocks_are_done() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(dir.path().join("log.txt"), "first\n").unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "app".into()));
        let start = |app: &mut App| {
            app.entries.push(Entry::Reply(Reply { root: Some(dir.path().to_path_buf()), ..Default::default() }));
            app.turn = Some(Turn {
                started: Instant::now(),
                task: runtime.spawn(async {}),
                entry: app.entries.len() - 1,
                tokens: 0,
                activity: None,
                files_dir: Some(dir.path().to_path_buf()),
                whole: Vec::new(),
                calls: Vec::new(),
            });
        };
        let chunk = |app: &mut App, text: &str| app.apply(AppEvent::Chat(ChatEvent::Content(text.into())));
        let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).ok();
        start(&mut app);
        chunk(&mut app, "Here:\n\n```sh\ncat > new.txt <<'EOF'\nhello\n");
        assert_eq!(read("new.txt"), None, "not while it's coming");
        chunk(&mut app, "EOF\ncat >> new.txt <<'EOF'\nmore\nEOF\n");
        // A new file, as soon as its heredoc's done; and added to after.
        assert_eq!(read("new.txt").as_deref(), Some("hello\nmore\n"));
        chunk(&mut app, "```\n\n```edit a.txt\n<<<<<<< SEARCH\ntwo\n=======\n2\n>>>>>>> REPLACE\n```\n");
        // A change to a file that's there is written as soon as it's done
        // too, without asking.
        assert_eq!(read("a.txt").as_deref(), Some("one\n2\n"));
        app.apply(AppEvent::TurnDone(Ok(TurnStats::default())));
        assert!(app.ask.is_none());
        // Nothing made twice, and each change reported once.
        assert_eq!(read("new.txt").as_deref(), Some("hello\nmore\n"));
        assert_eq!(read("a.txt").as_deref(), Some("one\n2\n"));
        let notices: Vec<&String> = app.entries.iter().filter_map(|e| match e { Entry::Notice(n) => Some(n), _ => None }).collect();
        assert!(notices.iter().any(|n| n.as_str() == "  created new.txt (+2 −0)"), "{notices:?}");
        assert!(notices.iter().any(|n| n.as_str() == "  updated a.txt (+1 −1)"), "{notices:?}");
        // And again, made once.
        start(&mut app);
        chunk(&mut app, "```sh\ncat >> log.txt <<'EOF'\nsecond\nEOF\n```\n");
        assert_eq!(read("log.txt").as_deref(), Some("first\nsecond\n"));
        chunk(&mut app, "```edit a.txt\n<<<<<<< SEARCH\n2\n=======\n3\n>>>>>>> REPLACE\n```\n");
        assert_eq!(read("a.txt").as_deref(), Some("one\n3\n"));
        app.apply(AppEvent::TurnDone(Ok(TurnStats::default())));
        assert_eq!(read("log.txt").as_deref(), Some("first\nsecond\n"));
        assert_eq!(read("a.txt").as_deref(), Some("one\n3\n"));
        assert!(!app.entries.iter().any(|e| matches!(e, Entry::Warning(w) if w.starts_with("Not changed"))));
    }

    #[test]
    fn a_turns_working_word_stays_the_same_through_it() {
        let started = Instant::now();
        assert_eq!(working_word(started), working_word(started));
        assert!(WORKING_WORDS.contains(&working_word(started)));
    }

    #[test]
    fn a_replys_commits_are_co_authored_by_docent() {
        let with = |c: &str| format!("git commit --trailer \"{CO_AUTHOR}\"{c}");
        assert_eq!(co_authored("git commit -m \"wip\""), with(" -m \"wip\""));
        assert_eq!(co_authored("git add -A && git commit -am x\ngit push"), format!("git add -A && {}\ngit push", with(" -am x")));
        assert_eq!(co_authored("git add .; git commit"), format!("git add .; {}", with("")));
        assert_eq!(co_authored("git add -A\n  git commit -m x"), format!("git add -A\n  {}", with(" -m x")));
        // Not another command, a word in a message, or one already so.
        assert_eq!(co_authored("git commit-tree abc"), "git commit-tree abc");
        assert_eq!(co_authored("echo \"run git commit\""), "echo \"run git commit\"");
        let done = format!("git commit -m x --trailer \"{CO_AUTHOR}\"");
        assert_eq!(co_authored(&done), done);
    }

    #[test]
    fn a_reply_with_no_files_for_an_empty_folder_asks_for_them_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app();
        app.phase = Phase::Ready;
        let asked = |app: &App| {
            app.entries.iter().filter(|e| matches!(e, Entry::Notice(n) if n.starts_with("No files came with that reply"))).count()
        };
        app.reply_done(dir.path().into(), files::Extracted::default(), Vec::new(), vec!["which cargo".into()], false);
        assert_eq!(asked(&app), 1);
        // The reply's commands wait for the files rather than run alone.
        assert!(app.commands.is_none() && app.ask.is_none());
        // Still none: asked once only, and its commands go ahead.
        app.reply_done(dir.path().into(), files::Extracted::default(), Vec::new(), vec!["which cargo".into()], false);
        assert_eq!(asked(&app), 1);
        assert!(app.ask.is_some());
    }

    #[test]
    fn rust_source_with_no_cargo_toml_asks_for_it_once() {
        let dir = tempfile::tempdir().unwrap();
        let file = |path: &str, content: &str| files::File { path: path.into(), content: content.into() };
        let mut app = app();
        app.phase = Phase::Ready;
        let asked = |app: &App| {
            app.entries.iter().filter(|e| matches!(e, Entry::Notice(n) if n.starts_with("No Cargo.toml came"))).count()
        };
        let main = files::Extracted { files: vec![file("main.rs", "fn main() {}\n")], ..Default::default() };
        app.reply_done(dir.path().into(), main, Vec::new(), Vec::new(), false);
        assert_eq!(std::fs::read_to_string(dir.path().join("main.rs")).unwrap(), "fn main() {}\n");
        assert_eq!(asked(&app), 1);
        // Asked once: a second reply without it isn't asked about again.
        let again = files::Extracted { files: vec![file("src/main.rs", "fn main() {}\n")], ..Default::default() };
        app.reply_done(dir.path().into(), again, Vec::new(), Vec::new(), false);
        assert_eq!(asked(&app), 1);
    }

    #[test]
    fn a_reply_with_no_files_for_a_folder_with_files_asks_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.md"), "hi").unwrap();
        let mut app = app();
        app.phase = Phase::Ready;
        app.reply_done(dir.path().into(), files::Extracted::default(), Vec::new(), Vec::new(), false);
        assert!(!app.entries.iter().any(|e| matches!(e, Entry::Notice(n) if n.starts_with("No files came"))));
    }

    #[test]
    fn a_fix_that_changes_no_file_is_said_so_unless_it_runs_a_command() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.md"), "hi").unwrap();
        let mut app = app();
        app.phase = Phase::Ready;
        app.fix_round = 1;
        let said = |app: &App| app.entries.iter().filter(|e| matches!(e, Entry::Warning(w) if w.starts_with("The fix changed no file"))).count();
        // Its command, `git checkout` say, may yet change them.
        app.reply_done(dir.path().into(), files::Extracted::default(), Vec::new(), vec!["git checkout -- notes.md".into()], false);
        assert_eq!(said(&app), 0);
        assert!(app.ask.is_some());
        app.ask = None;
        app.reply_done(dir.path().into(), files::Extracted::default(), Vec::new(), Vec::new(), false);
        assert_eq!(said(&app), 1);
    }

    #[test]
    fn a_replys_files_are_written_without_asking_and_only_its_commands_are_asked() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.rs"), "old\n").unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"t\"\n").unwrap();
        let file = |path: &str, content: &str| files::File { path: path.into(), content: content.into() };
        let mut app = app();
        app.phase = Phase::Ready;
        app.reply_done(
            dir.path().into(),
            files::Extracted { files: vec![file("main.rs", "new\n"), file("a.rs", "a\n")], ..Default::default() },
            Vec::new(),
            vec!["git add -A".into()],
            false,
        );
        assert_eq!(std::fs::read_to_string(dir.path().join("main.rs")).unwrap(), "new\n");
        assert_eq!(std::fs::read_to_string(dir.path().join("a.rs")).unwrap(), "a\n");
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Notice(n) if n == "  updated main.rs (+1 −1)")));
        // Checked first in a code folder, and tested, then the commands are
        // asked about.
        while let Some(check) = app.check.as_ref().map(|c| c.id) {
            app.apply(AppEvent::Check(check, String::new(), Ended::Exited(0)));
        }
        assert!(app.ask.is_some());
    }

    #[test]
    fn writing_a_replys_files_reports_each_change() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.rs"), "old\n").unwrap();
        std::fs::write(dir.path().join("same.rs"), "same\n").unwrap();
        let file = |path: &str, content: &str| files::File { path: path.into(), content: content.into() };
        let mut app = app();
        app.phase = Phase::Ready;
        let written = app.reply_files(
            dir.path(),
            vec![file("main.rs", "new\n"), file("same.rs", "same\n"), file("src/a.rs", "a\n")],
            &[],
        );
        assert_eq!(written, ["src/a.rs", "main.rs"]);
        assert_eq!(std::fs::read_to_string(dir.path().join("main.rs")).unwrap(), "new\n");
        assert_eq!(std::fs::read_to_string(dir.path().join("src/a.rs")).unwrap(), "a\n");
        let text = screen(&app, 120, 24);
        assert!(text.contains("created src/a.rs (+1 −0)"), "{}", text);
        assert!(text.contains("updated main.rs (+1 −1)"), "{}", text);
        // Unchanged, it isn't reported.
        assert!(!text.contains("same.rs"), "{}", text);
    }

    #[test]
    fn login_masks_the_token_and_keeps_it_out_of_history() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.input = "/login --token".into();
        app.submit();
        assert!(app.token_entry);
        app.input = "sl_secret".into();
        app.cursor = 9;
        let text = screen(&app, 80, 24);
        assert!(text.contains("token: •••••••••"), "{}", text);
        assert!(!text.contains("sl_secret"), "{}", text);
        assert!(text.contains("[enter] sign in  [esc] cancel"), "{}", text);
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.token_entry && app.input.is_empty());
        assert_eq!(app.history, vec!["/login".to_string()]);
    }

    /// A command's `sudo` asks at the prompt, masked: what's typed goes
    /// back to it, and what was typed before comes back after.
    #[test]
    fn a_password_a_command_asks_for_is_asked_at_the_prompt() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.input = "half a message".into();
        app.cursor = 4;
        app.overlay = Overlay::Help;
        let (reply, answer) = std::sync::mpsc::channel();
        app.apply(AppEvent::Password(crate::askpass::Ask { prompt: "[sudo] password for me:".into(), reply }));
        assert!(matches!(app.overlay, Overlay::None) && app.input.is_empty());
        let text = screen(&app, 80, 24);
        assert!(text.contains("password: [sudo] password for me:"), "{}", text);
        assert!(text.contains("[enter] send to the command  [esc] decline"), "{}", text);
        for c in "hunter2".chars() {
            app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        // Keys that would open a panel are typing too.
        app.key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE));
        let text = screen(&app, 80, 24);
        assert!(text.contains("password: ••••••••") && !text.contains("hunter2"), "{}", text);
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(answer.recv().unwrap(), Some("hunter2?".to_string()));
        assert_eq!((app.input.as_str(), app.cursor), ("half a message", 4));
        assert!(app.history.is_empty(), "a password isn't kept as a prompt");

        // Esc declines it.
        let (reply, answer) = std::sync::mpsc::channel();
        app.apply(AppEvent::Password(crate::askpass::Ask { prompt: "Password:".into(), reply }));
        app.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(answer.recv().unwrap(), None);
        assert_eq!(app.input, "half a message");
    }

    #[test]
    fn the_banner_opens_the_conversation_and_scrolls_away() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        let text = screen(&app, 100, 24);
        let rows: Vec<&str> = text.lines().collect();
        // Short: the banner sits just above the prompt. The lantern's top is
        // the row above its widest.
        let banner = rows.iter().position(|r| r.contains("▀█████▀")).expect(&text) - 1;
        // The project isn't on the card, nor what it holds.
        assert!(!text.contains("project") && !text.contains("Default"), "{}", text);
        assert!(!text.contains("docs ·") && !text.contains("connections"), "{}", text);
        // A line each beside the lantern, from its top row, four columns
        // off its widest: the name and version, the description, the models,
        // the agent, the folder.
        assert!(rows[banner].contains(&format!("█▀█      Docent {}", env!("CARGO_PKG_VERSION"))), "{}", text);
        assert!(rows[banner + 1].contains("▀█████▀    …"), "{}", text);
        assert!(rows[banner + 2].contains("█████     …"), "{}", text);
        assert!(rows[banner + 3].contains(&format!("█▀█▀█     {}", app.spinner())), "{}", text);
        let here = shown_folder(&std::env::current_dir().unwrap());
        assert!(rows[banner + 4].contains(&format!("▀▀▀▀▀▀▀    {}", here)), "{}", text);
        assert!(!text.contains(&format!("agent {}", framework::VERSION)), "{}", text);
        assert_eq!(text.matches("Docent").count(), 1, "{}", text);
        assert!(!text.contains("Frontier quality"), "{}", text);
        assert!(!text.contains("Smartloop") && !text.contains("for shortcuts"), "{}", text);

        // Filled in as the agent and the platform answer.
        let state = |state: &str| crate::AgentState { state: state.into(), memory: Some(31), documents: 5, pending: 0 };
        app.apply(AppEvent::Agent(app.project.as_ref().map(|p| p.0.clone()), Some(state("healthy"))));
        let server = |state: &str| mcp::Server {
            id: state.into(), name: state.into(), location: String::new(), state: state.into(), tools: 0, error: None,
        };
        app.apply(AppEvent::Connections("p1".into(), vec![server("ready"), server("provisioning"), server("failed")]));
        app.apply(AppEvent::Connections("p0".into(), Vec::new()));
        app.apply(AppEvent::Account(Some("mehfuz@smartloop.ai".into())));
        let filled = screen(&app, 80, 30);
        assert!(!filled.contains("5 docs"), "{}", filled);
        assert!(filled.contains("█▀█▀█     ▰▰▰▱▱▱▱▱▱▱ 31% memory"), "{}", filled);
        app.apply(AppEvent::Agent(app.project.as_ref().map(|p| p.0.clone()), Some(state("indexing"))));
        assert!(screen(&app, 80, 30).contains(&format!("{} ▰▰▰▱▱▱▱▱▱▱ 31% memory", app.spinner())));
        app.apply(AppEvent::Agent(app.project.as_ref().map(|p| p.0.clone()), Some(crate::AgentState { memory: None, ..state("healthy") })));
        // No figure to draw: the square says it's up.
        assert!(screen(&app, 80, 30).contains("█▀█▀█     ■ "));
        // Who's signed in, and the plan once the credits are in.
        assert!(filled.contains("▀█████▀    mehfuz@smartloop.ai") && !filled.contains("(Pro)"), "{}", filled);
        app.apply(AppEvent::Credits(Some(CreditUsage {
            percent_used: Some(24.0), used: None, limit: None, plan: "paid".into(), resets_at: None, requests: 0, tokens: 0,
        })));
        assert!(screen(&app, 80, 30).contains("▀█████▀    mehfuz@smartloop.ai (Pro)"));
        assert!(!filled.contains("healthy"), "{}", filled);
        app.apply(AppEvent::Account(None));
        assert!(screen(&app, 80, 30).contains("▀█████▀    not signed in · /login"));
        app.apply(AppEvent::Agent(app.project.as_ref().map(|p| p.0.clone()), None));
        assert!(screen(&app, 80, 30).contains("█▀█▀█     ■ not responding"));
        // Only as wide as what it holds, not the screen.
        let wide = screen(&app, 120, 30);
        let top = wide.lines().find(|r| r.starts_with('╭')).expect(&wide);
        assert!(top.ends_with('╮') && top.chars().count() < 100, "{}", wide);
        assert!(rows[banner + 6].contains("Here are some commands to get you started"), "{}", text);
        assert!(rows[banner + 7].contains("/login"), "{}", text);
        assert!(!text.contains("search the web"), "{}", text);
        assert!(rows[banner - 2].starts_with('╭') && rows[banner + 10].starts_with('╰'), "{}", text);
        // Under the card, a tip with a bar down its left, till Esc puts it away.
        assert!(rows[banner + 11].starts_with("▎ Press ? for the shortcuts"), "{}", text);
        assert!(rows[banner + 12].contains("Tab on an empty prompt") && rows[banner + 13].contains("esc to dismiss"), "{}", text);
        app.key_edit(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let gone = screen(&app, 100, 24);
        assert!(!gone.contains("for the shortcuts") && gone.contains("▀█████▀"), "{}", gone);
        for i in 0..40 {
            app.entries.push(Entry::Notice(format!("line {}", i)));
        }
        let text = screen(&app, 80, 24);
        assert!(!text.contains("▀█████▀"), "{}", text);
        assert!(text.contains("line 39"), "{}", text);
    }

    #[test]
    fn a_narrow_card_keeps_the_lantern_and_puts_the_details_under_it() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        // Too narrow to set the details beside the lantern.
        let text = screen(&app, 36, 30);
        let rows: Vec<&str> = text.lines().collect();
        let banner = rows.iter().position(|r| r.contains("▀█████▀")).expect(&text) - 1;
        assert!(rows[banner].contains("█▀█") && !rows[banner].contains("Docent"), "{}", text);
        assert!(rows[banner + 1].contains("▀█████▀") && !text.contains(crate::BANNER[0]), "{}", text);
        assert!(rows[banner + 6].contains("Docent"), "{}", text);
        assert!(rows[banner + 7].contains("…") && !text.contains("project"), "{}", text);
    }

    /// Writes the README screenshot's screen, cell by cell, to the JSON file
    /// `SCREENSHOT_JSON` names; `docs/render-screenshot.py` turns it into a
    /// PNG. Run with `cargo test screenshot -- --ignored`.
    #[test]
    #[ignore]
    fn screenshot() {
        let Ok(path) = std::env::var("SCREENSHOT_JSON") else { return };
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "qtop".into()));
        app.agent = Some(crate::AgentState { state: "healthy".into(), memory: Some(42), documents: 12, pending: 0 });
        app.connections = Some((2, 0));
        app.account = Some(Some("you@example.com".into()));
        app.enabled_models = Some(vec!["sl-mini".into()]);
        app.credits = Some(CreditUsage {
            percent_used: Some(24.0), used: None, limit: None, plan: "paid".into(), resets_at: None, requests: 0, tokens: 0,
        });
        // Two of qtop's files as they are, for the reply's edits to show as
        // diffs against, in ~/src/qtop: the card shows the folder docent
        // runs in. Run alone, so moving home and the working folder touches
        // no other test.
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("src/qtop");
        std::fs::create_dir_all(&dir).unwrap();
        // SAFETY: the screenshot runs on its own (`cargo test screenshot -- --ignored`).
        unsafe { std::env::set_var("HOME", home.path()) };
        std::env::set_current_dir(&dir).unwrap();
        std::fs::create_dir_all(dir.join("src/lib")).unwrap();
        std::fs::create_dir_all(dir.join("tests")).unwrap();
        std::fs::write(
            dir.join("src/lib/format.ts"),
            "export function fmtUptime(seconds: number): string {\n  \
             const d = Math.floor(seconds / 86400);\n  \
             const h = Math.floor((seconds % 86400) / 3600);\n  \
             const m = Math.floor((seconds % 3600) / 60);\n  \
             return d > 0 ? `${d}d ${h}h` : `${h}h ${m}m`;\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("tests/format.test.ts"),
            "test('fmtUptime shows days when >= 1 day, hours/minutes otherwise', () => {\n  \
             assert.equal(fmtUptime(90061), '1d 1h');\n  \
             assert.equal(fmtUptime(3661), '1h 1m');\n});\n",
        )
        .unwrap();
        app.entries.push(Entry::User("qtop's uptime drops the minutes once it passes a day; keep them".into()));
        app.entries.push(Entry::Reply(Reply {
            warnings: Vec::new(),
            model: Some("sl-mini".into()),
            text: "`fmtUptime` only adds the minutes under a day. It keeps them now:\n\n\
                   ```edit src/lib/format.ts\n\
                   <<<<<<< SEARCH\n  return d > 0 ? `${d}d ${h}h` : `${h}h ${m}m`;\n\
                   =======\n  return d > 0 ? `${d}d ${h}h ${m}m` : `${h}h ${m}m`;\n\
                   >>>>>>> REPLACE\n```\n\n\
                   ```edit tests/format.test.ts\n\
                   <<<<<<< SEARCH\n  assert.equal(fmtUptime(90061), '1d 1h');\n\
                   =======\n  assert.equal(fmtUptime(90061), '1d 1h 1m');\n\
                   >>>>>>> REPLACE\n```\n\n\
                   `npm test` passes."
                .into(),
            root: Some(dir.clone()),
            stats: Some(TurnStats { tokens: 412, elapsed: Duration::from_secs(9), cut_off: false }),
            ended: None,
            ..Default::default()
        }));
        app.entries.push(Entry::User("Color the uptime from the theme when it passes 30 days".into()));
        app.entries.push(Entry::Reply(Reply::default()));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        app.turn = Some(Turn {
            started: Instant::now() - Duration::from_secs(4),
            task: runtime.spawn(async {}),
            entry: 3,
            tokens: 0,
            activity: Some("Reading src/lib/theme.ts".into()),
            files_dir: None,
            whole: Vec::new(),
            calls: Vec::new(),
        });
        app.input = "".into();

        let (width, height) = (100, 52);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let buffer = terminal.backend().buffer();
        let color = |c: Color| match c {
            Color::Rgb(r, g, b) => format!("#{:02x}{:02x}{:02x}", r, g, b),
            Color::Indexed(205) => "#ff5faf".to_string(),
            Color::Indexed(220) => "#ffd700".to_string(),
            Color::Indexed(169) => "#e55d9c".to_string(),
            Color::Indexed(147) => "#b1b9f9".to_string(),
            Color::Reset => String::new(),
            other => format!("{:?}", other),
        };
        let mut rows = Vec::new();
        for y in 0..height {
            let mut cells = Vec::new();
            for x in 0..width {
                let cell = &buffer[(x, y)];
                cells.push(serde_json::json!({
                    "s": cell.symbol(),
                    "fg": color(cell.fg),
                    "dim": cell.modifier.contains(Modifier::DIM),
                    "bold": cell.modifier.contains(Modifier::BOLD),
                }));
            }
            rows.push(cells);
        }
        std::fs::write(path, serde_json::to_string(&rows).unwrap()).unwrap();
    }

    #[test]
    fn a_short_conversation_sits_above_the_prompt() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.entries.push(Entry::Notice("hello".into()));
        let text = screen(&app, 80, 24);
        let rows: Vec<&str> = text.lines().collect();
        let at = rows.iter().position(|r| r.contains("hello")).expect(&text);
        let prompt = rows.iter().rposition(|r| r.starts_with('>')).expect(&text) - 1;
        // A blank row and the (empty) status row between them.
        assert_eq!(prompt - at, 3, "{}", text);
    }

    #[test]
    fn scrolling_stops_at_the_top_and_the_end() {
        let mut app = app();
        app.phase = Phase::Ready;
        for i in 0..60 {
            app.entries.push(Entry::Notice(format!("line {}", i)));
        }
        screen(&app, 80, 24);
        let limit = app.scroll_limit.get();
        assert!(limit > 0);
        for _ in 0..100 {
            app.scroll(WHEEL_LINES as i32);
        }
        assert_eq!(app.scroll_back, limit);
        assert!(screen(&app, 80, 24).contains("▀█████▀"), "the top shows the welcome card");
        assert!(!screen(&app, 80, 24).contains(crate::BANNER[0]), "the card shows the lantern alone, no wordmark");
        app.scroll(-1000);
        assert_eq!(app.scroll_back, 0);
        assert!(screen(&app, 80, 24).contains("line 59"));
    }

    #[test]
    fn clicking_a_link_opens_it_and_dragging_over_one_copies() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.entries.push(Entry::Reply(Reply {
            text: "Read [the docs](https://smartloop.ai/docs) first.".into(),
            citations: vec!["Guide (https://smartloop.ai/guide)".into()],
            ..Default::default()
        }));
        let text = screen(&app, 80, 24);
        let rows: Vec<&str> = text.lines().collect();
        let find = |wanted: &str| {
            let y = rows.iter().position(|r| r.contains(wanted)).expect(&text);
            let x = rows[y][..rows[y].find(wanted).unwrap()].chars().count();
            (x as u16, y as u16)
        };
        let mouse = |kind, (column, row): (u16, u16)| MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE };
        let click = |app: &mut App, at| {
            app.mouse(mouse(MouseEventKind::Down(MouseButton::Left), at));
            app.mouse(mouse(MouseEventKind::Up(MouseButton::Left), at));
            app.opened.take().map(|(url, _)| url)
        };

        let (x, y) = find("the docs");
        assert_eq!(click(&mut app, (x + 4, y)).as_deref(), Some("https://smartloop.ai/docs"));
        assert_eq!(click(&mut app, find("https://smartloop.ai/docs")).as_deref(), Some("https://smartloop.ai/docs"));
        assert_eq!(click(&mut app, find("https://smartloop.ai/guide")).as_deref(), Some("https://smartloop.ai/guide"));
        assert_eq!(click(&mut app, find("Read")), None, "plain text opens nothing");
        assert_eq!(app.copied, None);

        app.mouse(mouse(MouseEventKind::Down(MouseButton::Left), (x, y)));
        app.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), (x + 7, y)));
        app.mouse(mouse(MouseEventKind::Up(MouseButton::Left), (x + 7, y)));
        assert_eq!(app.opened, None);
        assert_eq!(app.copied.map(|(n, _)| n), Some(8));

        app.copied = None;
        app.mouse(mouse(MouseEventKind::Down(MouseButton::Left), (x, y)));
        app.mouse(mouse(MouseEventKind::Up(MouseButton::Left), (x, y)));
        assert!(screen(&app, 80, 24).contains("Opening https://smartloop.ai/docs"));
    }

    #[test]
    fn clicking_a_document_reference_opens_its_file_while_it_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("plan.md");
        std::fs::write(&file, "plan").unwrap();
        let target = crate::links::file_url(&file);
        let mut app = app();
        app.phase = Phase::Ready;
        app.entries.push(Entry::Reply(Reply {
            text: "The plan ships in May.".into(),
            citations: vec![chat::Reference { label: "notes/plan.md, p. 2".into(), target: Some(target.clone()) }],
            ..Default::default()
        }));
        let text = screen(&app, 80, 24);
        let y = text.lines().position(|r| r.contains("notes/plan.md")).expect(&text);
        let x = text.lines().nth(y).unwrap().find("notes/plan.md").unwrap() as u16;
        let click = |app: &mut App| {
            let at = |kind| MouseEvent { kind, column: x + 2, row: y as u16, modifiers: KeyModifiers::NONE };
            app.mouse(at(MouseEventKind::Down(MouseButton::Left)));
            app.mouse(at(MouseEventKind::Up(MouseButton::Left)));
        };

        click(&mut app);
        assert_eq!(app.opened.as_ref().map(|(url, _)| url.clone()), Some(target));
        assert!(screen(&app, 120, 24).contains(&format!("Opening {}", file.display())));

        std::fs::remove_file(&file).unwrap();
        click(&mut app);
        assert_eq!(app.opened, None, "a file that's gone opens nothing");
        assert!(screen(&app, 120, 24).contains("File no longer exists"));
    }

    #[test]
    fn workspace_lists_the_accounts_workspaces_and_this_machine() {
        let mut app = app();
        app.phase = Phase::Ready;
        let ws = |name: &str, default, status: Option<&str>, ready, description: &str| crate::workspaces::Workspace {
            id: format!("id-{name}"),
            name: name.into(),
            description: description.into(),
            default,
            url: Some(format!("https://{name}.smartloop.ai")),
            url_ready: ready,
            status: status.map(str::to_string),
            base_model: None,
            embedding_model: None,
        };
        // One that names its own models shows its base model.
        let mut demo = ws("demo", false, None, false, "");
        demo.base_model = Some("qwen3.5-9b".into());
        app.input = "/workspace".into();
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.overlay, Overlay::Workspaces { rows: None, .. }));
        app.apply(AppEvent::Workspaces(Ok(vec![
            ws("research", true, Some("running"), true, "Long runs"),
            demo,
        ])));
        let text = screen(&app, 100, 30);
        assert!(text.contains("research      default     running   Long runs"), "{}", text);
        assert!(text.contains("demo                      stopped   [qwen3.5-9b]"), "{}", text);
        // Not in a workspace yet: this machine is current, and selected.
        assert!(text.contains("› This machine  ✓ current"), "{}", text);
        assert!(text.contains("[enter] use"), "{}", text);

        // A workspace that isn't running says how to start it, and nothing switches.
        app.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.overlay, Overlay::None));
        assert!(screen(&app, 100, 30).contains("start it with: t5m up -w demo"));
        assert!(crate::remote::get().is_none());

        // By name: an unknown one is said so; this machine is where it is.
        app.input = "/workspace nope".into();
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.apply(AppEvent::Workspaces(Ok(vec![ws("research", true, Some("running"), true, "")])));
        assert!(screen(&app, 100, 30).contains("No workspace nope"));
        app.input = "/workspace local".into();
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(screen(&app, 100, 30).contains("Already on this machine's agent"));

        // Without a sign-in the panel says so.
        app.input = "/workspace".into();
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.apply(AppEvent::Workspaces(Err("Sign in first: /login".into())));
        assert!(screen(&app, 100, 30).contains("Sign in first: /login"));
    }

    #[test]
    fn dragging_selects_and_copies_the_text() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.entries.push(Entry::Notice("first line".into()));
        app.entries.push(Entry::Notice("second line".into()));
        let text = screen(&app, 80, 24);
        let rows: Vec<&str> = text.lines().collect();
        let y0 = rows.iter().position(|r| r.contains("first line")).unwrap() as u16;
        let y1 = rows.iter().position(|r| r.contains("second line")).unwrap() as u16;
        let mouse = |kind, column, row| MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE };
        // From "first" (after "■ ") to the end of "second".
        app.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 2, y0));
        app.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 12, y1));
        let selection = app.selection.as_ref().unwrap();
        assert_eq!(app.selected_text(selection), "first line\n\n■ second line");
        app.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 12, y1));
        assert_eq!(app.copied.map(|(n, _)| n), Some(25));
        assert!(screen(&app, 80, 24).contains("Copied 25 characters"));
        assert_eq!(base64(b"hi!"), "aGkh");
        assert_eq!(base64(b"hi"), "aGk=");
    }

    #[test]
    fn footer_warns_from_70_percent_of_searches() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        let usage = |used| SearchUsage { used, limit: Some(50), plan: "free".into(), resets_on: None };
        app.apply(AppEvent::Usage(Some(usage(34))));
        assert!(!screen(&app, 100, 24).contains("AI search budget"));
        app.apply(AppEvent::Usage(Some(usage(35))));
        let text = screen(&app, 100, 24);
        assert!(text.contains("You have used 70% of your allocated AI search budget · 15 searches left · /upgrade"), "{}", text);
        // The free plan's 4 of 5: in full where it fits.
        let five = SearchUsage { used: 4, limit: Some(5), plan: "free".into(), resets_on: None };
        app.apply(AppEvent::Usage(Some(five)));
        let text = screen(&app, 100, 24);
        assert!(text.contains("You have used 80% of your allocated AI search budget · 1 search left · /upgrade"), "{}", text);
        // Narrower windows get shorter wording rather than a cut-off line.
        let text = screen(&app, 60, 24);
        assert!(text.contains("⚠ 80% of AI search budget used · 1 left · /upgrade"), "{}", text);
        let text = screen(&app, 40, 24);
        assert!(text.contains("⚠ AI search 80% used · /upgrade"), "{}", text);
        app.apply(AppEvent::Usage(Some(usage(50))));
        assert!(screen(&app, 120, 24).contains("⚠ You are out of AI search credits for this month · /upgrade"));
        assert!(screen(&app, 40, 24).contains("⚠ Out of AI search credits · /upgrade"));
    }

    #[test]
    fn usage_shows_only_credits_and_how_to_get_more() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.overlay = Overlay::Usage { loading: true };
        assert!(screen(&app, 80, 24).contains("asking the agent"));
        app.apply(AppEvent::Usage(Some(SearchUsage {
            used: 12,
            limit: Some(50),
            plan: "free".into(),
            resets_on: Some("2026-11-01".into()),
        })));
        app.apply(AppEvent::Credits(Some(CreditUsage {
            percent_used: Some(24.0),
            used: None,
            limit: None,
            plan: "free".into(),
            resets_at: None,
            requests: 3,
            tokens: 12_000,
        })));
        let text = screen(&app, 100, 24);
        assert!(!text.contains("Web search"), "{}", text);
        assert!(!text.contains("38 left of 50"), "{}", text);
        for expected in ["Credits", "24% used", "/upgrade to Pro or Plus for more credits a month"] {
            assert!(text.contains(expected), "{}\n{}", expected, text);
        }
        // Signed out: nothing to show but how to sign in.
        app.apply(AppEvent::Credits(None));
        assert!(screen(&app, 100, 24).contains("sign in with /login"));
    }

    #[test]
    fn usage_shows_credits_used_of_what_is_allowed() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.overlay = Overlay::Usage { loading: false };
        let credits = |used, limit, percent_used, plan: &str| CreditUsage {
            percent_used,
            used,
            limit,
            plan: plan.into(),
            resets_at: None,
            requests: 316,
            tokens: 11_848_606,
        };
        // Metered with the amounts: the share, then what's spent of what's allowed.
        app.apply(AppEvent::Credits(Some(credits(Some(1_700.0), Some(2_000.0), Some(85.0), "paid"))));
        let text = screen(&app, 100, 30);
        for expected in [
            "85% used · running low",
            "1,700 of 2,000 credits used",
            "316 calls · 11,848,606 tokens · Pro",
            "/upgrade to Plus for more credits a month",
        ] {
            assert!(text.contains(expected), "{}\n{}", expected, text);
        }
        // Unmetered: the credits spent, and no bar.
        app.apply(AppEvent::Credits(Some(credits(Some(565.66), None, None, "admin"))));
        let text = screen(&app, 100, 30);
        assert!(text.contains("Credits     ██████████████████████████████  566 credits used · unlimited"), "{}", text);
        assert!(text.contains("unlimited credits for cloud models and web searches"), "{}", text);
    }

    #[test]
    fn status_lists_the_session_and_what_the_agent_reports() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.overlay = Overlay::Status(None);
        app.apply(AppEvent::Status(vec![
            ("account".into(), "you@example.com".into()),
            ("model".into(), "sl-mini (Q4_K_M, 32768 ctx, 769 MB)".into()),
        ]));
        let text = screen(&app, 80, 24);
        for expected in [" project   Default", " session   cli-test", " account   you@example.com", " model     sl-mini (Q4_K_M"] {
            assert!(text.contains(expected), "{}\n{}", expected, text);
        }
        // In the dropdown under the prompt, where the command hints show.
        let rows: Vec<&str> = text.lines().collect();
        let top = rows.iter().position(|r| r.starts_with("  project   Default")).expect(&text);
        assert!(rows[top - 1].starts_with('─') && rows[top - 2].starts_with('>'), "{}", text);
        assert!(!text.contains('┌') && !text.contains("Status"), "{}", text);
        assert!(rows[23].contains("[esc] close"), "{}", text);
    }

    #[test]
    fn clear_empties_the_chat_and_starts_a_new_session() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.entries.push(Entry::Notice("earlier".into()));
        app.input = "/clear".into();
        app.submit();
        assert!(app.entries.is_empty());
        assert_ne!(app.session, "cli-test");
        app.input = "/new".into();
        app.submit();
        assert!(matches!(app.entries.last(), Some(Entry::Error(e)) if e.contains("Unknown command /new")));
    }

    #[test]
    fn project_switches_to_a_new_session() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.entries.push(Entry::Notice("earlier".into()));
        app.input = "/project".into();
        app.submit();
        let project = |id: &str, name: &str| serde_json::json!({ "id": id, "name": name, "client": "docent" });
        // Studio's projects stay out of docent's list.
        let studio = serde_json::json!({ "id": "p9", "name": "Slides", "client": "studio" });
        app.apply(AppEvent::Projects(Ok(vec![project("p1", "Default"), studio, project("p2", "Research")])));
        let text = screen(&app, 80, 24);
        assert!(text.contains("› Default   ✓ current"), "{}", text);
        assert!(text.contains("  Research"), "{}", text);
        assert!(!text.contains("Slides"), "{}", text);

        app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.overlay, Overlay::None));
        assert_eq!(app.project, Some(("p2".into(), "Research".into())));
        assert_ne!(app.session, "cli-test");
        assert!(matches!(&app.entries[..], [Entry::Notice(n)] if n == "Switched to project Research"));
    }

    #[test]
    fn projects_create_delete_and_switch_from_the_panel() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p2".into(), "Research".into()));
        let project = |id: &str, name: &str, system| {
            serde_json::json!({ "id": id, "name": name, "description": format!("about {}", name), "system": system, "client": "docent" })
        };
        let list = || vec![project("p1", "general_chat", true), project("p2", "Research", false), project("p3", "Legal", false)];
        app.key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert!(matches!(app.overlay, Overlay::Projects { rows: None, .. }));
        app.apply(AppEvent::Projects(Ok(list())));
        let text = screen(&app, 100, 30);
        assert!(text.contains("  general_chat  system      about general_chat"), "{}", text);
        assert!(text.contains("› Research      ✓ current   about Research"), "{}", text);
        assert!(text.contains("  + New project"), "{}", text);
        assert!(text.contains("  + Import project"), "{}", text);
        assert!(text.contains("[enter] switch  [ctrl+n] new  [ctrl+d] delete"), "{}", text);

        // The project in use can't be deleted out from under the chat.
        let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        app.key(ctrl_d);
        assert!(screen(&app, 100, 30).contains("Delete Research? [ctrl+d] delete  [esc] cancel"));
        app.key(ctrl_d);
        assert!(matches!(app.entries.last(), Some(Entry::Error(e)) if e.contains("Research is the project in use")));

        // Esc takes the question back before it closes the panel.
        app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app.key(ctrl_d);
        assert!(matches!(app.overlay, Overlay::Projects { deleting: true, .. }));
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.overlay, Overlay::Projects { deleting: false, .. }));

        // A reload after a delete keeps the selection, the new row included.
        app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert!(screen(&app, 100, 30).contains("› + New project"));
        app.apply(AppEvent::Projects(Ok(list()[..2].to_vec())));
        assert!(screen(&app, 100, 30).contains("› + New project"));

        // The last row asks for a name in the prompt; ctrl+d does nothing there.
        app.key(ctrl_d);
        assert!(matches!(app.overlay, Overlay::Projects { deleting: false, .. }));
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.overlay, Overlay::None));
        assert_eq!((app.input.as_str(), app.cursor), ("/project new ", 13));
        // ctrl+n does the same from any row, even while the list loads.
        app.input.clear();
        app.overlay = Overlay::Projects { rows: None, selected: 0, deleting: false };
        app.key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
        assert_eq!(app.input, "/project new ");

        // The row under it asks for the archive, which a drop then fills in.
        app.input.clear();
        app.overlay = Overlay::Projects { rows: None, selected: 0, deleting: false };
        app.apply(AppEvent::Projects(Ok(list())));
        for _ in 0..5 {
            app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        assert!(screen(&app, 100, 30).contains("› + Import project"));
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.overlay, Overlay::None));
        assert_eq!((app.input.as_str(), app.cursor), ("/project import ", 16));
        assert!(screen(&app, 100, 30).contains("Drop an exported project's .zip here, or type its path"));
        app.input.clear();

        // A project just created or imported is switched to, and a reply
        // still running stops: its session is gone.
        let runtime = tokio::runtime::Runtime::new().unwrap();
        app.entries.push(Entry::Reply(Reply::default()));
        app.turn = Some(Turn { started: Instant::now(), task: runtime.spawn(async {}), entry: app.entries.len() - 1, tokens: 0, activity: None, files_dir: None, whole: Vec::new(), calls: Vec::new() });
        app.apply(AppEvent::SwitchProject(Project::from_json(&project("p4", "Contracts", false))));
        assert!(app.turn.is_none());
        assert_eq!(app.project, Some(("p4".into(), "Contracts".into())));
        assert!(matches!(&app.entries[..], [Entry::Notice(n)] if n == "Switched to project Contracts"));
    }

    #[test]
    fn project_commands_check_what_they_are_given() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.input = "/project new".into();
        app.submit();
        assert!(matches!(app.entries.last(), Some(Entry::Error(e)) if e.contains("/project new <name>")));
        app.input = "/project import /no/such/archive.zip".into();
        app.submit();
        assert!(matches!(app.entries.last(), Some(Entry::Error(e)) if e == "No such file: /no/such/archive.zip"));

        // With no project to chat in yet, the panel still opens, to make one.
        app.project = None;
        app.input = "/project".into();
        app.submit();
        app.apply(AppEvent::Projects(Ok(Vec::new())));
        assert!(screen(&app, 80, 24).contains("› + New project"));

        let research = Project { id: "abc123".into(), name: "Research Notes".into(), description: String::new(), system: false };
        assert!(research.named("abc123") && research.named("research notes"));
        assert!(!research.named("Research"));
    }

    #[test]
    fn with_no_model_enabled_the_suggested_one_is_named() {
        let model = |name: &str, caps: &str, recommended, enabled| ModelRow {
            name: name.into(),
            capabilities: caps.into(),
            overridden: false,
            context: None,
            access: "free".into(),
            accessible: true,
            downloaded: false,
            enabled,
            cloud: false,
            local: false,
            recommended,
            suggested: false,
            cloud_ready: false,
            size_b: None,
            disk_bytes: None,
            cloud_variant: false,
            thinking: None,
            display_name: String::new(),
            fits: true,
        };
        let list = vec![
            model("big", "general, reasoning", false, false),
            model("small", "general", true, false),
            model("thinker", "general, reasoning", true, false),
        ];
        // Without the agent's suggestion, no model is named, badges or not.
        assert_eq!(model_nudge(&list).as_deref(), Some("No models enabled yet: pick at least one · /models (ctrl+o)"));
        // The one the agent's base model chose is named, badged or not.
        let mut suggested = list.clone();
        suggested[0].suggested = true;
        let nudge = model_nudge(&suggested).unwrap();
        assert!(nudge.contains("Recommended for your system: big"), "{}", nudge);
        let mut enabled = suggested.clone();
        enabled[1].enabled = true;
        assert_eq!(model_nudge(&enabled), None);
    }

    #[test]
    fn with_no_model_enabled_the_card_says_how_to_pick_one() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        let row = |name: &str, recommended, enabled| ModelRow {
            name: name.into(),
            capabilities: "general, reasoning".into(),
            overridden: false,
            context: None,
            access: "free".into(),
            accessible: true,
            downloaded: false,
            enabled,
            cloud: false,
            local: false,
            recommended,
            suggested: recommended,
            cloud_ready: false,
            size_b: None,
            disk_bytes: None,
            cloud_variant: false,
            thinking: None,
            display_name: String::new(),
            fits: true,
        };
        app.apply(AppEvent::Models(Ok(vec![row("big", false, false), row("small", true, false)])));
        let text = screen(&app, 120, 30);
        assert!(text.contains("⚠ no model enabled · ctrl+o to pick one"), "{}", text);
        assert!(text.contains("Recommended for your system: small"), "{}", text);
        assert!(text.contains("Ask anything"), "{}", text);
        app.apply(AppEvent::Models(Ok(vec![row("big", false, true), row("small", true, true)])));
        let text = screen(&app, 120, 30);
        assert!(text.contains("big +1 more"), "{}", text);
        assert!(text.contains("Ask anything"), "{}", text);
    }

    #[test]
    fn a_long_prompt_wraps_onto_the_next_row() {
        assert_eq!(prompt_rows("", 10), [(0, 0)]);
        // At the last space that fits, the space kept on the row.
        assert_eq!(prompt_rows("hello world again", 12), [(0, 12), (12, 17)]);
        // A word longer than the row is cut.
        assert_eq!(prompt_rows("abcdefghij", 4), [(0, 4), (4, 8), (8, 10)]);
        // A line break starts a row of its own.
        assert_eq!(prompt_rows("ab\ncd", 10), [(0, 2), (3, 5)]);
        assert_eq!(cursor_row(&prompt_rows("hello world again", 12), 13), 1);

        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.input = "make a python script that renames my photos by the date they were taken".into();
        app.cursor = app.input.chars().count();
        assert_eq!(app.input_rows(40), 2);
        let text = screen(&app, 40, 24);
        assert!(text.contains("> make a python script that renames my"), "{}", text);
        assert!(text.contains("  photos by the date they were taken"), "{}", text);
    }

    #[test]
    fn a_newer_release_asks_for_an_upgrade_in_the_footer() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.apply(AppEvent::Update("9.9.9".into()));
        let text = screen(&app, 140, 24);
        assert!(text.contains("docent 9.9.9 is available"), "{}", text);
        let narrow = screen(&app, 30, 24);
        assert!(narrow.contains("docent 9.9.9 available"), "{}", narrow);
    }

    #[test]
    fn a_click_on_the_upgrade_command_copies_it() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.apply(AppEvent::Update("9.9.9".into()));
        let command = crate::update::upgrade_command();
        let text = screen(&app, 140, 24);
        assert!(text.contains(&format!("{} ⧉ copy", command)), "{}", text);
        // Narrower, the icon stays after the command.
        let narrower = screen(&app, 90, 24);
        assert!(narrower.contains(&format!("{} ⧉", command)) && !narrower.contains("⧉ copy"), "{}", narrower);
        // Clicks land on the screen as last drawn.
        let text = screen(&app, 140, 24);
        let rows: Vec<&str> = text.lines().collect();
        let y = rows.iter().position(|r| r.contains(command)).expect(&text);
        let x = rows[y][..rows[y].find(command).unwrap()].chars().count() as u16 + 3;
        let mouse = |kind| MouseEvent { kind, column: x, row: y as u16, modifiers: KeyModifiers::NONE };
        app.mouse(mouse(MouseEventKind::Down(MouseButton::Left)));
        app.mouse(mouse(MouseEventKind::Up(MouseButton::Left)));
        assert_eq!(app.copied.map(|(n, _)| n), Some(command.chars().count()));
        assert!(app.opened.is_none());
        // So does a click on the icon, once the flash is gone.
        app.copied = None;
        screen(&app, 140, 24);
        let x = rows[y][..rows[y].find('⧉').unwrap()].chars().count() as u16;
        let mouse = |kind| MouseEvent { kind, column: x, row: y as u16, modifiers: KeyModifiers::NONE };
        app.mouse(mouse(MouseEventKind::Down(MouseButton::Left)));
        app.mouse(mouse(MouseEventKind::Up(MouseButton::Left)));
        assert_eq!(app.copied.map(|(n, _)| n), Some(command.chars().count()));
        assert!(app.opened.is_none());
        assert!(screen(&app, 140, 24).contains(&format!("Copied {} characters", command.chars().count())));
    }

    #[test]
    fn the_models_panel_groups_models_by_family_one_row_each() {
        let row = |name: &str, display: &str, cloud: bool| ModelRow {
            name: name.into(),
            display_name: display.into(),
            capabilities: "text, reasoning, tools".into(),
            overridden: false,
            context: None,
            access: "free".into(),
            accessible: true,
            downloaded: !cloud,
            enabled: false,
            cloud,
            local: !cloud,
            recommended: false,
            suggested: false,
            cloud_ready: false,
            size_b: None,
            disk_bytes: None,
            cloud_variant: false,
            thinking: None,
            fits: true,
        };
        // Served both ways, too big here, the plan covering its cloud copy.
        let both = ModelRow { cloud_ready: true, fits: false, downloaded: false, size_b: Some(27.3), ..row("qwen3.8-27b", "Qwen3.8 27B", false) };
        let coder = ModelRow { downloaded: false, size_b: Some(30.5), ..row("qwen3-coder-30b-a3b", "Qwen3 Coder 30B A3B", false) };
        let small = ModelRow { recommended: true, ..row("qwen3.5-2b", "Qwen3.5 2B", false) };
        let glm = ModelRow { size_b: Some(744.0), ..row("glm-5.3", "GLM 5.3", true) };
        let max = ModelRow { size_b: Some(2400.0), ..row("qwen4-max", "Qwen4 Max", true) };
        let gemma = row("gemma4-e4b", "Gemma 4 E4B", false);
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.overlay = Overlay::Models { rows: None, selected: 0 };
        app.apply(AppEvent::Models(Ok(vec![glm, both, gemma, coder, max, small])));
        let Overlay::Models { rows: Some(Ok(list)), .. } = &app.overlay else { panic!("no models") };
        let names: Vec<&str> = list.iter().map(|m| m.name.as_str()).collect();
        // Qwen first, as it has the recommended model; one row per model,
        // by version, then Gemma, then the cloud-only GLM.
        assert_eq!(names, ["qwen3-coder-30b-a3b", "qwen3.5-2b", "qwen3.8-27b", "qwen4-max", "gemma4-e4b", "glm-5.3"]);
        let text = screen(&app, 140, 44);
        let rows: Vec<&str> = text.lines().collect();
        let head = rows.iter().position(|r| r.contains("Caps")).expect(&text);
        let line = |needle: &str| rows[head..].iter().find(|r| r.contains(needle)).map(|r| r.split_whitespace().collect::<Vec<_>>().join(" ")).unwrap_or_else(|| panic!("no {}: {}", needle, text));
        assert!(line("Caps").starts_with("Model Params Size Caps Note"), "{}", text);
        assert_eq!(line("Coder"), "› ↓ Qwen3 Coder 30B ~17 GB ✦ ⚒", "no A3B; its size guessed from its parameters");
        assert_eq!(line("Qwen3.5"), "● Qwen3.5 2B ✦ ⚒ recommended");
        assert_eq!(line("Qwen3.8"), "↓ Qwen3.8 ☁ 27B ~15 GB ✦ ⚒ too big here: runs in cloud");
        assert_eq!(line("Max"), "Qwen4 Max 2.4T cloud ✦ ⚒", "size from the catalog; nothing on disk in the cloud");
        assert_eq!(line("Gemma"), "● Gemma 4 4B ✦ ⚒");
        assert_eq!(line("GLM"), "GLM 5.3 744B cloud ✦ ⚒");
        assert!(text.contains("✦ reasoning   ◉ vision   ⚒ tools   ● downloaded   ↓ not downloaded"), "the key: {}", text);
        // Narrow, the key wraps, and nothing of it is lost.
        let key: Vec<String> = model_key(40).iter().map(|l| l.to_string()).collect();
        assert!(key.len() > 1 && key.iter().all(|l| l.chars().count() < 40), "{:?}", key);
        assert!(key.concat().contains("↓ not downloaded") && !key.concat().contains("☁"), "{:?}", key);
        // Off, a name is plain.
        assert_eq!(color_of(&app, 140, 44, "Qwen3.5"), Some(Color::Reset));

        // Too narrow for a row, its note breaks onto a line under its column.
        let narrow = screen(&app, 60, 44);
        let rows: Vec<&str> = narrow.lines().collect();
        let at = rows.iter().position(|r| r.contains("Qwen3.8")).expect(&narrow);
        assert!(rows[at].trim_end().ends_with("too big here: runs"), "{}", narrow);
        let column = |row: &str, text: &str| row.find(text).map(|i| row[..i].chars().count());
        assert_eq!(column(rows[at + 1], "in cloud"), column(rows[at], "too big"), "{}", narrow);

        // On the both-ways row, Enter runs it in the cloud.
        let select = |app: &mut App, i| {
            if let Overlay::Models { selected, .. } = &mut app.overlay {
                *selected = i;
            }
        };
        select(&mut app, 2);
        assert!(screen(&app, 140, 44).contains("[enter] enable in cloud  [ctrl+r]"));

        // In a short pane the list scrolls to keep the selected model in
        // view, the header staying put.
        select(&mut app, 5);
        let text = screen(&app, 140, 19);
        assert!(text.contains("›   GLM 5.3") && text.contains("Caps"), "{}", text);
        assert!(text.contains('↑') && text.contains('┃'), "a scrollbar says there's more: {}", text);
        let at = |app: &App| match &app.overlay {
            Overlay::Models { selected, .. } => *selected,
            _ => usize::MAX,
        };
        app.key_models(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(at(&app), 0);
        app.key_models(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        assert_eq!(at(&app), 5, "a page down stops at the last");
        app.key_models(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(at(&app), 0);
        // With room for all of them, no scrollbar.
        let text = screen(&app, 140, 44);
        assert!(!text.contains('┃'), "{}", text);

        // On in the cloud, its one row says so.
        let on = ModelRow { cloud: true, enabled: true, cloud_ready: true, fits: false, downloaded: false, ..row("qwen3.8-27b", "Qwen3.8 27B", false) };
        app.overlay = Overlay::Models { rows: Some(Ok(vec![on])), selected: 0 };
        let text = screen(&app, 140, 24);
        assert!(text.contains("Qwen3.8 ☁") && text.contains("[enter] disable"), "{}", text);
        assert_eq!(color_of(&app, 140, 24, "Qwen3.8 ☁"), Some(Color::Green), "on: green");

        // Signed out, or off the plan: the catalog still says there's a cloud
        // copy; Enter has nothing to turn on, ctrl+d downloads it.
        let locked_copy = ModelRow { cloud_variant: true, downloaded: false, ..row("qwen3.8-27b", "Qwen3.8 27B", false) };
        assert_eq!(enter_action(&locked_copy, true), EnterAction::NeedsDownload);
        assert!(can_download(&locked_copy));
    }

    #[test]
    fn a_download_is_told_in_the_conversation_not_the_status_line() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.enable_model("qwen3.5-2b".into(), false);
        assert!(matches!(app.entries.last(), Some(Entry::Notice(n)) if n == "Downloading qwen3.5-2b"));
        assert!(app.status_lines().is_empty());
    }

    #[test]
    fn capabilities_show_as_icons_in_fixed_slots() {
        assert_eq!(capability_icons("text, reasoning, vision, thinking, tools"), "✦ ◉ ⚒");
        assert_eq!(capability_icons("text, tools"), "    ⚒");
        // Set by hand, not the catalog's: by name.
        assert_eq!(capability_icons("coding, dp"), "      coding, dp");
        assert_eq!(capability_icons("tools, coding"), "    ⚒ coding");
        assert_eq!(capability_icons("text"), "");
        // Thinking alone isn't reasoning: Gemma 4 E2B only sees.
        assert_eq!(capability_icons("text, vision, thinking"), "  ◉");
    }

    #[test]
    fn a_downloaded_model_shows_its_size_on_disk() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        let row = |name: &str, display: &str, disk: Option<u64>| ModelRow {
            name: name.into(),
            display_name: display.into(),
            capabilities: "text, vision".into(),
            overridden: false,
            context: None,
            access: "free".into(),
            accessible: true,
            downloaded: disk.is_some(),
            enabled: false,
            cloud: false,
            local: true,
            recommended: false,
            suggested: false,
            cloud_ready: false,
            size_b: None,
            disk_bytes: disk,
            cloud_variant: false,
            thinking: None,
            fits: true,
        };
        let list = vec![row("qwen3.5-2b", "Qwen3.5 2B", Some(1_932_735_283)), row("gemma4-e4b", "Gemma 4 E4B", None)];
        app.overlay = Overlay::Models { rows: Some(Ok(list)), selected: 0 };
        let text = screen(&app, 120, 24);
        let lines: Vec<String> = text.lines().map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")).collect();
        assert!(lines.iter().any(|l| l == "Model Params Size Caps Note"), "{}", text);
        assert!(lines.iter().any(|l| l == "› ● Qwen3.5 2B 1.8 GB ◉"), "{}", text);
        assert!(lines.iter().any(|l| l == "↓ Gemma 4 4B ◉"), "{}", text);
    }

    #[test]
    fn model_names_split_into_family_name_and_size() {
        let parts = |display: &str, size_b| {
            let m = ModelRow {
                name: "code".into(),
                display_name: display.into(),
                capabilities: String::new(),
                overridden: false,
                context: None,
                access: String::new(),
                accessible: true,
                downloaded: false,
                enabled: false,
                cloud: false,
                local: true,
                recommended: false,
                suggested: false,
                cloud_ready: false,
                size_b,
                disk_bytes: None,
                cloud_variant: false,
                thinking: None,
                fits: true,
            };
            model_parts(&m)
        };
        let p = |a: &str, b: &str, c: &str| (a.to_string(), b.to_string(), c.to_string());
        assert_eq!(parts("Qwen3 Coder 30B A3B", Some(30.5)), p("Qwen", "Qwen3 Coder", "30B"));
        assert_eq!(parts("Gemma 4 E4B", None), p("Gemma", "Gemma 4", "4B"));
        assert_eq!(parts("Qwen2 VL 2B", None), p("Qwen", "Qwen2 VL", "2B"));
        assert_eq!(parts("MiniMax M3", Some(428.0)), p("MiniMax", "MiniMax M3", "428B"));
        assert_eq!(parts("Qwen4 Max", Some(2400.0)), p("Qwen", "Qwen4 Max", "2.4T"));
        assert_eq!(parts("SLP Orchestra Mini", Some(1.0)), p("SLP", "SLP Orchestra Mini", "1B"));
        assert_eq!(parts("", Some(27.3)), p("code", "code", "27.3B"), "no display name: the code name");
    }

    #[test]
    fn a_model_too_big_for_the_machine_is_offered_in_the_cloud_not_as_a_download() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        let big = |name: &str| ModelRow {
            name: name.into(),
            capabilities: "general".into(),
            overridden: false,
            context: None,
            access: "free".into(),
            accessible: true,
            downloaded: false,
            enabled: false,
            cloud: false,
            local: true,
            recommended: false,
            suggested: false,
            cloud_ready: false,
            size_b: None,
            disk_bytes: None,
            cloud_variant: false,
            thinking: None,
            display_name: String::new(),
            fits: false,
        };
        let ready = ModelRow { cloud_ready: true, ..big("qwen-ready") };
        let local_only = big("llama-big");
        app.overlay = Overlay::Models { rows: Some(Ok(vec![ready, local_only])), selected: 0 };
        let select = |app: &mut App, i| {
            if let Overlay::Models { selected, .. } = &mut app.overlay {
                *selected = i;
            }
        };

        let text = screen(&app, 120, 24);
        assert!(text.contains("too big here: runs in cloud"), "{}", text);
        assert!(text.contains("[enter] enable in cloud  [ctrl+r]"), "{}", text);
        assert!(!text.contains("ctrl+d"), "not offered as a download: {}", text);

        // With no cloud copy to use (none, or not on the pro plan) it can
        // still be downloaded, marked too big.
        select(&mut app, 1);
        let text = screen(&app, 120, 24);
        assert!(text.lines().any(|l| l.contains("› ↓ llama-big") && l.contains("too big") && !l.contains("runs in cloud")), "{}", text);
        assert!(text.contains("[ctrl+d] download & enable"), "{}", text);
    }

    #[test]
    fn signed_out_a_cloud_model_is_disabled_and_asks_for_a_sign_in() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.account = Some(None);
        let row = ModelRow {
            name: "qwen3.8-27b".into(),
            capabilities: "general".into(),
            overridden: false,
            context: None,
            access: "free".into(),
            accessible: true,
            downloaded: false,
            enabled: true,
            cloud: true,
            local: true,
            recommended: false,
            suggested: false,
            cloud_ready: false,
            size_b: None,
            disk_bytes: None,
            cloud_variant: false,
            thinking: None,
            display_name: String::new(),
            fits: true,
        };
        app.overlay = Overlay::Models { rows: Some(Ok(vec![row])), selected: 0 };
        let text = screen(&app, 120, 24);
        assert!(text.contains("sign in to use"), "{}", text);
        assert_ne!(color_of(&app, 120, 24, "qwen3.8-27b"), Some(Color::Green), "locked: not green");
        assert!(!text.contains("[enter]"), "{}", text);
        assert!(text.contains("[ctrl+d] download & enable"), "its local copy can still come: {}", text);
        app.key_models(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.entries.last(), Some(Entry::Error(e)) if e.contains("/login")));

        // Signed in, it's on as before.
        app.account = Some(Some("me".into()));
        let text = screen(&app, 120, 24);
        assert!(!text.contains("sign in to use"), "{}", text);
        assert_eq!(color_of(&app, 120, 24, "qwen3.8-27b"), Some(Color::Green), "{}", text);
    }

    #[test]
    fn models_show_by_their_display_names() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        let model = |name: &str, display: &str, enabled| ModelRow {
            name: name.into(),
            display_name: display.into(),
            capabilities: "coding".into(),
            overridden: false,
            context: None,
            access: "free".into(),
            accessible: true,
            downloaded: true,
            enabled,
            cloud: false,
            local: true,
            recommended: false,
            suggested: false,
            cloud_ready: false,
            size_b: None,
            disk_bytes: None,
            cloud_variant: false,
            thinking: None,
            fits: true,
        };
        let list = vec![model("qwen3-coder-30b-a3b", "Qwen3 Coder 30B A3B", true), model("plain-name", "", false)];
        app.apply(AppEvent::Models(Ok(list.clone())));
        assert_eq!(app.model_label("qwen3-coder-30b-a3b"), "Qwen3 Coder 30B A3B");
        assert_eq!(app.model_label("plain-name"), "plain-name", "no display name: the code name");
        assert_eq!(app.enabled_models.as_deref(), Some(&["Qwen3 Coder 30B A3B".to_string()][..]));
        app.overlay = Overlay::Models { rows: Some(Ok(list)), selected: 0 };
        let text = screen(&app, 100, 24);
        let flat = |t: &str| t.lines().map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")).collect::<Vec<_>>();
        let lines = flat(&text);
        assert!(lines.iter().any(|l| l.starts_with("› ● Qwen3 Coder 30B coding")), "{}", text);
        assert_eq!(color_of(&app, 100, 24, "Qwen3 Coder"), Some(Color::Green));
        let panel = &text[text.find("Caps").expect(&text)..];
        assert!(!panel.contains("qwen3-coder-30b-a3b") && !panel.contains("A3B"), "{}", text);
        assert!(lines.iter().any(|l| l.starts_with("● plain-name coding")), "{}", text);
    }

    #[test]
    fn models_show_as_a_list() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        let model = |name: &str, downloaded, enabled| ModelRow {
            name: name.into(),
            capabilities: "general, vision".into(),
            overridden: false,
            context: None,
            access: "free".into(),
            accessible: true,
            downloaded,
            enabled,
            cloud: false,
            local: true,
            recommended: false,
            suggested: false,
            cloud_ready: false,
            size_b: None,
            disk_bytes: None,
            cloud_variant: false,
            thinking: None,
            display_name: String::new(),
            fits: true,
        };
        let cloud = ModelRow { cloud: true, local: false, ..model("sonnet", false, false) };
        let both = model("qwen3.8-27b", false, false);
        app.overlay = Overlay::Models {
            rows: Some(Ok(vec![model("gemma4-e4b", false, false), model("qwen3.5-2b", true, true), cloud, both])),
            selected: 1,
        };
        let text = screen(&app, 100, 24);
        // A row each: version, size, where it runs, state, capabilities.
        let lines: Vec<String> = text.lines().map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")).collect();
        assert!(lines.iter().any(|l| l == "↓ gemma4-e4b ◉ general"), "{}", text);
        assert!(lines.iter().any(|l| l == "› ● qwen3.5-2b ◉ general"), "{}", text);
        assert!(lines.iter().any(|l| l == "sonnet cloud ◉ general"), "{}", text);
        assert_eq!(color_of(&app, 100, 24, "qwen3.5-2b"), Some(Color::Green), "on: green");
        assert!(text.contains("[enter] disable  [ctrl+r] refresh"), "{}", text);
        let select = |app: &mut App, i| {
            if let Overlay::Models { selected, .. } = &mut app.overlay {
                *selected = i;
            }
        };
        select(&mut app, 2);
        let text = screen(&app, 100, 24);
        assert!(text.contains("[enter] enable  [ctrl+r]"), "a cloud model only turns on: {}", text);
        select(&mut app, 3);
        let text = screen(&app, 100, 24);
        // Enter never downloads: a model with a copy to fetch is only
        // downloaded when asked, with ctrl+d.
        assert!(text.contains("[ctrl+d] download & enable  [ctrl+r]"), "{}", text);
        assert!(!text.contains("[enter]"), "{}", text);
        // While it downloads, it can be cancelled.
        app.downloads.push(Download { model: "qwen3.8-27b".into(), list: StepList::new(), finished: false, cancelling: false });
        let text = screen(&app, 100, 24);
        assert!(!text.contains("[ctrl+d]") && !text.contains("[enter]") && text.contains("[ctrl+x] cancel download"), "{}", text);
        assert!(text.contains("[ctrl+r] refresh"), "{}", text);
        // Its note follows the download: the bar's percentage, then the
        // agent checking the finished files.
        app.apply(AppEvent::Download(0, StepEvent::Add("Download qwen3.8-27b".into())));
        app.apply(AppEvent::Download(0, StepEvent::Progress(0, 50, 100)));
        assert!(screen(&app, 100, 24).contains("downloading 50%"));
        app.apply(AppEvent::Download(0, StepEvent::Note(0, "verifying…".into())));
        let text = screen(&app, 100, 24);
        assert!(text.contains(&format!("verifying {}", app.spinner())) && !text.contains("downloading"), "{}", text);
    }

    #[test]
    fn a_dropped_zip_fills_in_the_import() {
        let dir = std::env::temp_dir().join(format!("slp-zip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("my project.zip");
        std::fs::write(&archive, b"zip").unwrap();
        // As a terminal drops it: the space escaped.
        let dropped = archive.display().to_string().replace(' ', "\\ ");
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));

        // On an empty prompt (a drop on the projects panel closes it first).
        app.paste(&dropped);
        assert_eq!(app.input, format!("/project import {}", dropped));
        assert_eq!(app.cursor, app.input.chars().count());
        assert!(app.attachments.is_empty() && app.entries.is_empty());
        // Nothing's imported until Enter, and then it's the file dropped.
        assert!(app.turn.is_none());

        // After a typed `/project import`, as its path.
        app.input = "/project import".into();
        app.cursor = app.input.chars().count();
        app.paste(&dropped);
        assert_eq!(app.input, format!("/project import {}", dropped));
        assert_eq!(dropped_files(app.input.split_once("import ").unwrap().1).unwrap(), [archive.clone()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropped_files_become_chips() {
        let dir = std::env::temp_dir().join(format!("slp-drop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let photo = dir.join("my photo.png");
        let report = dir.join("report.pdf");
        std::fs::write(&photo, b"png").unwrap();
        std::fs::write(&report, b"pdf").unwrap();

        // How terminals paste a drop: escaped spaces, quotes, file:// URLs.
        let escaped = format!("{} {}", photo.display().to_string().replace(' ', "\\ "), report.display());
        assert_eq!(dropped_files(&escaped), Some(vec![photo.clone(), report.clone()]));
        assert_eq!(dropped_files(&format!("'{}'", photo.display())), Some(vec![photo.clone()]));
        assert_eq!(
            dropped_files(&format!("file://{}", photo.display().to_string().replace(' ', "%20"))),
            Some(vec![photo.clone()])
        );
        assert_eq!(dropped_files("just some text"), None);

        let mut app = app();
        app.phase = Phase::Ready;
        app.input = "compare".into();
        app.cursor = 7;
        app.paste(&escaped);
        assert_eq!(app.input, "compare [Image 1] [Doc 1] ");
        assert_eq!(app.attachments.len(), 2);

        // Backspace takes a chip, and its file, in one go.
        app.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        app.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(app.input, "compare [Image 1] ");
        assert_eq!(app.attachments.len(), 1);

        // A file the agent can't read isn't attached, and says why.
        let archive = dir.join("bundle.zip");
        std::fs::write(&archive, b"zip").unwrap();
        app.paste(&archive.display().to_string());
        assert_eq!(app.input, "compare [Image 1] ");
        assert_eq!(app.attachments.len(), 1);
        assert!(matches!(app.entries.last(), Some(Entry::Error(e)) if e.contains("Can't attach bundle.zip: to import it")));
        // Nor an image the vision model can't read.
        let heic = dir.join("IMG_0001.HEIC");
        std::fs::write(&heic, b"heic").unwrap();
        app.paste(&heic.display().to_string());
        assert_eq!(app.attachments.len(), 1);
        assert!(matches!(app.entries.last(), Some(Entry::Error(e)) if e.contains("Can't attach IMG_0001.HEIC")));

        // Plain text pastes as text.
        app.paste("these two");
        assert_eq!(app.input, "compare [Image 1] these two");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dropped_folder_attaches_the_files_in_it_and_under_it() {
        let dir = std::env::temp_dir().join(format!("slp-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let nested = dir.join("Legal cap").join("contracts");
        std::fs::create_dir_all(&nested).unwrap();
        let deck = dir.join("Legal cap").join("deck.pdf");
        let sow = nested.join("SOW.docx");
        std::fs::write(&deck, b"pdf").unwrap();
        std::fs::write(&sow, b"docx").unwrap();
        std::fs::write(nested.join("bundle.zip"), b"zip").unwrap();
        std::fs::write(nested.join(".DS_Store"), b"").unwrap();
        let folder = dir.join("Legal cap");

        // A folder is a drop too, escaped or as its path is copied.
        assert_eq!(dropped_files(&folder.display().to_string().replace(' ', "\\ ")), Some(vec![folder.clone()]));
        assert_eq!(dropped_files(&folder.display().to_string()), Some(vec![folder.clone()]));
        assert_eq!(dropped_files(&sow.display().to_string()), Some(vec![sow.clone()]));

        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.paste(&folder.display().to_string());
        assert_eq!(app.input, "[Doc 1] [Doc 2] ");
        assert_eq!(app.attachments.iter().map(|a| a.path.clone()).collect::<Vec<_>>(), [deck, sow]);
        assert!(app.entries.is_empty());

        // One with nothing to read says so, and attaches nothing.
        let empty = dir.join("empty");
        std::fs::create_dir_all(empty.join("deeper")).unwrap();
        app.paste(&empty.display().to_string());
        assert_eq!(app.attachments.len(), 2);
        assert!(matches!(app.entries.last(), Some(Entry::Error(e)) if e.contains("Can't attach empty: no images or documents")));

        // And one with too many attaches the first of them.
        let many = dir.join("many");
        std::fs::create_dir_all(&many).unwrap();
        for n in 0..FOLDER_FILES + 3 {
            std::fs::write(many.join(format!("note-{:02}.txt", n)), b"text").unwrap();
        }
        app.paste(&many.display().to_string());
        assert_eq!(app.attachments.len(), 2 + FOLDER_FILES);
        assert!(matches!(app.entries.last(), Some(Entry::Error(e)) if e.contains("Attached the first 20 of the 23 files in many")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_path_typed_first_isnt_an_unknown_command() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.input = "/Users/someone/Downloads/Missing what does it say".into();
        app.submit();
        assert!(!app.entries.iter().any(|e| matches!(e, Entry::Error(e) if e.contains("Unknown command"))));
        app.input = "/nosuchcommand".into();
        app.submit();
        assert!(matches!(app.entries.last(), Some(Entry::Error(e)) if e.contains("Unknown command /nosuchcommand")));
    }

    #[test]
    fn shift_enter_starts_a_new_line_for_the_question() {
        let dir = std::env::temp_dir().join(format!("slp-multi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let report = dir.join("report.pdf");
        std::fs::write(&report, b"pdf").unwrap();

        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        let press = |app: &mut App, code, modifiers| app.key(KeyEvent::new(code, modifiers));
        app.paste(&report.display().to_string());
        press(&mut app, KeyCode::Enter, KeyModifiers::SHIFT);
        for c in "what does it conclude?".chars() {
            press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Enter, KeyModifiers::ALT);
        press(&mut app, KeyCode::Char('j'), KeyModifiers::CONTROL);
        assert_eq!(app.input, "[Doc 1] \nwhat does it conclude?\n\n");
        assert_eq!(app.input_rows(80), 4);

        let text = screen(&app, 80, 24);
        let rows: Vec<&str> = text.lines().collect();
        let first = rows.iter().position(|r| r.starts_with("> [Doc 1]")).expect(&text);
        assert!(rows[first + 1].starts_with("  what does it conclude?"), "{}", text);

        // Up moves between the prompt's lines before going through history.
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.cursor, "[Doc 1] \n".chars().count());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn esc_twice_clears_a_pasted_prompt() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.paste("a lot\nof text\npasted by mistake");
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.input, "a lot\nof text\npasted by mistake");
        assert!(screen(&app, 80, 24).contains("[esc] again to clear"));
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.input.is_empty() && app.cursor == 0);
        // Esc, a key, then Esc again doesn't.
        app.paste("kept");
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.input, "kept");
    }

    #[test]
    fn up_goes_through_history_past_the_first_line() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.history = vec!["first".into(), "long\npasted\ntext".into()];
        let press = |app: &mut App, code| app.key(KeyEvent::new(code, KeyModifiers::NONE));
        app.paste("draft\nline two");
        press(&mut app, KeyCode::Up);
        assert_eq!(app.input, "draft\nline two");
        press(&mut app, KeyCode::Up);
        assert_eq!(app.input, "long\npasted\ntext");
        press(&mut app, KeyCode::Up);
        assert_eq!(app.input, "first");
        press(&mut app, KeyCode::Down);
        assert_eq!(app.input, "long\npasted\ntext");
        assert_eq!(app.cursor, app.input.chars().count());
        press(&mut app, KeyCode::Down);
        assert!(app.input.is_empty());
    }

    #[test]
    fn slash_shows_matching_commands() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        for c in "/l".chars() {
            app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        let text = screen(&app, 80, 24);
        assert!(text.contains("› /login"), "{}", text);
        assert!(text.contains("  /logout"), "{}", text);
        // The /models hint (not the card's tip) is filtered out.
        assert!(!text.contains("enable, disable and download models"), "{}", text);
        app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.input, "/logout ");
        assert!(app.command_hints().is_empty());
        app.input = "/mo".into();
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.overlay, Overlay::Models { .. }));
    }

    #[test]
    fn slash_hints_and_runs_the_projects_skills() {
        // Sending a turn spawns it on the runtime.
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        let skills = vec![
            ("morning".to_string(), "the day's brief".to_string()),
            ("Meeting_Notes".to_string(), String::new()),
            ("status".to_string(), "shadowed by /status".to_string()),
        ];
        // A late answer for a project switched away from is dropped.
        app.apply(AppEvent::Skills("p0".into(), skills.clone()));
        assert!(app.skills.is_empty());
        app.apply(AppEvent::Skills("p1".into(), skills));

        app.input = "/m".into();
        let names: Vec<String> = app.command_hints().into_iter().map(|(name, _)| name).collect();
        assert_eq!(names, ["/mcp", "/Meeting_Notes", "/memory", "/models", "/morning"]);
        app.input = "/".into();
        let names: Vec<String> = app.command_hints().into_iter().map(|(name, _)| name).collect();
        assert_eq!(names.last().map(String::as_str), Some("/workspace"));
        assert!(names.windows(2).all(|w| w[0].to_lowercase() <= w[1].to_lowercase()), "{:?}", names);
        assert!(!app.command_hints().iter().any(|(_, what)| what.contains("shadowed")));
        app.input = "/mor".into();
        let text = screen(&app, 80, 24);
        assert!(text.contains("› /morning"), "{}", text);
        assert!(text.contains("the day's brief"), "{}", text);
        assert!(!text.contains("skill:"), "{}", text);
        // A long name widens the column instead of running into its text.
        app.apply(AppEvent::Skills("p1".into(), vec![
            ("weekly-competitor-digest".to_string(), "rivals' news this week".to_string()),
            ("wiki".to_string(), "notes kept as linked pages, compiled from what you add and kept up to date as sources change".to_string()),
        ]));
        app.input = "/w".into();
        let text = screen(&app, 80, 24);
        assert!(text.contains("› /weekly-competitor-digest  rivals' news this week"), "{}", text);
        // The rest wraps under the description column, not cut off.
        assert!(text.contains("  /wiki                      notes kept as linked pages, compiled from what you"), "{}", text);
        let column = |needle: &str| text.lines().find_map(|l| l.find(needle)).unwrap();
        let rest = text.lines().find(|l| l.contains("add and kept up to date as sources change")).unwrap();
        assert_eq!(rest.trim_start().len(), rest.len() - column("notes kept"), "{}", text);
        assert!(!text.lines().any(|l| (l.contains("notes kept") || l.contains("add and kept")) && l.contains('…')), "{}", text);
        app.apply(AppEvent::Skills("p1".into(), vec![
            ("morning".to_string(), "the day's brief".to_string()),
            ("Meeting_Notes".to_string(), String::new()),
            ("status".to_string(), "shadowed by /status".to_string()),
        ]));
        app.input = "/mee".into();
        assert_eq!(app.command_hints(), [("/Meeting_Notes".to_string(), "Meeting_Notes".to_string())]);

        // Sent to the agent as typed, which runs the skill, in any spelling.
        app.input = "/meeting-notes summarize today".into();
        app.submit();
        assert!(matches!(app.entries.last(), Some(Entry::Reply(_))));
        assert!(app.entries.iter().any(|e| matches!(e, Entry::User(t) if t == "/meeting-notes summarize today")));
        app.stop_turn();
        app.input = "/nightly".into();
        app.submit();
        assert!(matches!(app.entries.last(), Some(Entry::Error(e)) if e.contains("Unknown command /nightly")));
    }

    #[test]
    fn memory_bar_colors_each_cell_by_its_pressure() {
        let colors = |percent| memory_bar(percent).into_iter().map(|s| (s.content.to_string(), s.style.fg)).collect::<Vec<_>>();
        let bar = colors(95);
        assert_eq!(bar.iter().map(|(c, _)| c.as_str()).collect::<String>(), "▰▰▰▰▰▰▰▰▰▰");
        assert_eq!(bar[6].1, Some(Color::Green));
        assert_eq!((bar[7].1, bar[8].1), (Some(Color::Yellow), Some(Color::Yellow)));
        assert_eq!(bar[9].1, Some(Color::Red));
        let low = colors(31);
        assert_eq!(low.iter().map(|(c, _)| c.as_str()).collect::<String>(), "▰▰▰▱▱▱▱▱▱▱");
        assert!(low[..3].iter().all(|(_, c)| *c == Some(Color::Green)));
        assert_eq!(colors(0).iter().filter(|(c, _)| c == "▰").count(), 0);
    }

    #[test]
    fn wraps_between_words() {
        assert_eq!(wrap("the day's brief", 40), ["the day's brief"]);
        assert_eq!(wrap("one two three four", 9), ["one two", "three", "four"]);
        assert_eq!(wrap("abcdefghij kl", 4), ["abcd", "efgh", "ij", "kl"]);
        assert_eq!(wrap("", 10), [""]);
    }

    #[test]
    fn mcp_lists_the_servers_and_checks_the_url() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.input = "/mcp".into();
        app.submit();
        let server = |name: &str, state: &str, tools| mcp::Server {
            id: name.into(),
            name: name.into(),
            location: format!("https://{}.example.com/mcp", name),
            state: state.into(),
            tools,
            error: None,
        };
        app.apply(AppEvent::Mcp(Ok(vec![server("linear", "ready", 12), server("notion", "provisioning", 0)])));
        let text = screen(&app, 100, 30);
        assert!(text.contains("› linear"), "{}", text);
        assert!(text.contains("✓ 12 tools"), "{}", text);
        assert!(text.contains("https://linear.example.com/mcp"), "{}", text);
        assert!(text.contains("connecting"), "{}", text);

        // Typing closes the panel and goes to the prompt.
        for c in "/mcp add not-a-url".chars() {
            app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        assert!(matches!(app.overlay, Overlay::None));
        assert_eq!(app.input, "/mcp add not-a-url");
        app.submit();
        assert!(matches!(app.entries.last(), Some(Entry::Error(e)) if e.contains("Not a URL")));
    }

    #[test]
    fn finished_setup_steps_read_as_sentences_without_the_port() {
        let row = |label: &str, detail: &str, downloaded: Option<u64>| StepRow {
            label: label.into(), state: State::Done, detail: detail.into(), bytes: None, downloaded, started: None,
        };
        assert_eq!(step_notice(&row("Start agent", "port 38049", None)), "Started the agent");
        assert_eq!(step_notice(&row("Wait for agent", "port 38049", None)), "The agent is up");
        assert_eq!(step_notice(&row("Embeddings", "417 MB", Some(417 << 20))), "Downloaded embeddings (417 MB)");
        assert_eq!(step_notice(&row("Embeddings", "downloaded", None)), "Embeddings already downloaded");
        assert_eq!(step_notice(&row("Decision model sl-mini", "ready", None)), "Decision model sl-mini ready");
        assert_eq!(step_notice(&row("Default project", "", None)), "Default project is ready");
        assert_eq!(step_notice(&row("Load model", "sl-mini", None)), "Loaded model sl-mini");
        assert_eq!(step_notice(&row("Load model", "", None)), "Loaded the model");
        assert_eq!(step_notice(&row("Skills and connections", "", None)), "Skills and connections are set up");
        assert_eq!(step_notice(&row("Stop agent (pid 42)", "upgrading to 1.0.90", None)), "Stopped the old agent (upgrading to 1.0.90)");
    }

    #[test]
    fn setup_steps_show_in_the_conversation_like_notices() {
        let mut app = app();
        // Before any step, the status line says the agent's being reached.
        assert!(screen(&app, 80, 30).contains("Connecting to the agent… ("));
        for event in [
            StepEvent::Add("Embeddings".into()),
            StepEvent::Add("Decision model".into()),
            StepEvent::Add("Load model".into()),
            StepEvent::Progress(0, 417 << 20, 417 << 20),
            StepEvent::Done(0),
        ] {
            app.apply(AppEvent::Setup(event));
        }
        assert_eq!(app.entries.iter().filter(|e| matches!(e, Entry::Setup)).count(), 1);
        // A finished step stays as a notice with its size; the next one
        // shows below it, and the pending ones after it don't.
        let text = screen(&app, 100, 30);
        assert!(text.contains("■ Downloaded embeddings (417 MB)") && text.contains("■ Decision model") && !text.contains("Load model"), "{}", text);
        assert!(text.find("embeddings") < text.find("Decision model"), "{}", text);
        app.apply(AppEvent::Setup(StepEvent::Name(1, "sl-mini".into())));
        app.apply(AppEvent::Setup(StepEvent::Progress(1, 377 << 20, 769 << 20)));
        let text = screen(&app, 100, 30);
        let row = text.lines().find(|l| l.contains("Decision model")).unwrap_or_else(|| panic!("{}", text));
        // Just the numbers: no bar.
        assert!(row.trim_end().ends_with("■ Decision model sl-mini  49%  377 MB/769 MB (0s)") && !row.contains('█'), "{}", text);
        assert!(!text.contains("Decision model…") && !text.contains("Connecting to the agent"), "{}", text);
        // A step with no download says what it's at.
        app.apply(AppEvent::Setup(StepEvent::Done(1)));
        app.apply(AppEvent::Setup(StepEvent::Note(2, "sl-mini".into())));
        let text = screen(&app, 100, 30);
        assert!(text.contains("■ Downloaded decision model sl-mini (769 MB)") && text.contains("■ Load model  sl-mini (0s)"), "{}", text);
        // A step done twice is noted once.
        app.apply(AppEvent::Setup(StepEvent::Done(1)));
        assert_eq!(app.entries.iter().filter(|e| matches!(e, Entry::Notice(n) if n.contains("decision model"))).count(), 1);
        // Done, the live line goes for the notice; the steps stay.
        app.apply(AppEvent::SetupDone(Ok(())));
        assert!(!app.entries.iter().any(|e| matches!(e, Entry::Setup)));
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Notice(n) if n == "Downloaded embeddings (417 MB)")));
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Notice(n) if n.starts_with("Setup complete in "))));
    }

    #[test]
    fn a_resumed_session_says_where_it_left_off() {
        crate::sessions::write_history(
            "cli-back",
            &[
                ("user", "add a --verbose flag"),
                ("assistant", "Added it."),
                ("user", "now document it"),
                ("assistant", "Documented."),
                ("user", "I ran `ls` in the shell; it exited with 0:\n```\nsrc\n```\n\ncommit it"),
                ("assistant", "Committed as `abc123`."),
            ],
        );
        let mut app = App::new(Client::new(), None, None, Some("cli-back".into()));
        app.open_project(Some(("p-1".into(), "My App".into())));
        let notices: Vec<&str> = app.entries.iter().filter_map(|e| if let Entry::Notice(n) = e { Some(n.as_str()) } else { None }).collect();
        assert!(notices[0].starts_with("Welcome back: resuming your session from just now in My App · 6 messages"), "{:?}", notices);
        assert_eq!(notices[1], "You asked “add a --verbose flag”, then “now document it”, then “commit it”");
        assert!(app.entries.iter().any(|e| matches!(e, Entry::User(u) if u == "commit it")));
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Reply(r) if r.text == "Committed as `abc123`.")));
        // Once: a project opened later isn't greeted again.
        let before = app.entries.len();
        app.open_project(Some(("p-1".into(), "My App".into())));
        assert_eq!(app.entries.len(), before);
    }

    #[test]
    fn a_fresh_session_points_back_to_the_last_one() {
        crate::sessions::write_history("cli-last", &[("user", "fix the login bug"), ("assistant", "Fixed.")]);
        crate::sessions::remember("cli-last", "p-2").unwrap();
        let mut app = app();
        app.open_project(Some(("p-2".into(), "Web".into())));
        assert!(
            app.entries.iter().any(|e| matches!(e, Entry::Notice(n) if n == "Last time here (just now, 2 messages): “fix the login bug”")),
            "{}",
            app.entries.len()
        );
    }

    #[test]
    fn asked_lines_keep_the_first_and_the_latest() {
        let p = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(asked_line(&[]), None);
        assert_eq!(asked_line(&p(&["a"])).unwrap(), "You asked “a”");
        assert_eq!(asked_line(&p(&["a", "b", "c", "d", "e"])).unwrap(), "You asked “a”, then 2 more, then “d”, then “e”");
        assert_eq!(quoted(&"word ".repeat(30)).chars().count(), 62);
    }

    #[test]
    fn an_everyday_start_leaves_the_conversation_to_the_card() {
        let mut app = app();
        for event in [
            StepEvent::Add("Start agent".into()),
            StepEvent::Add("Load model".into()),
            StepEvent::Done(0),
            StepEvent::Note(1, "sl-mini".into()),
        ] {
            app.apply(AppEvent::Setup(event));
        }
        // The step it's at shows while it runs.
        assert!(screen(&app, 100, 30).contains("■ Load model  sl-mini"));
        app.apply(AppEvent::Setup(StepEvent::Done(1)));
        app.apply(AppEvent::SetupDone(Ok(())));
        assert!(!app.entries.iter().any(|e| matches!(e, Entry::Setup | Entry::Notice(_))), "{:?}", app.entries.len());
        let text = screen(&app, 100, 30);
        assert!(!text.contains("Started the agent") && !text.contains("Setup complete"), "{}", text);
    }

    #[test]
    fn prose_keeps_to_the_slots_every_theme_sets() {
        let lines = prose_lines("# Title\n\n## Part\n\n### Step\n\n#### Note\n\n- a `call()` here\n- [a link](https://example.com)\n\n> quoted", 60);
        let colors: Vec<Color> = lines.iter().flat_map(|l| &l.spans).flat_map(|s| [s.style.fg, s.style.bg]).flatten().collect();
        // Black, white and the grays and bright slots vary most between
        // themes: Solarized makes them grays, its bright black the
        // background itself, and a light theme's white vanishes.
        let shaky = |c: &Color| {
            matches!(
                c,
                Color::Black | Color::White | Color::Gray | Color::DarkGray | Color::Rgb(..) | Color::Indexed(_)
                    | Color::LightRed | Color::LightGreen | Color::LightYellow | Color::LightBlue | Color::LightMagenta | Color::LightCyan
            )
        };
        assert!(!colors.iter().any(shaky), "{:?}", colors);
        let call = lines.iter().flat_map(|l| &l.spans).find(|s| s.content.contains("call()")).expect("inline code");
        assert_eq!((call.style.fg, call.style.bg), (Some(Color::Cyan), None), "{:?}", call);
    }

    #[test]
    fn code_takes_the_terminals_colors() {
        let lines = code_lines("```rust\n// note\nfn main() { let x = \"hi\"; 42 }\n```", 60);
        let colors: Vec<Color> = lines.iter().flat_map(|l| &l.spans).flat_map(|s| [s.style.fg, s.style.bg]).flatten().collect();
        assert!(!colors.iter().any(|c| matches!(c, Color::Rgb(..))), "{:?}", colors);
        let dim = lines.iter().flat_map(|l| &l.spans).find(|s| s.content.contains("note")).expect("the comment");
        assert!(dim.style.add_modifier.contains(Modifier::DIM) && dim.style.fg == Some(Color::Reset), "the comment is dim text: {:?}", dim);
        assert!(!colors.contains(&Color::DarkGray), "no gray slot, which can be the background: {:?}", colors);
        assert!(colors.iter().any(|c| *c != Color::Reset), "it's highlighted: {:?}", colors);
        assert_eq!(slot(Color::Rgb(0xbf, 0x61, 0x6a)), Color::Red);
        assert_eq!(slot(Color::Rgb(0x8f, 0xa1, 0xb3)), Color::Blue);
        assert_eq!(slot(Color::Rgb(0xc0, 0xc5, 0xce)), Color::Reset);
        assert_eq!(slot(Color::Rgb(40, 200, 60)), Color::Green);
    }

    #[test]
    fn code_blocks_are_drawn_as_blocks() {
        let reply = Reply {
            text: "Go:\n\n```go\nfunc main() {\n\tfmt.Println(\"a long line that wraps\")\n}\n```\n\nThen `run`.".into(),
            ..Default::default()
        };
        let lines = reply.body(20);
        let rows: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        let width = |row: &str| unicode_width::UnicodeWidthStr::width(row);
        assert_eq!(rows[0], "Go:");
        assert_eq!(rows[1], "");
        // Tabs expanded, rows cut at the width less the margins, each
        // behind a dim bar.
        assert_eq!(rows[2], "┃ func main() {");
        assert_eq!(rows[3], "┃     fmt.Println(");
        assert_eq!(rows[4], "┃ \"a long line tha");
        assert_eq!(rows[5], "┃ t wraps\")");
        assert_eq!(rows[6], "┃ }");
        // A blank row closes the block.
        assert_eq!(rows[7], "");
        assert!(rows[2..7].iter().all(|row| width(row) <= 18), "{:?}", rows);
        assert!(lines[2..7].iter().all(|l| l.spans[0].style == dim()), "{:?}", lines);
        assert!(lines[2..7].iter().all(|l| l.spans.iter().all(|s| !matches!(s.style.bg, Some(c) if c != Color::Reset))), "{:?}", lines);
        assert_eq!(rows[8], "");
        assert_eq!(rows[9], "Then run.");
        // A block still open while the reply streams is code to its end.
        assert_eq!(segments("a\n```\nb\n"), [(false, "a".to_string(), 0), (true, "```\nb".to_string(), 1)]);
        assert_eq!(
            segments("```\nb\n```\n```\nc\n```\nd"),
            [(true, "```\nb\n```".to_string(), 0), (true, "```\nc\n```".to_string(), 3), (false, "d".to_string(), 6)]
        );
    }

    #[test]
    fn a_file_streaming_in_is_laid_out_again_once_a_line_is_done() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.rs"), "fn main() {\n    old();\n}\n").unwrap();
        let mut reply = Reply { root: Some(dir.path().to_path_buf()), ..Default::default() };
        let shown = |reply: &Reply| reply.body(40).iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n");
        // While the reply comes in, the file is named, with its line count.
        reply.text = "Here:\n\n`main.rs`\n```rust\nfn main() {\n    ne".into();
        assert!(shown(&reply).contains("● main.rs · 2 lines"), "{}", shown(&reply));
        // More of the same line: it isn't laid out again.
        reply.text.push_str("w();");
        reply.rendered_at.set(None);
        assert!(shown(&reply).contains("· 2 lines"));
        // Another line done, it is.
        reply.text.push_str("\n}\n");
        reply.rendered_at.set(None);
        assert!(shown(&reply).contains("· 3 lines"), "{}", shown(&reply));
        // Its code isn't drawn while it comes, and it isn't a change yet.
        assert!(!shown(&reply).contains("new();"), "{}", shown(&reply));
        assert!(!shown(&reply).contains("← main.rs"), "{}", shown(&reply));
        // The reply in, its change shows.
        reply.text.push_str("```\n");
        reply.stats = Some(TurnStats::default());
        assert!(shown(&reply).contains("← main.rs"), "{}", shown(&reply));
        // The prose before it is kept as it was laid out.
        assert_eq!(reply.pieces.borrow()[0].key, "Here:\n\n`main.rs`");
    }

    #[test]
    fn a_reply_making_files_shows_each_as_its_change_once_its_in() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.rs"), "fn main() {\n    old();\n}\n").unwrap();
        let mut reply = Reply { root: Some(dir.path().to_path_buf()), ..Default::default() };
        // Streaming, a file still coming shows its code, heredocs too, with the
        // commands around them.
        reply.text = "Here:\n\n```sh\ncat > main.rs <<'EOF'\nfn main() {\n    new();\n}\nEOF\ngit add -A\ncat > lib.rs <<'EOF'\npub".into();
        let rows: Vec<String> = reply.body(40).iter().map(|l| l.to_string().trim_end().to_string()).collect();
        // A file done shows its change while the next is still coming.
        assert!(rows.contains(&"← main.rs  +1 −1".to_string()), "{:?}", rows);
        assert!(rows.contains(&"● lib.rs · 1 line".to_string()), "{:?}", rows);
        assert!(rows.iter().any(|r| r.contains("git add -A")), "{:?}", rows);
        // In, each heredoc is its change.
        reply.text.push_str(" fn l() {}\nEOF\n```\n");
        reply.stats = Some(TurnStats::default());
        let rows: Vec<String> = reply.body(40).iter().map(|l| l.to_string().trim_end().to_string()).collect();
        assert!(rows.contains(&"← main.rs  +1 −1".to_string()), "{:?}", rows);
        assert!(rows.contains(&"# lib.rs  +1".to_string()), "{:?}", rows);
        assert!(rows.iter().any(|r| r.contains("git add -A")), "{:?}", rows);
        // Cut short with its block still open, the old file's end isn't
        // gone yet.
        let mut reply = Reply { root: Some(dir.path().to_path_buf()), ended: Some("stopped".into()), ..Default::default() };
        reply.text = "Here:\n\n`main.rs`\n```rust\nfn main() {\n    new();".into();
        let rows: Vec<String> = reply.body(40).iter().map(|l| l.to_string().trim_end().to_string()).collect();
        let at = |rows: &[String]| rows.iter().position(|r| r == "← main.rs  +1 −1").unwrap_or_else(|| panic!("{:?}", rows));
        let h = at(&rows);
        // Each line numbered once: where it is in the new file, or in the
        // old for one taken out. The first hunk needs no header.
        assert_eq!(rows[h + 1..h + 4], ["┃  1  fn main() {", "┃  2 -    old();", "┃  2 +    new();"]);
        assert!(!rows.iter().any(|r| r.contains("-}")), "{:?}", rows);
        // Closed: the whole change. A new file is all additions.
        reply.ended = None;
        reply.stats = Some(TurnStats::default());
        reply.text = "Here:\n\n`main.rs`\n```rust\nfn main() {\n    new();\n}\n```\n\n`lib.rs`\n```rust\npub fn l() {}\n```\n".into();
        reply.rendered_at.set(None);
        let rows: Vec<String> = reply.body(40).iter().map(|l| l.to_string().trim_end().to_string()).collect();
        let h = at(&rows);
        assert_eq!(rows[h + 1..h + 5], ["┃  1  fn main() {", "┃  2 -    old();", "┃  2 +    new();", "┃  3  }"]);
        assert!(rows.contains(&"# lib.rs  +1".to_string()), "{:?}", rows);
        assert!(rows.contains(&"┃  1 +pub fn l() {}".to_string()), "{:?}", rows);
        // Written since, the change still reads against the file as it was.
        std::fs::write(dir.path().join("main.rs"), "fn main() {\n    new();\n}\n").unwrap();
        reply.text.push(' ');
        reply.rendered_at.set(None);
        let rows: Vec<String> = reply.body(40).iter().map(|l| l.to_string().trim_end().to_string()).collect();
        at(&rows);
        // A reply holding much less than the file isn't all of it: shown
        // as it is, not as the rest of the file taken out.
        let long: String = (1..=30).map(|i| format!("line {}\n", i)).collect();
        std::fs::write(dir.path().join("big.rs"), &long).unwrap();
        reply.text = "`big.rs`\n```rust\nline 1\nline 2\n```\n".into();
        reply.rendered_at.set(None);
        let rows: Vec<String> = reply.body(40).iter().map(|l| l.to_string().trim_end().to_string()).collect();
        assert!(rows.contains(&"← big.rs · less than the file, so not written over it".to_string()), "{:?}", rows);
        assert!(rows.contains(&"┃ line 1".to_string()) && !rows.iter().any(|r| r.contains("-line")), "{:?}", rows);
        // Shown the file whole, the agent's shorter one is all of it.
        reply.whole = vec!["big.rs".into()];
        reply.text.push_str("\nDone.");
        reply.rendered_at.set(None);
        let rows: Vec<String> = reply.body(40).iter().map(|l| l.to_string().trim_end().to_string()).collect();
        assert!(rows.contains(&"← big.rs  +0 −28".to_string()), "{:?}", rows);
        // Without a folder, a reply's code shows as it is.
        let plain = Reply { text: "`main.rs`\n```rust\nfn main() {}\n```".into(), ..Default::default() };
        let rows: Vec<String> = plain.body(40).iter().map(|l| l.to_string().trim_end().to_string()).collect();
        assert!(rows.contains(&"┃ fn main() {}".to_string()), "{:?}", rows);
    }

    #[test]
    fn shell_output_loses_its_escape_codes_and_keeps_its_columns() {
        assert_eq!(strip_ansi("\x1b[32mok\x1b[0m done"), "ok done");
        assert_eq!(strip_ansi("\x1b]0;title\x07x\x1b]2;t\x1b\\y"), "xy");
        assert_eq!(strip_ansi("50%\r100%\ndone\r\n"), "100%\ndone\n");
        assert_eq!(expand_tabs("a\tbc\td", 4), "a   bc  d");
        assert_eq!(expand_tabs("名\tx", 8), "名      x");
    }

    #[test]
    fn br_breaks_a_reply_line() {
        let reply = Reply { text: "one<br>two<br>\nthree<br>\n- four".into(), ..Default::default() };
        let rows: Vec<String> = reply.body(40).iter().map(|l| l.to_string()).collect();
        assert_eq!(rows, ["one", "two", "three", "", "- four"]);
    }

    #[test]
    fn links_in_tables_keep_the_borders_straight() {
        let reply = Reply {
            text: "| Name | Link |\n|---|---|\n\
                   | Crates | https://crates.io/ |\n\
                   | Docs | [https://doc.rust-lang.org/](https://doc.rust-lang.org/)<br>Language docs |\n\
                   | Guide | see [the guide](https://example.com/a/long/guide/path) here |"
                .into(),
            ..Default::default()
        };
        let lines = reply.body(40);
        let rows: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        let text = rows.join("\n");
        let width = |row: &String| unicode_width::UnicodeWidthStr::width(row.as_str());
        assert!(rows.iter().all(|row| width(row) == width(&rows[0])), "{}", text);
        assert!(!text.contains("<br>") && !text.contains("(https://crates.io") && !text.contains("(https://doc."), "{}", text);
        assert!(text.contains("│ Language docs"), "{}", text);
        let links = |wanted: &str| -> Vec<Option<String>> {
            let spans = lines.iter().flat_map(|l| &l.spans).filter(|s| s.content.contains(wanted));
            spans.map(|s| crate::links::id(s.style).and_then(crate::links::url)).collect()
        };
        assert_eq!(links("crates.io"), [Some("https://crates.io/".to_string())]);
        assert_eq!(links("doc.rust-lang"), [Some("https://doc.rust-lang.org/".to_string())]);
        // The guide's address wraps over two rows, and opens from both.
        let guide = Some("https://example.com/a/long/guide/path".to_string());
        assert_eq!(links("the guide"), vec![guide.clone()]);
        assert_eq!(links("(https://example.com"), vec![guide.clone()]);
        assert_eq!(links("/guide/path)"), [guide]);
        assert_eq!(links(" here"), [None]);
        let padding = lines.iter().flat_map(|l| &l.spans).filter(|s| s.content.trim().is_empty());
        assert!(padding.into_iter().all(|s| crate::links::id(s.style).is_none()), "padding is no link");
    }

    #[test]
    fn reply_links_and_bare_addresses_open_but_code_does_not() {
        let reply = Reply {
            text: "Read [the docs](https://smartloop.ai/docs), https://a.io/x_y_z*1 and `https://not.a/link`.\n\n\
                   ```\nhttps://nor.this\n```\n\n[notes](notes.md) and [top](#top), <https://auto.link>."
                .into(),
            ..Default::default()
        };
        let lines = reply.body(200);
        let spans: Vec<&Span> = lines.iter().flat_map(|l| &l.spans).collect();
        let span = |wanted: &str| *spans.iter().find(|s| s.content.contains(wanted)).unwrap_or_else(|| panic!("{wanted}: {lines:?}"));
        let link = |wanted: &str| crate::links::id(span(wanted).style).and_then(crate::links::url);
        let text: String = lines.iter().map(|l| l.to_string() + "\n").collect();

        assert_eq!(link("the docs").as_deref(), Some("https://smartloop.ai/docs"));
        assert_eq!(link("https://smartloop.ai/docs").as_deref(), Some("https://smartloop.ai/docs"));
        assert_eq!(span("https://a.io").content, "https://a.io/x_y_z*1");
        assert_eq!(link("https://a.io").as_deref(), Some("https://a.io/x_y_z*1"));
        assert_eq!(link("https://auto.link").as_deref(), Some("https://auto.link"));
        assert_eq!(link("not.a"), None);
        assert_eq!(link("nor.this"), None);
        assert_eq!(link("notes"), None);
        assert_eq!(link("top"), None);
        assert!(text.contains("https://a.io/x_y_z*1 and") && !text.contains("<https://auto.link>"), "{}", text);
        assert!(text.contains("notes (notes.md)") && text.contains("top,"), "{}", text);
        assert!(!text.contains("(https://a.io") && !text.contains("(https://auto.link"), "{}", text);
        assert!(spans.iter().all(|s| s.style.underline_color != Some(Color::Indexed(0))), "{:?}", lines);
    }

    #[test]
    fn replies_render_as_markdown() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.entries.push(Entry::Reply(Reply {
            text: "## Plan\n\n- **one** step\n- `two`\n\n```rust\nfn main() {}\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |".into(),
            ..Default::default()
        }));
        let text = screen(&app, 40, 30);
        let rows: Vec<&str> = text.lines().collect();
        let top = rows.iter().position(|r| r.starts_with("■ Plan")).expect(&text);
        assert_eq!(
            &rows[top..top + 15],
            [
                "■ Plan",
                "",
                "  - one step",
                "  - two",
                "",
                "  ┃ fn main() {}",
                "",
                "",
                "  ┌───┬───┐",
                "  │ a │ b │",
                "  ├───┼───┤",
                "  │ 1 │ 2 │",
                "  ├───┼───┤",
                "  │ 3 │ 4 │",
                "  └───┴───┘",
            ],
            "{}",
            text
        );
        assert!(!text.contains("**") && !text.contains("```") && !text.contains('#'), "{}", text);
    }

    #[test]
    fn conversation_logs_steps_and_status_sits_above_the_prompt() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.entries.push(Entry::User("what is in my docs?".into()));
        app.entries.push(Entry::Reply(Reply {
            warnings: Vec::new(),
            model: Some("sl-mini".into()),
            text: "Your documents cover the roadmap.".into(),
            citations: vec!["roadmap.pdf".into()],
            stats: Some(TurnStats { tokens: 12, elapsed: Duration::from_secs(2), cut_off: false }),
            ended: None,
            ..Default::default()
        }));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        app.turn = Some(Turn {
            started: Instant::now(),
            task: runtime.spawn(async {}),
            entry: 1,
            tokens: 40,
            activity: Some("Reading roadmap.pdf".into()),
            files_dir: None,
            whole: Vec::new(),
            calls: Vec::new(),
        });
        let text = screen(&app, 80, 24);
        let rows: Vec<&str> = text.lines().collect();
        assert!(text.contains("> what is in my docs?"), "{}", text);
        assert!(text.contains("■ Your documents cover the roadmap."), "{}", text);
        assert!(text.contains("[1] roadmap.pdf"), "{}", text);
        assert!(text.contains("⎿  sl-mini · 12 tokens · 6.0 tok/s · 2s"), "{}", text);
        // The status line sits right above the prompt box.
        let status = rows.iter().position(|r| r.contains("Reading roadmap.pdf…")).expect(&text);
        assert!(rows[status].ends_with("(0s · 40 tokens)"), "{}", text);
        assert!(rows[status + 1].starts_with("────"), "{}", text);
        assert!(rows[status + 2].starts_with('>'), "{}", text);
        assert!(rows[23].contains("[enter] queue  [esc] interrupt  [tab] auto-approve off  [?] shortcuts"), "{}", text);
    }

    #[test]
    fn asked_commands_show_in_a_box_counted_when_more_than_one() {
        let text = |commands: &[&str], width: u16| {
            let mut lines = Vec::new();
            let commands: Vec<String> = commands.iter().map(|c| c.to_string()).collect();
            ask_lines(&commands, width, &mut lines);
            lines.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>()).collect::<Vec<_>>()
        };
        // Comments left out.
        let rows = text(&["# Build it\ncargo build \\\n  --release", "git push"], 40);
        assert_eq!(rows[0], format!("╭─ Shell · 2 commands {}╮", "─".repeat(17)));
        assert_eq!(rows[1..], [
            "│ $ cargo build \\                      │",
            "│     --release                        │",
            "│ $ git push                           │",
            "╰──────────────────────────────────────╯",
        ]);
        // One isn't counted; a long command, and a placeholder's warning,
        // wrap inside the box.
        let rows = text(&["echo 0123456789012345678901234567890123456789 <your-name>"], 40);
        assert!(rows[0].starts_with("╭─ Shell ──"), "{:?}", rows);
        assert!(rows.iter().all(|r| r.chars().count() == 40), "{:?}", rows);
        assert!(rows[1].starts_with("│ $ echo 0123") && rows[2].starts_with("│   "), "{:?}", rows);
        assert!(rows.iter().any(|r| r.contains("■ won't run as it is")), "{:?}", rows);
        // An emoji takes two columns, and the border stays in line.
        let rows = text(&["echo '👋 hello'"], 40);
        assert!(rows.iter().all(|r| unicode_width::UnicodeWidthStr::width(r.as_str()) == 40), "{:?}", rows);
    }

    #[test]
    fn the_prompt_asks_to_run_the_commands_naming_the_folder_only_when_its_another() {
        let blocks = |b: &[&str]| b.iter().map(|c| c.to_string()).collect::<Vec<_>>();
        let here = std::env::current_dir().unwrap();
        assert_eq!(run_question(&here, &blocks(&["git push"]), 60), "Run this command?");
        assert_eq!(run_question(&here, &blocks(&["cargo build\ncargo test", "git push"]), 60), "Run these 3 commands?");
        let there = std::path::Path::new("/srv/app");
        assert_eq!(run_question(there, &blocks(&["git push"]), 60), "Run this command in /srv/app?");
        let deep = std::path::Path::new("/srv/clients/acme/services/billing/api");
        assert_eq!(run_question(deep, &blocks(&["git push"]), 40), "Run this command in /…/billing/api?");
    }

    #[test]
    fn a_notice_says_commands_on_one_line_as_the_shell_reads_them() {
        let commands = ["# Build it\ncargo build --release \\\n  && cargo run".to_string(), "git push".to_string()];
        assert_eq!(one_line(&commands), "cargo build --release && cargo run; git push");
        assert_eq!(one_line(&["git add -A\ngit commit -m \"wip\"".to_string()]), "git add -A; git commit -m \"wip\"");
    }

    #[test]
    fn a_long_path_is_shortened_from_the_middle() {
        assert_eq!(fit_path("~/src/app", 20), "~/src/app");
    }

    #[test]
    fn a_bare_cd_moves_docent_and_anything_more_runs_in_a_shell() {
        let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
        assert_eq!(cd_target("cd"), Some(home.clone()));
        assert_eq!(cd_target("cd ~/src"), Some(home.join("src")));
        assert_eq!(cd_target("cd ../app"), Some("../app".into()));
        assert_eq!(cd_target("cd 'my app'"), Some("my app".into()));
        assert_eq!(cd_target("cd app && make"), None);
        assert_eq!(cd_target("cd a b"), None);
        assert_eq!(cd_target("cdk deploy"), None);
        assert_eq!(cd_target("cd $HOME"), None);
        assert_eq!(fit_path("~/src/.worktrees/docent/test_docent", 24), "~/…/docent/test_docent");
        assert_eq!(fit_path("/var/folders/x/T/tmp1", 10), "/…/T/tmp1");
        assert_eq!(fit_path("~/a/very_long_folder_name", 8), "very_lo…");
    }

    #[test]
    fn commands_are_counted_without_comments_or_continued_lines() {
        let blocks = |b: &[&str]| b.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(count_commands(&blocks(&["# Build it\ncargo build\n\n# Run it\ncargo run"])), "2 commands");
        assert_eq!(count_commands(&blocks(&["#!/bin/sh\ncargo build \\\n  --release", "git push"])), "2 commands");
        assert_eq!(count_commands(&blocks(&["cargo build  # debug"])), "1 command");
    }

    #[test]
    fn answering_a_command_question_keeps_the_conversation_scrollable() {
        let mut app = app();
        app.phase = Phase::Ready;
        for i in 0..30 {
            app.entries.push(Entry::Notice(format!("line {i}")));
        }
        let commands: Vec<String> = (0..12).map(|i| format!("echo step {i}")).collect();
        app.entries.push(Entry::Ask(std::path::PathBuf::from("."), commands.clone()));
        app.ask = Some((std::path::PathBuf::from("."), commands));
        screen(&app, 80, 24);
        // Skipped: the question goes, a one-line notice takes its place.
        app.answer_ask(false, false);
        screen(&app, 80, 24);
        let limit = app.scroll_limit.get();
        // Measured afresh, the conversation is just as long.
        app.heights.borrow_mut().clear();
        screen(&app, 80, 24);
        assert_eq!(app.scroll_limit.get(), limit);
        // And scrolling up shows what's above.
        app.scroll(i32::MAX / 2);
        // At the top: the start card, all of it, nearly fills the screen.
        let top = screen(&app, 80, 24);
        assert!(top.contains('╭') && top.contains("▀█████▀"), "{}", top);
    }

    #[test]
    fn prompts_sent_during_a_turn_queue_and_esc_lets_the_next_in() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _inside = runtime.enter();
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "notes".into()));
        app.input = "first".into();
        app.submit();
        assert!(app.turn.is_some());

        // While it replies, the next prompts wait, shown over the prompt.
        for prompt in ["second", "third", "fourth"] {
            app.input = prompt.into();
            app.submit();
        }
        assert!(app.input.is_empty());
        let queued: Vec<&str> = app.queued.iter().map(|q| q.input.as_str()).collect();
        assert_eq!(queued, ["second", "third", "fourth"]);
        let text = screen(&app, 100, 24);
        assert!(text.contains("[queued] second") && text.contains("[queued] third"), "{}", text);
        assert!(text.contains("[esc] interrupt") && text.contains("[↑] unqueue"), "{}", text);

        // Up on the empty prompt takes back the last one, to edit.
        app.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.input, "fourth");
        assert_eq!(app.queued.len(), 2);
        app.input.clear();
        app.cursor = 0;

        // Esc interrupts the reply even with prompts queued, and the next
        // one goes at once, as its own turn.
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.turn.is_none());
        app.send_queued();
        assert!(app.turn.is_some());
        assert_eq!(app.queued.len(), 1);
        assert!(screen(&app, 80, 24).contains("> second"));
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.send_queued();
        assert!(app.queued.is_empty() && app.turn.is_some());
        assert!(screen(&app, 80, 24).contains("> third"));
    }

    #[test]
    fn a_queued_prompt_goes_once_the_task_before_it_has_finished() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _inside = runtime.enter();
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "notes".into()));
        let done = |app: &mut App, tokens: u64| {
            app.apply(AppEvent::TurnDone(Ok(TurnStats { tokens, elapsed: Duration::from_secs(1), cut_off: false })));
        };
        // As the event loop goes round: the task settles, then the queue.
        let round = |app: &mut App| {
            app.settle();
            app.send_queued();
        };
        let at = |app: &App, wanted: &dyn Fn(&Entry) -> bool| app.entries.iter().position(|e| wanted(e)).unwrap();
        let user = |text: &'static str| move |e: &Entry| matches!(e, Entry::User(t) if t == text);
        let finished = |app: &App| app.entries.iter().filter(|e| matches!(e, Entry::Finished(..))).count();
        app.input = "first".into();
        app.submit();
        app.input = "second".into();
        app.submit();
        assert_eq!(app.queued.len(), 1);

        // An answer ends on its line before the next prompt goes.
        done(&mut app, 3);
        round(&mut app);
        assert!(app.queued.is_empty() && app.turn.is_some(), "the next prompt went");
        let line = at(&app, &|e| matches!(e, Entry::Finished(_, 3)));
        assert!(line < at(&app, &user("second")));
        assert_eq!(app.task_tokens, 0, "the next prompt counts from nothing");

        // One that changed files ends on the summary the model gave as it
        // ran; the next prompt doesn't wait for one, and goes under it.
        app.task.as_mut().unwrap().file("notes.md", false, 1, 0);
        app.chat_event(ChatEvent::Summary("Updated notes.md.".into()));
        app.input = "third".into();
        app.submit();
        done(&mut app, 4);
        round(&mut app);
        assert!(app.queued.is_empty() && app.turn.is_some(), "the next prompt went at once");
        assert!(app.entries.iter().any(|e| matches!(e, Entry::Summary(s) if s == "Updated notes.md.")));
        let summary = at(&app, &|e| matches!(e, Entry::Summary(_)));
        let line = at(&app, &|e| matches!(e, Entry::Finished(_, 4)));
        assert!(summary < line && line < at(&app, &user("third")), "summary, line, then the next prompt");

        // Interrupted with a prompt queued, it never finished: no line, and
        // the next counts afresh.
        app.input = "fourth".into();
        app.submit();
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        round(&mut app);
        assert!(app.queued.is_empty() && app.turn.is_some());
        assert_eq!(finished(&app), 2);
        assert_eq!(app.task_tokens, 0);
        done(&mut app, 5);
        round(&mut app);
        assert!(matches!(app.entries.last(), Some(Entry::Finished(_, 5))));
    }

    #[test]
    fn a_queued_prompt_waits_for_the_question_about_the_reply() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _inside = runtime.enter();
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "notes".into()));
        app.ask = Some((std::path::PathBuf::from("."), vec!["ls".into()]));
        app.input = "next".into();
        app.submit();
        app.send_queued();
        assert_eq!(app.queued.len(), 1);
        assert!(app.turn.is_none());
        app.ask = None;
        app.send_queued();
        assert!(app.queued.is_empty() && app.turn.is_some());
    }
    #[test]
    fn a_file_still_coming_shows_only_its_name_and_line_count() {
        let dir = tempfile::tempdir().unwrap();
        let mut reply = Reply { root: Some(dir.path().to_path_buf()), ..Default::default() };
        reply.text = "It's in `src/render.js`.\n```sh\ncat > src/render.js <<'EOF'\nconst A = 1;\nconst B = 2;\nconst C = 3;\n".into();
        let rows: Vec<String> = reply.body(60).iter().map(|l| l.to_string()).collect();
        assert!(rows.iter().any(|r| r.contains("● src/render.js · 3 lines")), "{:?}", rows);
        assert!(!rows.iter().any(|r| r.contains("const B")), "its code isn't drawn while it streams: {:?}", rows);
    }


    #[test]
    #[ignore]
    fn a_long_reply_streams_without_stalling() {
        let dir = tempfile::tempdir().unwrap();
        let body: String = (0..430).map(|i| format!("  <div class=\"row-{i}\">some markup {i} with text</div>\n")).collect();
        let reply = format!("Making it bold.\n\n```sh\ncat > index.html <<'EOF'\n{body}EOF\n```\n\n```sh\ncat > render.js <<'EOF'\n{body}EOF\n```\n");
        let chunks: Vec<String> = reply.chars().collect::<Vec<_>>().chunks(3).map(|c| c.iter().collect()).collect();

        // As it was: the whole reply parsed on every line, and scanned for
        // markup on every chunk.
        let started = Instant::now();
        let mut text = String::new();
        for chunk in &chunks {
            text.push_str(chunk);
            if chunk.contains('\n') {
                let _ = files::blocks(&text);
            }
        }
        let old = started.elapsed();

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let mut app = app();
        app.phase = Phase::Ready;
        app.entries.push(Entry::Reply(Reply { root: Some(dir.path().to_path_buf()), ..Default::default() }));
        app.turn = Some(Turn {
            started: Instant::now(),
            task: runtime.spawn(async {}),
            entry: app.entries.len() - 1,
            tokens: 0,
            activity: None,
            files_dir: Some(dir.path().to_path_buf()),
            whole: Vec::new(),
            calls: Vec::new(),
        });
        let started = Instant::now();
        for chunk in &chunks {
            app.apply(AppEvent::Chat(ChatEvent::Content(chunk.clone())));
        }
        let new = started.elapsed();
        println!("{} chars in {} chunks: before {:?}, now {:?}", reply.len(), chunks.len(), old, new);
        // Still written as each block ends.
        assert_eq!(std::fs::read_to_string(dir.path().join("index.html")).unwrap(), body);
        assert_eq!(std::fs::read_to_string(dir.path().join("render.js")).unwrap(), body);
    }

    #[test]
    fn an_idle_screen_lays_a_reply_out_once() {
        let dir = tempfile::tempdir().unwrap();
        let file: String = (0..430).map(|i| format!("  <div class=\"row-{i}\">markup {i}</div>\n")).collect();
        std::fs::write(dir.path().join("index.html"), &file).unwrap();
        let mut edits = String::new();
        for i in (0..400).step_by(20) {
            edits.push_str(&format!("<<<<<<< SEARCH\n  <div class=\"row-{i}\">markup {i}</div>\n=======\n  <div class=\"row-{i} bold\">markup {i}</div>\n>>>>>>> REPLACE\n"));
        }
        let text = format!("Bolder rows.\n\n```edit index.html\n{edits}```\n\nDone.\n");
        let mut app = app();
        app.phase = Phase::Ready;
        app.entries.push(Entry::User("make it bold".into()));
        let stats = TurnStats { tokens: 10, elapsed: Duration::from_secs(1), cut_off: false };
        app.entries.push(Entry::Reply(Reply { text, root: Some(dir.path().to_path_buf()), stats: Some(stats), ..Default::default() }));
        let _ = screen(&app, 120, 40);
        // Drawn again with nothing new, it isn't laid out again.
        let Some(Entry::Reply(reply)) = app.entries.last() else { panic!() };
        let at = reply.rendered_at.get();
        let _ = screen(&app, 120, 40);
        assert_eq!(reply.rendered_at.get(), at, "laid out again on an idle frame");
    }
}
