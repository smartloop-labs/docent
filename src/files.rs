//! Files a reply hands over, written into the working folder.
//!
//! The agent answers in text: asked to make a project, it shows the files
//! rather than writing them. A prompt that asks for something to be made
//! carries `HINT`, so the reply gives each new file whole, as a `cat > path`
//! heredoc in a shell block (or, as models also write it, a fenced block
//! with its path on the line above), and each change to a file that's there
//! as an `edit` block of SEARCH/REPLACE pairs; `extract` finds those, and the TUI
//! shows each as a diff and writes it, asking before it replaces a file
//! that's already there. A skill is a file like any other, under
//! `.docent/skills/`, which docent hands on to the framework.
//! Work that isn't a file, such as a commit, comes as a shell block with
//! no path; `commands` finds those, and the TUI runs them in the folder.

use crate::lookup;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Told to the agent with a prompt that asks for something to be made.
pub const HINT: &str = "If your answer creates or changes files, start with a line or two on what the \
files below do and why, then give every change: a change you only describe isn't made. Change a file that's \
there with an edit block, never by giving it again whole: a fenced block marked `edit` with the file's path \
after it (```` ```edit src/app.js ````), holding one or more pairs of a line `<<<<<<< SEARCH`, the lines to \
change copied exactly from the file with a line or two around them so they're found once, a line `=======`, \
the lines to put in their place, and a line `>>>>>>> REPLACE`. Every change to a file comes this way, the \
last and the smallest too, such as a line of the README after the code: a fenced `edit` block of its own with \
the file's path in the fence, all of one file's pairs in the one block, and the three marker lines written \
exactly as here, angle brackets and all. Nothing else is read as a change, so it isn't made: no pairs outside \
a fence or indented under a numbered step, no path left to the sentence above, no markers of your own. Copy \
the lines as the file has them, without the line numbers `explore` shows. Give only the lines that change and a little around them, never the rest of \
the file. Give a new file whole with a shell heredoc in a fenced block marked `sh`: a line \
`cat > path/to/file <<'EOF'`, with the path relative to the working folder, then the file's complete contents, \
then `EOF` alone on its line; never a comment such as `// ... rest unchanged` in place of lines. When a block's \
contents hold a line of three backticks, open and close it with four. Include every change the request \
needs, such as the manifest when the code uses a new dependency. I'm shown each change as a diff and the files \
are written for me from those blocks, so don't tell me to create or edit them by hand. Asked to make \
or save a skill, write it as a new file, to `.docent/skills/<name>/SKILL.md`: frontmatter with its `name` and a \
one-line `description` of when to use it, then its instructions. Something to do in the folder that isn't a \
file, such as committing or pushing to git, installing a dependency or running the tests, you do by giving the \
shell commands for it in a fenced block marked `sh`: they're run for me in the working folder, in order, after \
the files are written, and their output comes back to you with my next message. So never say you can't run \
commands or reach git: give the commands. Use the folder's real values in them, such as its git branch and \
remote as given below, never a placeholder like `<your-username>`; something you'd need and don't have, such as \
a remote that isn't set, ask me for instead. A command that keeps running until it's stopped, such as a dev \
server or a watcher, you give with `&` at its end, as `npm run dev &`, in a block of its own: it's started in \
the background, and what comes after doesn't wait for it.";

/// A change to a file that's there, as an edit block of just the lines
/// that change, shown to the agent with `HINT` and again when a change is
/// asked for over.
pub const EDIT_EXAMPLE: &str = "For example, to change the speed in `src/app.js`, give just those lines:\n\n```edit src/app.js\n<<<<<<< SEARCH\nconst speed = 3;\n\nfunction tick(x) {\n=======\nconst speed = 5;\n\nfunction tick(x) {\n>>>>>>> REPLACE\n```\n\nA second change, however small, to that file or another, is written the same way, never loosely:\n\n```edit README.md\n<<<<<<< SEARCH\nRuns at speed 3.\n=======\nRuns at speed 5.\n>>>>>>> REPLACE\n```";

/// Files at a folder's top that say it's a code project, and its kind.
const MARKERS: [(&str, &str); 14] = [
    ("Cargo.toml", "Rust"),
    ("package.json", "JavaScript/TypeScript"),
    ("pyproject.toml", "Python"),
    ("requirements.txt", "Python"),
    ("setup.py", "Python"),
    ("go.mod", "Go"),
    ("pom.xml", "Java"),
    ("build.gradle", "Java/Kotlin"),
    ("build.gradle.kts", "Kotlin"),
    ("Gemfile", "Ruby"),
    ("composer.json", "PHP"),
    ("Package.swift", "Swift"),
    ("CMakeLists.txt", "C/C++"),
    ("mix.exs", "Elixir"),
];

/// Folders of build output and dependencies, never the project's own code.
const SKIPPED: [&str; 10] =
    ["target", "node_modules", "dist", "build", ".venv", "venv", "__pycache__", "vendor", ".out", ".docent"];

/// Extensions of build output and debug symbols: compiled code, libraries
/// and the like, which `explore` neither lists nor reads. Documents, such as
/// a PDF, aren't among them: the agent reads those with its own tool.
const BINARIES: [&str; 22] = [
    "pdb", "ilk", "idb", "exp", "pch", "gch", "obj", "o", "a", "lib", "so", "dylib", "dll", "exe", "rlib",
    "rmeta", "class", "jar", "pyc", "pyo", "wasm", "dSYM",
];

/// Whether `path` is build output or debug symbols, by its extension.
fn is_binary(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| BINARIES.iter().any(|b| b.eq_ignore_ascii_case(ext)))
}

/// How searching the project treats a file or folder, by its name.
#[derive(Debug, PartialEq)]
pub enum Guard {
    /// Searched.
    Open,
    /// Left out of a search of the folder above it, as build output,
    /// dependencies or lockfiles only bury the project's own code; still
    /// searched when asked for by its path or a glob.
    Noise,
    /// Never searched, however it's asked for: it may hold keys, tokens or
    /// passwords, or a repository's own history and config.
    Secret,
}

/// Folders searched never: version control, and where keys and logins
/// are kept.
const SECRET_DIRS: [&str; 8] = [".git", ".hg", ".svn", ".ssh", ".aws", ".gnupg", ".docker", ".kube"];
/// Files searched never, by their whole name.
const SECRET_FILES: [&str; 17] = [
    ".npmrc",
    ".pypirc",
    ".netrc",
    ".git-credentials",
    ".htpasswd",
    ".pgpass",
    ".envrc",
    ".vault-token",
    ".s3cfg",
    ".boto",
    "kubeconfig",
    "secrets.yaml",
    "secrets.yml",
    "application_default_credentials.json",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
];
/// SSH keys by how their name starts: `id_dsa`, and the rest of
/// `SECRET_FILES` named `id_` with their `.pub` and `_sk` forms.
const KEY_STARTS: [&str; 1] = ["id_dsa"];
/// Files searched never, by how their name ends.
const SECRET_ENDINGS: [&str; 13] = [
    ".pem",
    ".key",
    ".p12",
    ".pfx",
    ".p8",
    ".ppk",
    ".keystore",
    ".jks",
    ".tfstate",
    ".tfstate.backup",
    ".tfvars",
    ".tfvars.json",
    ".kdbx",
];
/// Endings of a `.env` file that holds no secrets, only their names,
/// after a `.`, `_` or `-`.
const ENV_EXAMPLES: [&str; 4] = ["example", "sample", "template", "dist"];
/// Folders left out of a search besides `SKIPPED`: tools' caches and
/// state.
const NOISE_DIRS: [&str; 10] =
    [".idea", ".gradle", ".next", ".cache", "Pods", ".terraform", ".tox", ".mypy_cache", ".pytest_cache", ".turbo"];
/// Lockfiles: long, generated, and matching every dependency's name.
const LOCKFILES: [&str; 7] =
    ["Cargo.lock", "package-lock.json", "yarn.lock", "pnpm-lock.yaml", "poetry.lock", "Gemfile.lock", "composer.lock"];
/// Endings of generated files: minified code and source maps.
const NOISE_ENDINGS: [&str; 3] = [".min.js", ".min.css", ".map"];

/// How a search treats the file or folder `name`.
pub fn guard(name: &str, is_dir: bool) -> Guard {
    let lower = name.to_lowercase();
    // A worktree's or a submodule's `.git` is a file, pointing at the
    // repository: as shut as the folder.
    if SECRET_DIRS.contains(&lower.as_str()) {
        return Guard::Secret;
    }
    if is_dir {
        if SKIPPED.contains(&name) || NOISE_DIRS.contains(&name) {
            return Guard::Noise;
        }
        return Guard::Open;
    }
    // `.env`, `.env.local`, `.env_dev`, `.env-prod`, `prod.env`: not
    // `.env.example` or `.env_sample`, nor `.environment.ts`.
    let example = ENV_EXAMPLES.iter().any(|e| [".", "_", "-"].iter().any(|s| lower.ends_with(&format!("{s}{e}"))));
    let env = lower == ".env"
        || ((lower.starts_with(".env.") || lower.starts_with(".env_") || lower.starts_with(".env-") || lower.ends_with(".env"))
            && !example);
    let key = SECRET_FILES.iter().any(|f| lower == *f || (f.starts_with("id_") && lower.starts_with(f)))
        || KEY_STARTS.iter().any(|f| lower.starts_with(f))
        || SECRET_ENDINGS.iter().any(|e| lower.ends_with(e))
        || (lower.starts_with("credentials") && lower.ends_with(".json"))
        || ((lower.starts_with("service-account") || lower.starts_with("service_account")) && lower.ends_with(".json"));
    if env || key {
        return Guard::Secret;
    }
    if LOCKFILES.contains(&name) || NOISE_ENDINGS.iter().any(|e| lower.ends_with(e)) {
        return Guard::Noise;
    }
    Guard::Open
}

/// Most of the project's files listed for the agent.
const LISTED: usize = 200;
/// Characters of file contents sent with a prompt when nothing better is
/// known of the model's window: what a 32k-token local model takes.
pub const DEFAULT_BUDGET: usize = 32_000;
/// Fewest characters of file contents one `explore` call returns, however
/// narrow the window: two excerpts' worth.
pub const LEAST_BUDGET: usize = 4_000;
/// Most characters of file contents sent with one prompt, however wide the
/// model's window: a turn's worth of reading, not the whole disk.
pub const MOST_BUDGET: usize = 400_000;

/// Characters of file contents one `explore` call may return for a model
/// with a `window` of tokens: a character a token. Code runs three to four
/// characters a token, so a read takes about a third of the window, leaving
/// the rest for the system prompt, the tools, what was read before, and the
/// answer. At two characters a token a read filled the whole window, and an
/// 8k-token model was given 60k characters: the prompt no longer fit, and
/// the model failed without a word.
pub fn budget_for(window: Option<u64>) -> usize {
    match window {
        Some(tokens) => usize::try_from(tokens).unwrap_or(usize::MAX).clamp(LEAST_BUDGET, MOST_BUDGET),
        None => DEFAULT_BUDGET,
    }
}

/// The kind of code project `root` is, from the files at its top.
pub fn project_kind(root: &Path) -> Option<&'static str> {
    MARKERS.iter().find(|(marker, _)| root.join(marker).is_file()).map(|(_, kind)| *kind)
}

/// Extensions of source that runs as it is, with no manifest beside it:
/// `(extension, kind)`.  Rust and Go are left out, as theirs builds only in a
/// project (see `NEEDS_MANIFEST`).
const SCRIPTS: [(&str, &str); 14] = [
    ("sh", "Shell"),
    ("bash", "Shell"),
    ("zsh", "Shell"),
    ("fish", "Shell"),
    ("py", "code"),
    ("js", "code"),
    ("mjs", "code"),
    ("ts", "code"),
    ("rb", "code"),
    ("pl", "code"),
    ("lua", "code"),
    ("php", "code"),
    ("ps1", "code"),
    ("swift", "code"),
];

/// Top-level entries looked at for a script, at most: a folder of thousands
/// of files isn't walked to learn what it is.
const SCRIPT_SCAN: usize = 400;

/// The kind of a folder that holds scripts and no manifest, from the files
/// at its top: a repository of shell scripts is a code project too, though
/// nothing in it says so by name.  "Shell" when a shell script is among them,
/// else "code"; none for a folder of documents.
pub fn script_kind(root: &Path) -> Option<&'static str> {
    let mut found = None;
    for entry in fs::read_dir(root).ok()?.flatten().take(SCRIPT_SCAN) {
        let path = entry.path();
        let hidden = path.file_name().and_then(|n| n.to_str()).is_none_or(|n| n.starts_with('.'));
        if hidden || !path.is_file() {
            continue;
        }
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else { continue };
        match SCRIPTS.iter().find(|(e, _)| e.eq_ignore_ascii_case(ext)) {
            Some((_, "Shell")) => return Some("Shell"),
            Some((_, kind)) => found = Some(*kind),
            None => {}
        }
    }
    found
}

/// Languages whose source doesn't build without a manifest beside it:
/// `(extension, manifest, language)`.
const NEEDS_MANIFEST: [(&str, &str, &str); 2] = [("rs", "Cargo.toml", "Rust"), ("go", "go.mod", "Go")];

/// The manifest `written` needs and `root` hasn't, with its language: Rust
/// or Go source written into a folder that isn't a project yet, as a small
/// model leaves it.
pub fn missing_manifest(root: &Path, written: &[String]) -> Option<(&'static str, &'static str)> {
    if project_kind(root).is_some() {
        return None;
    }
    written.iter().find_map(|path| {
        let ext = Path::new(path).extension()?.to_str()?;
        NEEDS_MANIFEST.iter().find(|(e, _, _)| *e == ext).map(|(_, manifest, lang)| (*manifest, *lang))
    })
}

/// Least room left for one more file's contents to be worth reading.
const EXCERPT_MIN: usize = 1_500;

/// The name of the tool the agent reads the project with.
pub const EXPLORE_TOOL: &str = "explore";

/// Characters of one manifest or README the overview shows, at most.
const OVERVIEW_DOC: usize = 6_000;
/// Top-level docs the overview shows with the manifests.
const READMES: [&str; 4] = ["README.md", "README", "readme.md", "README.txt"];

/// What the agent is told of a code project with a prompt: the kind of
/// project, where it is and its git state, and that `explore` reads the
/// code, a tool like its others, used as the request needs. Nothing of the
/// files' contents: the agent asks for what the request needs, rather than
/// docent guessing it from the prompt's words.
pub fn project_brief(root: &Path, kind: &str) -> String {
    let mut text = format!(
        "I'm working in the {} project at {}. This is about that project, not a general question: answer from \
         its files. For what they and your own knowledge don't tell, or may have out of date, such as a \
         library's current API or an error message, call the `web_search` tool, and `web_fetch` to read a page by its URL, not curl or wget. To read its code, \
         call the `{tool}` tool when you need it: with no arguments for an overview of the codebase (its files, \
         manifests and README), or with the `paths` to read. To find where something is defined or used, call `{grep}` with a pattern \
         rather than running rg or grep in the shell, then read around what it finds with `{tool}`. An image is opened with `{image}` and a PDF read \
         with `{pdf}`, not with `{tool}`; `{write}` makes a PDF. When I ask for code \
         or a change, answer with the code itself, not a description of it: change the project's files where the \
         request fits them, keeping what they already do unless I ask otherwise. Read only the parts of a large \
         file you need, by its lines, and change it with edit blocks quoting the lines you read.\n",
        kind,
        root.display(),
        tool = EXPLORE_TOOL,
        grep = crate::search::TOOL,
        image = crate::media::IMAGE_TOOL,
        pdf = crate::media::PDF_READ_TOOL,
        write = crate::media::PDF_WRITE_TOOL,
    );
    if let Some(git) = git_state(root) {
        text.push_str("\nIts git state:\n```\n");
        text.push_str(&git);
        text.push_str("\n```\n");
    }
    text
}

/// Files one walk of a folder collects, at most: a folder with more isn't
/// read through to the end to be listed.
const WALKED: usize = 5_000;

/// The files under `dir` of `root` (`""` for all of it), relative to `root`
/// and with `/` separators: hidden folders but the project's `.docent/`,
/// `.gitignore`d files, build output, debug symbols and dependencies left
/// out; the manifests first,
/// then by path. At most `WALKED` of them, with whether there were more. In the home
/// folder, or one holding it, only the top level of `dir`: it holds
/// everything its owner has, not one project's files.
fn project_files(root: &Path, dir: &str) -> (Vec<String>, bool) {
    let depth = crate::docent::refusal(root).map(|_| 1);
    let mut walk = ignore::WalkBuilder::new(root.join(dir))
        .require_git(false)
        .max_depth(depth)
        .filter_entry(|e| e.depth() == 0 || !SKIPPED.contains(&e.file_name().to_string_lossy().as_ref()))
        .build()
        .flatten()
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .filter_map(|e| e.path().strip_prefix(root).ok().map(|p| p.to_string_lossy().replace('\\', "/")))
        .filter(|p| !is_binary(p));
    let mut paths: Vec<String> = walk.by_ref().take(WALKED).collect();
    let mut more = walk.next().is_some();
    // The project's own `.docent/`, hidden as it is: its skills are the
    // project's too. Not in the home folder, where `.docent/` holds every
    // project's data, not this one's.
    if dir.is_empty() && depth.is_none() && root.join(crate::docent::DIR).is_dir() {
        let (docent, over) = project_files(root, crate::docent::DIR);
        let room = WALKED.saturating_sub(paths.len());
        more |= over || docent.len() > room;
        paths.extend(docent.into_iter().take(room));
    }
    let is_manifest = |p: &str| MARKERS.iter().any(|(m, _)| *m == p);
    paths.sort_by_key(|p| (!is_manifest(p), p.clone()));
    (paths, more)
}

/// `explore` with no paths: an overview of the folder at `root`, for the
/// agent to decide from what to read. What kind of project it is, its
/// files with their sizes (lines for text, bytes otherwise), and the
/// contents of its manifests and README, each cut at `OVERVIEW_DOC`.
pub fn explore_overview(root: &Path) -> String {
    let (paths, more) = project_files(root, "");
    let count = if more { format!("over {}", paths.len()) } else { paths.len().to_string() };
    let mut text = match project_kind(root) {
        Some(kind) => format!("A {} project at {}, {} files.\n", kind, root.display(), count),
        None if paths.is_empty() => format!("{} is empty.\n", root.display()),
        None if crate::docent::refusal(root).is_some() => format!(
            "{} is the home folder, no project: only the {} files at its top are listed, not what's in its folders.\n",
            root.display(),
            count
        ),
        None => format!("A folder at {}, {} files, with no build manifest.\n", root.display(), count),
    };
    if paths.is_empty() {
        return text;
    }
    text.push_str("\nFiles:\n");
    for path in paths.iter().take(LISTED) {
        let size = match fs::read(root.join(path)) {
            Ok(bytes) if !bytes.contains(&0) => format!("{} lines", bytes.iter().filter(|b| **b == b'\n').count()),
            Ok(bytes) => format!("{} bytes", bytes.len()),
            Err(_) => "unreadable".to_string(),
        };
        text.push_str(&format!("- {} ({})\n", path, size));
    }
    if more || paths.len() > LISTED {
        let rest = paths.len().saturating_sub(LISTED);
        let rest = if more { format!("over {}", rest) } else { rest.to_string() };
        text.push_str(&format!(
            "- …and {} more; `{}` with a folder's path lists its files, and `{}` finds code by a pattern\n",
            rest,
            EXPLORE_TOOL,
            crate::search::TOOL
        ));
    }
    let docs = MARKERS.iter().map(|(m, _)| *m).chain(READMES).filter(|p| root.join(p).is_file());
    let mut seen = Vec::new();
    for path in docs {
        let Ok(content) = fs::read_to_string(root.join(path)) else { continue };
        // A case-insensitive file system finds `README.md` twice.
        if seen.contains(&content) {
            continue;
        }
        let body = cut(&content, OVERVIEW_DOC).trim_end();
        let note = if body.len() < content.trim_end().len() { " (its start)" } else { "" };
        let fence = if body.contains("```") { "````" } else { "```" };
        text.push_str(&format!("\n`{}`{}\n{}\n{}\n{}\n", path, note, fence, body, fence));
        seen.push(content);
    }
    text.push_str(&format!(
        "\nRead the files the request concerns with `{}` and their `paths`; a large one by its lines, as \
         `src/app.rs:120-260`.\n",
        EXPLORE_TOOL
    ));
    text
}

/// What `explore` with paths read: the text for the agent, and the files it
/// was given whole, which a reply may give back whole.
pub struct Explored {
    pub text: String,
    pub whole: Vec<String>,
    /// Files and folders of the call read now, not on an earlier one.
    pub new: usize,
    /// Those left out as read already.
    pub again: usize,
    /// Each path not read and why, by kind: `secret`, `outside`,
    /// `missing`, `binary`, `not_text` or `unreadable`, for the reply's
    /// line, as grep's refusals are.
    pub refused: Vec<(String, &'static str)>,
}

/// What a turn's `explore` calls have read so far, as a walk of a tree
/// keeps the nodes it has been to, and how often: a file's lines, or a
/// folder's listing, are given once, and asked for again the agent is
/// pointed at what it hasn't read. They're given a second time, and no
/// more, when another call has read something since: the first result may
/// be out of a small model's window by then. A file changed since is new
/// again.
#[derive(Default)]
pub struct Seen {
    /// By relative path, a folder's ending in `/`.
    read: std::collections::HashMap<String, Visit>,
    /// The calls so far that read something.
    calls: u64,
}

/// One file or folder of the walk.
struct Visit {
    /// A hash of what was there.
    hash: u64,
    /// The lines given, both ends kept, sorted.
    spans: Vec<(usize, usize)>,
    /// The call that last gave any of it, counted as `Seen::calls` is.
    at: u64,
    /// Given a second time already.
    again: bool,
}

impl Seen {
    /// The first of `path`'s lines `first` to `last` not given yet, when
    /// it's still as `hash` saw it; `None` once they all were. A span of no
    /// lines counts as given when the file was read at all.
    fn unread(&self, path: &str, hash: u64, first: usize, last: usize) -> Option<usize> {
        let Some(visit) = self.read.get(path).filter(|v| v.hash == hash) else {
            return Some(first);
        };
        let mut next = first;
        // Sorted by where they start, each span moves `next` past its end.
        for &(from, to) in &visit.spans {
            if from > next {
                break;
            }
            next = next.max(to + 1);
        }
        (next <= last).then_some(next)
    }

