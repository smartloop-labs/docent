use std::io::IsTerminal;
use std::process::exit;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use prettytable::{Attr, Cell, Row, Table, color};
use reqwest::blocking::{Client, Response, multipart};

use progress::Steps;

mod agent;
mod apidocs;
mod askpass;
mod chat;
mod docent;
mod files;
mod framework;
mod herdr;
mod links;
mod lookup;
mod lsp;
mod mcp;
mod media;
mod prerun;
mod progress;
mod remote;
mod sessions;
mod skills;
mod summary;
mod telemetry;
mod tui;
mod update;
mod usage;

/// The Docent wordmark: `--help` and the setup checklist (the welcome card
/// shows the lantern alone).
/// `install.sh` prints its own copy.
pub const BANNER: [&str; 3] = [
    "█▀▀▀▄ ▄▀▀▀▄ ▄▀▀▀▀ █▀▀▀▀ █▄  █ ▀▀█▀▀",
    "█   █ █   █ █     █▀▀▀  █ ▀▄█   █",
    "▀▀▀▀   ▀▀▀   ▀▀▀▀ ▀▀▀▀▀ ▀   ▀   ▀",
];

/// A terminal palette slot: 0-15 the theme's own, 16-255 the 256-color
/// palette.
pub type Slot = u8;

/// Pink, the 256-color slot nearest the brand pink: the lantern and the
/// wordmark.
pub const PINK: Slot = 205;
/// The lantern's fire: the 256-color slot nearest the website's yellow, so
/// no theme draws it grey.
pub const FIRE: Slot = 220;

/// Docent's mark, as the website draws it (docs.smartloop.ai, DocentMark):
/// a lit lantern in pixels, `#` frame and `o` fire. Drawn here without the
/// website's tile, on the terminal's own background (see [`logo`]).
const LANTERN: [&str; 9] = [
    "...###...",
    "...#.#...",
    ".#######.",
    "..#####..",
    "..#o#o#..",
    "..#o#o#..",
    "..#o#o#..",
    "..#####..",
    ".#######.",
];

/// One cell of the logo: its glyph and colors (`None`: the terminal's).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LogoCell {
    pub ch: char,
    pub fg: Option<Slot>,
    pub bg: Option<Slot>,
}

/// The logo: the website's lantern, two pixels to a cell, and the
/// wordmark beside it, centered on it, both in pink. The lantern's empty
/// side columns are left off.
pub fn logo() -> Vec<Vec<LogoCell>> {
    mark(true)
}

/// The lantern alone, without the wordmark: the welcome card's mark.
pub fn lantern() -> Vec<Vec<LogoCell>> {
    mark(false)
}

/// The lantern, and the wordmark beside it when `wordmark`.
fn mark(wordmark: bool) -> Vec<Vec<LogoCell>> {
    let plain = |ch| LogoCell { ch, fg: None, bg: None };
    let word = |word: &str| -> Vec<LogoCell> {
        word.chars().map(|ch| if ch == ' ' { plain(ch) } else { LogoCell { ch, fg: Some(PINK), bg: None } }).collect()
    };
    let pixel = |x: usize, y: usize| match LANTERN.get(y).map(|row| row.as_bytes()[x]) {
        Some(b'#') => Some(PINK),
        Some(b'o') => Some(FIRE),
        _ => None,
    };
    // The upper pixel and the lower one as one cell: a full block when they
    // match, else a half block in front of the other.
    let cell = |upper: Option<Slot>, lower: Option<Slot>| match (upper, lower) {
        (None, None) => plain(' '),
        (Some(u), Some(l)) if u == l => LogoCell { ch: '█', fg: Some(u), bg: None },
        (Some(u), l) => LogoCell { ch: '▀', fg: Some(u), bg: l },
        (None, Some(l)) => LogoCell { ch: '▄', fg: Some(l), bg: None },
    };
    let rows = (LANTERN.len() + 1) / 2;
    let top = (rows - BANNER.len()) / 2;
    (0..rows)
        .map(|r| {
            let mut cells: Vec<LogoCell> =
                (1..LANTERN[0].len() - 1).map(|x| cell(pixel(x, 2 * r), pixel(x, 2 * r + 1))).collect();
            if let Some(word_row) = r.checked_sub(top).and_then(|i| BANNER.get(i)).filter(|_| wordmark) {
                cells.extend("  ".chars().map(plain));
                cells.extend(word(word_row));
            }
            cells
        })
        .collect()
}

/// The logo's rows with ANSI color escapes (slots 0-7 as 30-37/40-47, 8-15
/// as their bright 90-97/100-107, the rest as 38;5/48;5).
pub fn logo_ansi() -> Vec<String> {
    let code = |base: u8, slot: Slot| match slot {
        0..=7 => (base + slot).to_string(),
        8..=15 => (base + 60 + slot - 8).to_string(),
        _ => format!("{};5;{}", base + 8, slot),
    };
    logo()
        .iter()
        .map(|row| {
            let mut line = String::new();
            for cell in row {
                match (cell.fg, cell.bg) {
                    (None, None) => line.push(cell.ch),
                    (fg, bg) => {
                        let codes: Vec<String> = fg.map(|f| code(30, f)).into_iter().chain(bg.map(|b| code(40, b))).collect();
                        line.push_str(&format!("\x1b[{}m{}\x1b[0m", codes.join(";"), cell.ch));
                    }
                }
            }
            line.trim_end().to_string()
        })
        .collect()
}

#[derive(Parser)]
#[command(
    name = "docent", 
    version, 
    author,
    about=format!("\n{}\n\nDocent by Smartloop: frontier quality, local first", BANNER.join("\n")),
    args_conflicts_with_subcommands = true,
)]

struct Args {
    /// Without one, `docent` opens the chat, as `docent run` does, and
    /// takes the same options: `docent -s <id>` resumes a session.
    #[command(subcommand)]
    command: Option<Commands>,
    #[command(flatten)]
    run: RunArgs,
}

/// The chat's options, the same on `docent` and `docent run`.
#[derive(clap::Args, Default)]
struct RunArgs {
    /// First message to send; the conversation continues interactively
    #[arg(value_name = "PROMPT")]
    prompt: Option<String>,
    /// Project ID to use; prompts for one when omitted
    #[arg(long, short)]
    project: Option<String>,
    /// Session ID to resume, in the project it was in; a fresh one is
    /// created when omitted
    #[arg(long, short)]
    session: Option<String>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start, stop, and inspect the local agent
    Agent {
        #[command(subcommand)]
        command: AgentCommands,
    },
    /// Stream an interactive chat with the local agent
    Run(RunArgs),
}

#[derive(Subcommand)]
enum AgentCommands {
    /// Show the agent's endpoint, whether it is running, its model, and each project agent
    Status,
    /// Install the SLP framework if needed, start the agent, and download its models
    Start,
    /// Stop the local agent
    Stop,
}

/// Base URL of the Smartloop agent: `SMARTLOOP_API_URL`, else the agent a
/// tool such as nearbox has pointed this CLI at (see [`remote`]), else the
/// local one.
pub fn base_url() -> String {
    let base = std::env::var("SMARTLOOP_API_URL")
        .ok()
        .or_else(|| remote::get().map(|r| r.url.clone()))
        .unwrap_or_else(|| format!("http://localhost:{}", framework::port()));
    base.trim_end_matches('/').to_string()
}