    /// Whether `path`, read already, is given once more: not asked for
    /// straight after it was given, and not a third time.
    fn once_more(&mut self, path: &str) -> bool {
        let calls = self.calls;
        match self.read.get_mut(path) {
            Some(visit) if !visit.again && visit.at < calls => {
                visit.again = true;
                true
            }
            _ => false,
        }
    }

    /// `path`, as `hash` sees it, had its lines `first` to `last` given.
    fn add(&mut self, path: &str, hash: u64, first: usize, last: usize) {
        let at = self.calls + 1;
        let visit = self.read.entry(path.to_string()).or_insert(Visit { hash, spans: Vec::new(), at, again: false });
        if visit.hash != hash {
            *visit = Visit { hash, spans: Vec::new(), at, again: false };
        }
        visit.at = at;
        if first <= last {
            visit.spans.push((first, last));
            visit.spans.sort();
        }
    }
}

fn hash_of(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// `path`, or `path:START-END`, as the agent asks for it: the relative path
/// and the 1-based lines, both ends kept.
fn explore_target(asked: &str) -> (&str, Option<(usize, usize)>) {
    if let Some((path, lines)) = asked.rsplit_once(':')
        && let Some((a, b)) = lines.split_once('-')
        && let (Ok(a), Ok(b)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>())
        && a >= 1
        && b >= a
    {
        return (path, Some((a, b)));
    }
    (asked, None)
}

/// `path` relative to `root`, when it's an absolute path inside it: as
/// given, or with the folder's real path, links resolved.
pub(crate) fn within(root: &Path, path: &str) -> Option<String> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return None;
    }
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let rest = path.strip_prefix(root).ok().or_else(|| path.strip_prefix(real(root)).ok())?;
    Some(rest.to_string_lossy().replace('\\', "/"))
}

/// A path the agent `asked` for, made safe to read under `root`: the path
/// relative to `root`, with `/` separators, and the full path. Or why it
/// isn't read, for the agent: it isn't relative and inside the folder, or
/// it's a link leading outside it. The tools that read the project all
/// take their paths through here.
pub fn resolve(root: &Path, asked: &str) -> Result<(String, PathBuf), &'static str> {
    // Models give back the folder's full path, as the prompt shows it:
    // one inside the folder is read by its relative path.
    let relative = within(root, asked);
    let path = relative.as_deref().unwrap_or(asked).trim_end_matches('/');
    let safe = !path.is_empty()
        && Path::new(path).components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    if !safe {
        return Err("give a path relative to the project folder, inside it");
    }
    let full = root.join(path);
    // A link inside the folder to a file outside it isn't read either.
    let real_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    if full.canonicalize().is_ok_and(|real| !real.starts_with(&real_root)) {
        return Err("it leads outside the project folder");
    }
    Ok((path.to_string(), full))
}

/// Whether `path` of `root`, found at `full`, is a secret or inside one,
/// by its own name or by where a link in it leads: never read or searched,
/// however it's asked for.
pub fn is_secret(root: &Path, path: &str, full: &Path) -> bool {
    let is_dir = full.is_dir();
    let named = |path: &str| {
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        parts.iter().enumerate().any(|(i, name)| guard(name, i + 1 < parts.len() || is_dir) == Guard::Secret)
    };
    if named(path) {
        return true;
    }
    let real_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    full.canonicalize()
        .ok()
        .and_then(|real| real.strip_prefix(&real_root).ok().map(|rest| rest.to_string_lossy().replace('\\', "/")))
        .is_some_and(|rest| named(&rest))
}

/// Said of a path that `is_secret`, by the tools that refuse it.
pub const SECRET: &str = "it may hold secrets, such as keys or passwords";

/// `explore` with `paths`: each file's contents, numbered by line, as far as
/// `budget` characters go, half of it at most for one file; a folder's
/// files listed. Paths are relative to `root` and stay in it.
#[cfg(test)]
pub fn explore_files(root: &Path, paths: &[String], budget: usize) -> Explored {
    explore_walk(root, paths, budget, &mut Seen::default())
}

/// `explore_files`, as one step of a turn's walk of the project: what
/// `seen` holds as read already isn't given again, and what's read is
/// added to it.
pub fn explore_walk(root: &Path, paths: &[String], budget: usize, seen: &mut Seen) -> Explored {
    let (mut new, mut again) = (0, 0);
    let each = (budget / 2).max(EXCERPT_MIN);
    let mut room = budget;
    let (mut text, mut whole, mut refused) = (String::new(), Vec::new(), Vec::new());
    for asked in paths {
        let asked = asked.trim().trim_start_matches("./");
        let (path, lines) = explore_target(asked);
        let (path, full) = match resolve(root, path) {
            Ok(found) => found,
            Err(why) => {
                text.push_str(&format!("\n`{}`: not read; {}\n", asked, why));
                refused.push((asked.to_string(), "outside"));
                continue;
            }
        };
        let path = path.as_str();
        if is_secret(root, path, &full) {
            text.push_str(&format!("\n`{}`: not read; {}\n", asked, SECRET));
            refused.push((asked.to_string(), "secret"));
            continue;
        }
        if is_binary(path) {
            text.push_str(&format!("\n`{}`: build output or debug symbols, not read\n", asked));
            refused.push((asked.to_string(), "binary"));
            continue;
        }
        if full.is_dir() {
            let (inside, more) = project_files(root, path);
            let (key, hash) = (format!("{}/", path), hash_of(inside.join("\n").as_bytes()));
            if seen.unread(&key, hash, 1, 0).is_none() && !seen.once_more(&key) {
                again += 1;
                text.push_str(&format!("\n`{}/`: already listed, above, and nothing in it has been added or removed since; not sent again\n", path));
                continue;
            }
            seen.add(&key, hash, 1, 0);
            new += 1;
            let count = if more { format!("over {}", inside.len()) } else { inside.len().to_string() };
            text.push_str(&format!("\n`{}/` holds {} files:\n", path, count));
            for p in inside.iter().take(LISTED) {
                text.push_str(&format!("- {}\n", p));
            }
            continue;
        }
        let content = match fs::read(&full) {
            Ok(bytes) if bytes.contains(&0) => {
                // An image or a PDF has a tool of its own.
                let with = crate::media::tool_for(&full).map_or_else(String::new, |tool| format!("; read it with `{}`", tool));
                text.push_str(&format!("\n`{}`: not text ({} bytes){}\n", path, bytes.len(), with));
                refused.push((asked.to_string(), "not_text"));
                continue;
            }
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) => {
                text.push_str(&format!("\n`{}`: not read ({})\n", path, e));
                let kind = if e.kind() == std::io::ErrorKind::NotFound { "missing" } else { "unreadable" };
                refused.push((asked.to_string(), kind));
                continue;
            }
        };
        let all: Vec<&str> = content.lines().collect();
        let (first, last) = lines.map_or((1, all.len()), |(a, b)| (a, b.min(all.len())));
        // Been here already, and the file is as it was: on to what's left.
        let hash = hash_of(content.as_bytes());
        if seen.unread(path, hash, first, last).is_none() && !seen.once_more(path) {
            again += 1;
            let which = if first == 1 && last >= all.len() { String::new() } else { format!(" lines {}-{}", first, last) };
            let rest = match seen.unread(path, hash, 1, all.len()) {
                Some(next) => format!("; lines you haven't read start at `{}:{}-…`", path, next),
                None => "; you have the whole file".to_string(),
            };
            text.push_str(&format!(
                "\n`{}`{}: already read, above, and not changed since; not sent again{}\n",
                path, which, rest
            ));
            continue;
        }
        if room < EXCERPT_MIN {
            text.push_str(&format!("\n`{}`: not read, as this call read as much as fits; ask for it again\n", asked));
            continue;
        }
        let limit = each.min(room);
        let mut body = String::new();
        let mut shown_to = first.saturating_sub(1);
        for (i, line) in all.iter().enumerate().take(last).skip(first.saturating_sub(1)) {
            let numbered = lookup::numbered(i + 1, line);
            if body.len() + numbered.len() > limit {
                break;
            }
            body.push_str(&numbered);
            shown_to = i + 1;
        }
        room = room.saturating_sub(body.len());
        seen.add(path, hash, first, shown_to);
        new += 1;
        let complete = first == 1 && shown_to >= all.len();
        let note = if complete {
            whole.push(path.to_string());
            format!("{} lines, whole", all.len())
        } else if shown_to < first {
            format!("{} lines; nothing in lines {}-{}", all.len(), first, last)
        } else {
            let more = if shown_to < last { format!("; ask for `{}:{}-…` for more", path, shown_to + 1) } else { String::new() };
            format!("lines {}-{} of {}{}, for reference: don't give this file back whole", first, shown_to, all.len(), more)
        };
        let fence = if body.contains("```") { "````" } else { "```" };
        let lang = path.rsplit_once('.').map_or("", |(_, ext)| ext);
        text.push_str(&format!("\n`{}` ({})\n{}{}\n{}{}\n", path, note, fence, lang, body, fence));
    }
    if text.is_empty() {
        text = format!("No paths given; call `{}` with none for the overview, or with `paths` to read files.", EXPLORE_TOOL);
    } else {
        text.push_str(&format!("\n{}\n", lookup::NUMBERS_NOTE));
    }
    if new > 0 {
        seen.calls += 1;
    }
    if new == 0 && again > 0 {
        text.push_str(&format!("\nNothing new was read. Don't ask for these again: call `{}` for files or lines you haven't read, or answer from what you have.\n", EXPLORE_TOOL));
    }
    Explored { text: text.trim_start().to_string(), whole, new, again, refused }
}

/// The folder's git branch, remotes and changed files, as `git status
/// --short --branch` and `git remote -v` print them, for commands that
/// commit or push; `None` where it isn't a repository, or git is missing.
fn git_state(root: &Path) -> Option<String> {
    if !root.join(".git").exists() {
        return None;
    }
    let run = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim_end().to_string())
    };
    let status = run(&["status", "--short", "--branch"])?;
    let mut lines: Vec<&str> = status.lines().collect();
    let more = lines.len().saturating_sub(GIT_STATUS_LINES + 1);
    lines.truncate(GIT_STATUS_LINES + 1);
    let mut text = lines.join("\n");
    if more > 0 {
        text.push_str(&format!("\n… and {} more changed files", more));
    }
    match run(&["remote", "-v"]) {
        Some(remotes) if !remotes.is_empty() => {
            text.push('\n');
            text.push_str(&remotes);
        }
        _ => text.push_str("\n(no remote is set)"),
    }
    Some(text)
}

/// Changed files the git state lists, at most.
const GIT_STATUS_LINES: usize = 40;

/// Tools looked for on `PATH`, so commands use the ones the machine has:
/// its package manager above all (`apt-get` or `brew`, `dnf` or `pacman`).
const TOOLS: [&str; 34] = [
    "git", "gh", "apt-get", "dnf", "yum", "pacman", "zypper", "apk", "brew", "port", "nix", "winget", "choco",
    "scoop", "cargo", "rustup", "node", "npm", "pnpm", "yarn", "bun", "deno", "python3", "python", "pip3", "uv",
    "go", "java", "mvn", "gradle", "make", "cmake", "docker", "podman",
];

/// Environment variables worth knowing for commands: the locale, the
/// active toolchains and virtual environments, and whether it's CI or WSL.
/// A fixed list, never the whole environment, which holds tokens and keys.
const ENV_VARS: [&str; 18] = [
    "LANG", "LC_ALL", "TERM", "VIRTUAL_ENV", "CONDA_DEFAULT_ENV", "PYENV_VERSION", "NVM_BIN", "NODE_ENV",
    "GOPATH", "GOROOT", "CARGO_HOME", "RUSTUP_TOOLCHAIN", "JAVA_HOME", "ANDROID_HOME", "CI", "WSL_DISTRO_NAME",
    "container", "XDG_SESSION_TYPE",
];

/// The machine the reply's commands run on, told to the agent ahead of a
/// prompt that works in a folder, so its commands fit it: the OS and its
/// version, the architecture, the shell they run with, the user, the tools
/// on `PATH` and a few environment variables. Worked out once.
pub fn system_context() -> &'static str {
    static TEXT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TEXT.get_or_init(|| {
        let os = sysinfo::System::long_os_version().unwrap_or_else(|| std::env::consts::OS.to_string());
        let kernel = sysinfo::System::kernel_version().map(|k| format!(", kernel {}", k)).unwrap_or_default();
        let shell = command_shell().join(" ");
        let mut text = format!(
            "The machine my commands run on:\n- OS: {} ({}{})\n- Shell: commands run with `{}`\n",
            os,
            std::env::consts::ARCH,
            kernel,
            shell
        );
        let user = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).ok();
        let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).ok();
        match (user, home) {
            (Some(u), Some(h)) => text.push_str(&format!("- User: {}, home {}\n", u, h)),
            (Some(u), None) => text.push_str(&format!("- User: {}\n", u)),
            (None, Some(h)) => text.push_str(&format!("- Home: {}\n", h)),
            (None, None) => {}
        }
        let found: Vec<&str> = TOOLS.iter().copied().filter(|t| on_path(t)).collect();
        if !found.is_empty() {
            text.push_str(&format!("- On PATH: {}\n", found.join(", ")));
        }
        let vars: Vec<String> = ENV_VARS
            .iter()
            .filter_map(|v| std::env::var(v).ok().filter(|x| !x.is_empty()).map(|x| format!("{}={}", v, x)))
            .collect();
        if !vars.is_empty() {
            text.push_str(&format!("- Environment: {}\n", vars.join(", ")));
        }
        text.push_str(
            "Give commands for this machine: its shell, and its package manager rather than another OS's.\n",
        );
        if cfg!(windows) {
            text.push_str(
                "Commands are PowerShell, not bash: Get-ChildItem, Get-Content, Select-String, Remove-Item, \
                 $env:NAME for a variable, and `;` between commands.\n",
            );
        }
        text
    })
}

/// The program and leading arguments commands run with; the command
/// follows as one more argument. A login shell's `-c` on Unix; PowerShell
/// on Windows, `pwsh` when it's installed, as `cmd /C` runs only the first
/// line of a script and knows none of the commands models reach for.
pub fn command_shell() -> Vec<String> {
    if cfg!(windows) {
        let program = if on_path("pwsh") { "pwsh" } else { "powershell" };
        [program, "-NoLogo", "-NoProfile", "-NonInteractive", "-Command"].map(String::from).to_vec()
    } else {
        vec![std::env::var("SHELL").unwrap_or_else(|_| "sh".to_string()), "-c".to_string()]
    }
}

/// Whether `tool` is a program in a `PATH` directory.
pub(crate) fn on_path(tool: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else { return false };
    let names: Vec<String> = if cfg!(windows) {
        ["exe", "cmd", "bat"].iter().map(|ext| format!("{}.{}", tool, ext)).collect()
    } else {
        vec![tool.to_string()]
    };
    std::env::split_paths(&path).any(|dir| names.iter().any(|n| dir.join(n).is_file()))
}

/// The placeholders in `script`, a command the agent gave with a value
/// to fill in, as `<your-username>`, `<API KEY>` or `YOUR_TOKEN`: it
/// mustn't run as it is. A redirect, `< file`, a heredoc, `<<EOF`, or an
/// HTML tag the command writes, `<h1>`, isn't one: a placeholder names a
/// thing, in more than one word or in capitals, where a tag is one short
/// lowercase word.
pub fn placeholders(script: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut add = |text: String| {
        if !found.contains(&text) {
            found.push(text);
        }
    };
    for (i, _) in script.match_indices('<') {
        let rest = &script[i + 1..];
        let Some(end) = rest.find('>') else { continue };
        let inner = &rest[..end];
        let named = !script[..i].ends_with('<')
            && inner.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            && inner.chars().last().is_some_and(|c| c.is_ascii_alphanumeric())
            && inner.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ' ' | '.'))
            && !inner.contains("  ");
        let lower = inner.to_lowercase();
        let names_a_thing = inner.contains(['-', '_', ' '])
            || lower.starts_with("your")
            || (inner.len() > 1 && inner.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()));
        if named && names_a_thing {
            add(format!("<{}>", inner));
        }
    }
    for token in script.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        if token.starts_with("YOUR_") && token.len() > 5 {
            add(token.to_string());
        }
    }
    found
}

/// The first `limit` bytes of `text`, on a character.
fn cut(text: &str, limit: usize) -> &str {
    let mut end = limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Words that ask for something to be made or done in the folder, as the
/// prompt's first concern. A turn of one works in the folder, where the
/// reply's commands run: without them, "install terraform" outside a code
/// project was a chat turn, and the agent wrote out the steps for the user
/// to run instead of giving them to be run.
const MAKING: [&str; 23] = [
    "create", "generate", "scaffold", "build", "make", "write", "add", "implement", "bootstrap", "init",
    "setup", "update", "fix", "save", "install", "uninstall", "reinstall", "run", "deploy", "configure",
    "upgrade", "commit", "push",
];

/// Names without an extension that are still files a project keeps.
const BARE_NAMES: [&str; 8] =
    ["Makefile", "Dockerfile", "Justfile", "Procfile", "Gemfile", "Rakefile", "LICENSE", "Containerfile"];

/// The working folder `root`, said to be the project's root: a small model
/// otherwise makes a project folder inside it (`cargo new name`) and `cd`s
/// about, expecting that to move where files go.
pub fn folder_note(root: &Path) -> String {
    format!(
        "The working folder is `{}`, and it is the project's root: every path is relative to it, as `README.md` \
         or `src/app` rather than `<name>/src/app`. Don't make a project folder inside it (no scaffolding command \
         that takes a project name), and don't `cd`: commands always run in this folder, and a `cd` doesn't \
         change where files are written.",
        root.display()
    )
}

/// Told to the agent when the folder it works in has no files yet, so it
/// doesn't take an edit block's example path for a file that's there.
pub const EMPTY_FOLDER: &str = "The working folder is empty: there are no files to change, so write every file \
whole as a heredoc, with no edit blocks. Write it in TypeScript on Node, with its `package.json` and \
`tsconfig.json`, unless the request names another language or one is otherwise preferred, as Python or Rust.";

/// Whether `root` has no files of its own: nothing but hidden entries,
/// such as docent's `.docent/`.
pub fn is_empty_folder(root: &Path) -> bool {
    fs::read_dir(root).map_or(false, |entries| {
        entries.flatten().all(|e| e.file_name().to_string_lossy().starts_with('.'))
    })
}

/// Where a project keeps the notes the user asked docent to remember, one
/// `- ` line each, in its data folder under `~/.docent/`: told to the agent
/// in every coding turn in the folder.
const MEMORY: &str = "memory.md";

/// Where `root`'s memory is kept, when it has a data folder.
pub fn memory_path(root: &Path) -> Option<PathBuf> {
    crate::docent::data(root).map(|dir| dir.join(MEMORY))
}

/// The notes kept in `root`'s memory.
pub fn memory(root: &Path) -> Vec<String> {
    memory_path(root).and_then(|path| fs::read_to_string(path).ok()).map_or_else(Vec::new, |text| notes(&text))
}

/// The notes in `text`, one a line, without their `- ` or `* `.
fn notes(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| {
            let line = line.trim();
            line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")).unwrap_or(line).trim().to_string()
        })
        .filter(|note| !note.is_empty() && !note.starts_with('#'))
        .collect()
}

/// `root`'s memory as told to the agent, ahead of the request; nothing
/// when there's none.
pub fn memory_note(root: &Path) -> String {
    let notes = memory(root);
    if notes.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = notes.iter().map(|note| format!("- {note}")).collect();
    format!("Notes I asked you to remember in this project, from earlier sessions:\n{}\n\n", lines.join("\n"))
}

/// The notes a reply gave to remember, in its `remember` blocks.
pub fn remembered(reply: &str) -> Vec<String> {
    let lines: Vec<&str> = reply.lines().collect();
    let mut found = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let at = i;
        i += 1;
        let Some((fence, info)) = opening_fence(lines[at]) else { continue };
        let close = close_of(&lines, at, &fence, info);
        i = close.map_or(lines.len(), |c| c + 1);
        // A block still open is a note still being given.
        if let Some(close) = close
            && info.split_whitespace().next().is_some_and(|lang| lang.eq_ignore_ascii_case("remember"))
        {
            found.extend(notes(&lines[at + 1..close].join("\n")));
        }
    }
    found
}

/// Add the `notes` that aren't there yet to `root`'s memory, making it if
/// need be; the ones added.
pub fn remember(root: &Path, notes: &[String]) -> std::io::Result<Vec<String>> {
    let mut kept = memory(root);
    let mut added = Vec::new();
    for note in notes {
        if !kept.iter().any(|k| k.eq_ignore_ascii_case(note)) {
            kept.push(note.clone());
            added.push(note.clone());
        }
    }
    if !added.is_empty() {
        let path = crate::docent::data_dir(root).map_err(std::io::Error::other)?.join(MEMORY);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut text = fs::read_to_string(&path).unwrap_or_default();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        for note in &added {
            text.push_str(&format!("- {note}\n"));
        }
        fs::write(&path, text)?;
    }
    Ok(added)
}

/// Whether `message` asks for something to be remembered, so the turn
/// goes to the folder, where the reply's notes are kept.
pub fn wants_memory(message: &str) -> bool {
    let lower = message.to_lowercase();
    ["remember", "don't forget", "do not forget", "from now on", "keep in mind", "memorize", "memorise"]
        .iter()
        .any(|phrase| lower.contains(phrase))
}

/// Whether `message` asks for something to be made, so the reply should
/// come as files.
pub fn wants_files(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("set up")
        || lower.split(|c: char| !c.is_alphanumeric()).any(|word| MAKING.contains(&word))
}

/// Whether `message` names a file that's under `root`, as a pasted build
/// error or stack trace does (`src/app.js:2:7`, or the path in full): a
/// prompt about the project's files, to be answered with files.
pub fn mentions_file(root: &Path, message: &str) -> bool {
    let root_text = root.to_string_lossy().replace('\\', "/");
    message
        .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '<' | '>' | ','))
        .filter_map(|token| {
            // `path:12:7`, and the folder itself ahead of the path.
            let mut token = token.replace('\\', "/");
            while let Some((head, tail)) = token.rsplit_once(':')
                && !tail.is_empty()
                && tail.chars().all(|c| c.is_ascii_digit())
            {
                token = head.to_string();
            }
            let token = token.strip_prefix(&root_text).map_or(token.as_str(), |rest| rest.trim_start_matches('/'));
            as_path(token)
        })
        .any(|path| path.contains('/') && root.join(path).is_file())
}

/// One file from a reply: its path as given, relative, and its contents.
#[derive(Debug, Clone, PartialEq)]
pub struct File {
    pub path: String,
    pub content: String,
}

/// A file in a reply, and the lines of the reply that give it: from the
/// opening fence, the first indented line, or the heredoc's `cat` line, to
/// the line past its end.
pub struct Block {
    pub file: File,
    pub fence: usize,
    pub end: usize,
    /// A heredoc written with `>>`: its contents go at the end of the file.
    pub append: bool,
    /// Its end has come: its closing fence, or its heredoc's end word.
    pub closed: bool,
    /// An edit block: search/replace pairs for the file there, in place of
    /// its whole contents (`file.content` is then empty).
    pub edit: Option<Vec<Edit>>,
}

/// One change of an edit block: `search`, text of the file as it is,
/// becomes `replace`.
#[derive(Debug, Clone, PartialEq)]
pub struct Edit {
    pub search: String,
    pub replace: String,
    /// Other ways to split the pair, as (search, replace), when it has more
    /// than one `=======` line, as a markdown heading underlined with one
    /// gives it: the first whose search is in the file is made.
    pub splits: Vec<(String, String)>,
}

impl Edit {
    /// The edit of the lines `pair`, split at each of `dividers` in turn:
    /// the first is the edit, the rest are tried after it.
    fn split(pair: &[&str], dividers: &[usize]) -> Edit {
        let at = |d: usize| (pair[..d].join("\n"), pair[d + 1..].join("\n"));
        let (search, replace) = at(dividers[0]);
        Edit { search, replace, splits: dividers[1..].iter().map(|&d| at(d)).collect() }
    }

    /// The ways to read it, each a search and what goes in its place: as
    /// given, split at each other divider, then each of those without the
    /// line numbers `explore` shows, where it has them. None with an empty
    /// search.
    fn readings(&self) -> Vec<(String, String)> {
        let given: Vec<(String, String)> =
            std::iter::once((self.search.clone(), self.replace.clone())).chain(self.splits.iter().cloned()).collect();
        let plain: Vec<(String, String)> = given.iter().filter_map(|(search, replace)| lookup::unnumbered_pair(search, replace)).collect();
        given.into_iter().chain(plain).filter(|(search, _)| !search.trim().is_empty()).collect()
    }
}

/// What a reply gives: its files, whole, with its edits made; the paths
/// it edited; and each edit that couldn't be made, by path, with why.
#[derive(Debug, Default)]
pub struct Extracted {
    pub files: Vec<File>,
    pub edited: Vec<String>,
    pub failed: Vec<(String, String)>,
    /// Files whose block the reply never closed: it was cut off, as at
    /// the model's token limit, partway through them. Not written.
    pub cut: Vec<String>,
}

/// The files in `reply`: each fenced block whose path is on the line above
/// it, in its info string (```` ```rust src/main.rs ````), or in a comment
/// on its first line, and each `cat > path <<'EOF'` heredoc of a shell
/// block. A path given twice keeps its last contents. A heredoc written
/// with `>>` adds to what's before it in the reply, or else to nothing: see
/// `extract_in` for the file it adds to.
#[cfg(test)]
pub fn extract(reply: &str) -> Vec<File> {
    gather(reply, true, |_| None).files
}

/// `extract` for a reply about the folder `root`: a heredoc written with
/// `>>` adds to the file there when the reply hasn't given it before, and
/// an edit block changes it, or what the reply gave of it before.
#[cfg(test)]
pub fn extract_in(root: &Path, reply: &str) -> Extracted {
    gather(reply, true, |path| fs::read_to_string(root.join(path)).ok())
}

/// `extract` for a reply about files as `before` gives them, by path, as
/// they were before any of its files were written; `ended` as `blocks_of`
/// has it.
pub fn extract_with(reply: &str, ended: bool, before: impl Fn(&str) -> Option<String>) -> Extracted {
    gather(reply, ended, before)
}

fn gather(reply: &str, ended: bool, on_disk: impl Fn(&str) -> Option<String>) -> Extracted {
    let mut files: Vec<File> = Vec::new();
    let (mut edited, mut failed, mut cut) = (Vec::new(), Vec::new(), Vec::new());
    for block in blocks_of(reply, ended) {
        // Never closed, the reply stopped partway through it: written, the
        // file would lose all it didn't get to.
        if !block.closed {
            cut.push(block.file.path);
            continue;
        }
        let mut file = block.file;
        let before = files.iter().find(|f| f.path == file.path).map(|f| f.content.clone()).or_else(|| on_disk(&file.path));
        if let Some(edits) = &block.edit {
            match apply_edits(before.as_deref(), edits) {
                Ok(after) => file.content = after,
                Err(why) => {
                    failed.push((file.path, why));
                    continue;
                }
            }
            if !edited.contains(&file.path) {
                edited.push(file.path.clone());
            }
        } else if block.append
            && let Some(before) = &before
        {
            file.content = format!("{before}{}", file.content);
        }
        // What's written is the change to the file as it was, and no edit
        // markup the reply left in it.
        if let Some(before) = &before {
            file.content = without_markup(before, std::mem::take(&mut file.content));
        }
        files.retain(|f| f.path != file.path);
        files.push(file);
    }
    Extracted { files, edited, failed, cut }
}

/// `after`, a file's new contents, without the edit markup a reply left
/// in it: a `<<<<<<< SEARCH` or `>>>>>>> REPLACE` line among the lines it
/// adds to `before`, the file as it was. The two are diffed by line
/// (`similar`'s Myers, as `git diff` does), so only a line the change
/// brings in can go; one the file already had stays, as in a document
/// about edit blocks.
///
/// A model leaves one behind when it ends a block of new lines with a
/// REPLACE line and no pair around it, or writes a file whole with a pair's
/// markers still in it.
fn without_markup(before: &str, after: String) -> String {
    // With its angle brackets: the word alone may be a line of the file.
    let markup = |line: &str| (is_search(line) || is_replace(line)) && line.trim_start().starts_with(['<', '>']);
    if !after.lines().any(markup) {
        return after;
    }
    let (old, new): (Vec<&str>, Vec<&str>) = (before.split_inclusive('\n').collect(), after.split_inclusive('\n').collect());
    let mut out = String::with_capacity(after.len());
    for op in similar::capture_diff_slices(similar::Algorithm::Myers, &old, &new) {
        let (tag, _, came) = op.as_tag_tuple();
        let kept = tag == similar::DiffTag::Equal;
        for line in &new[came] {
            if kept || !markup(line) {
                out.push_str(line);
            }
        }
    }
    out
}

/// A line opening an edit's search text: `<<<<<<< SEARCH`, or the word
/// alone, as models also write it.
pub(crate) fn is_search(line: &str) -> bool {
    let t = line.trim();
    t == "SEARCH" || (t.starts_with("<<<<<<<") && t.trim_start_matches('<').trim() == "SEARCH")
}

/// A line ending an edit's replacement: `>>>>>>> REPLACE`, or the word
/// alone.
pub(crate) fn is_replace(line: &str) -> bool {
    let t = line.trim();
    t == "REPLACE" || (t.starts_with(">>>>>>>") && t.trim_start_matches('>').trim() == "REPLACE")
}

/// A line between an edit's search and its replacement: `=======`, seven
/// and no more, so a markdown heading's longer underline isn't taken for it.
pub(crate) fn is_divider(line: &str) -> bool {
    line.trim() == "======="
}

/// An edit given bare, its SEARCH/REPLACE pairs outside any fence, as
/// models also write it, when `lines[k]` opens it: the index past its
/// last pair (past the reply while one is still coming in), and whether
/// it has ended, its last pair done and something else after it.
pub(crate) fn bare_edit(lines: &[&str], k: usize) -> Option<(usize, bool)> {
    if !is_search(lines.get(k)?) {
        return None;
    }
    // The word alone opens one only once its divider has come: a line of
    // prose may be just that word.
    if lines[k].trim() == "SEARCH" && !lines[k + 1..].iter().any(|l| is_divider(l)) {
        return None;
    }
    let mut at = k;
    loop {
        let Some(divider) = (at + 1..lines.len()).find(|&j| is_divider(lines[j])) else { return Some((lines.len(), false)) };
        let Some(replace) = (divider + 1..lines.len()).find(|&j| is_replace(lines[j])) else { return Some((lines.len(), false)) };
        let next = (replace + 1..lines.len()).find(|&j| !lines[j].trim().is_empty());
        match next {
            Some(j) if is_search(lines[j]) => at = j,
            Some(_) => return Some((replace + 1, true)),
            None => return Some((replace + 1, false)),
        }
    }
}

/// The file named by a line `EDIT path`, which opens an edit written in a
/// form of the model's own, down to a line `END_EDIT`.
pub(crate) fn own_edit_path(line: &str) -> Option<String> {
    let rest = line.trim().strip_prefix("EDIT ")?.trim().trim_matches(|c| matches!(c, '`' | '*' | ':'));
    as_path(rest).or_else(|| edited_name(rest))
}

/// A line that ends such an edit.
pub(crate) fn is_own_edit_end(line: &str) -> bool {
    matches!(line.trim(), "END_EDIT" | "END EDIT")
}

/// An edit written in a form of the model's own, when `lines[k]` opens it:
/// `EDIT path`, its lines, `END_EDIT`. Its file and the index past its end;
/// none until its end has come. It's read so it's told as a change not
/// made and asked for again, not passed over as code.
pub(crate) fn own_edit(lines: &[&str], k: usize) -> Option<(String, usize)> {
    let path = own_edit_path(lines.get(k)?)?;
    let end = (k + 1..lines.len()).find(|&j| is_own_edit_end(lines[j]))?;
    Some((path, end + 1))
}

/// The pairs of an edit block's `body` given with no SEARCH lines: each
/// runs to a REPLACE line or the body's end and has an `=======`. None
/// when one hasn't.
fn markerless_edits(body: &[&str]) -> Vec<Edit> {
    let mut out = Vec::new();
    let mut from = 0;
    while from < body.len() {
        let to = (from..body.len()).find(|&j| is_replace(body[j])).unwrap_or(body.len());
        let chunk = &body[from..to];
        from = to + 1;
        if chunk.iter().all(|l| l.trim().is_empty()) {
            continue;
        }
        let lead = chunk.iter().take_while(|l| l.trim().is_empty()).count();
        let chunk = &chunk[lead..];
        let dividers: Vec<usize> = (0..chunk.len()).filter(|&k| is_divider(chunk[k])).collect();
        if dividers.is_empty() {
            return Vec::new();
        }
        out.push(Edit::split(chunk, &dividers));
    }
    out
}

/// The search/replace pairs of an edit block's `body` that have ended;
/// one still coming in isn't among them.
pub fn edits(body: &[&str]) -> Vec<Edit> {
    let mut out = Vec::new();
    let mut k = 0;
    while k < body.len() {
        if !is_search(body[k]) {
            k += 1;
            continue;
        }
        // To its REPLACE line; or, that left out, to the next pair's SEARCH,
        // which would else be taken into this one's replacement.
        let Some(end) = (k + 1..body.len()).find(|&j| is_replace(body[j]) || is_search(body[j])) else { break };
        let pair = &body[k + 1..end];
        let dividers: Vec<usize> = (0..pair.len()).filter(|&j| is_divider(pair[j])).collect();
        if !dividers.is_empty() {
            out.push(Edit::split(pair, &dividers));
        }
        k = if is_replace(body[end]) { end + 1 } else { end };
    }
    out
}

/// `old`, a file's contents (none when it isn't there), with `edits`
/// made in turn; or why one couldn't be. Each edit's search text must be
/// found once: as it is, else line by line ignoring the whitespace around
/// each, else ignoring all whitespace, else by its first and last lines,
/// as opencode finds an edit. An empty search makes a file that isn't
/// there.
pub fn apply_edits(old: Option<&str>, edits: &[Edit]) -> Result<String, String> {
    if edits.is_empty() {
        return Err("the edit block has no complete SEARCH/REPLACE pair".to_string());
    }
    let (mut text, rest) = match old {
        Some(old) => (old.to_string(), edits),
        None if edits[0].search.trim().is_empty() => (format!("{}\n", edits[0].replace), &edits[1..]),
        None => return Err("the file isn't there; give a new file whole as a heredoc".to_string()),
    };
    if let Some(done) = apply_at_once(&text, rest) {
        return Ok(done);
    }
    for (n, edit) in rest.iter().enumerate() {
        let which = if edits.len() > 1 { format!("edit {} of {}", n + 1 + edits.len() - rest.len(), edits.len()) } else { "the edit".to_string() };
        if edit.search.trim().is_empty() {
            return Err(format!("{which} has an empty SEARCH, and the file is there"));
        }
        // Of the ways to read it, the one with the most search text found
        // in the file is made; if none is, why it couldn't be as given.
        let best = most_found(edit.readings().into_iter().filter_map(|(search, replace)| {
            let one = Edit { search, replace, splits: Vec::new() };
            replace_exactly(&text, &one).ok().map(|t| (one.search, t))
        }));
        text = match best {
            Some((_, t)) => t,
            None => return Err(format!("{which}: {}", replace_exactly(&text, edit).unwrap_err())),
        };
    }
    Ok(text)
}

/// Why an edit couldn't be made, as `apply_edits` tells the agent, put
/// for the person reading along: what's wrong with the change, not the
/// format it was to be written in.
pub fn plainly(why: &str) -> String {
    let (which, rest) = match why.split_once(": ") {
        Some((which, rest)) if which == "the edit" || which.starts_with("edit ") => (which.replacen("edit", "change", 1), rest),
        _ => (String::new(), why),
    };
    let what = if rest.starts_with("the edit block has no complete") {
        "the change came in a form that can't be read".to_string()
    } else if rest.starts_with("the file isn't there") {
        "the file isn't there".to_string()
    } else if rest.contains("has an empty SEARCH") {
        let which = rest.split(" has an empty").next().unwrap_or("").replacen("edit", "change", 1);
        return format!("{which} doesn't say which lines it replaces");
    } else if let Some(n) = rest.strip_prefix("its SEARCH is found ").and_then(|r| r.split(' ').next()) {
        format!("the lines it replaces are in the file {n} times, so it's unclear which to change")
    } else if rest.starts_with("its SEARCH isn't in the file") {
        "the lines it replaces aren't in the file as it is now".to_string()
    } else {
        rest.to_string()
    };
    if which.is_empty() || which == "the change" { what } else { format!("{which}: {what}") }
}

/// Of `found`, each a reading's search and what came of it, the one with
/// the longest search: the first of those as long.
fn most_found<T>(found: impl Iterator<Item = (String, T)>) -> Option<(String, T)> {
    found.min_by_key(|(search, _)| std::cmp::Reverse(search.len()))
}

fn replace_exactly(text: &str, edit: &Edit) -> Result<String, String> {
    let replace = edit.replace.as_str();
    Ok(match find(text, &edit.search)? {
        Found::Bytes(start, end) => format!("{}{replace}{}", &text[..start], &text[end..]),
        Found::Lines(from, to) => splice(&text.split_inclusive('\n').collect::<Vec<_>>(), from, to, replace),
    })
}

/// Where a SEARCH is in a file's text.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Found {
    /// Its bytes, found exactly within lines.
    Bytes(usize, usize),
    /// Whole lines, by index: exactly, or as near as `find` reads them.
    Lines(usize, usize),
}