/// True when the CLI talks to the agent it manages itself: the default local
/// endpoint rather than a `SMARTLOOP_API_URL` or [`remote`] agent someone
/// else runs.
pub fn is_local() -> bool {
    std::env::var("SMARTLOOP_API_URL").is_err() && remote::get().is_none()
}

pub fn api_url() -> String {
    format!("{}/v1", base_url())
}

fn projects_url() -> String {
    format!("{}/projects", api_url())
}

/// Print an error and stop; used instead of panicking so failures read as
/// CLI output rather than a Rust backtrace.
pub fn fail(message: String) -> ! {
    if std::io::stderr().is_terminal() {
        eprintln!("\x1b[1;31mError:\x1b[0m {}", message);
    } else {
        eprintln!("Error: {}", message);
    }
    exit(1);
}

/// Turn a non-2xx response into a message, preferring FastAPI's `detail` field
/// over the bare status code.
fn error_message(action: &str, response: Response) -> String {
    let status = response.status();
    let detail = response
        .json::<serde_json::Value>()
        .ok()
        .and_then(|body| body["detail"].as_str().map(str::to_string));

    match detail {
        Some(detail) => format!("Failed to {}: {} ({})", action, detail, status),
        None => format!("Failed to {}: {}", action, status),
    }
}

pub fn try_fetch_projects(client: &Client) -> Result<Vec<serde_json::Value>, String> {
    let mut data = request_json(client, projects_url(), "list projects")?;
    match data["projects"].take() {
        serde_json::Value::Array(projects) => Ok(projects),
        _ => Err("Expected projects to be an array".to_string()),
    }
}

/// Whether docent lists `project`: one marked docent's, or a system
/// project (the agent's own, which every client shares). Another client's
/// (Studio's), or one nobody has claimed, stays out of docent's lists.
pub fn is_docents(project: &serde_json::Value) -> bool {
    project["system"].as_bool().unwrap_or(false) || project["client"].as_str() == Some("docent")
}

/// Whether `project`, as the agent lists it, is nobody's yet: made before
/// projects carried a client, or by a client that didn't say. One that is
/// another client's (Studio's) is left alone, and so is a system project:
/// the agent's own, which every client shares.
pub fn needs_claim(project: &serde_json::Value) -> bool {
    !project["system"].as_bool().unwrap_or(false) && project["client"].as_str().is_none_or(str::is_empty)
}

/// Whether `project` is the agent's own, marked docent's by a docent that
/// didn't yet know better: to be let go, so every client sees it again.
pub fn needs_release(project: &serde_json::Value) -> bool {
    project["system"].as_bool().unwrap_or(false) && project["client"].as_str() == Some("docent")
}

/// Mark project `id` docent's, when it is nobody's yet: a folder linked
/// before projects carried a client stays out of Studio's list from the
/// next run on. A system project marked docent's is let go instead.
/// Returns whether anything changed now.
pub fn try_claim_project(client: &Client, id: &str) -> Result<bool, String> {
    let projects = try_fetch_projects(client)?;
    let Some(project) = projects.iter().find(|p| p["id"].as_str() == Some(id)) else {
        return Ok(false);
    };
    let client_name = if needs_claim(project) {
        "docent"
    } else if needs_release(project) {
        ""
    } else {
        return Ok(false);
    };
    let response = client
        .patch(format!("{}/{}", projects_url(), id))
        .json(&serde_json::json!({ "client": client_name }))
        .send()
        .map_err(|e| format!("Failed to claim project: {}", e))?;
    if !response.status().is_success() {
        return Err(error_message("claim the project", response));
    }
    Ok(true)
}

/// Create an empty project and return it as the agent lists it.
pub fn try_create_project(client: &Client, name: &str, description: Option<String>) -> Result<serde_json::Value, String> {
    // Named as docent's: a project made from a folder of code, which the
    // framework reports so other clients (Studio) can leave it out.
    let mut body = serde_json::json!({
        "name": name,
        "system": false,
        "skills": [],
        "client": "docent",
    });

    if let Some(description) = description {
        body["description"] = serde_json::Value::String(description);
    }

    let response = client
        .post(projects_url())
        .json(&body)
        .send()
        .map_err(|e| format!("Failed to create project: {}", e))?;

    if !response.status().is_success() {
        return Err(error_message("create project", response));
    }

    response.json().map_err(|e| format!("Failed to parse response as JSON: {}", e))
}

/// Upload a file for a chat message to reference: the agent turns documents
/// into markdown and returns the asset's id for `message.attachments`.
pub fn upload_asset(client: &Client, path: &std::path::Path) -> Result<String, String> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file").to_string();
    let form = multipart::Form::new()
        .file("file", path)
        .map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;
    let response = client
        .post(format!("{}/assets", api_url()))
        .multipart(form)
        .send()
        .map_err(|e| format!("Failed to upload {}: {}", name, e))?;
    if !response.status().is_success() {
        return Err(error_message(&format!("upload {}", name), response));
    }
    let asset: serde_json::Value = response
        .json()
        .map_err(|e| format!("Failed to parse response as JSON: {}", e))?;
    asset["asset_id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| format!("The agent returned no asset id for {}", name))
}

/// Import a project archive and return the new project.
pub fn try_import_project(client: &Client, path: &str, name: Option<String>) -> Result<serde_json::Value, String> {
    let mut form = multipart::Form::new()
        .file("file", path)
        .map_err(|e| format!("Failed to read {}: {}", path, e))?;

    if let Some(name) = name {
        form = form.text("name", name);
    }

    let response = client
        .post(format!("{}/import", projects_url()))
        .multipart(form)
        .send()
        .map_err(|e| format!("Failed to import project: {}", e))?;

    if !response.status().is_success() {
        return Err(error_message("import project", response));
    }

    response.json().map_err(|e| format!("Failed to parse response as JSON: {}", e))
}

/// GET a JSON document from the agent, `None` when it is unreachable or
/// answers with an error.
fn get_json(client: &Client, url: String) -> Option<serde_json::Value> {
    let response = client.get(url).send().ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json().ok()
}

fn format_bytes(bytes: u64) -> String {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb >= 1024.0 {
        format!("{:.1} GB", mb / 1024.0)
    } else {
        format!("{:.0} MB", mb)
    }
}

/// Report the agent's health from `/health` and its per-project processes from
/// `/agents`. Exits non-zero when the agent cannot be reached, so scripts can
/// use it as a liveness check.
fn agent_status(client: &Client) {
    println!("Endpoint: {}", base_url());

    let pid = if is_local() { framework::agent_pid() } else { None };
    let Some(health) = get_json(client, format!("{}/health", base_url())) else {
        match pid {
            // The process is up but not answering: still starting, or hung.
            Some(pid) => println!("Status:   not responding (pid {})", pid),
            None => println!("Status:   not running"),
        }
        exit(1);
    };

    println!("Status:   {}", health["status"].as_str().unwrap_or("unknown"));

    let model = health["model_name"].as_str().unwrap_or_default();
    if health["model_loaded"].as_bool().unwrap_or_default() {
        let mut details = Vec::new();
        if let Some(quantization) = health["quantization"].as_str() {
            details.push(quantization.to_string());
        }
        if let Some(n_ctx) = health["n_ctx"].as_u64() {
            details.push(format!("{} ctx", n_ctx));
        }
        if let Some(size) = health["model_size_bytes"].as_u64() {
            details.push(format_bytes(size));
        }
        if details.is_empty() {
            println!("Model:    {}", model);
        } else {
            println!("Model:    {} ({})", model, details.join(", "));
        }
    } else {
        println!("Model:    not loaded");
    }

    let Some(agents) = get_json(client, format!("{}/agents", base_url())) else {
        return;
    };
    if !agents["supervised"].as_bool().unwrap_or_default() {
        return;
    }

    let supervisor = &agents["supervisor"];
    println!(
        "Process:  pid {}, {}",
        supervisor["pid"],
        format_bytes(supervisor["rss_bytes"].as_u64().unwrap_or_default())
    );

    let children = agents["agents"].as_array().cloned().unwrap_or_default();
    if children.is_empty() {
        println!("No project agents running");
        return;
    }

    // Project agents report only their id; show the name alongside it.
    let names: std::collections::HashMap<String, String> =
        get_json(client, projects_url())
            .and_then(|data| data["projects"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .map(|p| {
                (
                    p["id"].as_str().unwrap_or_default().to_string(),
                    p["name"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect();

    let mut table = Table::new();
    table.add_row(Row::new(vec![
        Cell::new("Project"),
        Cell::new("PID"),
        Cell::new("Port"),
        Cell::new("Alive"),
        Cell::new("Idle"),
        Cell::new("Memory"),
    ]));

    for agent in &children {
        let id = agent["project_id"].as_str().unwrap_or_default();
        let project = names.get(id).map(String::as_str).unwrap_or(id);
        let alive = if agent["alive"].as_bool().unwrap_or_default() {
            Cell::new("true").with_style(Attr::ForegroundColor(color::GREEN))
        } else {
            Cell::new("false").with_style(Attr::ForegroundColor(color::RED))
        };
        table.add_row(Row::new(vec![
            Cell::new(project),
            Cell::new(&agent["pid"].to_string()),
            Cell::new(&agent["port"].to_string()),
            alive,
            Cell::new(&format!("{:.0}s", agent["idle_seconds"].as_f64().unwrap_or_default())),
            Cell::new(&format_bytes(agent["rss_bytes"].as_u64().unwrap_or_default())),
        ]));
    }

    table.printstd();
}

fn project_models_url(project_id: &str) -> String {
    format!("{}/{}/models", projects_url(), project_id)
}

fn request_json(client: &Client, url: String, action: &str) -> Result<serde_json::Value, String> {
    let response = client
        .get(url)
        .send()
        .map_err(|e| format!("Failed to {}: {}", action, e))?;
    if !response.status().is_success() {
        return Err(error_message(action, response));
    }
    response
        .json()
        .map_err(|e| format!("Failed to parse response as JSON: {}", e))
}

/// The project's registered models, keyed by name: the downloaded/enabled
/// state the catalog doesn't carry.
fn project_model_state(
    client: &Client,
    project_id: &str,
) -> Result<std::collections::HashMap<String, serde_json::Value>, String> {
    Ok(request_json(client, project_models_url(project_id), "list project models")?
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|m| (m["model_name"].as_str().unwrap_or_default().to_string(), m))
        .collect())
}

/// One model as `model list` and the TUI show it.
#[derive(Debug, Clone)]
pub struct ModelRow {
    /// The code name commands and the agent take, e.g. `qwen3.5-4b`.
    pub name: String,
    /// What people read, e.g. "Qwen3.5 4B": the catalog's `display_name`,
    /// empty when it has none.
    pub display_name: String,
    pub capabilities: String,
    /// Whether the capabilities were set here, over the catalog's.
    pub overridden: bool,
    /// The model's context window in tokens: for a local model, the window
    /// the server runs it with on this machine (`n_ctx`), which can be
    /// narrower than the catalog's; otherwise the catalog's, when it says.
    pub context: Option<u64>,
    pub access: String,
    /// False when the model needs a sign-in first.
    pub accessible: bool,
    pub downloaded: bool,
    pub enabled: bool,
    /// A cloud (remote) model: nothing to download, only on or off.
    pub cloud: bool,
    /// The model has a local copy to download (the agent's `local` flag).
    pub local: bool,
    /// Light enough for this machine, as the agent judges by its RAM.
    pub recommended: bool,
    /// Served both ways and the plan (pro) covers the cloud copy: it can
    /// run in the cloud instead of being downloaded (the catalog's `cloud`).
    pub cloud_ready: bool,
    /// The catalog also lists it to run in the cloud, whether or not the
    /// plan covers that (`cloud_ready`): its cloud copy shows, locked.
    pub cloud_variant: bool,
    /// Its local copy fits this machine's memory, as far as its size is
    /// known; one of unknown size is taken to fit.
    pub fits: bool,
    /// Its size in billions of parameters, when the catalog says.
    pub size_b: Option<f64>,
    /// What its downloaded files take on disk, when the agent is on this
    /// machine to look.
    pub disk_bytes: Option<u64>,
    /// Whether it reasons before it answers: `None` for a model that can't,
    /// so it has nothing to turn on or off.
    pub thinking: Option<bool>,
}

/// The catalog (`/v1/models`) joined with the project's state. A model the
/// project has never registered is neither downloaded nor enabled for it.
pub fn model_rows(client: &Client, project_id: &str) -> Result<Vec<ModelRow>, String> {
    let catalog = request_json(client, format!("{}/models", api_url()), "list models")?;
    let state = project_model_state(client, project_id)?;
    let total_gb = agent_memory_gb(client);
    Ok(catalog
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|model| {
            let entry = state.get(model["name"].as_str().unwrap_or_default());
            let mut row = model_row(model, entry, total_gb);
            let dir = model["model_id"].as_str().and_then(local_model_dir);
            // The agent's flag only follows downloads it made: weights put in
            // the models folder by hand count too, as the agent finds them
            // there when it loads the model.
            if !row.downloaded
                && row.local
                && !registered_remote(model, entry)
                && dir.as_deref().is_some_and(has_weights)
            {
                row.downloaded = true;
            }
            if row.downloaded {
                row.disk_bytes = dir.as_deref().and_then(dir_bytes);
            }
            row
        })
        .collect())
}

/// Where `model_id`'s files go in SLP's shared `models/`: only for the agent
/// this CLI runs, on this machine.
fn local_model_dir(model_id: &str) -> Option<std::path::PathBuf> {
    if !is_local() || model_id.is_empty() || model_id.split('/').any(|part| part == "..") {
        return None;
    }
    Some(framework::models_dir().join(model_id))
}

/// Whether `dir` holds a model's weights as the agent judges them: a `.gguf`
/// other than a vision projector (`mmproj`), in it or its `bin/`, and no
/// `.part` of a download still under way.
fn has_weights(dir: &std::path::Path) -> bool {
    smartloop::api::routers::init::gguf_exists(&dir.to_string_lossy())
}

/// What the files in `dir` take on disk.
fn dir_bytes(dir: &std::path::Path) -> Option<u64> {
    let bytes: u64 = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|entry| entry.metadata().ok())
        .filter(|meta| meta.is_file())
        .map(|meta| meta.len())
        .sum();
    (bytes > 0).then_some(bytes)
}

/// Registered to run in the cloud, by the catalog or by the project's own
/// `entry` for the model.
fn registered_remote(model: &serde_json::Value, entry: Option<&serde_json::Value>) -> bool {
    model["type"].as_str() == Some("remote") || entry.is_some_and(|m| m["type"].as_str() == Some("remote"))
}

/// One catalog `model` as a row, with the project's `entry` for it, on a
/// machine with `total_gb` of memory.
pub fn model_row(model: &serde_json::Value, entry: Option<&serde_json::Value>, total_gb: f64) -> ModelRow {
    let name = model["name"].as_str().unwrap_or_default().to_string();
    let flag = |key: &str| entry.and_then(|m| m[key].as_bool()).unwrap_or_default();
    let local = model["local"].as_bool().unwrap_or_default();
    // Registered to run in the cloud, by the catalog or by the project's own
    // entry: signed out, the catalog no longer folds a cloud registration in,
    // but the project still has the model there, with nothing downloaded.
    let remote = registered_remote(model, entry);
    ModelRow {
        capabilities: model["capabilities"]
            .as_array()
            .map(|c| c.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", "))
            .unwrap_or_default(),
        overridden: model["capabilities_overridden"].as_bool().unwrap_or_default(),
        context: model["n_ctx"].as_u64().or_else(|| model["context_length"].as_u64()).filter(|n| *n > 0),
        access: model["access_level"].as_str().unwrap_or_default().to_string(),
        accessible: model["is_accessible"].as_bool() != Some(false),
        // Registered to run in the cloud, a model with a local copy hasn't
        // been downloaded: that copy is what ctrl+d fetches.
        downloaded: flag("downloaded") && !(local && remote),
        enabled: flag("enabled"),
        // Runs in the cloud: a cloud-only model, or one served both ways that
        // is on in the cloud.  A both-ways model registered there but off
        // reads as a local one still to download.
        cloud: remote && (!local || flag("enabled")),
        local,
        recommended: model["recommended"].as_bool().unwrap_or_default(),
        cloud_ready: local && model["cloud"].as_bool().unwrap_or_default(),
        cloud_variant: local && model["cloud_variant"].as_bool().unwrap_or_default(),
        fits: fits(model["param_size_b"].as_f64(), total_gb),
        size_b: model["param_size_b"].as_f64().filter(|n| *n > 0.0),
        disk_bytes: None,
        thinking: model["thinking"].as_bool(),
        display_name: model["display_name"].as_str().unwrap_or_default().trim().to_string(),
        name,
    }
}

impl ModelRow {
    /// The name to show: the display name, or the code name without one.
    pub fn label(&self) -> &str {
        if self.display_name.is_empty() { &self.name } else { &self.display_name }
    }
}

/// Memory of the machine the agent runs on, in GiB, for judging which models
/// fit. That's this machine for the agent docent manages; for one at
/// `SMARTLOOP_API_URL` (a GPU box, say) it's whatever the agent reports as
/// `memory_total_gb` on `/health`, and 0 (unknown, so every model is taken to
/// fit) when it doesn't say: this machine's memory says nothing about it.
fn agent_memory_gb(client: &Client) -> f64 {
    if is_local() {
        return smartloop::utils::device_utils::available_memory_gb().1;
    }
    get_json(client, format!("{}/health", base_url()))
        .and_then(|health| health["memory_total_gb"].as_f64())
        .filter(|gb| *gb > 0.0)
        .unwrap_or(0.0)
}

/// Whether a model of `size_b` billion parameters fits `total_gb` of memory,
/// by the agent's own measure: ~1GB per billion parameters, under
/// [`FITS_PCT`](smartloop::api::routers::models::FITS_PCT) of the RAM.  An
/// unknown size, or memory, is taken to fit.
fn fits(size_b: Option<f64>, total_gb: f64) -> bool {
    match size_b {
        Some(size) if size > 0.0 && total_gb > 0.0 => size / total_gb * 100.0 < smartloop::api::routers::models::FITS_PCT,
        _ => true,
    }
}

/// Set a model's capabilities here, over the catalog's, for routing: an
/// empty list takes the setting off. The capabilities as they stand after.
pub fn set_model_capabilities(client: &Client, name: &str, capabilities: &[String]) -> Result<Vec<String>, String> {
    let action = "set the model's capabilities";
    let response = client
        .patch(format!("{}/models/workspace/{}", api_url(), name))
        .json(&serde_json::json!({ "capabilities": capabilities }))
        .send()
        .map_err(|e| format!("Failed to {}: {}", action, e))?;
    if !response.status().is_success() {
        return Err(error_message(action, response));
    }
    let reply: serde_json::Value = response.json().map_err(|e| format!("Failed to {}: {}", action, e))?;
    Ok(reply["capabilities"].as_array().map_or_else(Vec::new, |c| c.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()))
}

/// Turn a model's reasoning on or off, for every project: off, it answers
/// without first thinking in a hidden block, so the answer starts sooner.
/// Whether it reasons, as it stands after.
pub fn set_model_thinking(client: &Client, name: &str, on: bool) -> Result<bool, String> {
    let action = if on { "turn reasoning on" } else { "turn reasoning off" };
    let response = client
        .patch(format!("{}/models/workspace/{}", api_url(), name))
        .json(&serde_json::json!({ "thinking": on }))
        .send()
        .map_err(|e| format!("Failed to {}: {}", action, e))?;
    if !response.status().is_success() {
        return Err(error_message(action, response));
    }
    let reply: serde_json::Value = response.json().map_err(|e| format!("Failed to {}: {}", action, e))?;
    Ok(reply["thinking"].as_bool().unwrap_or(on))
}

/// PATCH a project's model entry; the server canonicalizes the name.
pub fn patch_project_model(client: &Client, project_id: &str, name: &str, enabled: bool) -> Result<(), String> {
    let action = if enabled { "enable model" } else { "disable model" };
    let response = client
        .patch(format!("{}/{}", project_models_url(project_id), name))
        .json(&serde_json::json!({ "enabled": enabled }))
        .send()
        .map_err(|e| format!("Failed to {}: {}", action, e))?;
    if !response.status().is_success() {
        return Err(error_message(action, response));
    }
    Ok(())
}

/// Stop the download of `name` the agent is running, as the studio app's
/// stop button does: the agent signals the transfer, which discards its
/// bytes, and the `/v1/init` stream ends with a `cancelled` event. False
/// when there was nothing to stop, as when it finished just before.
pub fn cancel_download(client: &Client, name: &str) -> Result<bool, String> {
    let action = "cancel the download";
    let response = client
        .delete(format!("{}/downloads/{}", api_url(), name))
        .send()
        .map_err(|e| format!("Failed to {}: {}", action, e))?;
    if !response.status().is_success() {
        return Err(error_message(action, response));
    }
    let reply: serde_json::Value = response.json().map_err(|e| format!("Failed to {}: {}", action, e))?;
    Ok(reply["cancelled"].as_bool().unwrap_or_default())
}

/// Make `project_id` the agent's current project, as the studio app does on
/// picking one: `/v1/models/load` records the selection (which a client
/// that names no project gets, and which the next launch opens in) and loads
/// the project's model. Loading can take a while, so this gets longer than
/// the client's usual 30 seconds.
pub fn set_current_project(client: &Client, project_id: &str) -> Result<(), String> {
    let action = "switch project";
    let response = client
        .post(format!("{}/models/load", api_url()))
        .json(&serde_json::json!({ "project_id": project_id }))
        .timeout(std::time::Duration::from_secs(600))
        .send()
        .map_err(|e| format!("Failed to {}: {}", action, e))?;
    if !response.status().is_success() {
        return Err(error_message(action, response));
    }
    Ok(())
}

/// The agent as the welcome card shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentState {
    /// `healthy`, `indexing`, or what's wrong.
    pub state: String,
    /// The memory the project's enabled models need, as a percentage of the
    /// device's.
    pub memory: Option<u8>,
    /// The project's documents indexed so far.
    pub documents: usize,
    /// The project's documents still on their way in.
    pub pending: usize,
}

/// What the agent is doing, for the welcome card: `healthy`, or
/// `indexing` while the project's documents go in. `None` when it doesn't
/// answer.
pub fn agent_state(client: &Client, project_id: Option<&str>) -> Option<AgentState> {
    let health = get_json(client, format!("{}/health", base_url()))?;
    // Every document with its status: `/health` lists only the indexed ones,
    // so one being converted or indexed would read as ready.
    let documents = project_id
        .and_then(|id| get_json(client, format!("{}/{}/documents", projects_url(), id)))
        .and_then(|reply| reply["documents"].as_array().cloned());
    let indexed = match &documents {
        Some(docs) => docs.iter().filter(|d| matches!(d["status"].as_str(), Some("indexed" | "processed"))).count(),
        None => health["indexing"]["documents"].as_array().map_or(0, Vec::len),
    };
    let pending = documents.as_deref().unwrap_or_default().iter().filter(|d| on_the_way(d)).count();
    // Picked up but not yet listed, the queue knows of them first.
    let pending = pending.max(health["indexing"]["queued"].as_u64().unwrap_or_default() as usize);
    Some(AgentState {
        state: describe_agent(&health, documents.as_deref()),
        memory: health["memory_percent"].as_u64().map(|p| p.min(100) as u8),
        documents: indexed,
        pending,
    })
}

/// A document still being converted or indexed.
fn on_the_way(document: &serde_json::Value) -> bool {
    matches!(document["status"].as_str().unwrap_or("pending"), "pending" | "converting" | "indexing")
}

/// Who's signed in: `Name <email>`, or the email alone; `None` when no one
/// is, or the agent can't say.
pub fn account(client: &Client) -> Option<String> {
    let status = request_json(client, format!("{}/auth/status", api_url()), "read sign-in status").ok()?;
    let user = &status["user"];
    user["email"].as_str().map(|email| match user["name"].as_str() {
        Some(name) if !name.is_empty() => format!("{} <{}>", name, email),
        _ => email.to_string(),
    })
}

/// `healthy`, or `indexing` while any of the project's documents are on
/// their way in, from `/health` and the project's documents when they could
/// be read; otherwise what's wrong.
fn describe_agent(health: &serde_json::Value, documents: Option<&[serde_json::Value]>) -> String {
    let status = health["status"].as_str().unwrap_or("unknown");
    if status != "healthy" {
        return status.to_string();
    }
    let indexing = &health["indexing"];
    if indexing["status"] == "failed" {
        return "indexing failed".to_string();
    }
    // `/health` counts only what's still queued; a document being converted
    // or indexed has left the queue.
    let busy = documents.unwrap_or_default().iter().any(on_the_way);
    // The agent's workspace scan runs from startup, whether or not a folder
    // is synced, so on its own it isn't documents going in.
    let queued = indexing["queued"].as_u64().unwrap_or_default() > 0;
    if busy || queued { "indexing" } else { "healthy" }.to_string()
}

/// The project's own skills, as `(name, description)`: the agent runs one
/// when a prompt starts with `/<name>`. Its built-in skills aren't listed.
pub fn project_skills(client: &Client, project_id: &str) -> Result<Vec<(String, String)>, String> {
    let reply = request_json(client, format!("{}/{}/skills", projects_url(), project_id), "list skills")?;
    let text = |skill: &serde_json::Value, key: &str| skill[key].as_str().unwrap_or_default().trim().to_string();
    Ok(reply["skills"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|skill| (text(skill, "name"), text(skill, "description")))
        .filter(|(name, _)| !name.is_empty())
        .collect())
}

/// The steps of enabling `name`, reported on `list`: the checklist, or the
/// TUI's downloads panel.  With `cloud`, a model served both ways is set to
/// run in the cloud, with nothing downloaded.
pub fn enable_steps(list: &mut dyn Steps, client: &Client, project_id: &str, name: &str, cloud: bool) {
    if cloud {
        let register = list.add(&format!("Run {} in the cloud", name));
        let enable = list.add("Enable for project");
        list.start(register);
        framework::stream_progress(
            &base_url(),
            "/v1/init",
            serde_json::json!({ "model_name": name, "project_id": project_id, "cloud": true }),
            list,
            register,
            &|status| match status {
                "model_ready" => framework::Stage::Done(register),
                _ => framework::Stage::Other,
            },
        );
        list.finish_before(enable);
        list.start(enable);
        if let Err(e) = patch_project_model(client, project_id, name, true) {
            list.fail(enable, e);
        }
        list.done(enable);
        return;
    }
    let download = list.add(&format!("Download {}", name));
    let enable = list.add("Enable for project");

    // A model with a local copy that is registered to run in the cloud
    // reads as downloaded (a cloud model has nothing to fetch), but it's the
    // local copy that gets enabled: `/v1/init` switches it back and fetches
    // it, so docent never turns a paid cloud model on in its place.
    let state = project_model_state(client, project_id).unwrap_or_else(|e| list.fail(download, e));
    let entry = state.get(name);
    let needs_local = request_json(client, format!("{}/models", api_url()), "list models")
        .ok()
        .and_then(|catalog| catalog.as_array().and_then(|rows| rows.iter().find(|m| m["name"] == name).cloned()))
        .is_some_and(|row| {
            let remote = |m: &serde_json::Value| m["type"].as_str() == Some("remote");
            row["local"].as_bool() == Some(true) && (remote(&row) || entry.is_some_and(remote))
        });
    let downloaded = !needs_local && entry.and_then(|m| m["downloaded"].as_bool()).unwrap_or_default();
    if downloaded {
        list.set_detail(download, "downloaded");
        list.done(download);
    } else {
        list.start(download);
        framework::stream_progress(
            &base_url(),
            "/v1/init",
            serde_json::json!({ "model_name": name, "project_id": project_id }),
            list,
            download,
            &|status| match status {
                "downloading" => framework::Stage::Start(download),
                "download_complete" => framework::Stage::Done(download),
                "model_ready" => framework::Stage::Present(download),
                _ => framework::Stage::Other,
            },
        );
        list.finish_before(enable);
    }

    list.start(enable);
    if let Err(e) = patch_project_model(client, project_id, name, true) {
        list.fail(enable, e);
    }
    list.done(enable);
}

/// Send `token` to the agent as a developer token, the kind meant for the
/// CLI and scripts. Returns "Logged in as …" for the user it resolves to.
pub fn try_login(client: &Client, token: &str) -> Result<String, String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("No token given".to_string());
    }

    let response = client
        .post(format!("{}/auth/token", api_url()))
        .json(&serde_json::json!({ "token": token, "type": "developer_token" }))
        .send()
        .map_err(|e| format!("Failed to log in: {}", e))?;
    if !response.status().is_success() {
        return Err(error_message("log in", response));
    }

    let status: serde_json::Value = response
        .json()
        .map_err(|e| format!("Failed to parse response as JSON: {}", e))?;

    // The agent resolves the user with the token; no user means the platform
    // refused it.
    match logged_in_as(&status) {
        Some(who) => Ok(who),
        None => {
            let _ = client
                .delete(format!("{}/auth/token?type=developer_token", api_url()))
                .send();
            Err("The token was not accepted".to_string())
        }
    }
}