/// Where `search`, found once, is in `text`: exactly, else line by line
/// with its spacing let go, else by its first and last lines.
fn find(text: &str, search: &str) -> Result<Found, String> {
    match text.matches(search).count() {
        1 => {
            let start = text.find(search).unwrap_or_default();
            return Ok(Found::Bytes(start, start + search.len()));
        }
        0 => {}
        n => return Err(format!("its SEARCH is found {n} times; give more lines around it so it's found once")),
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let wanted: Vec<&str> = search.lines().collect();
    let squeeze = |s: &str| s.split_whitespace().collect::<String>();
    let trimmed = |a: &str, b: &str| a.trim() == b.trim();
    let spaced = |a: &str, b: &str| squeeze(a) == squeeze(b);
    for same in [&trimmed as &dyn Fn(&str, &str) -> bool, &spaced] {
        let found: Vec<usize> = (0..lines.len().saturating_sub(wanted.len() - 1))
            .filter(|&i| wanted.iter().enumerate().all(|(j, w)| same(lines[i + j], w)))
            .collect();
        match found.as_slice() {
            [i] => return Ok(Found::Lines(*i, *i + wanted.len())),
            [] => {}
            many => return Err(format!("its SEARCH is found {} times; give more lines around it so it's found once", many.len())),
        }
    }
    // By its first and last lines, with as many lines between, give or
    // take a quarter: the middle may differ a little from the file's.
    if wanted.len() >= 3 {
        let (first, last) = (wanted[0].trim(), wanted[wanted.len() - 1].trim());
        let slack = wanted.len() / 4;
        let found: Vec<(usize, usize)> = (0..lines.len())
            .filter(|&i| !first.is_empty() && lines[i].trim() == first)
            .filter_map(|i| {
                let lo = i + wanted.len() - 1 - slack.min(wanted.len() - 2);
                (lo..=(i + wanted.len() - 1 + slack).min(lines.len().saturating_sub(1))).find(|&j| lines[j].trim() == last).map(|j| (i, j))
            })
            .collect();
        if let [(i, j)] = found.as_slice() {
            return Ok(Found::Lines(*i, j + 1));
        }
    }
    Err("its SEARCH isn't in the file".to_string())
}

/// `text` with all of `edits` made at once, each found in `text` as it is
/// and none in what another made; None when one isn't found, or two
/// change the same lines differently, and they're made one at a time.
///
/// Models write pairs whose SEARCH lines overlap, each with the same
/// lines around it as context, or a later pair repeating an earlier one.
/// Made one at a time, the first changes what the next one searches for.
/// Here each pair is diffed (`similar`), SEARCH to REPLACE, so it changes
/// only the lines it really changes, where its SEARCH is in the file; a
/// line two pairs keep as context is no clash, and the same change twice
/// is made once.
fn apply_at_once(text: &str, edits: &[Edit]) -> Option<String> {
    if edits.len() < 2 {
        return None;
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut changes = Vec::new();
    for edit in edits {
        changes.extend(edit_changes(text, &lines, edit)?);
    }
    // In order through the file; for two at the same place, in the
    // pairs' order.
    changes.sort_by_key(|c| (c.start, c.end));
    changes.dedup();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (n, change) in changes.iter().enumerate() {
        if change.start < at {
            return None;
        }
        // An insertion where another change starts, after it, is fine;
        // the same lines changed by two is a clash.
        if changes[n + 1..].iter().any(|later| later.start < change.end) {
            return None;
        }
        out.push_str(&text[at..change.start]);
        out.push_str(&change.with);
        at = change.end;
    }
    out.push_str(&text[at..]);
    Some(out)
}

/// A change to a file's text as it is: its bytes from `start` to `end`
/// give way to `with`.
#[derive(Debug, Clone, PartialEq)]
struct Change {
    start: usize,
    end: usize,
    with: String,
}

/// The changes `edit` makes to `text` (its `lines`), found in it as it is:
/// for whole lines, only those its REPLACE changes; else its SEARCH as a
/// whole. None when it isn't found.
fn edit_changes(text: &str, lines: &[&str], edit: &Edit) -> Option<Vec<Change>> {
    // Of the ways to read it, the one with the most search text found.
    let (search, (replace, found)) = most_found(
        edit.readings().into_iter().filter_map(|(search, replace)| find(text, &search).ok().map(|found| (search, (replace, found)))),
    )?;
    let offset = |line: usize| lines[..line].iter().map(|l| l.len()).sum::<usize>();
    let (from, to) = match found {
        Found::Lines(from, to) => (from, to),
        // Found exactly, on whole lines, it's those lines.
        Found::Bytes(start, end) => {
            let at_start = start == 0 || text.as_bytes()[start - 1] == b'\n';
            let at_end = end == text.len() || text.as_bytes()[end - 1] == b'\n' || text.as_bytes()[end] == b'\n';
            if !(at_start && at_end) {
                return Some(vec![Change { start, end, with: replace }]);
            }
            let from = text[..start].matches('\n').count();
            let to = from + text[start..end].strip_suffix('\n').unwrap_or(&text[start..end]).matches('\n').count() + 1;
            (from, to)
        }
    };
    let (old, new): (Vec<&str>, Vec<&str>) = (search.lines().collect(), replace.lines().collect());
    // Found by its first and last lines, its middle isn't the file's line
    // for line: it's all changed.
    if old.len() != to - from {
        let mut with = replace.clone();
        if !with.is_empty() && (lines[to - 1].ends_with('\n') || to < lines.len()) {
            with.push('\n');
        }
        return Some(vec![Change { start: offset(from), end: offset(to), with }]);
    }
    let ends_bare = !text.is_empty() && !text.ends_with('\n');
    let changes = similar::capture_diff_slices(similar::Algorithm::Myers, &old, &new)
        .iter()
        .filter_map(|op| match op.as_tag_tuple() {
            (similar::DiffTag::Equal, ..) => None,
            (_, gone, came) => {
                let (a, b) = (from + gone.start, from + gone.end);
                let mut with: String = new[came].iter().map(|l| format!("{l}\n")).collect();
                // At the end of a file with no newline at its end, the
                // last line keeps none.
                if ends_bare && b == lines.len() && !with.is_empty() {
                    with.pop();
                    if a == b {
                        with.insert(0, '\n');
                    }
                }
                Some(Change { start: offset(a), end: offset(b), with })
            }
        })
        .collect();
    Some(changes)
}

/// `lines` with those from `from` to `to` put in place by `replace`.
fn splice(lines: &[&str], from: usize, to: usize, replace: &str) -> String {
    let mut out: String = lines[..from].concat();
    if !replace.is_empty() {
        out.push_str(replace);
        // The lines taken out ended a line; so does what goes in.
        if lines[to - 1].ends_with('\n') || to < lines.len() {
            out.push('\n');
        }
    }
    out.push_str(&lines[to..].concat());
    out
}

/// Every block of `reply` that gives a file, in order, with its lines,
/// as it stands while it's still coming in: see `blocks_of`.
pub fn blocks(reply: &str) -> Vec<Block> {
    blocks_of(reply, false)
}

/// `blocks` for a reply that has `ended`: all of it came, not cut off at
/// the model's output limit. A block indented rather than fenced has no
/// line of its own to end it, so one it ends in is done only then.
fn blocks_of(reply: &str, ended: bool) -> Vec<Block> {
    let lines: Vec<&str> = reply.lines().collect();
    let mut blocks: Vec<Block> = Vec::new();
    let mut above: Option<(usize, &str)> = None;
    // A heading naming a path since the last block: it names the next code
    // block even with a paragraph about the file between them.
    let mut heading: Option<String> = None;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let at = i;
        i += 1;
        let Some((fence, info)) = opening_fence(line) else {
            // SEARCH/REPLACE pairs with no fence around them: an edit of
            // the file named on the line above.
            if let Some((end, closed)) = bare_edit(&lines, at) {
                // Under a line that names no file ("Edit 2: drop the copy"),
                // it's one more edit of the file the heading or the block
                // before it names.
                let label = above.map(|(_, label)| label);
                let path = label
                    .and_then(|l| label_path(l).or_else(|| edited_name(l).filter(|n| n.contains(['-', '_', '.', '/']))))
                    .or_else(|| heading.take())
                    .or_else(|| blocks.last().map(|b| b.file.path.clone()))
                    .or_else(|| label.and_then(edited_name));
                if let Some(path) = path {
                    // Indented as a block, its lines lose that indent.
                    let indent = &line[..line.len() - line.trim_start().len()];
                    let body: Vec<&str> = lines[at..end].iter().map(|l| l.strip_prefix(indent).unwrap_or(l)).collect();
                    let file = File { path, content: String::new() };
                    blocks.push(Block { file, fence: at, end, append: false, closed, edit: Some(edits(&body)) });
                }
                i = end;
                above = None;
                continue;
            }
            // `EDIT path` to `END_EDIT`: its pairs when it has a divider,
            // else an edit that can't be read.
            if let Some((path, end)) = own_edit(&lines, at) {
                let indent = &line[..line.len() - line.trim_start().len()];
                let body: Vec<&str> = lines[at + 1..end - 1].iter().map(|l| l.strip_prefix(indent).unwrap_or(l)).collect();
                let edit = if body.iter().any(|l| is_search(l)) { edits(&body) } else { markerless_edits(&body) };
                blocks.push(Block { file: File { path, content: String::new() }, fence: at, end, append: false, closed: true, edit: Some(edit) });
                i = end;
                above = None;
                continue;
            }
            // A path on a line of its own, then a block indented by four
            // spaces rather than fenced, as markdown also has it, is that
            // file too. It has ended once a line that isn't indented comes
            // after it, or the reply has; running to the end of a reply
            // still coming in, or cut off, more of it may be missing.
            if let Some(path) = label_path(line).or_else(|| file_label(line))
                && let Some((content, next)) = indented_block(&lines, i)
            {
                let fence = (i..next).find(|k| !lines[*k].trim().is_empty()).unwrap_or(i);
                let closed = next < lines.len() || ended;
                // SEARCH/REPLACE pairs indented under the path: an edit of
                // the file, not its contents.
                if let Some(first) = (i..next).find(|k| is_search(lines[*k])) {
                    let edit = Some(edits(&content.lines().collect::<Vec<_>>()));
                    let file = File { path, content: String::new() };
                    blocks.push(Block { file, fence: first, end: next, append: false, closed, edit });
                } else {
                    blocks.push(Block { file: File { path, content }, fence, end: next, append: false, closed, edit: None });
                }
                i = next;
                above = None;
                continue;
            }
            if !line.trim().is_empty() {
                above = Some((at, line));
                if line.trim_start().starts_with('#')
                    && let Some(path) = label_path(line)
                {
                    heading = Some(path);
                }
            }
            continue;
        };
        let heading = heading.take();
        let start = i;
        let close = close_of(&lines, at, &fence, info);
        let mut body: Vec<&str> = lines[start..close.unwrap_or(lines.len())].to_vec();
        // Past the closing fence, when there is one.
        i = close.map_or(lines.len(), |c| c + 1);
        let mut path = info_path(info);
        if path.is_none()
            && let Some((_, label)) = above
            && let Some(labelled) = label_path(label)
        {
            path = Some(labelled);
        }
        // An edit's file may have a name with no extension, a script's:
        // after `edit` in the fence, or alone on the line above.
        let pairs = body.iter().any(|l| is_search(l));
        if path.is_none() && pairs {
            let mut words = info.split_whitespace();
            path = (words.next() == Some("edit")).then(|| words.next()).flatten().and_then(edited_name).or_else(|| {
                above.and_then(|(_, label)| edited_name(label)).filter(|n| n.contains(['-', '_', '.', '/']))
            });
        }
        if path.is_none() {
            path = body.first().and_then(|first| comment_path(first));
        }
        // An edit block's path on a line of its own ahead of its first
        // SEARCH, as models also write it: ```` ```edit ````, then the path.
        if path.is_none()
            && let Some(first) = body.iter().position(|l| !l.trim().is_empty())
            && !is_search(body[first])
            && body[first..].iter().any(|l| is_search(l))
            && let Some(named) = label_path(body[first]).or_else(|| edited_name(body[first]))
        {
            path = Some(named);
            body.drain(..=first);
        }
        // A "File: src/main.rs" line leading the block names it, and goes;
        // so does a fence right under it, the block's real start, as small
        // models write it inside a bare one.
        if path.is_none()
            && let Some(named) = body.first().and_then(|first| file_label(first))
        {
            path = Some(named);
            body.remove(0);
            if body.first().is_some_and(|l| opening_fence(l).is_some()) {
                body.remove(0);
            }
        }
        // Last, a heading a paragraph or so up; never for a shell block,
        // whose heredocs name their own files.
        if path.is_none() && !heredoc_lang(info) {
            path = heading;
        }
        // An edit that names no file is one more of the file before it.
        if path.is_none() && body.iter().any(|l| is_search(l)) {
            path = blocks.last().map(|b| b.file.path.clone());
        }
        above = None;
        // A block that opens with a heredoc writing a file is that heredoc,
        // however the block is marked or named: `**build.mjs**` over a
        // ```` ```sh ```` block of `cat > build.mjs <<'EOF'`, or a ```` ```js ````
        // block wrapped the same way, writes the heredoc's body, never the
        // `cat` line and end word around it.
        let wrapped = body
            .iter()
            .find(|l| !l.trim().is_empty())
            .is_some_and(|l| heredoc_word(l).is_some() && heredoc_target(l).is_some());
        let path = path.filter(|_| !wrapped);
        let Some(path) = path else {
            // A shell block names no file of its own; its heredocs do.
            if wrapped || heredoc_lang(info) {
                for doc in heredocs(&body) {
                    blocks.push(Block {
                        file: File { path: doc.path, content: doc.content },
                        fence: start + doc.from,
                        end: start + doc.to,
                        append: doc.append,
                        closed: doc.ended || close.is_some(),
                        edit: None,
                    });
                }
            }
            continue;
        };
        // Search/replace pairs, not the file whole: an edit block.
        if body.iter().any(|l| is_search(l)) {
            // Its closing fence left off, as small models do, it's done all
            // the same when the reply ended and its last pair is whole.
            let whole = ended && body.iter().rev().find(|l| is_search(l) || is_divider(l) || is_replace(l)).is_some_and(|l| is_replace(l));
            let file = File { path, content: String::new() };
            blocks.push(Block { file, fence: at, end: i, append: false, closed: close.is_some() || whole, edit: Some(edits(&body)) });
            continue;
        }
        // A block marked `edit` is never the file whole, markers or not.
        // Without its SEARCH lines, as models also write it, each pair
        // starts where the block or the last REPLACE line leaves off: what
        // to find above its `=======`, what goes in its place below it, to
        // its REPLACE line or the block's end. Anything else is no edit,
        // and asked for again.
        // So is one that has a pair's `=======` and REPLACE lines, whatever
        // it's marked: written whole, they'd be lines of the file.
        let unmarked = body.iter().any(|l| is_replace(l)) && body.iter().any(|l| is_divider(l));
        if info.split_whitespace().next() == Some("edit") || unmarked {
            let edit = if close.is_some() { markerless_edits(&body) } else { Vec::new() };
            let file = File { path, content: String::new() };
            blocks.push(Block { file, fence: at, end: i, append: false, closed: close.is_some(), edit: Some(edit) });
            continue;
        }
        let mut content = body.join("\n");
        content.push('\n');
        blocks.push(Block { file: File { path, content }, fence: at, end: i, append: false, closed: close.is_some(), edit: None });
    }
    blocks
}

/// A heredoc of a shell block that writes a file, by its lines in the
/// block: `from` its `cat` line to `to`, past its end word.
struct Heredoc {
    path: String,
    content: String,
    append: bool,
    from: usize,
    to: usize,
    /// Its end word has come.
    ended: bool,
}

/// The heredocs in a shell block's `body` that write a file.
fn heredocs(body: &[&str]) -> Vec<Heredoc> {
    let mut docs = Vec::new();
    let mut k = 0;
    while k < body.len() {
        let line = body[k];
        k += 1;
        let Some((word, tabs)) = heredoc_word(line) else { continue };
        let from = k - 1;
        let mut end = k;
        while end < body.len() && !ends_heredoc(body[end], &word) {
            end += 1;
        }
        let ended = end < body.len();
        let to = if ended { end + 1 } else { end };
        if let Some((path, append)) = heredoc_target(line) {
            let content: String = body[k..end]
                .iter()
                .map(|l| if tabs { l.trim_start_matches('\t') } else { l })
                .flat_map(|l| [l, "\n"])
                .collect();
            docs.push(Heredoc { path, content, append, from, to, ended });
        }
        k = to;
    }
    docs
}

/// Info strings of a block whose heredocs can write files: a shell block,
/// or one that names no language.
fn heredoc_lang(info: &str) -> bool {
    let lang = info.split_whitespace().next().unwrap_or("").to_lowercase();
    lang.is_empty() || SHELL_LANGS.contains(&lang.as_str())
}

/// The end word of a heredoc `line` starts (`<<EOF`, `<<'EOF'`,
/// `<<-"EOF"`), and whether its body's leading tabs go (`<<-`).
fn heredoc_word(line: &str) -> Option<(String, bool)> {
    if line.contains("$((") {
        return None;
    }
    let at = line.find("<<")?;
    let rest = &line[at + 2..];
    if rest.starts_with('<') || line[..at].ends_with('<') {
        return None;
    }
    let (tabs, rest) = match rest.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, rest),
    };
    let word: String =
        rest.trim_start().chars().take_while(|c| !c.is_whitespace() && !matches!(c, ';' | '|' | '&' | '>' | '<' | ')')).collect();
    let word = word.trim_start_matches('\\').trim_matches(|c| c == '\'' || c == '"');
    let named = word.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_')
        && word.chars().all(|c| c.is_alphanumeric() || c == '_');
    named.then(|| (word.to_string(), tabs))
}

/// Whether `line` ends the heredoc whose end word is `word`.
fn ends_heredoc(line: &str, word: &str) -> bool {
    line.trim() == word
}

/// The file a heredoc `line` writes, and whether it adds to it (`>>`):
/// `cat > path <<'EOF'`, `cat <<EOF >> path`, `tee path <<EOF`, after any
/// `mkdir -p dir &&`. None for a heredoc that does anything else.
fn heredoc_target(line: &str) -> Option<(String, bool)> {
    let mut parts: Vec<&str> = line.split("&&").map(str::trim).collect();
    let last = parts.pop()?;
    if parts.iter().any(|p| !p.starts_with("mkdir ")) {
        return None;
    }
    if last.contains(['|', ';', '`', '$']) {
        return None;
    }
    // The heredoc's own part goes: `<<`, `-`, and the word, quoted or not.
    let at = last.find("<<")?;
    let rest = last[at + 2..].trim_start_matches('-').trim_start();
    let word_len = rest.find(|c: char| c.is_whitespace() || c == '>').unwrap_or(rest.len());
    let command = format!("{} {}", &last[..at], &rest[word_len..]);
    let mut words: Vec<String> = Vec::new();
    for word in command.split_whitespace() {
        // `>path` and `>>path` as two words.
        let (op, rest) = if let Some(rest) = word.strip_prefix(">>") {
            (">>", rest)
        } else if let Some(rest) = word.strip_prefix('>') {
            (">", rest)
        } else {
            ("", word)
        };
        words.extend([op, rest].into_iter().filter(|w| !w.is_empty()).map(|w| w.trim_matches(['\'', '"']).to_string()));
    }
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let (path, append) = match words.as_slice() {
        ["cat", ">", path] => (*path, false),
        ["cat", ">>", path] => (*path, true),
        ["tee", rest @ ..] => {
            let append = rest.iter().any(|w| matches!(*w, "-a" | "--append"));
            let rest: Vec<&str> = rest.iter().copied().filter(|w| !matches!(*w, "-a" | "--append")).collect();
            match rest.as_slice() {
                [path] | [path, ">", "/dev/null"] => (*path, append),
                _ => return None,
            }
        }
        _ => return None,
    };
    as_path(path).map(|path| (path, append))
}

/// The line that closes the block opened at `lines[open]`, by `fence`;
/// none while it's open. In a shell block, a fence line in a heredoc is
/// the heredoc's, so long as the heredoc's end word comes after it, as a
/// README written with `cat` has its own code blocks.
pub(crate) fn close_of(lines: &[&str], open: usize, fence: &str, info: &str) -> Option<usize> {
    let shell = heredoc_lang(info);
    let mut doc: Option<String> = None;
    // Inside a SEARCH/REPLACE pair: a fence there is the edited file's,
    // as a README's code block is, so long as a REPLACE line is to come.
    let mut pair = false;
    for i in open + 1..lines.len() {
        let line = lines[i];
        if pair {
            if is_replace(line) {
                pair = false;
            } else if closes(line, fence) && !lines[i + 1..].iter().any(|l| is_replace(l)) {
                return Some(i);
            }
            continue;
        }
        if is_search(line) {
            pair = true;
            continue;
        }
        if let Some(word) = &doc {
            if ends_heredoc(line, word) {
                doc = None;
            } else if closes(line, fence) && !lines[i + 1..].iter().any(|l| ends_heredoc(l, word)) {
                return Some(i);
            }
            continue;
        }
        if closes(line, fence) {
            return Some(i);
        }
        if shell {
            doc = heredoc_word(line).map(|(word, _)| word);
        }
    }
    None
}

/// The shell commands `reply` gives to run, one script per fenced block
/// marked as shell (`sh`, `bash`, `zsh`, `shell`, `console`, `terminal`)
/// that names no file, in order. A block written as a transcript, with
/// `$ ` ahead of each command, keeps the commands and not what they
/// printed. A block with a path above or in its fence is a file to write,
/// not a script to run; so is a heredoc that writes a file, which is taken
/// out of its script.
pub fn commands(reply: &str) -> Vec<String> {
    let files: Vec<usize> = blocks(reply).iter().map(|b| b.fence).collect();
    let lines: Vec<&str> = reply.lines().collect();
    let mut scripts = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let at = i;
        i += 1;
        let Some((fence, info)) = opening_fence(lines[at]) else { continue };
        let start = i;
        let close = close_of(&lines, at, &fence, info);
        let body = &lines[start..close.unwrap_or(lines.len())];
        i = close.map_or(lines.len(), |c| c + 1);
        let lang = info.split_whitespace().next().unwrap_or("").to_lowercase();
        if files.contains(&at) || !SHELL_LANGS.contains(&lang.as_str()) {
            continue;
        }
        let written: Vec<(usize, usize)> = heredocs(body).iter().map(|d| (d.from, d.to)).collect();
        let body: Vec<&str> = body
            .iter()
            .enumerate()
            .filter(|(k, _)| !written.iter().any(|(from, to)| (*from..*to).contains(k)))
            .map(|(_, l)| *l)
            .collect();
        // A transcript, with prompts, shows what each command printed too:
        // only the commands are run.
        let prompted = |l: &str| l.starts_with("$ ") || l == "$";
        let transcript = body.iter().any(|l| prompted(l));
        let script: Vec<&str> = body
            .iter()
            .map(|l| l.trim_end())
            .filter(|l| !transcript || prompted(l))
            .map(|l| l.strip_prefix('$').map_or(l, str::trim_start))
            .collect();
        let script = script.join("\n");
        if script.lines().any(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#')) {
            scripts.push(script.trim().to_string());
        }
    }
    scripts
}

/// Info-string languages that mark a block as shell commands to run.
const SHELL_LANGS: [&str; 6] = ["sh", "bash", "zsh", "shell", "console", "terminal"];

/// Whether `line`, just ended in a streaming reply, may be the one that
/// closes a block: a fence, an edit's `>>>>>>> REPLACE`, or a heredoc's end
/// word (`EOF`). The reply is parsed for done blocks only then, not on
/// every line: parsed on every line, a long reply costs the square of its
/// length, and the terminal stalls while it streams.
pub fn may_close_block(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("```")
        || t.starts_with("~~~")
        || t.starts_with(">>>>>>>")
        || (!t.is_empty() && t.len() <= 32 && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

/// Whether `text` may hold an edit written in a model's call markup (see
/// [`edit_calls_as_blocks`]).
pub fn has_edit_call_markup(text: &str) -> bool {
    text.contains(FUNCTION_OPEN) || CALL_TAGS.iter().any(|tag| text.contains(tag))
}

/// `reply` with each edit written in a model's call markup made one docent
/// reads: a file block under a line naming its path.
///
/// Qwen3-Coder, used to its own calls, writes an edit block as
/// `<tool_call> <function=edit src/app.ts>`, then the SEARCH/REPLACE pairs
/// (fenced or not), then `</function></tool_call>`. Docent has no `edit`
/// tool, so the server reads no call there and passes the text on. The
/// `<function=…>` line becomes the path on a line of its own, and the tags
/// around the pairs go. Only whole lines change, so a line still streaming
/// is left for the next pass; a `<function=name>` naming no path (a real
/// call) is kept.
pub fn edit_calls_as_blocks(reply: &str) -> String {
    let mut out = String::with_capacity(reply.len());
    let mut rest = reply;
    while let Some(nl) = rest.find('\n') {
        let line = &rest[..nl];
        rest = &rest[nl + 1..];
        if let Some(lines) = edit_call_line(line) {
            for l in lines {
                out.push_str(&l);
                out.push('\n');
            }
            continue;
        }
        let mut kept = line;
        for tag in CALL_TAGS {
            kept = kept.trim_end().strip_suffix(tag).unwrap_or(kept);
        }
        let only_tags = kept.trim().is_empty() && !line.trim().is_empty();
        if !only_tags {
            out.push_str(if kept.len() < line.len() { kept.trim_end() } else { line });
            out.push('\n');
        }
    }
    out.push_str(rest);
    out
}

const FUNCTION_OPEN: &str = "<function=";
/// Tags around a call that go with it; trimmed from a line's end.
const CALL_TAGS: [&str; 3] = ["</tool_call>", "</function>", "<tool_call>"];

/// The lines a `<function=edit src/app.ts>` line becomes: what came ahead
/// of the markup, the path, and what came after the tag. None for any other
/// line, or a function tag naming no path.
fn edit_call_line(line: &str) -> Option<Vec<String>> {
    let open = line.find(FUNCTION_OPEN)?;
    let inside = &line[open + FUNCTION_OPEN.len()..];
    let close = inside.find('>')?;
    let mut words = inside[..close].split_whitespace();
    words.next()?;
    let path = words.find_map(|w| as_path(w.trim_matches(|c: char| matches!(c, '"' | '\'' | '`'))))?;
    let before = line[..open].trim_end();
    let before = before.strip_suffix("<tool_call>").unwrap_or(before).trim_end();
    let after = inside[close + 1..].trim();
    let mut lines = Vec::new();
    if !before.is_empty() {
        lines.push(before.to_string());
    }
    lines.push(path);
    if !after.is_empty() {
        lines.push(after.to_string());
    }
    Some(lines)
}

/// Whether `block`, a fenced block's text from its opening fence, has its
/// closing fence: not while it streams.
pub fn block_closed(block: &str) -> bool {
    let lines: Vec<&str> = block.lines().collect();
    let Some((fence, info)) = lines.first().and_then(|l| opening_fence(l)) else { return false };
    close_of(&lines, 0, &fence, info).is_some()
}

/// Lines of context shown around a change in a diff.
const CONTEXT: usize = 3;
/// Lines of a new file shown before the rest is folded.
const NEW_SHOWN: usize = 40;

/// The change a reply makes to a file, by lines, as opencode shows an
/// edit: hunks with `@@` headers, each line numbered in the old and the
/// new file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diff {
    pub path: String,
    /// New: there was no old file.
    pub created: bool,
    pub added: usize,
    pub removed: usize,
    pub lines: Vec<DiffLine>,
}

/// A line of a `Diff`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffLine {
    /// `@@ -old,count +new,count @@`: where the next lines are in each file.
    Hunk { old: (usize, usize), new: (usize, usize) },
    /// Kept, with its number in the old and the new file.
    Keep(usize, usize, String),
    /// Put in, with its number in the new file.
    Add(usize, String),
    /// Taken out, with its number in the old file.
    Remove(usize, String),
    /// Lines of a new file past `NEW_SHOWN`, folded.
    Fold(usize),
}

impl std::fmt::Display for Diff {
    /// As a unified diff, under a line naming the file and its counts.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.created {
            writeln!(f, "{} · created, +{}", self.path, self.added)?;
        } else {
            writeln!(f, "{} · updated, +{} −{}", self.path, self.added, self.removed)?;
        }
        for line in &self.lines {
            match line {
                DiffLine::Hunk { old, new } => writeln!(f, "@@ -{},{} +{},{} @@", old.0, old.1, new.0, new.1)?,
                DiffLine::Keep(_, _, text) => writeln!(f, " {}", text)?,
                DiffLine::Add(_, text) => writeln!(f, "+{}", text)?,
                DiffLine::Remove(_, text) => writeln!(f, "-{}", text)?,
                DiffLine::Fold(n) => writeln!(f, "… {} more lines", n)?,
            }
        }
        Ok(())
    }
}

/// Words that, in a comment of a file a reply gives with `...` in it, say
/// lines were left out: `// ... rest of the file unchanged`.
const LEFT_OUT: &[&str] =
    &["rest", "unchanged", "existing", "same as", "remain", "previous", "omitted", "as before", "other", "more", "etc"];

/// Whether a reply's `new` contents of a file leave lines out, a comment
/// such as `// ... rest unchanged` standing in for them, where the `old`
/// file there has no such line: so not a file to write over it.
pub fn elides(old: &str, new: &str) -> bool {
    let had: std::collections::HashSet<&str> = old.lines().map(str::trim).collect();
    new.lines().map(str::trim).filter(|l| !had.contains(l)).any(|line| {
        let Some(said) = ["//", "#", "/*", "<!--", "--", ";", "*", "{/*"].iter().find_map(|c| line.strip_prefix(c)) else {
            return false;
        };
        let said = said.to_lowercase();
        (said.contains("...") || said.contains('…')) && LEFT_OUT.iter().any(|w| said.contains(w))
    })
}

/// Why a file `elides` lines, as told to the agent when it's asked for
/// the file again.
pub const ELIDED: &str = "it leaves lines out, a comment standing in for them, so it wasn't written over the file";

/// Why a file a reply was cut off in partway through isn't written, as
/// told to the agent when it's asked for the change again.
pub const CUT: &str = "the reply stopped partway through it, at the model's output limit, so it wasn't written; give \
the change as edit blocks, never the whole file again";

/// Whether a reply's `new` contents of a file hold less than the `old`
/// file there: not all of it, so not a file to write over it.
pub fn partial(old: &str, new: &str) -> bool {
    new.len() < old.len() / 10 * 9
}

/// The change from `old`, the file as it is (none when it's new), to
/// `new`, the file as a reply gives it, by lines: `+` and `-` lines with
/// `CONTEXT` lines around them, in hunks. A new file is all `+`, folded
/// past `NEW_SHOWN` lines. While the reply is `streaming` the block, what's
/// left of the old file past the new one's end isn't taken out yet, so it
/// doesn't show as removed.
pub fn diff(path: &str, old: Option<&str>, new: &str, streaming: bool) -> Diff {
    let b: Vec<&str> = new.lines().collect();
    let mut diff = Diff { path: path.to_string(), created: old.is_none(), added: 0, removed: 0, lines: Vec::new() };
    let Some(old) = old else {
        diff.added = b.len();
        if !b.is_empty() {
            diff.lines.push(DiffLine::Hunk { old: (0, 0), new: (1, b.len()) });
        }
        for (i, line) in b.iter().enumerate().take(NEW_SHOWN) {
            diff.lines.push(DiffLine::Add(i + 1, line.to_string()));
        }
        if b.len() > NEW_SHOWN {
            diff.lines.push(DiffLine::Fold(b.len() - NEW_SHOWN));
        }
        return diff;
    };
    let a: Vec<&str> = old.lines().collect();
    let mut ops = line_ops(&a, &b);
    // Streaming, the last run of changes is still arriving: of the old
    // lines in it, only as many as new lines have come are taken out, as
    // replaced; the rest may yet be kept, so they don't show as removed.
    if streaming {
        let run = ops.iter().rposition(|(c, _)| *c == ' ').map_or(0, |i| i + 1);
        let arrived = ops[run..].iter().filter(|(c, _)| *c == '+').count();
        let mut kept = 0;
        let tail: Vec<(char, &str)> = ops[run..]
            .iter()
            .filter(|(c, _)| {
                if *c != '-' {
                    return true;
                }
                kept += 1;
                kept <= arrived
            })
            .copied()
            .collect();
        ops.truncate(run);
        ops.extend(tail);
    }
    diff.added = ops.iter().filter(|(c, _)| *c == '+').count();
    diff.removed = ops.iter().filter(|(c, _)| *c == '-').count();
    let changed: Vec<bool> = ops.iter().map(|(c, _)| *c != ' ').collect();
    let keep = |i: usize| (i.saturating_sub(CONTEXT)..(i + CONTEXT + 1).min(ops.len())).any(|k| changed[k]);
    // Each run of kept lines is a hunk, headed by where it starts in each
    // file and how many lines of each it holds.
    let (mut old_no, mut new_no) = (1, 1);
    let mut hunk: Option<usize> = None;
    for (i, (c, line)) in ops.iter().enumerate() {
        if keep(i) {
            if hunk.is_none() {
                hunk = Some(diff.lines.len());
                diff.lines.push(DiffLine::Hunk { old: (old_no, 0), new: (new_no, 0) });
            }
            let at = hunk.unwrap();
            let DiffLine::Hunk { old, new } = &mut diff.lines[at] else { unreachable!() };
            match c {
                '+' => {
                    new.1 += 1;
                    diff.lines.push(DiffLine::Add(new_no, line.to_string()));
                }
                '-' => {
                    old.1 += 1;
                    diff.lines.push(DiffLine::Remove(old_no, line.to_string()));
                }
                _ => {
                    old.1 += 1;
                    new.1 += 1;
                    diff.lines.push(DiffLine::Keep(old_no, new_no, line.to_string()));
                }
            }
        } else {
            hunk = None;
        }
        match c {
            '+' => new_no += 1,
            '-' => old_no += 1,
            _ => {
                old_no += 1;
                new_no += 1;
            }
        }
    }
    diff
}

/// `a` turned into `b` line by line, as `git diff` has it (`similar`'s
/// Myers): each line kept (` `), taken out (`-`) or put in (`+`), the
/// lines a change takes out ahead of those it puts in.
fn line_ops<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<(char, &'a str)> {
    let mut ops = Vec::with_capacity(a.len().max(b.len()));
    for op in similar::capture_diff_slices(similar::Algorithm::Myers, a, b) {
        let (tag, gone, came) = op.as_tag_tuple();
        if tag == similar::DiffTag::Equal {
            ops.extend(a[gone].iter().map(|l| (' ', *l)));
        } else {
            ops.extend(a[gone].iter().map(|l| ('-', *l)));
            ops.extend(b[came].iter().map(|l| ('+', *l)));
        }
    }
    ops
}

/// The indented code block starting at `lines[from]`, past any blank
/// lines: its contents with the indent taken off, and the index of the
/// line after it. None when what follows isn't indented by four spaces or
/// a tab.
fn indented_block(lines: &[&str], from: usize) -> Option<(String, usize)> {
    let indented = |l: &str| l.starts_with("    ") || l.starts_with('\t');
    let mut i = from;
    while i < lines.len() && lines[i].trim().is_empty() {
        i += 1;
    }
    if i >= lines.len() || !indented(lines[i]) {
        return None;
    }
    let mut body: Vec<&str> = Vec::new();
    while i < lines.len() && (lines[i].trim().is_empty() || indented(lines[i])) {
        body.push(lines[i].strip_prefix("    ").or_else(|| lines[i].strip_prefix('\t')).unwrap_or(""));
        i += 1;
    }
    while body.last().is_some_and(|l| l.trim().is_empty()) {
        body.pop();
    }
    let mut content = body.join("\n");
    content.push('\n');
    Some((content, i))
}

/// The fence and info string of a line that opens a code block.
pub(crate) fn opening_fence(line: &str) -> Option<(String, &str)> {
    let trimmed = line.trim_start();
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let mark = trimmed.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let fence: String = trimmed.chars().take_while(|c| *c == mark).collect();
    let info = trimmed[fence.len()..].trim();
    (fence.len() >= 3 && !(mark == '`' && info.contains('`'))).then_some((fence, info))
}

/// Whether `line` closes the block `fence` opened.
pub(crate) fn closes(line: &str, fence: &str) -> bool {
    let trimmed = line.trim();
    let mark = fence.chars().next().unwrap_or('`');
    trimmed.len() >= fence.len() && trimmed.chars().all(|c| c == mark)
}

/// A path in a fence's info string: the word after the language, a
/// `title=`/`file=` attribute, or the info string alone.
fn info_path(info: &str) -> Option<String> {
    info.split_whitespace()
        .map(|word| {
            let word = word.split_once('=').map_or(word, |(key, value)| {
                if matches!(key, "title" | "file" | "filename" | "path") { value } else { "" }
            });
            word.trim_matches(|c| c == '"' || c == '\'')
        })
        .find_map(as_path)
}

/// A path that's all a line above a block says, past markdown and a
/// "File:" label: `**src/main.rs**`, `### Cargo.toml`, `` `a.rs`: ``.
fn label_path(line: &str) -> Option<String> {
    let mut text = line.trim().trim_start_matches(|c: char| c == '#' || c == '>' || c.is_whitespace());
    text = text.strip_prefix("- ").or_else(|| text.strip_prefix("* ")).unwrap_or(text);
    if let Some((number, rest)) = text.split_once(". ")
        && number.chars().all(|c| c.is_ascii_digit())
    {
        text = rest;
    }
    let text = text.trim_matches(|c: char| matches!(c, '*' | '_' | '`' | ':') || c.is_whitespace());
    let text = ["File:", "Filename:", "Path:"]
        .iter()
        .find_map(|label| text.strip_prefix(label))
        .unwrap_or(text);
    let text = text.trim_matches(|c: char| matches!(c, '*' | '_' | '`' | ':' | '(' | ')') || c.is_whitespace());
    as_path(text).or_else(|| described_path(text))
}

/// The file a line names for the edit under it when its name has no
/// extension, as a script's hasn't (`jade-shell`, `bin/setup`): all the
/// line says, one word of path characters. An edit is of a file that's
/// there, so a word that names none makes no file; it's an edit not made.
fn edited_name(line: &str) -> Option<String> {
    let text = line.trim().trim_matches(|c: char| matches!(c, '*' | '_' | '`' | ':' | '#') || c.is_whitespace());
    let text = text.strip_prefix("./").unwrap_or(text);
    let allowed = |c: char| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '+' | '@');
    let named = !text.is_empty()
        && text.chars().all(allowed)
        && text.chars().any(char::is_alphabetic)
        && !text.starts_with('/')
        && !text.ends_with('/')
        && Path::new(text).components().all(|c| matches!(c, Component::Normal(_)));
    named.then(|| text.to_string())
}

/// A path ahead of a note on it, as small models write one: `Cargo.toml -
/// Edit block`, `src/main.rs (updated)`.
fn described_path(text: &str) -> Option<String> {
    let (path, _) = [" - ", " — ", " – ", " ("].iter().filter_map(|sep| text.split_once(sep)).min_by_key(|(p, _)| p.len())?;
    as_path(path.trim().trim_matches(|c: char| matches!(c, '*' | '_' | '`' | ':')))
}

/// The path in a "File: src/main.rs" line.
fn file_label(line: &str) -> Option<String> {
    let text = line.trim().trim_matches(|c| c == '*' || c == '`');
    let rest = ["File:", "file:", "Filename:", "Path:"].iter().find_map(|label| text.strip_prefix(label))?;
    as_path(rest.trim().trim_matches(|c: char| matches!(c, '*' | '`')))
}

/// A path named by a comment alone on a block's first line.
fn comment_path(line: &str) -> Option<String> {
    let text = line.trim();
    let inner = ["//", "#", "--", ";"]
        .iter()
        .find_map(|open| text.strip_prefix(open))
        .or_else(|| text.strip_prefix("<!--").and_then(|t| t.strip_suffix("-->")))
        .or_else(|| text.strip_prefix("/*").and_then(|t| t.strip_suffix("*/")))?;
    let inner = inner.trim();
    let inner = ["File:", "file:", "Filename:"].iter().find_map(|l| inner.strip_prefix(l)).unwrap_or(inner).trim();
    as_path(inner).or_else(|| described_path(inner))
}

/// `text` when it reads as a relative file path: one word of path
/// characters, with no way out of the folder, whose name has an extension
/// or is one of `BARE_NAMES`.
fn as_path(text: &str) -> Option<String> {
    let text = text.strip_prefix("./").unwrap_or(text);
    let allowed = |c: char| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '+' | '@');
    if text.is_empty() || !text.chars().all(allowed) || text.starts_with('/') || text.ends_with('/') {
        return None;
    }
    if Path::new(text).components().any(|c| !matches!(c, Component::Normal(_))) {
        return None;
    }
    let name = text.rsplit('/').next()?;
    let named = match name.rsplit_once('.') {
        // `.gitignore`, `main.rs`; not `1.0` or `e.g.`.
        Some((_, ext)) => !ext.is_empty() && !ext.chars().all(|c| c.is_ascii_digit()) && name.chars().any(char::is_alphabetic),
        None => BARE_NAMES.contains(&name),
    };
    named.then(|| text.to_string())
}

/// Where `file` goes under `root`, unless that leads outside it, e.g.
/// through a linked directory.
pub fn target(root: &Path, file: &File) -> Option<PathBuf> {
    let path = root.join(&file.path);
    let root = root.canonicalize().ok()?;
    let parent = path.ancestors().skip(1).find(|dir| dir.exists())?.canonicalize().ok()?;
    if !parent.starts_with(&root) {
        return None;
    }
    // A link at the file's own place would be followed by the write.
    if path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
        return None;
    }
    Some(path)
}

/// The files of a reply sorted by what writing them would do.
#[derive(Debug, Default)]
pub struct Plan {
    /// Not there yet: safe to write.
    pub new: Vec<File>,
    /// There, with other contents: to ask about.
    pub changed: Vec<File>,
    /// Paths that lead outside the folder, left alone.
    pub refused: Vec<String>,
    /// There, and not shown to the agent whole: a reply shorter than the
    /// file can't be all of it, so it's left as it is.
    pub kept: Vec<File>,
    /// There, and a comment in the reply stands in for lines of it: see
    /// `elides`. Left as it is.
    pub elided: Vec<File>,
}

/// Sort `files` against what's under `root`, `whole` being the files the
/// agent was shown whole; a file already holding the same contents is left
/// out.
pub fn plan(root: &Path, files: Vec<File>, whole: &[String]) -> Plan {
    let mut plan = Plan::default();
    for file in files {
        match target(root, &file) {
            None => plan.refused.push(file.path),
            Some(path) => match fs::read_to_string(&path) {
                Ok(text) if text == file.content => {}
                Ok(text) if elides(&text, &file.content) => plan.elided.push(file),
                Ok(text) if !whole.contains(&file.path) && partial(&text, &file.content) => plan.kept.push(file),
                Ok(_) => plan.changed.push(file),
                Err(_) if path.exists() => plan.changed.push(file),
                Err(_) => plan.new.push(file),
            },
        }
    }
    plan
}

/// Lines added and removed going from `old` to `new`, by a Myers diff of
/// their lines, as `git diff` counts them.
pub fn line_changes(old: &str, new: &str) -> (usize, usize) {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    similar::capture_diff_slices(similar::Algorithm::Myers, &a, &b).iter().fold((0, 0), |(added, removed), op| {
        match op.as_tag_tuple() {
            (similar::DiffTag::Equal, ..) => (added, removed),
            (_, gone, came) => (added + came.len(), removed + gone.len()),
        }
    })
}

/// Write `files` under `root`, making their folders: the paths written,
/// then a message for each that failed.
pub fn write(root: &Path, files: &[File]) -> (Vec<String>, Vec<String>) {
    let (mut written, mut failed) = (Vec::new(), Vec::new());
    for file in files {
        let Some(path) = target(root, file) else {
            failed.push(format!("{}: outside {}", file.path, root.display()));
            continue;
        };
        let result = path
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(&path, &file.content));
        match result {
            Ok(()) => written.push(file.path.clone()),
            Err(e) => failed.push(format!("{}: {}", file.path, e)),
        }
    }
    (written, failed)
}

/// The command that checks the project at `root` still builds after
/// `written` changed, by its `kind`, when it has one: a quick one that
/// needs only the toolchain, run in `root`. A project with no build of its
/// own, or no kind at all, as a folder of scripts, gets each file written
/// checked on its own by what it is: a shell script parsed by `bash -n`, a
/// Python file compiled, and so on. None when nothing fitting can be run.
pub fn check_command(root: &Path, kind: Option<&str>, written: &[String]) -> Option<String> {
    let project = match kind {
        Some("Rust") => Some("cargo check --quiet".to_string()),
        Some("Go") => Some("go build ./...".to_string()),
        Some("Elixir") => Some("mix compile".to_string()),
        Some("Swift") => Some("swift build".to_string()),
        // The project's own build, which resolves imports as a bundler
        // does; else the type checker.
        Some("JavaScript/TypeScript") if build_script(root) => Some("npm run --silent build".to_string()),
        Some("JavaScript/TypeScript") if root.join("tsconfig.json").is_file() => {
            Some("npx --no-install tsc --noEmit -p .".to_string())
        }
        Some("Java") => Some("mvn -q -DskipTests compile".to_string()),
        Some("Java/Kotlin" | "Kotlin") => root.join("gradlew").is_file().then(|| "./gradlew -q build -x test".to_string()),
        _ => None,
    };
    project.or_else(|| each_file(written))
}

/// What checks each file of `written` on its own, by its extension, run
/// one after the other and stopping at the first that fails.
fn each_file(written: &[String]) -> Option<String> {
    let checks: Vec<String> = written
        .iter()
        .filter_map(|path| {
            let ext = path.rsplit_once('.').map(|(_, e)| e)?;
            let cmd = match ext {
                "sh" | "bash" => "bash -n",
                "zsh" => "zsh -n",
                "py" => "python3 -m py_compile",
                "js" | "mjs" | "cjs" | "jsx" => "node --check",
                "rb" => "ruby -c",
                "php" => "php -l",
                "pl" => "perl -c",
                "lua" => "luac -p",
                _ => return None,
            };
            Some(format!("{} '{}'", cmd, path.replace('\'', "'\\''")))
        })
        .collect();
    (!checks.is_empty()).then(|| checks.join(" && "))
}

/// The command that runs `root`'s tests once a change builds, for the
/// post-run skill: its end-to-end tests when it has some, else all of them;
/// none when it has no tests to run.
pub fn test_command(root: &Path, kind: Option<&str>) -> Option<String> {
    let scripts = package_scripts(root);
    if let Some(name) = ["test:e2e", "e2e"].into_iter().find(|name| scripts[*name].is_string()) {
        return Some(format!("npm run --silent {name}"));
    }
    if let Some(target) = make_target(root, &["e2e", "test-e2e"]) {
        return Some(format!("make {target}"));
    }
    match kind {
        Some("Rust") => Some("cargo test --quiet".to_string()),
        Some("Go") => Some("go test ./...".to_string()),
        Some("Elixir") => Some("mix test".to_string()),
        Some("Swift") => Some("swift test".to_string()),
        // `npm init`'s placeholder only fails.
        Some("JavaScript/TypeScript") => scripts["test"]
            .as_str()
            .filter(|script| !script.contains("no test specified"))
            .map(|_| "npm test --silent".to_string()),
        Some("Python") => ["pytest.ini", "conftest.py", "tests"]
            .iter()
            .any(|name| root.join(name).exists())
            .then(|| "python3 -m pytest -q".to_string()),
        Some("Java") => Some("mvn -q test".to_string()),
        Some("Java/Kotlin" | "Kotlin") => root.join("gradlew").is_file().then(|| "./gradlew -q test".to_string()),
        _ => None,
    }
}

/// `root`'s `package.json` scripts; null when there are none.
fn package_scripts(root: &Path) -> serde_json::Value {
    fs::read_to_string(root.join("package.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .map_or(serde_json::Value::Null, |pkg| pkg["scripts"].clone())
}

/// The first of `targets` that `root`'s Makefile has.
fn make_target<'a>(root: &Path, targets: &[&'a str]) -> Option<&'a str> {
    let makefile = fs::read_to_string(root.join("Makefile")).ok()?;
    targets.iter().copied().find(|target| makefile.lines().any(|line| line.starts_with(&format!("{target}:"))))
}