/// "Logged in as …" for the user an `/auth/status` reply names.
fn logged_in_as(status: &serde_json::Value) -> Option<String> {
    let email = status["user"]["email"].as_str()?;
    Some(match status["user"]["name"].as_str() {
        Some(name) if !name.is_empty() => format!("Logged in as {} <{}>", name, email),
        _ => format!("Logged in as {}", email),
    })
}

/// "… ; log out first" when the agent already has a signed-in user.
fn already_signed_in(client: &Client) -> Result<Option<String>, String> {
    let status = request_json(client, format!("{}/auth/status", api_url()), "read sign-in status")?;
    if status["has_access_token"].as_bool().unwrap_or_default() {
        if let Some(who) = logged_in_as(&status) {
            return Ok(Some(format!("{}; log out first to switch accounts", who)));
        }
    }
    Ok(None)
}

/// What the platform knows Docent Code by; the approval page names it.
const DEVICE_CLIENT_ID: &str = "docent-code";

/// Sign in with a code (RFC 8628), the one way `/login` signs in: the agent
/// asks the platform for a code, `on_code` shows it with the page to enter
/// it on (from any device), and the agent collects the tokens once it's
/// approved. Docent only ever talks to the agent.
pub fn device_login(client: &Client, on_code: impl FnOnce(&str, &str)) -> Result<String, String> {
    if let Some(who) = already_signed_in(client)? {
        return Ok(who);
    }

    let response = client
        .post(format!("{}/auth/device", api_url()))
        .json(&serde_json::json!({ "client_id": DEVICE_CLIENT_ID }))
        .send()
        .map_err(|e| format!("Failed to start sign-in: {}", e))?;
    if !response.status().is_success() {
        return Err(error_message("start sign-in", response));
    }
    let started: serde_json::Value = response
        .json()
        .map_err(|e| format!("Failed to parse response as JSON: {}", e))?;
    let code = started["user_code"].as_str().unwrap_or_default();
    let url = started["verification_uri_complete"]
        .as_str()
        .or_else(|| started["verification_uri"].as_str())
        .unwrap_or_default();
    on_code(code, url);

    // The agent gives up at the platform's deadline; a little longer here
    // so its verdict, not this timeout, is what's reported.
    let expires_in = started["expires_in"].as_u64().unwrap_or(600);
    let deadline = std::time::Duration::from_secs(expires_in + 10);
    let polling = std::time::Instant::now();
    while polling.elapsed() < deadline {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let Ok(status) = request_json(client, format!("{}/auth/device", api_url()), "read sign-in status") else {
            continue;
        };
        match device_outcome(&status, code) {
            None => continue,
            Some(Err(e)) => return Err(e),
            Some(Ok(())) => {
                let status = request_json(client, format!("{}/auth/status", api_url()), "read sign-in status")?;
                return Ok(logged_in_as(&status).unwrap_or_else(|| "Logged in".to_string()));
            }
        }
    }
    Err("Timed out waiting for the code to be approved".to_string())
}