/// Whether the package.json at `root` has a `build` script.
fn build_script(root: &Path) -> bool {
    package_scripts(root)["build"].is_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_heading_names_the_block_after_a_paragraph_about_it() {
        let reply = "Here is the app.\n\n### File: `main.rs`\nThis file reads a line and prints it.\n\n```rust\nfn main() {}\n```\n";
        assert_eq!(paths(reply), ["main.rs"]);
        // Named once: a second block under no heading of its own is no file.
        let twice = format!("{reply}\nRun it:\n\n```rust\nfn other() {{}}\n```\n");
        assert_eq!(paths(&twice), ["main.rs"]);
        // A shell block under it is commands; its heredoc names the file.
        let shell = "### File: `main.rs`\nWrite it with:\n\n```sh\ncat > src/main.rs <<'EOF'\nfn main() {}\nEOF\n```\n";
        assert_eq!(paths(shell), ["src/main.rs"]);
    }

    fn paths(reply: &str) -> Vec<String> {
        extract(reply).into_iter().map(|f| f.path).collect()
    }

    #[test]
    fn finds_paths_above_in_the_info_string_and_in_a_first_comment() {
        let reply = "Here's the project.\n\n**`Cargo.toml`**\n```toml\n[package]\nname = \"hi\"\n```\n\n\
            ### src/main.rs\n\n```rust\nfn main() {}\n```\n\n```rust src/lib.rs\npub fn f() {}\n```\n\n\
            ```python\n# tools/run.py\nprint(1)\n```\n";
        let files = extract(reply);
        assert_eq!(paths(reply), ["Cargo.toml", "src/main.rs", "src/lib.rs", "tools/run.py"]);
        assert_eq!(files[0].content, "[package]\nname = \"hi\"\n");
        assert_eq!(files[3].content, "# tools/run.py\nprint(1)\n");
    }

    #[test]
    fn leaves_commands_and_unnamed_blocks_alone() {
        let reply = "Run this:\n\n```bash\ncargo new hello\n```\n\nThen edit your `Cargo.toml`:\n\n```toml\n\
            [dependencies]\n```\n\nVersion 1.0\n```\nplain\n```\n";
        assert!(extract(reply).is_empty(), "{:?}", extract(reply));
    }

    #[test]
    fn shell_blocks_without_a_path_are_commands_to_run() {
        let reply = "Committing it:\n\n```bash\ngit add -A\ngit commit -m \"feat: tags\"\n```\n\nthen\n\n```sh\n$ git push\n```\n\n\
            `scripts/run.sh`\n```sh\necho a file\n```\n\n```\nplain\n```\n\n```sh\n# only a comment\n```\n";
        assert_eq!(commands(reply), ["git add -A\ngit commit -m \"feat: tags\"", "git push"]);
        assert_eq!(extract(reply).len(), 1);
        assert!(commands("No commands here\n").is_empty());
        let transcript = "```console\n$ git status\nOn branch main\nnothing to commit\n$ git push\n```\n";
        assert_eq!(commands(transcript), ["git status\ngit push"]);
        assert_eq!(
            placeholders("git remote add origin https://github.com/<your-username>/todo-app.git\ngit push -u origin main"),
            ["<your-username>"]
        );
        assert_eq!(placeholders("export TOKEN=YOUR_TOKEN_HERE"), ["YOUR_TOKEN_HERE"]);
        assert_eq!(placeholders("sort < names.txt > out.txt && a <branch-name> c"), ["<branch-name>"]);
        assert_eq!(placeholders("export KEY=<API KEY> && cd <PATH>"), ["<API KEY>", "<PATH>"]);
        assert_eq!(placeholders("ssh <yourhost>"), ["<yourhost>"]);
        // HTML a command writes isn't a placeholder.
        assert!(placeholders("echo '<h1>Hello</h1><p>Hi</p><br/>' > index.html").is_empty());
        assert!(placeholders("cat > index.html <<EOF\n<div class=\"app\"><b>x</b></div>\nEOF").is_empty());
        assert!(placeholders("git push -u origin main").is_empty());
        assert!(placeholders("cat <<EOF > x\nhi\nEOF").is_empty());
    }

    #[test]
    fn refuses_paths_out_of_the_folder() {
        for bad in ["/etc/passwd", "../x.rs", "src/../../x.rs", "~/.zshrc", "a b.rs", "http://x.io/a.js"] {
            assert_eq!(as_path(bad), None, "{}", bad);
        }
        assert_eq!(as_path("./src/main.rs").as_deref(), Some("src/main.rs"));
        assert_eq!(as_path(".gitignore").as_deref(), Some(".gitignore"));
        assert_eq!(as_path("Makefile").as_deref(), Some("Makefile"));
    }

    #[test]
    fn a_file_line_over_an_indented_block_is_that_file() {
        let reply = "Here's the missing file:\n\nFile: src/components/ThemeToggle.css\n\n    .theme-toggle {\n      \
            background: transparent;\n\n      border: none;\n    }\n\nThen import it.\n\n`src/x.js`\n\n\tconst a = 1;\n";
        let files = extract(reply);
        assert_eq!(paths(reply), ["src/components/ThemeToggle.css", "src/x.js"]);
        assert_eq!(files[0].content, ".theme-toggle {\n  background: transparent;\n\n  border: none;\n}\n");
        assert_eq!(files[1].content, "const a = 1;\n");
        // A path line with prose after it names nothing.
        assert!(extract("File: a.rs\nnot code\n    nor this\n").is_empty());
        // A fence left open is the reply cut off in it: not taken.
        let open = extract_with("`a.rs`\n```rust\nfn f() {}\n", true, |_| None);
        assert!(open.files.is_empty() && open.cut == ["a.rs"], "{:?}", open.cut);
        // So is an indented block a cut-off reply ends in, or one still
        // coming in: nothing after it shows it ended.
        let cut = "File: a.rs\n\n    fn f() {}\n    fn g";
        let open = extract_with(cut, false, |_| None);
        assert!(open.files.is_empty() && open.cut == ["a.rs"], "{:?}", open.cut);
        assert!(!blocks(cut)[0].closed);
        // All of the reply come, it ended there.
        assert_eq!(extract_with(cut, true, |_| None).files[0].content, "fn f() {}\nfn g\n");
    }

    #[test]
    fn the_system_context_names_the_os_shell_and_tools_but_no_secrets() {
        let text = system_context();
        assert!(text.starts_with("The machine my commands run on:\n- OS: "), "{}", text);
        assert!(text.contains(std::env::consts::ARCH) && text.contains("- Shell: commands run with `"), "{}", text);
        // Only the listed variables: never a token from the environment.
        for (key, _) in std::env::vars() {
            if !ENV_VARS.contains(&key.as_str()) {
                let leaked = [": ", ", "].iter().any(|at| text.contains(&format!("{}{}=", at, key)));
                assert!(!leaked, "{} leaked: {}", key, text);
            }
        }
    }

    #[test]
    fn a_file_label_inside_a_bare_fence_names_the_block_within() {
        let reply = "```\nFile: src/main.rs\n```rust\nfn main() {}\n```\n";
        let files = extract(reply);
        assert_eq!(files, [File { path: "src/main.rs".into(), content: "fn main() {}\n".into() }]);
        let reply = "```toml\nFile: Cargo.toml\n[package]\n```\n";
        assert_eq!(extract(reply)[0].content, "[package]\n");
    }

    #[test]
    fn a_block_inside_a_longer_fence_is_its_content() {
        let reply = "`README.md`\n````markdown\n# Hi\n```sh\ncargo run\n```\n````\n";
        let files = extract(reply);
        assert_eq!(paths(reply), ["README.md"]);
        assert_eq!(files[0].content, "# Hi\n```sh\ncargo run\n```\n");
    }

    #[test]
    fn plans_new_changed_and_unchanged_files_then_writes() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("same.txt"), "same\n").unwrap();
        fs::write(dir.path().join("old.txt"), "old\n").unwrap();
        let file = |path: &str, content: &str| File { path: path.into(), content: content.into() };
        let plan = plan(dir.path(), vec![file("same.txt", "same\n"), file("old.txt", "new\n"), file("src/a.rs", "a\n")], &[]);
        assert_eq!(plan.new, [file("src/a.rs", "a\n")]);
        assert_eq!(plan.changed, [file("old.txt", "new\n")]);
        let (written, failed) = write(dir.path(), &plan.new);
        assert_eq!((written, failed), (vec!["src/a.rs".to_string()], vec![]));
        assert_eq!(fs::read_to_string(dir.path().join("src/a.rs")).unwrap(), "a\n");
    }

    #[cfg(unix)]
    #[test]
    fn will_not_write_through_a_link_out_of_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("out")).unwrap();
        let file = File { path: "out/x.rs".into(), content: "x\n".into() };
        assert_eq!(target(dir.path(), &file), None);
        assert_eq!(plan(dir.path(), vec![file], &[]).refused, ["out/x.rs"]);
    }

    #[test]
    fn a_file_the_agent_never_saw_whole_is_not_cut_down() {
        let dir = tempfile::tempdir().unwrap();
        let long: String = (1..=100).map(|i| format!("line {}\n", i)).collect();
        fs::write(dir.path().join("big.rs"), &long).unwrap();
        let file = |content: &str| File { path: "big.rs".into(), content: content.into() };
        // A snippet for a file shown in part, or not at all, is kept out.
        let sorted = plan(dir.path(), vec![file("fn snippet() {}\n")], &[]);
        assert_eq!(sorted.kept, [file("fn snippet() {}\n")]);
        assert!(sorted.changed.is_empty());
        // Shown whole, the reply is the edit, however short.
        let sorted = plan(dir.path(), vec![file("fn snippet() {}\n")], &["big.rs".to_string()]);
        assert_eq!(sorted.changed.len(), 1);
        // Near its size, it's taken as the whole file.
        let most = long.lines().skip(5).map(|l| format!("{}\n", l)).collect::<String>();
        assert_eq!(plan(dir.path(), vec![file(&most)], &[]).changed.len(), 1);
    }

    #[test]
    fn rust_or_go_source_outside_a_project_needs_its_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let w = |p: &[&str]| p.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(missing_manifest(dir.path(), &w(&["src/main.rs"])), Some(("Cargo.toml", "Rust")));
        assert_eq!(missing_manifest(dir.path(), &w(&["README.md", "main.go"])), Some(("go.mod", "Go")));
        assert_eq!(missing_manifest(dir.path(), &w(&["app.py", "index.html"])), None);
        fs::write(dir.path().join("Cargo.toml"), "[package]\n").unwrap();
        assert_eq!(missing_manifest(dir.path(), &w(&["src/main.rs"])), None);
    }

    #[test]
    fn the_folder_note_names_the_folder_as_the_projects_root() {
        let note = folder_note(Path::new("/home/me/small-app"));
        assert!(note.starts_with("The working folder is `/home/me/small-app`, and it is the project's root"), "{note}");
        assert!(note.contains("don't `cd`"), "{note}");
        // No one language as the example, which a model then writes in.
        assert!(!note.contains("Rust") && !note.contains("cargo") && !note.contains(".rs"), "{note}");
    }

    #[test]
    fn a_folder_with_only_hidden_entries_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(is_empty_folder(dir.path()));
        fs::create_dir_all(dir.path().join(".docent")).unwrap();
        fs::write(dir.path().join(".docentignore"), "").unwrap();
        assert!(is_empty_folder(dir.path()));
        fs::write(dir.path().join("notes.md"), "hi").unwrap();
        assert!(!is_empty_folder(dir.path()));
        assert!(!is_empty_folder(&dir.path().join("missing")));
    }

    #[test]
    fn explore_never_reads_a_secret_however_its_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let full = dir.path().join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, text).unwrap();
        };
        write(".env", "API_KEY=hunter2\n");
        write(".env.example", "API_KEY=\n");
        write("certs/server.pem", "-----BEGIN hunter2\n");
        write(".git/config", "token = hunter2\n");
        let asked: Vec<String> = [".env", "./.env:1-1", "certs/server.pem", ".git", ".git/config"]
            .iter()
            .map(|p| p.to_string())
            .chain([dir.path().join(".env").to_string_lossy().into_owned()])
            .collect();
        let read = explore_files(dir.path(), &asked, DEFAULT_BUDGET);
        assert!(!read.text.contains("hunter2"), "{}", read.text);
        assert_eq!(read.text.matches(SECRET).count(), asked.len(), "{}", read.text);
        // An example names the keys and holds none.
        let read = explore_files(dir.path(), &[".env.example".to_string()], DEFAULT_BUDGET);
        assert!(read.text.contains("API_KEY="), "{}", read.text);
        // Nor is a secret read through a link with an innocent name.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path().join(".env"), dir.path().join("notes.txt")).unwrap();
            let read = explore_files(dir.path(), &["notes.txt".to_string()], DEFAULT_BUDGET);
            assert!(!read.text.contains("hunter2") && read.text.contains(SECRET), "{}", read.text);
        }
    }

    #[test]
    fn searching_keeps_out_secrets_and_sets_aside_noise() {
        for secret in [
            ".env",
            ".env.local",
            ".env_dev",
            ".env-prod",
            ".envrc",
            "prod.env",
            "server.PEM",
            "id_rsa",
            "id_ed25519.pub",
            "id_ecdsa",
            "id_ecdsa_sk.pub",
            "id_dsa",
            "credentials-prod.json",
            ".npmrc",
            "prod.tfvars",
            "terraform.tfvars.json",
            "secrets.yaml",
            "secrets.yml",
            "putty.ppk",
            "AuthKey_ABC123.p8",
            ".vault-token",
            ".s3cfg",
            ".boto",
            "kubeconfig",
            "application_default_credentials.json",
            "service-account-prod.json",
            "service_account.json",
        ] {
            assert_eq!(guard(secret, false), Guard::Secret, "{}", secret);
        }
        for dir in [".git", ".ssh", ".aws"] {
            assert_eq!(guard(dir, true), Guard::Secret, "{}", dir);
        }
        // A worktree's `.git` is a file.
        assert_eq!(guard(".git", false), Guard::Secret);
        assert_eq!(guard(".GIT", false), Guard::Secret);
        for open in [
            ".env.example",
            ".env_sample",
            ".env-template",
            ".environment.ts",
            "env.rs",
            "keyboard.rs",
            "monkey.rs",
            "credentials.rs",
            "Cargo.toml",
            "terraform.tfvars.example",
            "variables.tf",
            "secrets.rs",
            "kubeconfig.go",
            "service.json",
            "id_card.rs",
        ] {
            assert_eq!(guard(open, false), Guard::Open, "{}", open);
        }
        for noise in ["Cargo.lock", "app.min.js", "app.js.map"] {
            assert_eq!(guard(noise, false), Guard::Noise, "{}", noise);
        }
        assert_eq!(guard("node_modules", true), Guard::Noise);
        assert_eq!(guard(".github", true), Guard::Open);
        // A file named like a folder that's skipped is still searched.
        assert_eq!(guard("build", false), Guard::Open);
    }

    #[test]
    fn a_code_project_is_briefed_and_left_for_the_agent_to_read() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(project_kind(dir.path()), None);
        fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"t\"\n").unwrap();
        assert_eq!(project_kind(dir.path()), Some("Rust"));
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        let text = project_brief(dir.path(), "Rust");
        assert!(text.starts_with("I'm working in the Rust project at"), "{}", text);
        assert!(text.contains("not a general question"), "{}", text);
        assert!(text.contains("call the `explore` tool when you need it"), "{}", text);
        assert!(!text.contains("Before you answer"), "{}", text);
        assert!(text.contains("call `grep` with a pattern"), "{}", text);
        // None of the files' contents: the agent asks for them.
        assert!(!text.contains("fn main()") && !text.contains("[package]"), "{}", text);
    }

    #[test]
    fn the_overview_lists_the_files_with_the_manifests_and_readme() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"t\"\n").unwrap();
        fs::write(dir.path().join("README.md"), "# Tool\nDoes things.\n").unwrap();
        fs::write(dir.path().join("Cargo.lock"), "lock\n").unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(dir.path().join("logo.png"), [0u8, 1, 2, 3]).unwrap();
        fs::write(dir.path().join("app.pdb"), [0u8, 1]).unwrap();
        fs::write(dir.path().join("spec.pdf"), [0u8, 1]).unwrap();
        fs::create_dir_all(dir.path().join("target/debug")).unwrap();
        fs::write(dir.path().join("target/debug/x.rs"), "built").unwrap();
        fs::create_dir_all(dir.path().join(".hidden")).unwrap();
        fs::write(dir.path().join(".hidden/x.rs"), "hidden").unwrap();
        let text = explore_overview(dir.path());
        assert!(text.starts_with("A Rust project at"), "{}", text);
        assert!(text.contains("- Cargo.toml (2 lines)\n"), "{}", text);
        assert!(text.contains("- src/main.rs (1 lines)\n"), "{}", text);
        assert!(text.contains("- logo.png (4 bytes)\n"), "{}", text);
        // Debug symbols aren't listed; a document is, for the agent's own tool to read.
        assert!(!text.contains("app.pdb") && text.contains("- spec.pdf (2 bytes)\n"), "{}", text);
        let read = explore_files(dir.path(), &["app.pdb".to_string()], DEFAULT_BUDGET);
        assert!(read.text.contains("`app.pdb`: build output or debug symbols, not read"), "{}", read.text);
        assert!(text.contains("`Cargo.toml`\n```\n[package]\nname = \"t\"\n```"), "{}", text);
        assert!(text.contains("`README.md`\n```\n# Tool\nDoes things.\n```"), "{}", text);
        // Source isn't shown, only listed; build output and hidden folders aren't.
        assert!(!text.contains("fn main()"), "{}", text);
        assert!(!text.contains("target") && !text.contains(".hidden"), "{}", text);

        let empty = tempfile::tempdir().unwrap();
        assert!(explore_overview(empty.path()).ends_with("is empty.\n"));
    }

    #[test]
    fn the_projects_own_docent_folder_is_explored_and_nothing_past_the_project() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("main.rs"), "fn main() {}\n").unwrap();
        fs::create_dir_all(dir.path().join(".docent/skills/review")).unwrap();
        fs::write(dir.path().join(".docent/skills/review/SKILL.md"), "---\nname: review\n---\nRead it.\n").unwrap();
        fs::write(dir.path().join(".docent/manifest.json"), "{}").unwrap();
        fs::write(dir.path().join(".docent/.gitignore"), "manifest.json\n").unwrap();
        // One under a subfolder is no part of this project's own.
        fs::create_dir_all(dir.path().join("sub/.docent")).unwrap();
        fs::write(dir.path().join("sub/.docent/notes.md"), "x\n").unwrap();

        let text = explore_overview(dir.path());
        assert!(text.contains("- .docent/skills/review/SKILL.md (4 lines)\n"), "{}", text);
        // What's this machine's, kept out of git, isn't listed.
        assert!(!text.contains("manifest.json") && !text.contains("sub/.docent"), "{}", text);
        let paths = |p: &[&str]| p.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let read = explore_files(dir.path(), &paths(&[".docent/", ".docent/skills/review/SKILL.md"]), DEFAULT_BUDGET);
        assert!(read.text.contains("`.docent/` holds 1 files:\n- .docent/skills/review/SKILL.md\n"), "{}", read.text);
        assert_eq!(read.whole, [".docent/skills/review/SKILL.md"]);

        // Reads stop at the project: not its parent's, nor a link out of it.
        let read = explore_files(dir.path(), &paths(&["../.docent/memory.md", ".docent/../../x"]), DEFAULT_BUDGET);
        assert!(read.whole.is_empty() && read.text.matches("not read; give a path relative").count() == 2, "{}", read.text);
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            fs::write(outside.path().join("memory.md"), "- secret\n").unwrap();
            std::os::unix::fs::symlink(outside.path(), dir.path().join(".docent/data")).unwrap();
            let read = explore_files(dir.path(), &paths(&[".docent/data/memory.md", ".docent/data"]), DEFAULT_BUDGET);
            assert!(read.whole.is_empty() && !read.text.contains("secret"), "{}", read.text);
            assert_eq!(read.text.matches("leads outside the project folder").count(), 2, "{}", read.text);
            assert!(!explore_overview(dir.path()).contains("memory.md"));
        }
    }

    #[test]
    fn the_home_folder_and_above_are_listed_only_at_their_top() {
        // `/` holds the home folder, as home does itself: its folders aren't walked.
        let (paths, _) = project_files(Path::new("/"), "");
        assert!(paths.iter().all(|p| !p.contains('/')), "{:?}", paths);
        if let Some(home) = std::env::var_os("HOME") {
            let (paths, more) = project_files(Path::new(&home), "");
            assert!(!more && paths.iter().all(|p| !p.contains('/')), "{:?}", paths);
        }
        // A project folder is walked all the way down.
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("a/b")).unwrap();
        fs::write(dir.path().join("a/b/c.txt"), "x").unwrap();
        assert_eq!(project_files(dir.path(), "").0, vec!["a/b/c.txt".to_string()]);
        assert_eq!(project_files(dir.path(), "a").0, vec!["a/b/c.txt".to_string()]);
    }

    #[test]
    fn explore_reads_files_by_line_within_the_folder_and_budget() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        let big: String = (1..=3000).map(|i| format!("let value_{} = {};\n", i, i)).collect();
        fs::write(dir.path().join("src/ui.rs"), &big).unwrap();
        let paths = |p: &[&str]| p.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        let read = explore_files(dir.path(), &paths(&["src/main.rs"]), DEFAULT_BUDGET);
        assert_eq!(read.whole, ["src/main.rs"]);
        assert!(read.text.contains("`src/main.rs` (1 lines, whole)\n```rs\n    1:fn main() {}\n```"), "{}", read.text);

        // A big file in part, said so, and how to read on.
        let read = explore_files(dir.path(), &paths(&["src/ui.rs"]), DEFAULT_BUDGET);
        assert!(read.whole.is_empty());
        assert!(read.text.contains("lines 1-"), "{}", read.text);
        assert!(read.text.contains("don't give this file back whole"), "{}", read.text);
        assert!(read.text.contains("ask for `src/ui.rs:"), "{}", read.text);

        // By its lines.
        let read = explore_files(dir.path(), &paths(&["src/ui.rs:2000-2002"]), DEFAULT_BUDGET);
        assert!(read.text.contains(" 2000:let value_2000 = 2000;\n 2001:let value_2001 = 2001;\n 2002:let value_2002 = 2002;\n"), "{}", read.text);
        assert!(!read.text.contains("value_1999") && !read.text.contains("value_2003"), "{}", read.text);

        // An absolute path inside the folder is read, as models give one.
        let full = format!("{}/src/main.rs", dir.path().display());
        let read = explore_files(dir.path(), &paths(&[full.as_str()]), DEFAULT_BUDGET);
        assert_eq!(read.whole, ["src/main.rs"], "{}", read.text);

        // A folder lists its files; nothing outside the folder is read.
        let read = explore_files(dir.path(), &paths(&["src/", "../etc/passwd", "/etc/passwd", "nope.rs"]), DEFAULT_BUDGET);
        assert!(read.text.contains("`src/` holds 2 files:\n- src/main.rs\n- src/ui.rs\n"), "{}", read.text);
        assert!(read.text.contains("`../etc/passwd`: not read; give a path relative"), "{}", read.text);
        assert!(read.text.contains("`/etc/passwd`: not read; give a path relative"), "{}", read.text);
        assert!(read.text.contains("`nope.rs`: not read ("), "{}", read.text);
        assert!(read.whole.is_empty());
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            fs::write(outside.path().join("secret"), "key\n").unwrap();
            std::os::unix::fs::symlink(outside.path().join("secret"), dir.path().join("link")).unwrap();
            let read = explore_files(dir.path(), &paths(&["link"]), DEFAULT_BUDGET);
            assert!(read.text.contains("`link`: not read; it leads outside"), "{}", read.text);
        }

        assert_eq!(budget_for(None), DEFAULT_BUDGET);
        assert_eq!(budget_for(Some(32_768)), 32_768);
        // A narrow window gets a narrow read: an 8k model's file reads
        // leave room for the rest of its prompt and its answer.
        assert_eq!(budget_for(Some(8_192)), 8_192);
        assert_eq!(budget_for(Some(2_048)), LEAST_BUDGET);
        assert_eq!(budget_for(Some(1_048_576)), MOST_BUDGET);
        assert_eq!(cut("héllo", 2), "h");
    }

    #[test]
    fn a_check_command_fits_the_project_and_the_files_written() {
        let dir = tempfile::tempdir().unwrap();
        let w = |paths: &[&str]| paths.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        assert_eq!(check_command(dir.path(), Some("Rust"), &w(&["src/main.rs"])).as_deref(), Some("cargo check --quiet"));
        assert_eq!(check_command(dir.path(), Some("Go"), &[]).as_deref(), Some("go build ./..."));
        assert_eq!(
            check_command(dir.path(), Some("Python"), &w(&["app.py", "README.md", "it's.py"])).as_deref(),
            Some("python3 -m py_compile 'app.py' && python3 -m py_compile 'it'\\''s.py'")
        );
        assert_eq!(check_command(dir.path(), Some("Python"), &w(&["README.md"])), None);
        assert_eq!(
            check_command(dir.path(), Some("JavaScript/TypeScript"), &w(&["index.js", "App.jsx"])).as_deref(),
            Some("node --check 'index.js' && node --check 'App.jsx'")
        );
        fs::write(dir.path().join("tsconfig.json"), "{}").unwrap();
        assert_eq!(
            check_command(dir.path(), Some("JavaScript/TypeScript"), &w(&["index.ts"])).as_deref(),
            Some("npx --no-install tsc --noEmit -p .")
        );
        fs::write(dir.path().join("package.json"), r#"{"scripts": {"build": "vite build"}}"#).unwrap();
        assert_eq!(
            check_command(dir.path(), Some("JavaScript/TypeScript"), &w(&["index.ts"])).as_deref(),
            Some("npm run --silent build")
        );
        // No build of its own, or no kind at all: each file by what it is.
        assert_eq!(check_command(dir.path(), Some("C/C++"), &w(&["main.c"])), None);
        assert_eq!(check_command(dir.path(), Some("Kotlin"), &w(&["App.kt", "run.sh"])).as_deref(), Some("bash -n 'run.sh'"));
        assert_eq!(
            check_command(dir.path(), None, &w(&["deploy.sh", "tool.py", "notes.md"])).as_deref(),
            Some("bash -n 'deploy.sh' && python3 -m py_compile 'tool.py'")
        );
        assert_eq!(check_command(dir.path(), None, &w(&["notes.md"])), None);
    }

    #[test]
    fn a_file_in_a_reply_shows_as_its_change_as_it_streams() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\n";
        let new = "a\nb\nc\nd\nE\nf\ng\nh\ni\nj\nk\nl\nm\n";
        assert_eq!(
            diff("x.rs", Some(old), new, false).to_string(),
            "x.rs · updated, +2 −1\n@@ -2,7 +2,7 @@\n b\n c\n d\n-e\n+E\n f\n g\n h\n@@ -10,3 +10,4 @@\n j\n k\n l\n+m\n"
        );
        let numbered = diff("x.rs", Some(old), new, false);
        assert_eq!(numbered.lines[4..6], [DiffLine::Remove(5, "e".into()), DiffLine::Add(5, "E".into())]);
        assert_eq!(numbered.lines[13], DiffLine::Add(13, "m".into()));
        assert_eq!(diff("x.rs", None, "x\ny\n", false).to_string(), "x.rs · created, +2\n@@ -0,0 +1,2 @@\n+x\n+y\n");
        let long: String = (1..=50).map(|i| format!("l{}\n", i)).collect();
        assert!(diff("x.rs", None, &long, true).to_string().ends_with("+l40\n… 10 more lines\n"));
        assert_eq!(diff("x.rs", Some("same\n"), "same\n", false).to_string(), "x.rs · updated, +0 −0\n");
        // Streaming, the old file's tail isn't removed yet; closed, it is.
        assert_eq!(diff("x.rs", Some("a\nb\nc\n"), "a\nB\n", true).to_string(), "x.rs · updated, +1 −1\n@@ -1,2 +1,2 @@\n a\n-b\n+B\n");
        assert_eq!(
            diff("x.rs", Some("a\nb\nc\n"), "a\nB\n", false).to_string(),
            "x.rs · updated, +1 −2\n@@ -1,3 +1,2 @@\n a\n-b\n-c\n+B\n"
        );
        // A reply with much less than the file isn't all of it.
        assert!(partial(old, "a\nb\n") && !partial(old, new));

        let reply = "Done.\n\n**`src/a.rs`**\n\n```rust\nfn a() {}\n```\n\n`b.txt`\n\n    hello\n\n```sh\nls\n";
        let blocks = blocks(reply);
        let seen: Vec<(&str, usize)> = blocks.iter().map(|b| (b.file.path.as_str(), b.fence)).collect();
        assert_eq!(seen, [("src/a.rs", 4), ("b.txt", 10)]);
        assert!(block_closed("```rust\nfn a() {}\n```"));
        assert!(!block_closed("```rust\nfn a() {}"));
    }

    #[test]
    fn counts_lines_added_and_removed() {
        assert_eq!(line_changes("", "a\nb\n"), (2, 0));
        assert_eq!(line_changes("a\nb\nc\n", "a\nx\nc\nd\n"), (2, 1));
        assert_eq!(line_changes("a\n", "a\n"), (0, 0));
        assert_eq!(line_changes("a\nb\n", ""), (0, 2));
        assert_eq!(line_changes("", ""), (0, 0));
        // A few lines in a big file are a few lines, not the whole file.
        let old: String = (0..5_000).map(|i| format!("line {i}\n")).collect();
        let new = old.replacen("line 10\n", "// why\nline 10\n", 1).replacen("line 4000\n", "line 4000!\n", 1);
        assert_eq!(line_changes(&old, &new), (2, 1));
    }

    #[test]
    fn a_prompt_naming_a_file_of_the_project_is_about_its_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src/components")).unwrap();
        fs::write(dir.path().join("src/components/TodoList.jsx"), "x").unwrap();
        let error = format!(
            "[plugin:vite:import-analysis] Failed to resolve import \"./TodoList.css\" from \"src/components/TodoList.jsx\". \
             Does the file exist?\n{}/src/components/TodoList.jsx:2:7",
            dir.path().display()
        );
        assert!(mentions_file(dir.path(), &error));
        assert!(mentions_file(dir.path(), &format!("see {}/src/components/TodoList.jsx:2:7", dir.path().display())));
        assert!(!mentions_file(dir.path(), "import ./TodoList.css fails"));
        assert!(!mentions_file(dir.path(), "what does the contract say about src/other.jsx?"));
    }

    #[test]
    fn asks_for_files_when_the_prompt_makes_something() {
        assert!(wants_files("Generate a rust project"));
        assert!(wants_files("set up a vite app"));
        assert!(!wants_files("what does the contract say about renewals?"));
        // Work in the folder that isn't a file is done by its commands.
        assert!(wants_files("install terraform"));
        assert!(wants_files("Run ./box.sh up"));
        assert!(wants_files("deploy it"));
    }

    #[test]
    fn heredocs_in_a_shell_block_are_files_and_not_commands() {
        let reply = "Done.\n\n```sh\nmkdir -p src && cat > src/main.rs <<'EOF'\nfn main() {}\nEOF\ncat >Cargo.toml << \"EOF\"\n[package]\nEOF\ngit add -A\n```\n";
        let files = extract(reply);
        assert_eq!(paths(reply), ["src/main.rs", "Cargo.toml"]);
        assert_eq!(files[0].content, "fn main() {}\n");
        assert_eq!(files[1].content, "[package]\n");
        assert_eq!(commands(reply), ["git add -A"]);
        let blocks = blocks(reply);
        assert_eq!((blocks[0].fence, blocks[0].end, blocks[0].closed), (3, 6, true));
    }

    #[test]
    fn a_heredoc_in_a_block_named_otherwise_writes_its_body_not_the_command() {
        let body = "cat > build.mjs <<'EOF'\nconsole.log(1);\nEOF\n";
        for reply in [
            format!("**build.mjs**\n\n```sh\n{body}```\n"),
            format!("### build.mjs\n\n```js\n{body}```\n"),
            format!("```js build.mjs\n{body}```\n"),
        ] {
            let files = extract(&reply);
            assert_eq!(files.len(), 1, "{reply}");
            assert_eq!((files[0].path.as_str(), files[0].content.as_str()), ("build.mjs", "console.log(1);\n"), "{reply}");
            assert!(commands(&reply).is_empty(), "{reply}");
        }
    }

    #[test]
    fn a_fence_inside_a_heredoc_is_the_files() {
        let reply = "```sh\ncat > README.md <<'EOF'\n# Hi\n```\ncargo run\n```\nEOF\n```\nafter";
        assert_eq!(extract(reply)[0].content, "# Hi\n```\ncargo run\n```\n");
        assert!(commands(reply).is_empty());
        // Its end word not come yet, the fence still closes the block.
        let cut = "```sh\ncat > a.txt <<EOF\nhi\n```\nmore prose";
        assert_eq!(extract(cut)[0].content, "hi\n");
        assert!(blocks(cut)[0].closed);
    }

    #[test]
    fn an_edit_copied_with_a_commands_line_numbers_applies() {
        let file = "const speed = 3;\n\nfunction tick(x) {\n  return x + speed;\n}\n";
        let edit = |search: &str, replace: &str| format!("```edit app.js\n<<<<<<< SEARCH\n{search}\n=======\n{replace}\n>>>>>>> REPLACE\n```\n");
        let want = "const speed = 5;\n\nfunction tick(x) {\n  return x + speed;\n}\n";
        for reply in [
            // explore's.
            edit("    1:const speed = 3;\n    2:\n    3:function tick(x) {", "    1:const speed = 5;\n    2:\n    3:function tick(x) {"),
            // explore's old style, its blank line's spaces trimmed.
            edit("    1  const speed = 3;\n    2\n    3  function tick(x) {", "    1  const speed = 5;\n    2\n    3  function tick(x) {"),
            // cat -n's.
            edit("     1\tconst speed = 3;\n     2\t\n     3\tfunction tick(x) {", "const speed = 5;\n\nfunction tick(x) {"),
            // rg's, piped and with headings.
            edit("app.js:1:const speed = 3;\napp.js-2-\napp.js-3-function tick(x) {", "app.js:1:const speed = 5;\napp.js-2-\napp.js-3-function tick(x) {"),
            edit("1:const speed = 3;\n2-", "1:const speed = 5;\n2-"),
        ] {
            let found = extract_with(&reply, true, |_| Some(file.into()));
            assert!(found.failed.is_empty(), "{reply}: {:?}", found.failed);
            assert_eq!(found.files[0].content, want, "{reply}");
        }
        // New lines in the REPLACE come with no number: the numbered ones
        // still lose theirs, and none is written into the file.
        let mixed = edit("    3  function tick(x) {\n    4    return x + speed;", "    3  function tick(x) {\n  x = clamp(x);\n    4    return x + speed;");
        let found = extract_with(&mixed, true, |_| Some(file.into()));
        assert_eq!(found.files[0].content, "const speed = 3;\n\nfunction tick(x) {\n  x = clamp(x);\n  return x + speed;\n}\n");
        // A line of the file that only looks numbered is found as it is.
        let found = extract_with(&edit("12:30 lunch", "13:00 lunch"), true, |_| Some("9:00 standup\n12:30 lunch\n".into()));
        assert_eq!(found.files[0].content, "9:00 standup\n13:00 lunch\n");
    }

    #[test]
    fn an_edit_block_left_open_at_a_finished_reply_applies() {
        let file = "const speed = 3;\n\nfunction tick(x) {\n  return x + speed;\n}\n";
        let pair = "```edit app.js\n<<<<<<< SEARCH\nconst speed = 3;\n=======\nconst speed = 5;\n>>>>>>> REPLACE\n";
        let want = "const speed = 5;\n\nfunction tick(x) {\n  return x + speed;\n}\n";
        // Its last pair whole, only its closing fence left off, as small
        // models write it: the reply ended, so nothing's missing.
        let found = extract_with(pair, true, |_| Some(file.into()));
        assert!(found.cut.is_empty() && found.failed.is_empty(), "{:?} {:?}", found.cut, found.failed);
        assert_eq!(found.files[0].content, want);
        // So with lines after it the pairs don't take in.
        let trailing = format!("{pair}\n    return x + speed;\n}}\n");
        let found = extract_with(&trailing, true, |_| Some(file.into()));
        assert!(found.cut.is_empty(), "{:?}", found.cut);
        assert_eq!(found.files[0].content, want);
        // Stopped at the output limit, it may be missing pairs: not made.
        let found = extract_with(pair, false, |_| Some(file.into()));
        assert_eq!(found.cut, ["app.js"]);
        assert!(found.files.is_empty());
        // Nor is one whose last pair has no REPLACE line.
        let open = "```edit app.js\n<<<<<<< SEARCH\nconst speed = 3;\n=======\nconst speed = 5;\n";
        let found = extract_with(open, true, |_| Some(file.into()));
        assert_eq!(found.cut, ["app.js"]);
        assert!(found.files.is_empty());
    }

    #[test]
    fn an_edit_with_explores_line_numbers_still_applies() {
        let file = "let a = 1;\nlet b = 2;\n\nlet c = 3;\n";
        let numbered = "```edit app.js\n<<<<<<< SEARCH\n    2  let b = 2;\n\n    4  let c = 3;\n=======\n    2  let b = 20;\n\n    4  let c = 3;\n>>>>>>> REPLACE\n```\n";
        let found = extract_with(numbered, true, |_| Some(file.into()));
        assert!(found.failed.is_empty(), "{:?}", found.failed);
        assert_eq!(found.files[0].content, "let a = 1;\nlet b = 20;\n\nlet c = 3;\n");
        // Two numbered pairs in a block, made together, read the same way.
        let two = "```edit app.js\n<<<<<<< SEARCH\n    1  let a = 1;\n=======\n    1  let a = 10;\n>>>>>>> REPLACE\n\
                   <<<<<<< SEARCH\n    4  let c = 3;\n=======\n    4  let c = 30;\n>>>>>>> REPLACE\n```\n";
        let found = extract_with(two, true, |_| Some(file.into()));
        assert!(found.failed.is_empty(), "{:?}", found.failed);
        assert_eq!(found.files[0].content, "let a = 10;\nlet b = 2;\n\nlet c = 30;\n");
        // The example the agent is shown applies.
        let example = EDIT_EXAMPLE.split_once("\n\n").unwrap().1;
        let app = "const speed = 3;\n\nfunction tick(x) {\n  return x + speed;\n}\n";
        let readme = "# App\n\nRuns at speed 3.\n";
        let done = extract_with(example, true, |p| Some(if p == "README.md" { readme.into() } else { app.into() }));
        assert!(done.failed.is_empty(), "{:?}", done.failed);
        assert_eq!(done.files[0].content, app.replace("speed = 3", "speed = 5"));
        assert_eq!((done.files[1].path.as_str(), done.files[1].content.as_str()), ("README.md", "# App\n\nRuns at speed 5.\n"));
    }

    #[test]
    fn only_a_line_that_may_end_a_block_is_worth_a_parse() {
        for line in ["```", "````\n", "  ```", "~~~", ">>>>>>> REPLACE", "EOF", "END_OF_FILE\n"] {
            assert!(may_close_block(line), "{line}");
        }
        for line in ["const a = 1;", "", "  <div class=\"row\">", "<<<<<<< SEARCH", "======="] {
            assert!(!may_close_block(line), "{line}");
        }
    }

    #[test]
    fn a_file_the_reply_was_cut_off_in_isnt_taken() {
        // At the token limit, partway through the second file.
        let reply = "```sh\ncat > a.txt <<'EOF'\nwhole\nEOF\n```\n\n```sh\ncat > index.html <<'EOF'\n<html>\n<script>\nctx";
        let found = extract_with(reply, true, |_| None);
        assert_eq!(found.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["a.txt"]);
        assert_eq!(found.cut, ["index.html"]);
        // An edit cut off is left too, not half made.
        let edit = "```edit app.js\n<<<<<<< SEARCH\nold\n=======\nne";
        let found = extract_with(edit, true, |_| Some("old\n".into()));
        assert!(found.files.is_empty() && found.cut == ["app.js"], "{:?}", found.cut);
    }

    #[test]
    fn a_heredoc_streaming_in_is_open() {
        let blocks = blocks("```sh\ncat > a.txt <<'EOF'\none\ntw");
        assert_eq!(blocks[0].file.content, "one\ntw\n");
        assert!(!blocks[0].closed);
    }

    #[test]
    fn a_fence_inside_an_edit_is_the_files() {
        let readme = "# App\n\n```sh\nnpm start\n```\n";
        let reply = "```edit README.md\n<<<<<<< SEARCH\n```sh\nnpm start\n```\n=======\n```sh\nnpm run dev\n```\n>>>>>>> REPLACE\n```\n\nDone.\n";
        let got = extract_with(reply, true, |_| Some(readme.to_string()));
        assert!(got.failed.is_empty(), "{:?}", got.failed);
        assert_eq!(got.files[0].content, "# App\n\n```sh\nnpm run dev\n```\n");
        assert!(blocks(reply)[0].closed);
        assert!(commands(reply).is_empty());
        // Its REPLACE line not come, the fence still closes the block.
        let cut = "```edit README.md\n<<<<<<< SEARCH\n```sh\nnpm start\n```\nmore prose";
        assert!(blocks(cut)[0].closed);
    }

    #[test]
    fn an_edit_block_opened_with_four_backticks_holds_three() {
        let readme = "# App\n\n```sh\nnpm start\n```\n";
        let reply = "````edit README.md\n<<<<<<< SEARCH\n```sh\nnpm start\n```\n=======\n```sh\nnpm run dev\n```\n>>>>>>> REPLACE\n````\n";
        let got = extract_with(reply, true, |_| Some(readme.to_string()));
        assert!(got.failed.is_empty(), "{:?}", got.failed);
        assert_eq!(got.files[0].content, "# App\n\n```sh\nnpm run dev\n```\n");
    }

    #[test]
    fn a_heading_underline_in_an_edit_isnt_its_divider() {
        // Underlined with seven: the split whose search is in the file.
        let readme = "Docent\n=======\n\nOld intro.\n";
        let reply = "```edit README.md\n<<<<<<< SEARCH\nDocent\n=======\n\nOld intro.\n=======\nDocent\n=======\n\nNew intro.\n>>>>>>> REPLACE\n```\n";
        let got = extract_with(reply, true, |_| Some(readme.to_string()));
        assert!(got.failed.is_empty(), "{:?}", got.failed);
        assert_eq!(got.files[0].content, "Docent\n=======\n\nNew intro.\n");
        // Underlined with more than seven: never a divider.
        let readme = "Smartloop\n=========\n\nOld.\n";
        let reply = "```edit README.md\n<<<<<<< SEARCH\nSmartloop\n=========\n\nOld.\n=======\nSmartloop\n=========\n\nNew.\n>>>>>>> REPLACE\n```\n";
        let got = extract_with(reply, true, |_| Some(readme.to_string()));
        assert!(got.failed.is_empty(), "{:?}", got.failed);
        assert_eq!(got.files[0].content, "Smartloop\n=========\n\nNew.\n");
    }

    fn edit(search: &str, replace: &str) -> Edit {
        Edit { search: search.into(), replace: replace.into(), splits: Vec::new() }
    }

    #[test]
    fn an_edit_block_gives_its_search_and_replace_pairs() {
        let reply = "Fix:\n\n```edit src/main.rs\n<<<<<<< SEARCH\n    old();\n=======\n    new();\n>>>>>>> REPLACE\n<<<<<<< SEARCH\nfn a() {}\n=======\n>>>>>>> REPLACE\n```\n";
        let blocks = blocks(reply);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].file.path, "src/main.rs");
        assert_eq!(blocks[0].edit.as_deref(), Some(&[edit("    old();", "    new();"), edit("fn a() {}", "")][..]));
        // Not a command to run, and not the file whole.
        assert!(commands(reply).is_empty());
        // Still coming in, only the pairs that have ended count.
        let open = "```edit a.rs\n<<<<<<< SEARCH\nx\n=======\ny\n>>>>>>> REPLACE\n<<<<<<< SEARCH\nz\n=======\n";
        let blocks = super::blocks(open);
        assert!(!blocks[0].closed);
        assert_eq!(blocks[0].edit.as_deref(), Some(&[edit("x", "y")][..]));
    }

    #[test]
    fn edit_markup_is_never_written_into_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let was = "const a = 1;\nget theme(){\n  return old;\n}\nconst z = 9;\n";
        fs::write(dir.path().join("app.js"), was).unwrap();
        let now = "const a = 1;\nget theme(){\n  return seasonal;\n}\nconst z = 9;\n";
        // A pair's lines in a block marked as code, with no SEARCH line.
        let unmarked = "app.js\n```js\nget theme(){\n  return old;\n}\n=======\nget theme(){\n  return seasonal;\n}\n    >>>>>>> REPLACE\n```\n";
        // The file whole, a REPLACE line left under the lines it changed.
        let whole = "app.js\n```js\nconst a = 1;\nget theme(){\n  return seasonal;\n}\n    >>>>>>> REPLACE\nconst z = 9;\n```\n";
        // The same in a heredoc.
        let heredoc = "```sh\ncat > app.js <<'EOF'\nconst a = 1;\nget theme(){\n  return seasonal;\n}\n>>>>>>> REPLACE\nconst z = 9;\nEOF\n```\n";
        // A pair with no REPLACE line, then another.
        let unended = "```edit app.js\n<<<<<<< SEARCH\n  return old;\n=======\n  return seasonal;\n<<<<<<< SEARCH\nconst z = 9;\n=======\nconst z = 9;\n>>>>>>> REPLACE\n```\n";
        for reply in [unmarked, whole, heredoc, unended] {
            let got = extract_in(dir.path(), reply);
            assert!(got.failed.is_empty(), "{reply}: {:?}", got.failed);
            assert_eq!(got.files[0].content, now, "{reply}");
        }
        // A marker line the file already had is the file's, and stays.
        let doc = "Use:\n>>>>>>> REPLACE\nold\n";
        fs::write(dir.path().join("doc.md"), doc).unwrap();
        let got = extract_in(dir.path(), "```edit doc.md\n<<<<<<< SEARCH\nold\n=======\nnew\n>>>>>>> REPLACE\n```\n");
        assert_eq!(got.files[0].content, "Use:\n>>>>>>> REPLACE\nnew\n");
    }

    #[test]
    fn an_edit_block_is_never_the_file_whole() {
        // Its markers left out: above the divider is found, below goes in.
        let reply = "```edit src/main.js\nold();\n=======\nnew();\n```\n";
        let blocks = blocks(reply);
        assert_eq!(blocks[0].edit.as_deref(), Some(&[edit("old();", "new();")][..]));
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.js"), "a();\nold();\nb();\n").unwrap();
        assert_eq!(extract_in(dir.path(), reply).files[0].content, "a();\nnew();\nb();\n");
        // No divider, or none splitting it into lines that are in the file:
        // no edit, and nothing written.
        for body in ["new();", "p\n=======\nq\n=======\nr"] {
            let found = extract_in(dir.path(), &format!("```edit src/main.js\n{body}\n```\n"));
            assert!(found.files.is_empty(), "{body}");
            assert_eq!(found.failed.len(), 1, "{body}");
        }
    }

    #[test]
    fn a_comment_standing_in_for_lines_is_found() {
        let old = "fn a() {}\nfn b() {}\nfn c() {}\n";
        for new in [
            "fn a() { 1 }\n// ... rest unchanged\n",
            "fn a() { 1 }\n    // ... existing code ...\n",
            "fn a() { 1 }\n/* … other functions as before */\n",
            "def a(): pass\n# ... rest of the file\n",
            "<p>hi</p>\n<!-- ... same as before -->\n",
        ] {
            assert!(elides(old, new), "{new}");
        }
        // Lines that aren't such a comment, or that the file had already.
        for new in [
            "fn a() { 1 }\nfn b() {}\nfn c() {}\n",
            "def stub(): ...\n",
            "// Loading...\nfn a() {}\n",
            "// see the rest of the docs\nfn a() {}\n",
        ] {
            assert!(!elides(old, new), "{new}");
        }
        let had = "x\n// ... rest unchanged\n";
        assert!(!elides(had, "y\n// ... rest unchanged\n"));
    }

    #[test]
    fn a_file_leaving_lines_out_isnt_planned_to_be_written() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}\nfn b() {}\n").unwrap();
        let file = File { path: "a.rs".into(), content: "fn a() { 1 }\n// ... rest unchanged\nfn b() {}\n".into() };
        let sorted = plan(dir.path(), vec![file.clone()], &["a.rs".to_string()]);
        assert_eq!(sorted.elided, [file]);
        assert!(sorted.changed.is_empty());
    }

    #[test]
    fn why_an_edit_failed_is_put_plainly() {
        let none = apply_edits(Some("a\n"), &[]).unwrap_err();
        assert_eq!(plainly(&none), "the change came in a form that can't be read");
        let missing = apply_edits(Some("a\n"), &[edit("zzz", "y")]).unwrap_err();
        assert_eq!(plainly(&missing), "the lines it replaces aren't in the file as it is now");
        let twice = apply_edits(Some("a\nb\na\n"), &[edit("b", "c"), edit("a", "y")]).unwrap_err();
        assert_eq!(plainly(&twice), "change 2 of 2: the lines it replaces are in the file 2 times, so it's unclear which to change");
        let empty = apply_edits(Some("a\n"), &[edit("", "y")]).unwrap_err();
        assert_eq!(plainly(&empty), "the change doesn't say which lines it replaces");
        assert!([none, missing, twice, empty].iter().all(|w| !plainly(w).contains("SEARCH")));
    }

    #[test]
    fn an_edit_block_may_leave_out_its_search_lines() {
        let reply = "```edit a.js\nold();\n=======\nnew();\n>>>>>>> REPLACE\n\nx();\n=======\ny();\n>>>>>>> REPLACE\n```\n";
        assert_eq!(blocks(reply)[0].edit.as_deref(), Some(&[edit("old();", "new();"), edit("x();", "y();")][..]));
    }

    #[test]
    fn an_edit_given_bare_is_an_edit_of_the_file_named_above() {
        let reply = "Now the canvas.\n\n**src/game.js**\n<<<<<<< SEARCH\nconst w = 1;\n=======\nconst w = 2;\n>>>>>>> REPLACE\n\n<<<<<<< SEARCH\ncanvas.\n=======\nboard.\n>>>>>>> REPLACE\n\nDone.\n";
        let blocks = blocks(reply);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].file.path, "src/game.js");
        assert!(blocks[0].closed);
        assert_eq!(blocks[0].edit.as_deref(), Some(&[edit("const w = 1;", "const w = 2;"), edit("canvas.", "board.")][..]));
        // Still coming in, it hasn't ended.
        let open = "src/game.js\n<<<<<<< SEARCH\nconst w = 1;\n=======\nconst w = 2;\n>>>>>>> REPLACE\n";
        assert!(!super::blocks(open)[0].closed);
        // With no file named, it isn't one.
        assert!(super::blocks("<<<<<<< SEARCH\na\n=======\nb\n>>>>>>> REPLACE\n").is_empty());
    }

    #[test]
    fn an_edit_naming_no_file_is_one_more_of_the_file_before_it() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("theme.sh"), "a=1\ntheme_palette\n\nhex2rgb() {\n  echo hi\n}\n").unwrap();
        let pair = "    <<<<<<< SEARCH\n    theme_palette\n\n    hex2rgb() {\n      echo hi\n    }\n    =======\n    theme_palette\n    >>>>>>> REPLACE\n";
        // Bare and indented, under prose that names no file.
        let bare = format!("```edit theme.sh\n<<<<<<< SEARCH\na=1\n=======\na=2\n>>>>>>> REPLACE\n```\n\nEdit 2 — remove the copy (it moved up):\n\n{pair}\nDone.\n");
        // Fenced, the same.
        let fenced = "**theme.sh**\n```\n<<<<<<< SEARCH\na=1\n=======\na=2\n>>>>>>> REPLACE\n```\n\nEdit 2:\n\n```\n<<<<<<< SEARCH\ntheme_palette\n\nhex2rgb() {\n  echo hi\n}\n=======\ntheme_palette\n>>>>>>> REPLACE\n```\n";
        for reply in [bare.as_str(), fenced] {
            let got = extract_in(dir.path(), reply);
            assert!(got.failed.is_empty(), "{reply}: {:?}", got.failed);
            assert_eq!(got.files[0].content, "a=2\ntheme_palette\n", "{reply}");
        }
        // Its SEARCH and REPLACE lines written as the words alone.
        let words = "```edit theme.sh\n<<<<<<< SEARCH\na=1\n=======\na=2\n>>>>>>> REPLACE\n```\n\nAnd a small tweak:\n\n    SEARCH\n    theme_palette\n\n    hex2rgb() {\n      echo hi\n    }\n    =======\n    theme_palette\n    REPLACE\n\nDone.\n";
        let got = extract_in(dir.path(), words);
        assert!(got.failed.is_empty(), "{:?}", got.failed);
        assert_eq!(got.files[0].content, "a=2\ntheme_palette\n");
        assert!(super::blocks("SEARCH\nfor the word.\n").is_empty());
        // A form of the model's own: with no divider it can't be read, and is asked for again.
        let own = "A touch-up:\n\n    EDIT theme.sh\n    a=1\n    a=2\n    END_EDIT\n";
        let got = extract_in(dir.path(), own);
        assert!(got.files.is_empty());
        assert_eq!(got.failed, vec![("theme.sh".to_string(), "the edit block has no complete SEARCH/REPLACE pair".to_string())]);
        let got = extract_in(dir.path(), "EDIT theme.sh\na=1\n=======\na=2\nEND_EDIT\n");
        assert_eq!(got.files[0].content, "a=2\ntheme_palette\n\nhex2rgb() {\n  echo hi\n}\n");
        // A script's name has no extension: alone above the pairs, or in the fence.
        fs::write(dir.path().join("jade-shell"), "x\ntheme_palette\n").unwrap();
        for reply in [
            "2. jade-shell — the call site:\n\n    jade-shell\n    <<<<<<< SEARCH\n    theme_palette\n    =======\n    pick\n    >>>>>>> REPLACE\n\nDone.\n",
            "```edit jade-shell\n<<<<<<< SEARCH\ntheme_palette\n=======\npick\n>>>>>>> REPLACE\n```\n",
            "jade-shell\n```\n<<<<<<< SEARCH\ntheme_palette\n=======\npick\n>>>>>>> REPLACE\n```\n",
        ] {
            let got = extract_in(dir.path(), reply);
            assert_eq!(got.files.first().map(|f| (f.path.as_str(), f.content.as_str())), Some(("jade-shell", "x\npick\n")), "{reply}");
        }
        // Indented under its path, it's an edit, not the file's contents.
        let got = extract_in(dir.path(), &format!("theme.sh\n\n{pair}"));
        assert_eq!(got.files[0].content, "a=1\ntheme_palette\n");
    }

    #[test]
    fn overlapping_pairs_are_made_together() {
        let file = "fn a() {\n    one();\n}\n\nfn b() {\n    two();\n}\n";
        // Both pairs hold the blank line and `fn b() {` as context: made one
        // at a time, the first changes what the second searches for.
        let made = apply_edits(
            Some(file),
            &[edit("    one();\n}\n\nfn b() {", "    uno();\n}\n\nfn b() {"), edit("}\n\nfn b() {\n    two();", "}\n\nfn b() {\n    dos();")],
        )
        .unwrap();
        assert_eq!(made, "fn a() {\n    uno();\n}\n\nfn b() {\n    dos();\n}\n");
        // The same pair twice is made once.
        let twice = apply_edits(Some(file), &[edit("one();", "uno();"), edit("one();", "uno();")]).unwrap();
        assert_eq!(twice, "fn a() {\n    uno();\n}\n\nfn b() {\n    two();\n}\n");
        // A pair searching for what an earlier one made still goes, one
        // at a time.
        let chained = apply_edits(Some(file), &[edit("one();", "uno();"), edit("uno();", "eins();")]).unwrap();
        assert!(chained.contains("eins();"), "{chained}");
        // Two pairs changing one line differently: the second finds it gone.
        assert!(apply_edits(Some(file), &[edit("    one();\n}", "    uno();\n}"), edit("fn a() {\n    one();", "fn a() {\n    eins();")]).is_err());
        // Pairs found by their spacing keep the file's own unchanged lines.
        let spaced = apply_edits(Some(file), &[edit("fn a() {\none();", "fn a() {\nuno();"), edit("two();\n}", "dos();\n}")]).unwrap();
        assert_eq!(spaced, "fn a() {\nuno();\n}\n\nfn b() {\n    dos();\n}\n");
        // At the end of a file with no newline there, none is added.
        let bare = apply_edits(Some("a\nb"), &[edit("a", "x"), edit("b", "y\nz")]).unwrap();
        assert_eq!(bare, "x\ny\nz");
    }

    #[test]
    fn an_edit_written_as_a_function_call_is_an_edit_of_its_path() {
        // As Qwen3-Coder writes it: the pairs bare, the tags on lines of
        // their own or on the REPLACE line.
        let reply = "Let me add it in `src/lib/graph.ts`:\n\n<tool_call> <function=edit src/lib/graph.ts>\n<<<<<<< SEARCH\nconst w = 1;\n=======\nconst w = 2;\n>>>>>>> REPLACE</function>\n</tool_call>\nDone.\n";
        assert!(has_edit_call_markup(reply));
        let tidy = edit_calls_as_blocks(reply);
        assert_eq!(tidy, "Let me add it in `src/lib/graph.ts`:\n\nsrc/lib/graph.ts\n<<<<<<< SEARCH\nconst w = 1;\n=======\nconst w = 2;\n>>>>>>> REPLACE\nDone.\n");
        assert!(!has_edit_call_markup(&tidy));
        let found = blocks(&tidy);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].file.path, "src/lib/graph.ts");
        assert!(found[0].closed);
        assert_eq!(found[0].edit.as_deref(), Some(&[edit("const w = 1;", "const w = 2;")][..]));
        assert_eq!(edit_calls_as_blocks(&tidy), tidy, "a second pass changes nothing");

        // Fenced, with the text ahead of the call on the same line.
        let fenced = "Now: <tool_call><function=edit src/a.rs>\n```rust\n<<<<<<< SEARCH\na\n=======\nb\n>>>>>>> REPLACE\n```\n</function></tool_call>\n";
        let found = blocks(&edit_calls_as_blocks(fenced));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].file.path, "src/a.rs");
        assert_eq!(found[0].edit.as_deref(), Some(&[edit("a", "b")][..]));
    }

    #[test]
    fn a_function_call_naming_no_path_and_a_line_still_coming_are_kept() {
        let call = "<function=bash>\n<parameter=command>\nls\n</parameter>\n";
        assert_eq!(edit_calls_as_blocks(call), call);
        let streaming = "Here.\n<tool_call> <function=edit src/li";
        assert_eq!(edit_calls_as_blocks(streaming), streaming);
    }

    #[test]
    fn a_path_may_come_with_a_note_on_it() {
        let reply = "Here are the changes:\n\n```\n# Cargo.toml - Edit block\n<<<<<<< SEARCH\na\n=======\nb\n>>>>>>> REPLACE\n```\n\n\
                     ### src/main.rs (updated)\n\n```rust\n<<<<<<< SEARCH\nc\n=======\nd\n>>>>>>> REPLACE\n```\n";
        let blocks = blocks(reply);
        let paths: Vec<&str> = blocks.iter().map(|b| b.file.path.as_str()).collect();
        assert_eq!(paths, ["Cargo.toml", "src/main.rs"]);
        assert_eq!(blocks[0].edit.as_deref(), Some(&[edit("a", "b")][..]));
        assert_eq!(super::label_path("see the docs - e.g. here"), None);
    }

    #[test]
    fn an_edit_blocks_path_may_be_its_first_line() {
        let reply = "```edit\nsrc/sound.js\n<<<<<<< SEARCH\na\n=======\nb\n>>>>>>> REPLACE\n```\n\n```edit\n**index.html**\n<<<<<<< SEARCH\nc\n=======\nd\n>>>>>>> REPLACE\n```\n";
        let blocks = blocks(reply);
        let paths: Vec<&str> = blocks.iter().map(|b| b.file.path.as_str()).collect();
        assert_eq!(paths, ["src/sound.js", "index.html"]);
        assert_eq!(blocks[0].edit.as_deref(), Some(&[edit("a", "b")][..]));
    }

    #[test]
    fn edits_are_made_in_turn_found_once() {
        let file = "fn main() {\n    old();\n}\n\nfn a() {}\n";
        let made = apply_edits(Some(file), &[edit("    old();", "    new();\n    more();"), edit("fn a() {}", "fn b() {}")]);
        assert_eq!(made.unwrap(), "fn main() {\n    new();\n    more();\n}\n\nfn b() {}\n");
        // Taking lines out.
        assert_eq!(apply_edits(Some("a\nb\nc\n"), &[edit("b", "")]).unwrap(), "a\n\nc\n");
        assert_eq!(apply_edits(Some("a\nb\nc\n"), &[edit("b\n", "")]).unwrap(), "a\nc\n");
        // Found twice, or not at all, it isn't made.
        let twice = apply_edits(Some("x\nx\n"), &[edit("x", "y")]).unwrap_err();
        assert!(twice.contains("found 2 times"), "{twice}");
        let missing = apply_edits(Some("a\n"), &[edit("a\n", "b"), edit("zz", "y")]).unwrap_err();
        assert!(missing.starts_with("edit 2 of 2") && missing.contains("isn't in the file"), "{missing}");
        // A new file from an empty search; an existing one isn't replaced so.
        assert_eq!(apply_edits(None, &[edit("", "hi")]).unwrap(), "hi\n");
        assert!(apply_edits(None, &[edit("a", "b")]).is_err());
        assert!(apply_edits(Some("a\n"), &[edit("", "b")]).is_err());
    }

    #[test]
    fn an_edit_is_found_past_whitespace_and_by_its_ends() {
        let file = "fn main() {\n\tlet x = 1;\n    let y  = 2;\n}\n";
        // Indented otherwise.
        let made = apply_edits(Some(file), &[edit("  let x = 1;\n  let y  = 2;", "\tlet z = 3;")]).unwrap();
        assert_eq!(made, "fn main() {\n\tlet z = 3;\n}\n");
        // Spaced otherwise inside the line.
        let made = apply_edits(Some(file), &[edit("let y = 2;", "let y = 4;")]).unwrap();
        assert_eq!(made, "fn main() {\n\tlet x = 1;\nlet y = 4;\n}\n");
        // Its middle a little off, found by its first and last lines.
        let file = "a\nb\nc\nd\ne\nf\n";
        let made = apply_edits(Some(file), &[edit("b\nC!\nd\ne", "x")]).unwrap();
        assert_eq!(made, "a\nx\nf\n");
    }

    #[test]
    fn a_reply_s_edits_change_the_file_there_or_say_why_not() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "fn a() {\n    old();\n}\n").unwrap();
        fs::write(dir.path().join("b.rs"), "fn b() {}\n").unwrap();
        let reply = "```edit a.rs\n<<<<<<< SEARCH\n    old();\n=======\n    new();\n>>>>>>> REPLACE\n```\n\n\
                     ```edit b.rs\n<<<<<<< SEARCH\nnope\n=======\nx\n>>>>>>> REPLACE\n```\n\n\
                     ```edit a.rs\n<<<<<<< SEARCH\n    new();\n=======\n    newer();\n>>>>>>> REPLACE\n```\n";
        let found = extract_in(dir.path(), reply);
        assert_eq!(found.files, [File { path: "a.rs".into(), content: "fn a() {\n    newer();\n}\n".into() }]);
        assert_eq!(found.edited, ["a.rs"]);
        assert_eq!(found.failed.len(), 1);
        assert_eq!(found.failed[0].0, "b.rs");
    }

    #[test]
    fn appending_adds_to_the_file_there() {
        let dir = std::env::temp_dir().join(format!("docent-append-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("notes.txt"), "a\n").unwrap();
        let reply = "```sh\ncat >> notes.txt <<'EOF'\nb\nEOF\ntee -a notes.txt <<EOF\nc\nEOF\n```\n";
        let files = extract_in(&dir, reply).files;
        assert_eq!(files, [File { path: "notes.txt".into(), content: "a\nb\nc\n".into() }]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn heredocs_that_dont_write_a_file_stay_commands() {
        for line in ["cat <<EOF | sh", "cat > /etc/hosts <<EOF", "cat > ../x.txt <<EOF", "python3 - <<'PY'"] {
            let reply = format!("```sh\n{line}\nbody\nEOF\nPY\n```\n");
            assert!(extract(&reply).is_empty(), "{line}");
            assert!(!commands(&reply).is_empty(), "{line}");
        }
    }

    #[test]
    fn a_skill_is_a_file_under_docent() {
        let reply = "```sh\nmkdir -p .docent/skills/review && cat > .docent/skills/review/SKILL.md <<'EOF'\n---\nname: review\n---\nRead it.\nEOF\n```";
        assert_eq!(paths(reply), [".docent/skills/review/SKILL.md"]);
    }

    #[test]
    fn remember_blocks_are_kept_once_and_neither_written_nor_run() {
        let reply = "Noted.\n\n```remember\n- Use pnpm, not npm\nTabs, not spaces\n```\n\n```remember\nunclosed";
        assert_eq!(remembered(reply), ["Use pnpm, not npm", "Tabs, not spaces"]);
        assert!(blocks(reply).is_empty() && commands(reply).is_empty());
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(memory_note(dir.path()), "");
        assert_eq!(remember(dir.path(), &remembered(reply)).unwrap(), ["Use pnpm, not npm", "Tabs, not spaces"]);
        let again = ["use PNPM, not npm".to_string(), "Run clippy".to_string()];
        assert_eq!(remember(dir.path(), &again).unwrap(), ["Run clippy"]);
        assert_eq!(
            fs::read_to_string(memory_path(dir.path()).unwrap()).unwrap(),
            "- Use pnpm, not npm\n- Tabs, not spaces\n- Run clippy\n"
        );
        assert!(memory_note(dir.path()).ends_with("- Use pnpm, not npm\n- Tabs, not spaces\n- Run clippy\n\n"));
    }

    #[test]
    fn asking_to_remember_is_told_apart() {
        assert!(wants_memory("Remember that we deploy with fly"));
        assert!(wants_memory("from now on use tabs"));
        assert!(wants_memory("don't forget the changelog"));
        assert!(!wants_memory("why does the build fail?"));
    }

    #[test]
    fn tests_run_end_to_end_first_and_only_when_there_are_some() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(test_command(root, Some("Rust")).as_deref(), Some("cargo test --quiet"));
        assert_eq!(test_command(root, Some("Go")).as_deref(), Some("go test ./..."));
        assert_eq!(test_command(root, Some("Python")), None);
        assert_eq!(test_command(root, Some("C/C++")), None);
        fs::create_dir(root.join("tests")).unwrap();
        assert_eq!(test_command(root, Some("Python")).as_deref(), Some("python3 -m pytest -q"));
        let package = |scripts: &str| fs::write(root.join("package.json"), format!("{{\"scripts\": {{{scripts}}}}}")).unwrap();
        package(r#""test": "echo \"Error: no test specified\" && exit 1""#);
        assert_eq!(test_command(root, Some("JavaScript/TypeScript")), None);
        package(r#""test": "vitest run""#);
        assert_eq!(test_command(root, Some("JavaScript/TypeScript")).as_deref(), Some("npm test --silent"));
        fs::write(root.join("Makefile"), "build:\n\tcc main.c\ntest-e2e: build\n\t./e2e.sh\n").unwrap();
        assert_eq!(test_command(root, Some("JavaScript/TypeScript")).as_deref(), Some("make test-e2e"));
        package(r#""test": "vitest run", "test:e2e": "playwright test""#);
        assert_eq!(test_command(root, Some("JavaScript/TypeScript")).as_deref(), Some("npm run --silent test:e2e"));
    }
}

#[cfg(test)]
mod script_kind_tests {
    use super::*;

    #[test]
    fn a_folder_of_scripts_is_a_code_project() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str| std::fs::write(dir.path().join(name), "x\n").unwrap();

        // Documents alone say nothing.
        write("README.md");
        write("notes.txt");
        assert_eq!(script_kind(dir.path()), None);
        // Nor a hidden script, nor Rust or Go source, which needs a manifest.
        write(".hook.sh");
        write("main.rs");
        write("tool.go");
        assert_eq!(script_kind(dir.path()), None);

        // A script that runs as it is does, and a shell script names the kind.
        write("build.py");
        assert_eq!(script_kind(dir.path()), Some("code"));
        write("jade.SH");
        assert_eq!(script_kind(dir.path()), Some("Shell"));

        // A manifest still decides for itself; this is only the fallback.
        assert_eq!(project_kind(dir.path()), None);
        assert_eq!(script_kind(std::path::Path::new("/no/such/folder")), None);
    }
}