/// How the device sign-in for `code` has ended, by what the agent reports,
/// or None while it's still waiting for approval. The agent runs one at a
/// time, so a different code means another sign-in took this one's place.
fn device_outcome(status: &serde_json::Value, code: &str) -> Option<Result<(), String>> {
    if status["user_code"].as_str().is_some_and(|c| c != code) {
        return Some(Err("Sign-in was replaced by another one".to_string()));
    }
    match status["status"].as_str().unwrap_or_default() {
        "pending" => None,
        "approved" => Some(Ok(())),
        "denied" => Some(Err("Sign-in was denied".to_string())),
        "expired" => Some(Err("The code expired before it was approved; /login to try again".to_string())),
        "failed" => Some(Err(format!(
            "Sign-in failed: {}",
            status["message"].as_str().unwrap_or("the platform refused it")
        ))),
        // Cancelled: a sign-out, or another sign-in started in its place.
        _ => Some(Err("Sign-in was cancelled".to_string())),
    }
}

/// Where `/upgrade` goes: the web app's checkout hand-off, which sends a
/// free account to Stripe checkout and a subscribed one to its billing
/// portal, signing in first if needed.
pub const UPGRADE_URL: &str = "https://app.smartloop.ai/upgrade";

/// Open `url` in the default browser. Best effort: the URL is shown too.
pub fn open_browser(url: &str) {
    let mut command = if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else if cfg!(windows) {
        // Not `cmd /C start`, which would split the URL at its `&`.
        let mut c = std::process::Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    } else {
        std::process::Command::new("xdg-open")
    };
    let _ = command
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// What `/status` in the chat app shows, as label and value: who's signed
/// in, the agent and its health, the loaded model and the agent process.
/// The account can take a platform round trip; this runs off the UI.
pub fn status_rows(client: &Client) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    let account = account(client).unwrap_or_else(|| "not signed in · /login".to_string());
    rows.push(("account".to_string(), account));

    let health = get_json(client, format!("{}/health", base_url()));
    let state = health.as_ref().and_then(|h| h["status"].as_str()).unwrap_or("not responding");
    rows.push(("agent".to_string(), format!("{} · {}", api_url(), state)));

    let model = health.as_ref().map(|h| {
        if !h["model_loaded"].as_bool().unwrap_or_default() {
            return "not loaded".to_string();
        }
        let mut details = Vec::new();
        if let Some(quantization) = h["quantization"].as_str() {
            details.push(quantization.to_string());
        }
        if let Some(n_ctx) = h["n_ctx"].as_u64() {
            details.push(format!("{} ctx", n_ctx));
        }
        if let Some(size) = h["model_size_bytes"].as_u64() {
            details.push(format_bytes(size));
        }
        let name = h["model_name"].as_str().unwrap_or_default();
        if details.is_empty() { name.to_string() } else { format!("{} ({})", name, details.join(", ")) }
    });
    rows.push(("model".to_string(), model.unwrap_or_else(|| "unknown".to_string())));

    if let Some(agents) = get_json(client, format!("{}/agents", base_url()))
        && agents["supervised"].as_bool().unwrap_or_default()
    {
        let supervisor = &agents["supervisor"];
        let children = agents["agents"].as_array().map_or(0, Vec::len);
        rows.push((
            "process".to_string(),
            format!(
                "pid {} · {} · {} project agent{}",
                supervisor["pid"],
                format_bytes(supervisor["rss_bytes"].as_u64().unwrap_or_default()),
                children,
                if children == 1 { "" } else { "s" }
            ),
        ));
    }
    rows.push((
        "version".to_string(),
        format!("CLI {} · agent {}", env!("CARGO_PKG_VERSION"), framework::VERSION),
    ));
    rows
}

pub fn try_logout(client: &Client) -> Result<(), String> {
    let response = client
        .delete(format!("{}/auth/token", api_url()))
        .send()
        .map_err(|e| format!("Failed to log out: {}", e))?;
    if !response.status().is_success() {
        return Err(error_message("log out", response));
    }
    Ok(())
}

pub fn try_delete_project(client: &Client, id: &str) -> Result<(), String> {
    let response = client
        .delete(format!("{}/{}", projects_url(), id))
        .send()
        .map_err(|e| format!("Failed to delete project: {}", e))?;

    if !response.status().is_success() {
        return Err(error_message("delete project", response));
    }
    Ok(())
}

fn main() {
    // The agent and its workers run from this same binary.
    let argv: Vec<String> = std::env::args().collect();
    // `sudo` in a command asks for its password through the TUI.
    if argv.get(1).map(String::as_str) == Some(askpass::SUBCOMMAND) {
        exit(askpass::helper(argv.get(2).map(String::as_str)));
    }
    if let Some(code) = agent::dispatch(&argv) {
        exit(code);
    }

    let args = Args::from_arg_matches(&Args::command().name("docent").bin_name("docent").get_matches())
        .unwrap_or_else(|e| e.exit());

    // Bare `docent` is `docent run`, options and all.
    let command = args.command.unwrap_or(Commands::Run(args.run));
    // A remote agent that's been pointed at is reached first: its tunnel
    // reopened, its machine started.
    if !matches!(command, Commands::Agent { command: AgentCommands::Stop }) {
        remote::reach();
    }
    match command {
        Commands::Agent { command } => match command {
            AgentCommands::Status => agent_status(&Client::new()),
            AgentCommands::Start => {
                if !is_local() {
                    fail(format!(
                        "docent talks to the agent at {}; start that agent where it runs (DOCENT_LOCAL=1 for this machine's)",
                        base_url()
                    ));
                }
                framework::start(&Client::new(), &base_url());
            }
            AgentCommands::Stop => framework::stop(),
        },
        Commands::Run(RunArgs { prompt, project, session }) => {
            if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
                fail("docent needs a terminal: run it in one, not with its input or output piped".to_string());
            }
            // Before the app's threads start: the exporters' HTTP client
            // can't be built inside its async runtime.
            for note in telemetry::init() {
                eprintln!("Telemetry: {note}");
            }
            herdr::init();
            // The app shows setup itself, so the agent may still be down.
            tui::run(&Client::new(), prompt, project, session);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(argv: &[&str]) -> Args {
        Args::try_parse_from(std::iter::once("docent").chain(argv.iter().copied())).unwrap()
    }

    #[test]
    fn bare_docent_takes_the_chat_options() {
        let args = parse(&["-s", "cli-1794030663371002000-34134", "-p", "p1", "hello"]);
        assert!(args.command.is_none());
        assert_eq!(args.run.session.as_deref(), Some("cli-1794030663371002000-34134"));
        assert_eq!(args.run.project.as_deref(), Some("p1"));
        assert_eq!(args.run.prompt.as_deref(), Some("hello"));
        let Some(Commands::Run(run)) = parse(&["run", "--session", "abc"]).command else {
            panic!("run");
        };
        assert_eq!(run.session.as_deref(), Some("abc"));
        assert!(matches!(parse(&["agent", "status"]).command, Some(Commands::Agent { .. })));
        // Options before a subcommand belong to the chat, not to `agent`.
        assert!(Args::try_parse_from(["docent", "-s", "abc", "agent", "status"]).is_err());
    }

    #[test]
    fn device_sign_in_outcomes() {
        let outcome = |status: &str| super::device_outcome(&serde_json::json!({"status": status, "user_code": "BCDF-GHJK"}), "BCDF-GHJK");
        assert_eq!(outcome("pending"), None);
        assert_eq!(outcome("approved"), Some(Ok(())));
        assert_eq!(outcome("denied"), Some(Err("Sign-in was denied".to_string())));
        assert!(matches!(outcome("expired"), Some(Err(e)) if e.contains("expired")));
        assert_eq!(
            super::device_outcome(
                &serde_json::json!({"status": "failed", "user_code": "BCDF-GHJK", "message": "Unknown device_code."}),
                "BCDF-GHJK"
            ),
            Some(Err("Sign-in failed: Unknown device_code.".to_string()))
        );
        assert!(matches!(super::device_outcome(&serde_json::json!({"status": "none"}), "BCDF-GHJK"), Some(Err(e)) if e.contains("cancelled")));
        // Another /login started a new code: this one won't be approved.
        assert!(matches!(
            super::device_outcome(&serde_json::json!({"status": "pending", "user_code": "XVJH-MZFF"}), "BCDF-GHJK"),
            Some(Err(e)) if e.contains("replaced")
        ));
    }

    #[test]
    fn needs_claim_only_for_a_project_nobody_owns() {
        assert!(super::needs_claim(&serde_json::json!({"id": "p1"})));
        assert!(super::needs_claim(&serde_json::json!({"id": "p1", "client": null})));
        assert!(super::needs_claim(&serde_json::json!({"id": "p1", "client": ""})));
        assert!(!super::needs_claim(&serde_json::json!({"id": "p1", "client": "docent"})));
        assert!(!super::needs_claim(&serde_json::json!({"id": "p1", "client": "studio"})));
        // The agent's own project is every client's, never docent's; one
        // marked so by an older docent is let go.
        assert!(!super::needs_claim(&serde_json::json!({"id": "p1", "system": true})));
        assert!(super::needs_release(&serde_json::json!({"id": "p1", "system": true, "client": "docent"})));
        assert!(!super::needs_release(&serde_json::json!({"id": "p1", "system": true})));
        assert!(!super::needs_release(&serde_json::json!({"id": "p1", "system": false, "client": "docent"})));
    }

    #[test]
    fn docent_lists_only_its_own_and_system_projects() {
        assert!(super::is_docents(&serde_json::json!({"id": "p1", "client": "docent"})));
        assert!(super::is_docents(&serde_json::json!({"id": "p1", "system": true, "client": ""})));
        assert!(!super::is_docents(&serde_json::json!({"id": "p1", "client": "studio"})));
        assert!(!super::is_docents(&serde_json::json!({"id": "p1"})));
    }

    use super::describe_agent;
    use serde_json::json;

    #[test]
    fn describes_what_the_agent_is_doing() {
        let health = |indexing: serde_json::Value| json!({ "status": "healthy", "indexing": indexing });
        let docs = |states: &[&str]| states.iter().map(|s| json!({ "status": s })).collect::<Vec<_>>();
        let idle = health(json!({ "status": "running", "queued": 0 }));
        assert_eq!(describe_agent(&json!({ "status": "healthy" }), None), "healthy");
        assert_eq!(describe_agent(&json!({ "status": "degraded" }), None), "degraded");
        assert_eq!(describe_agent(&idle, Some(&docs(&["indexed", "failed"]))), "healthy");
        // Out of the queue but not indexed yet: still indexing.
        assert_eq!(describe_agent(&idle, Some(&docs(&["indexed", "converting"]))), "indexing");
        assert_eq!(describe_agent(&idle, Some(&docs(&["pending"]))), "indexing");
        assert_eq!(describe_agent(&health(json!({ "status": "running", "queued": 3 })), None), "indexing");
        let scanning = health(json!({ "status": "running", "queued": 0, "workspace": { "scanning": true } }));
        assert_eq!(describe_agent(&scanning, Some(&[])), "healthy");
        assert_eq!(describe_agent(&health(json!({ "status": "failed" })), None), "indexing failed");
    }

    #[test]
    fn the_logo_is_the_lantern_beside_the_wordmark() {
        let logo = super::logo();
        let rows: Vec<String> = logo.iter().map(|r| r.iter().map(|c| c.ch).collect::<String>().trim_end().to_string()).collect();
        assert_eq!(rows[0], "  █▀█");
        assert_eq!(rows[1], format!("▀█████▀  {}", super::BANNER[0]));
        assert_eq!(rows[2], format!(" █████   {}", super::BANNER[1]));
        assert_eq!(rows[3], format!(" █▀█▀█   {}", super::BANNER[2]));
        assert_eq!(rows[4], "▀▀▀▀▀▀▀");
        // On the terminal's background, the lantern pink like the wordmark.
        assert_eq!(logo[0][0], super::LogoCell { ch: ' ', fg: None, bg: None });
        assert_eq!((logo[0][2].fg, logo[0][2].bg), (Some(super::PINK), None));
        assert_eq!(logo[1][9].fg, Some(super::PINK), "the wordmark");
        // Fire in both pixels of the middle row of the glass; over the frame
        // below it.
        assert_eq!((logo[2][2].ch, logo[2][2].fg), ('█', Some(super::FIRE)));
        assert_eq!((logo[3][2].ch, logo[3][2].fg, logo[3][2].bg), ('▀', Some(super::FIRE), Some(super::PINK)));
        assert_eq!(super::logo_ansi()[3].matches("\x1b[38;5;220;48;5;205m").count(), 2, "fire is 256-color yellow, 220");
        assert!(super::logo_ansi()[1].contains("\x1b[38;5;205m█"), "pink is 256-color slot 205");
    }

    #[test]
    fn the_installer_prints_the_same_banner() {
        let install = include_str!("../install.sh");
        for row in super::BANNER {
            assert!(install.contains(row), "install.sh is missing {:?}", row);
        }
    }

    #[test]
    fn a_model_served_both_ways_is_a_local_download_even_if_registered_as_cloud() {
        let model = serde_json::json!({"name": "qwen3.8-27b", "type": "remote", "cloud": true, "local": true});
        let registered = serde_json::json!({"downloaded": true, "enabled": false});
        let row = model_row(&model, Some(&registered), 16.0);
        assert!(row.local);
        assert!(!row.cloud, "off in the cloud, it reads as a local model");
        assert!(!row.downloaded, "the local copy is still to fetch");

        // Turned on in the cloud, it runs there.
        let on = serde_json::json!({"downloaded": true, "enabled": true});
        let row = model_row(&model, Some(&on), 16.0);
        assert!(row.cloud && row.enabled && !row.downloaded);
    }

    #[test]
    fn a_local_models_window_is_the_one_it_runs_with() {
        // Declared 262144, but loaded with what fits beside the other models:
        // a prompt sized to the catalog's window would be cut to fit.
        let model = serde_json::json!({"name": "qwen3.8-27b", "local": true, "context_length": 262144, "n_ctx": 65536});
        assert_eq!(model_row(&model, None, 64.0).context, Some(65536));
        // An older server, or a cloud model, says only what the catalog does.
        let model = serde_json::json!({"name": "qwen4-max", "type": "remote", "context_length": 262144, "n_ctx": null});
        assert_eq!(model_row(&model, None, 64.0).context, Some(262144));
    }

    #[test]
    fn a_model_the_project_runs_in_the_cloud_isnt_downloaded_when_signed_out() {
        // Signed out, the catalog no longer folds the cloud registration in:
        // its row reads local, but the project's entry is still remote.
        let model = serde_json::json!({"name": "qwen3.8-27b", "type": "local", "local": true});
        let row = model_row(&model, Some(&serde_json::json!({"type": "remote", "downloaded": true})), 16.0);
        assert!(!row.downloaded, "nothing of it is on disk");
        let on = model_row(&model, Some(&serde_json::json!({"type": "remote", "downloaded": true, "enabled": true})), 16.0);
        assert!(on.cloud && on.enabled);
    }

    #[test]
    fn weights_put_in_by_hand_count_but_a_projector_alone_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("Qwen").join("Qwen3-VL-4B");
        std::fs::create_dir_all(&model).unwrap();
        assert!(!has_weights(&model), "an empty folder holds no model");
        std::fs::write(model.join("mmproj-Qwen3-VL-4B-F16.gguf"), b"x").unwrap();
        assert!(!has_weights(&model), "a vision projector isn't the model");
        std::fs::write(model.join("Qwen3-VL-4B-Q4_K_M.gguf"), b"x").unwrap();
        assert!(has_weights(&model));
        std::fs::write(model.join("Qwen3-VL-4B-Q8_0.gguf.part"), b"x").unwrap();
        assert!(!has_weights(&model), "a download still under way");
    }

    #[test]
    fn a_cloud_only_model_stays_cloud() {
        let model = serde_json::json!({"name": "minimax-m3", "type": "remote"});
        let row = model_row(&model, Some(&serde_json::json!({"downloaded": true})), 16.0);
        assert!(row.cloud && !row.local && row.downloaded);
    }

    #[test]
    fn an_agent_without_the_local_flag_reads_as_before() {
        let model = serde_json::json!({"name": "gemma4-e2b", "type": "local"});
        let row = model_row(&model, Some(&serde_json::json!({"downloaded": true, "enabled": true})), 16.0);
        assert!(!row.cloud && !row.local && row.downloaded && row.enabled);
    }

    #[test]
    fn a_model_fits_under_four_fifths_of_the_memory() {
        let model = |size: f64| serde_json::json!({"name": "m", "type": "local", "local": true, "param_size_b": size});
        assert!(model_row(&model(9.0), None, 16.0).fits);
        assert!(!model_row(&model(27.0), None, 16.0).fits, "27B in 16GB doesn't fit");
        assert!(model_row(&serde_json::json!({"name": "m", "local": true}), None, 16.0).fits, "an unknown size is taken to fit");
    }

    #[test]
    fn the_cloud_copy_is_offered_only_for_a_model_served_both_ways() {
        let row = model_row(&serde_json::json!({"name": "q", "type": "local", "local": true, "cloud": true}), None, 16.0);
        assert!(row.cloud_ready && !row.cloud, "offered, not yet running there");
        let row = model_row(&serde_json::json!({"name": "s", "type": "remote", "cloud": true}), None, 16.0);
        assert!(!row.cloud_ready, "a cloud-only model has no copy to offer instead");
    }
}
