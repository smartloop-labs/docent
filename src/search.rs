//! The `grep` tool: the model searches the project's files for a pattern,
//! as it would with ripgrep, without a shell command to approve.
//!
//! It's ripgrep's own engine, run in process: `ignore` walks the folder,
//! keeping to `.gitignore`, and `grep-searcher` finds the lines. Docent
//! decides what it reaches: only the project folder, never a file
//! `files::guard` calls secret, and build output, dependencies and
//! lockfiles only when asked for by path or glob. Its arguments are named
//! after ripgrep's flags, which models already know, with none of the ones
//! that run commands or reach outside the folder.

use std::io;
use std::path::Path;

use grep_regex::RegexMatcherBuilder;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkContextKind, SinkMatch};
use ignore::overrides::OverrideBuilder;
use ignore::types::TypesBuilder;

use crate::files::{self, Guard};

/// The tool's name, as the model calls it.
pub const TOOL: &str = "grep";
/// Most matching lines one search gives back.
const MOST_MATCHES: usize = 200;
/// Most characters of one line shown: a minified file's line is cut.
const LINE_MAX: usize = 300;
/// Most lines of context around a match.
const MOST_CONTEXT: usize = 5;

/// The tool, as offered to the model.
pub fn tool() -> serde_json::Value {
    serde_json::json!({
        "type": "function",
        "function": {
            "name": TOOL,
            "description": "Search the project's files for a regex, as ripgrep does, to find where something is defined or used. Returns matching lines with their paths and line numbers, grouped by file. Respects .gitignore and leaves out build output, dependencies and secret files. Read what it finds with `explore`, by the lines around a match. Use this rather than rg or grep through the shell.",
            "parameters": {
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "The regex to search for (Rust regex syntax, as ripgrep's); literal text with `fixed_strings`"},
                    "path": {"type": "string", "description": "A file or folder to search, relative to the project folder; the whole project when left out"},
                    "glob": {"type": "array", "items": {"type": "string"}, "description": "Only files matching these globs, as ripgrep's -g: `*.rs`, `src/**/*.ts`, or a folder as `src/`; a glob starting with `!` leaves files out"},
                    "type": {"type": "string", "description": "Only files of this type, as ripgrep's -t: `rust`, `py`, `js`, `ts`, `go`, …"},
                    "ignore_case": {"type": "boolean", "description": "Match case-insensitively (-i)"},
                    "fixed_strings": {"type": "boolean", "description": "Treat the pattern as literal text, not a regex (-F)"},
                    "word_regexp": {"type": "boolean", "description": "Match whole words only (-w)"},
                    "context": {"type": "integer", "description": "Lines of context to show before and after each match (-C), at most 5"},
                    "files_with_matches": {"type": "boolean", "description": "Give only the paths of files that match (-l)"},
                    "multiline": {"type": "boolean", "description": "Let the pattern match across lines (-U)"},
                    "max_count": {"type": "integer", "description": "Most matching lines per file (-m)"},
                },
                "required": ["pattern"],
            },
        },
    })
}

/// A search, as a call's arguments ask for it.
#[derive(Debug, Default, PartialEq)]
pub struct Args {
    pub pattern: String,
    pub path: Option<String>,
    pub globs: Vec<String>,
    pub types: Vec<String>,
    pub ignore_case: bool,
    pub fixed_strings: bool,
    pub word: bool,
    pub before: usize,
    pub after: usize,
    pub files_only: bool,
    pub multiline: bool,
    pub max_count: Option<u64>,
}

impl Args {
    /// The search's options as ripgrep's flags, for the line the reply
    /// shows: `-i -t rust -g '*.rs'`; empty with none.
    pub fn flags(&self) -> String {
        let mut flags: Vec<String> = Vec::new();
        for (on, flag) in [
            (self.ignore_case, "-i"),
            (self.fixed_strings, "-F"),
            (self.word, "-w"),
            (self.multiline, "-U"),
            (self.files_only, "-l"),
        ] {
            if on {
                flags.push(flag.to_string());
            }
        }
        if self.before == self.after && self.before > 0 {
            flags.push(format!("-C {}", self.before));
        } else {
            for (lines, flag) in [(self.before, "-B"), (self.after, "-A")] {
                if lines > 0 {
                    flags.push(format!("{} {}", flag, lines));
                }
            }
        }
        if let Some(n) = self.max_count {
            flags.push(format!("-m {}", n));
        }
        flags.extend(self.types.iter().map(|t| format!("-t {}", t)));
        flags.extend(self.globs.iter().map(|g| format!("-g '{}'", g)));
        flags.join(" ")
    }
}

/// The search a call of `arguments` asks for, or what to tell the model.
/// Takes ripgrep's short flags too (`-i`, `-C`, `-A`, `-B`), and
/// `output_mode`, as models used to other grep tools give them.
pub fn args(arguments: &str) -> Result<Args, String> {
    let a: serde_json::Value = serde_json::from_str(arguments)
        .map_err(|e| format!("Error: the arguments aren't valid JSON ({}); give {{\"pattern\": \"...\"}}.", e))?;
    let Some(pattern) = a["pattern"].as_str().filter(|p| !p.is_empty()) else {
        return Err("Error: no `pattern` given; give {\"pattern\": \"...\"}.".to_string());
    };
    let flag = |names: &[&str]| names.iter().any(|n| a[*n].as_bool() == Some(true));
    let number = |names: &[&str]| names.iter().find_map(|n| a[*n].as_u64());
    let list = |name: &str| -> Vec<String> {
        match &a[name] {
            serde_json::Value::String(one) => vec![one.clone()],
            serde_json::Value::Array(many) => many.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
            _ => Vec::new(),
        }
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
    };
    let context = number(&["context", "-C"]).unwrap_or(0) as usize;
    let side = |name: &str| number(&[name]).map_or(context, |n| n as usize).min(MOST_CONTEXT);
    let path = a["path"].as_str().map(str::trim).filter(|p| !p.is_empty() && *p != "." && *p != "./");
    Ok(Args {
        pattern: pattern.to_string(),
        path: path.map(str::to_string),
        globs: list("glob"),
        types: list("type"),
        ignore_case: flag(&["ignore_case", "-i"]),
        fixed_strings: flag(&["fixed_strings", "-F"]),
        word: flag(&["word_regexp", "-w"]),
        before: side("-B"),
        after: side("-A"),
        files_only: flag(&["files_with_matches", "-l"]) || a["output_mode"].as_str() == Some("files_with_matches"),
        multiline: flag(&["multiline", "-U"]),
        max_count: number(&["max_count", "-m"]).filter(|n| *n > 0),
    })
}

/// What a search found: the text for the model, and how much it found,
/// for the line the reply shows.
#[derive(Debug)]
pub struct Found {
    pub text: String,
    pub matches: usize,
    pub files: usize,
    /// Matching lines past the search's limits, not shown: files, when
    /// only the files that match are asked for.
    pub more: usize,
    /// Why it couldn't search, as a word for telemetry: `outside`,
    /// `missing`, `secret`, `invalid_regex`, `invalid_glob`, `invalid_type`.
    pub refused: Option<&'static str>,
}

/// The lines one file matched, as they're gathered, and what's left of the
/// search's room for them.
struct Lines<'a> {
    text: String,
    matches: usize,
    /// Matching lines past the search's limits: counted, not shown.
    unshown: usize,
    room: &'a mut usize,
    left: &'a mut usize,
    /// The last line number written, to tell where context breaks.
    last: Option<u64>,
    /// Only whether the file matches is wanted, not its lines.
    files_only: bool,
}

impl Lines<'_> {
    /// Add line `number` of `bytes`, `sep` after its number: `:` for a
    /// match, `-` for context. False once the search's room is spent.
    fn line(&mut self, number: u64, bytes: &[u8], sep: char) -> bool {
        if *self.room == 0 {
            return false;
        }
        if let Some(last) = self.last
            && number > last + 1
        {
            self.text.push_str("--\n");
        }
        self.last = Some(number);
        let line = String::from_utf8_lossy(bytes);
        let line = line.trim_end_matches(['\n', '\r']);
        let shown = match line.char_indices().nth(LINE_MAX) {
            Some((at, _)) => format!("{}  [line cut]", &line[..at]),
            None => line.to_string(),
        };
        let row = format!("{}{}{}\n", number, sep, shown);
        *self.room = self.room.saturating_sub(row.len());
        self.text.push_str(&row);
        true
    }
}

impl Sink for Lines<'_> {
    type Error = io::Error;

    fn matched(&mut self, _: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, io::Error> {
        if self.files_only {
            self.matches += 1;
            return Ok(false);
        }
        let first = mat.line_number().unwrap_or(0);
        // A multiline match spans lines: each is shown, each counts. Past
        // the limits, each is still counted, to say how many weren't shown.
        for (i, line) in mat.lines().enumerate() {
            if *self.left > 0 && self.line(first + i as u64, line, ':') {
                *self.left -= 1;
                self.matches += 1;
            } else {
                self.unshown += 1;
            }
        }
        Ok(true)
    }

    fn context(&mut self, _: &Searcher, context: &SinkContext<'_>) -> Result<bool, io::Error> {
        if matches!(context.kind(), SinkContextKind::Other) || *self.left == 0 {
            return Ok(true);
        }
        self.line(context.line_number().unwrap_or(0), context.bytes(), '-');
        Ok(true)
    }
}

/// A glob naming a folder, as `src/` or `!tests/`, as the files in it:
/// ripgrep matches such a glob against folders alone, so a search with it
/// finds nothing, and a model asking for "only in src" is told no file
/// has what it's looking for.
fn folder_glob(glob: &str) -> String {
    if glob.ends_with('/') && glob.trim_start_matches('!') != "/" { format!("{}**", glob) } else { glob.to_string() }
}

/// Search the project at `root` as `args` ask, giving back at most
/// `budget` characters. Never fails: why it couldn't search is the
/// result, so the model can ask again.
pub fn run(root: &Path, args: &Args, budget: usize) -> Found {
    let refused = |kind: &'static str, text: String| Found { text, matches: 0, files: 0, more: 0, refused: Some(kind) };
    let (shown, start) = match &args.path {
        None => (".".to_string(), root.to_path_buf()),
        Some(asked) => match files::resolve(root, asked) {
            Ok((path, full)) => (path, full),
            Err(why) => return refused("outside", format!("Error: `{}` isn't searched; {}.", asked, why)),
        },
    };
    if args.path.is_some() {
        if !start.exists() {
            return refused("missing", format!("Error: there's no `{}` in the project folder.", shown));
        }
        // A secret named by its path, one inside it, or one a link leads
        // to, stays shut.
        if files::is_secret(root, &shown, &start) {
            return refused("secret", format!("Error: `{}` isn't searched: {}.", shown, files::SECRET));
        }
    }

    let matcher = RegexMatcherBuilder::new()
        .case_insensitive(args.ignore_case)
        .fixed_strings(args.fixed_strings)
        .word(args.word)
        .multi_line(args.multiline)
        .dot_matches_new_line(args.multiline)
        .line_terminator(if args.multiline { None } else { Some(b'\n') })
        .build(&args.pattern);
    let matcher = match matcher {
        Ok(m) => m,
        Err(e) => {
            return refused(
                "invalid_regex",
                format!(
                    "Error: `{}` isn't a valid regex ({}). Escape characters such as `(` and `[` with `\\`, or set \
                     `fixed_strings` to search for the text as it is.",
                    args.pattern, e
                ),
            );
        }
    };

    let mut overrides = OverrideBuilder::new(root);
    for glob in &args.globs {
        if let Err(e) = overrides.add(&folder_glob(glob)) {
            return refused("invalid_glob", format!("Error: `{}` isn't a valid glob ({}).", glob, e));
        }
    }
    let overrides = match overrides.build() {
        Ok(o) => o,
        Err(e) => return refused("invalid_glob", format!("Error: the globs aren't valid ({}).", e)),
    };
    let mut types = TypesBuilder::new();
    types.add_defaults();
    for name in &args.types {
        types.select(name);
    }
    let types = match types.build() {
        Ok(t) => t,
        Err(e) => return refused("invalid_type", format!("Error: {}; give one of ripgrep's types, such as `rust`, `py` or `ts`.", e)),
    };

    // Noise is searched when a glob names it; never a secret, nor a
    // repository's history.
    let globbed = overrides.clone();
    // The project's own `.docent/` is the project's, as `explore` lists it:
    // its skills, with what its `.gitignore` keeps out of git left out. Not
    // one in a subfolder, nor in the home folder, where `.docent/` holds
    // every project's data.
    let own_docent = shown == "." && crate::docent::refusal(root).is_none();
    let walk = ignore::WalkBuilder::new(&start)
        .require_git(false)
        .hidden(false)
        .overrides(overrides)
        .types(types)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(move |e| {
            if e.depth() == 0 {
                return true;
            }
            let is_dir = e.file_type().is_some_and(|t| t.is_dir());
            match files::guard(&e.file_name().to_string_lossy(), is_dir) {
                Guard::Open => true,
                Guard::Secret => false,
                Guard::Noise if is_dir => own_docent && e.depth() == 1 && e.file_name() == crate::docent::DIR,
                Guard::Noise => globbed.matched(e.path(), false).is_whitelist(),
            }
        })
        .build();

    let mut searcher = SearcherBuilder::new()
        .line_number(true)
        .multi_line(args.multiline)
        .before_context(if args.files_only { 0 } else { args.before })
        .after_context(if args.files_only { 0 } else { args.after })
        .binary_detection(BinaryDetection::quit(0))
        // Files as they are, as `explore` reads them: not a UTF-16 file
        // decoded by its byte order mark, which `explore` can't read, nor
        // a UTF-8 one's mark taken off line 1.
        .bom_sniffing(false)
        .max_matches(if args.files_only { Some(1) } else { args.max_count })
        .build();

    let (mut text, mut matches, mut files) = (String::new(), 0, 0);
    let mut room = budget;
    let mut left = MOST_MATCHES;
    let mut errors = Vec::new();
    // Past the limits, the rest of the search is counted, not shown: the
    // matching lines and the files they're in, or the files that match.
    let (mut more, mut more_files) = (0, 0);
    for entry in walk {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                errors.push(e.to_string());
                continue;
            }
        };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path().strip_prefix(root).unwrap_or(entry.path()).to_string_lossy().replace('\\', "/");
        let mut lines = Lines {
            text: String::new(),
            matches: 0,
            unshown: 0,
            room: &mut room,
            left: &mut left,
            last: None,
            files_only: args.files_only,
        };
        if let Err(e) = searcher.search_path(&matcher, entry.path(), &mut lines) {
            errors.push(format!("{}: {}", path, e));
            continue;
        }
        let (shown, unshown, file) = (lines.matches, lines.unshown, lines.text);
        if unshown > 0 {
            more += unshown;
            more_files += 1;
        }
        if shown == 0 {
            continue;
        }
        if args.files_only {
            if room == 0 {
                more += 1;
                continue;
            }
            room = room.saturating_sub(path.len() + 1);
            text.push_str(&format!("{}\n", path));
        } else {
            text.push_str(&format!("{}\n{}\n", path, file));
        }
        files += 1;
        matches += shown;
    }

    let place = if shown == "." { "the project".to_string() } else { format!("`{}`", shown) };
    if files == 0 && more == 0 {
        let mut text = format!("No matches for `{}` in {}.", args.pattern, place);
        if !args.fixed_strings && args.pattern.contains(['(', '[', '{', '\\', '*', '+', '?', '|']) {
            text.push_str(" The pattern is a regex; set `fixed_strings` to search for the text as it is.");
        }
        if !errors.is_empty() {
            text.push_str(&format!(" Some files couldn't be read: {}.", errors.iter().take(3).cloned().collect::<Vec<_>>().join("; ")));
        }
        return Found { text, matches: 0, files: 0, more: 0, refused: None };
    }
    let mut text = text.trim_end().to_string();
    text.push('\n');
    let narrow = "narrow it with a `path`, a `glob` or a more exact pattern";
    if args.files_only && more > 0 {
        let many = if more == 1 { "file matches" } else { "files match" };
        text.push_str(&format!("\n… {} more {}, not shown: {}.\n", more, many, narrow));
    } else if more > 0 {
        let lines = if more == 1 { "line" } else { "lines" };
        let in_files = if more_files == 1 { "1 file".to_string() } else { format!("{} files", more_files) };
        // `max_count` reads as a way past the limit, and a search for
        // every line as a way to read a file: neither is.
        text.push_str(&format!(
            "\n… {} more matching {} in {} not shown: {}, or set `files_with_matches` to list the files that \
             match. A search shows {} lines at most: `max_count` caps each file's matches and doesn't raise \
             that, and a file is read whole with `{}`.\n",
            more, lines, in_files, narrow, MOST_MATCHES, files::EXPLORE_TOOL
        ));
    }
    if !args.files_only {
        text.push_str(&format!(
            "\nRead around a match with `{}` and the lines you need, as `path:START-END`.\n",
            files::EXPLORE_TOOL
        ));
    }
    Found { text, matches, files, more, refused: None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A small project: code, a dependency, build output, a lockfile,
    /// secrets and a repository.
    fn project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let full = dir.path().join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, text).unwrap();
        };
        write("Cargo.toml", "[package]\nname = \"t\"\n");
        write("src/main.rs", "fn main() {\n    let budget = budget_for(None);\n    println!(\"{}\", budget);\n}\n");
        write("src/lib.rs", "pub fn budget_for(w: Option<u64>) -> usize {\n    0\n}\n");
        write("web/app.ts", "export const Budget = 1;\n");
        write("node_modules/dep/index.js", "budget_for()\n");
        write("target/debug/out.rs", "budget_for\n");
        write("Cargo.lock", "name = \"budget_for\"\n");
        write(".env", "BUDGET_FOR_KEY=hunter2\n");
        write(".env.example", "BUDGET_FOR_KEY=\n");
        write("certs/server.pem", "budget_for secret\n");
        write(".git/config", "budget_for = token\n");
        write(".github/workflows/ci.yml", "run: cargo test budget_for\n");
        dir
    }

    fn search(dir: &Path, arguments: &str) -> Found {
        run(dir, &args(arguments).unwrap(), files::DEFAULT_BUDGET)
    }

    #[test]
    fn a_call_gives_its_search() {
        let a = args(r#"{"pattern": "fn (\\w+)", "path": " src ", "glob": "*.rs", "-i": true, "-C": 9}"#).unwrap();
        assert_eq!(a.pattern, "fn (\\w+)");
        assert_eq!(a.path.as_deref(), Some("src"));
        assert_eq!(a.globs, vec!["*.rs"]);
        assert!(a.ignore_case);
        assert_eq!((a.before, a.after), (MOST_CONTEXT, MOST_CONTEXT));
        let a = args(r#"{"pattern": "x", "path": ".", "type": ["rust", "py"], "context": 2, "-A": 0, "output_mode": "files_with_matches"}"#).unwrap();
        assert_eq!(a.path, None);
        assert_eq!(a.types, vec!["rust", "py"]);
        assert_eq!((a.before, a.after), (2, 0));
        assert!(a.files_only);
        assert_eq!(a.flags(), "-l -B 2 -t rust -t py");
        let a = args(r#"{"pattern": "x", "ignore_case": true, "context": 3, "max_count": 4, "glob": ["*.rs", "!tests/**"]}"#).unwrap();
        assert_eq!(a.flags(), "-i -C 3 -m 4 -g '*.rs' -g '!tests/**'");
        assert_eq!(args(r#"{"pattern": "x"}"#).unwrap().flags(), "");
        assert!(args(r#"{"pattern": ""}"#).unwrap_err().contains("no `pattern` given"));
        assert!(args("{oops").unwrap_err().contains("aren't valid JSON"));
        assert_eq!(tool()["function"]["name"], TOOL);
    }

    #[test]
    fn finds_lines_by_file_with_their_numbers() {
        let dir = project();
        let found = search(dir.path(), r#"{"pattern": "budget_for"}"#);
        assert!(found.text.contains("src/lib.rs\n1:pub fn budget_for"), "{}", found.text);
        assert!(found.text.contains("src/main.rs\n2:    let budget = budget_for(None);"), "{}", found.text);
        // Hidden files are searched, as CI config is code too.
        assert!(found.text.contains(".github/workflows/ci.yml\n1:run: cargo test budget_for"), "{}", found.text);
        assert!(found.text.contains("`explore`"), "{}", found.text);
        assert_eq!((found.matches, found.files), (3, 3), "{}", found.text);
    }

    #[test]
    fn never_searches_secrets_dependencies_build_output_or_the_repository() {
        let dir = project();
        let found = search(dir.path(), r#"{"pattern": "budget_for", "ignore_case": true}"#);
        for left_out in ["node_modules", "target/", "Cargo.lock", ".env\n", "server.pem", ".git/", "hunter2", "token"] {
            assert!(!found.text.contains(left_out), "{} in {}", left_out, found.text);
        }
        // An example `.env` names the keys and holds none.
        assert!(found.text.contains(".env.example"), "{}", found.text);
        // Asked for by path, a secret stays shut, and noise opens.
        for secret in [".env", ".git", ".git/config", "certs/server.pem"] {
            let found = search(dir.path(), &format!(r#"{{"pattern": "budget_for", "path": "{}"}}"#, secret));
            assert!(found.text.contains("may hold secrets"), "{}: {}", secret, found.text);
            assert_eq!(found.refused, Some("secret"));
        }
        // So does one a link with an innocent name leads to.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path().join(".env"), dir.path().join("notes.txt")).unwrap();
            let found = search(dir.path(), r#"{"pattern": "budget_for", "path": "notes.txt"}"#);
            assert!(found.text.contains("may hold secrets") && !found.text.contains("hunter2"), "{}", found.text);
        }
        let found = search(dir.path(), r#"{"pattern": "budget_for", "path": "node_modules/dep"}"#);
        assert!(found.text.contains("node_modules/dep/index.js\n1:budget_for()"), "{}", found.text);
        let found = search(dir.path(), r#"{"pattern": "budget_for", "path": "Cargo.lock"}"#);
        assert!(found.text.contains("Cargo.lock\n1:"), "{}", found.text);
        // So does a lockfile a glob names, but not a secret.
        let found = search(dir.path(), r#"{"pattern": "budget_for", "glob": ["*.lock", "*.pem"]}"#);
        assert!(found.text.contains("Cargo.lock"), "{}", found.text);
        assert!(!found.text.contains("server.pem") && !found.text.contains("src/"), "{}", found.text);
    }

    #[test]
    fn keeps_inside_the_project_folder() {
        let dir = project();
        for outside in ["../", "/etc", "src/../../x"] {
            let found = search(dir.path(), &format!(r#"{{"pattern": "root", "path": "{}"}}"#, outside));
            assert!(found.text.contains("isn't searched; give a path relative"), "{}: {}", outside, found.text);
            assert_eq!(found.refused, Some("outside"));
        }
        let found = search(dir.path(), r#"{"pattern": "x", "path": "nope"}"#);
        assert!(found.text.contains("there's no `nope`"), "{}", found.text);
        assert_eq!(found.refused, Some("missing"));
        // The folder's full path, as the prompt shows it, is inside it.
        let full = dir.path().join("src").to_string_lossy().into_owned();
        let found = search(dir.path(), &serde_json::json!({"pattern": "budget_for", "path": full}).to_string());
        assert!(found.text.contains("src/lib.rs"), "{}", found.text);
        #[cfg(unix)]
        {
            let elsewhere = tempfile::tempdir().unwrap();
            fs::write(elsewhere.path().join("secret.txt"), "budget_for\n").unwrap();
            std::os::unix::fs::symlink(elsewhere.path(), dir.path().join("link")).unwrap();
            let found = search(dir.path(), r#"{"pattern": "budget_for", "path": "link"}"#);
            assert!(found.text.contains("leads outside"), "{}", found.text);
            // Nor does a search of the whole folder follow it.
            let found = search(dir.path(), r#"{"pattern": "budget_for"}"#);
            assert!(!found.text.contains("secret.txt"), "{}", found.text);
        }
    }

    #[test]
    fn a_glob_naming_a_folder_searches_the_files_in_it() {
        let dir = project();
        let found = search(dir.path(), r#"{"pattern": "budget", "glob": ["src/"], "ignore_case": true}"#);
        assert_eq!(found.files, 2, "{}", found.text);
        assert!(found.text.contains("src/lib.rs") && !found.text.contains("web/app.ts"), "{}", found.text);
        let found = search(dir.path(), r#"{"pattern": "budget", "glob": ["src/", "web/"], "ignore_case": true}"#);
        assert_eq!(found.files, 3, "{}", found.text);
        let found = search(dir.path(), r#"{"pattern": "budget", "glob": ["!src/"], "ignore_case": true}"#);
        assert!(found.text.contains("web/app.ts") && !found.text.contains("src/"), "{}", found.text);
        // Never a way into a secret folder.
        let found = search(dir.path(), r#"{"pattern": "budget_for", "glob": [".git/", "certs/"]}"#);
        assert_eq!(found.files, 0, "{}", found.text);
    }

    #[test]
    fn takes_ripgreps_flags() {
        let dir = project();
        let found = search(dir.path(), r#"{"pattern": "budget", "glob": "*.ts", "ignore_case": true}"#);
        assert!(found.text.contains("web/app.ts\n1:export const Budget"), "{}", found.text);
        assert_eq!(found.files, 1, "{}", found.text);
        let found = search(dir.path(), r#"{"pattern": "budget_for", "type": "rust"}"#);
        assert_eq!(found.files, 2, "{}", found.text);
        let found = search(dir.path(), r#"{"pattern": "budget_for", "glob": "!*.yml"}"#);
        assert!(!found.text.contains("ci.yml") && found.text.contains("src/lib.rs"), "{}", found.text);
        let found = search(dir.path(), r#"{"pattern": "budget_for(None)", "fixed_strings": true}"#);
        assert_eq!(found.matches, 1, "{}", found.text);
        let found = search(dir.path(), r#"{"pattern": "budget", "word_regexp": true, "path": "src"}"#);
        assert!(found.text.contains("src/main.rs\n2:") && !found.text.contains("lib.rs"), "{}", found.text);
        let found = search(dir.path(), r#"{"pattern": "budget_for", "files_with_matches": true, "path": "src"}"#);
        assert_eq!(found.text.lines().take(2).collect::<Vec<_>>(), ["src/lib.rs", "src/main.rs"], "{}", found.text);
        let found = search(dir.path(), r#"{"pattern": "let budget", "context": 1}"#);
        assert!(found.text.contains("src/main.rs\n1-fn main() {\n2:    let budget"), "{}", found.text);
        assert!(found.text.contains("\n3-    println!"), "{}", found.text);
        let found = search(dir.path(), r#"{"pattern": "main\\(\\) \\{\\n    let", "multiline": true}"#);
        assert!(found.text.contains("1:fn main() {\n2:    let budget"), "{}", found.text);
        assert!(search(dir.path(), r#"{"pattern": "x", "type": "nolang"}"#).text.contains("ripgrep's types"));
    }

    #[test]
    fn says_why_it_found_nothing() {
        let dir = project();
        let found = search(dir.path(), r#"{"pattern": "budget_for(Some"}"#);
        assert!(found.text.contains("isn't a valid regex") && found.text.contains("fixed_strings"), "{}", found.text);
        assert_eq!(found.refused, Some("invalid_regex"));
        let found = search(dir.path(), r#"{"pattern": "nothing_like_this", "path": "src"}"#);
        assert_eq!(found.text, "No matches for `nothing_like_this` in `src`.");
        // Finding nothing isn't a refusal.
        assert_eq!(found.refused, None);
        let found = search(dir.path(), r#"{"pattern": "nothing+like"}"#);
        assert!(found.text.contains("The pattern is a regex"), "{}", found.text);
    }

    #[test]
    fn a_match_is_the_line_explore_shows_by_that_number() {
        let dir = tempfile::tempdir().unwrap();
        // Windows line ends, and a byte that isn't UTF-8 ahead of a match.
        fs::write(dir.path().join("crlf.txt"), b"first\r\nbad \xff byte\r\nneedle here\r\nlast\r\n").unwrap();
        for (pattern, number) in [("byte", 2), ("needle", 3)] {
            let found = search(dir.path(), &format!(r#"{{"pattern": "{}"}}"#, pattern));
            let row = found.text.lines().nth(1).unwrap();
            let (n, line) = row.split_once(':').unwrap();
            assert_eq!(n, number.to_string(), "{}", found.text);
            let read = files::explore_files(dir.path(), &[format!("crlf.txt:{}-{}", n, n)], files::DEFAULT_BUDGET);
            assert!(read.text.contains(&crate::lookup::numbered(number, line)), "{:?} in {}", line, read.text);
        }
        // UTF-16, which `explore` won't read as text, isn't searched either.
        let utf16: Vec<u8> = [0xFF, 0xFE].into_iter().chain("needle\n".encode_utf16().flat_map(u16::to_le_bytes)).collect();
        fs::write(dir.path().join("wide.txt"), utf16).unwrap();
        let found = search(dir.path(), r#"{"pattern": "needle"}"#);
        assert!(!found.text.contains("wide.txt"), "{}", found.text);
    }

    #[test]
    fn stops_at_its_limits_and_cuts_long_lines() {
        let dir = tempfile::tempdir().unwrap();
        let many: String = (0..300).map(|i| format!("hit {}\n", i)).collect();
        fs::write(dir.path().join("many.txt"), &many).unwrap();
        fs::write(dir.path().join("wide.js"), format!("hit {}\n", "x".repeat(5_000))).unwrap();
        fs::write(dir.path().join("blob.bin"), b"hit\0\x01\x02").unwrap();
        let found = search(dir.path(), r#"{"pattern": "hit"}"#);
        assert_eq!((found.matches, found.more), (MOST_MATCHES, 101), "{}", found.text);
        // The rest is counted, the file cut short and the one not reached.
        assert!(found.text.contains("… 101 more matching lines in 2 files not shown: narrow it"), "{}", found.text);
        // Not to be raised with `max_count`, nor a file read through it.
        assert!(found.text.contains("200 lines at most: `max_count` caps each file's matches and doesn't raise that"), "{}", found.text);
        assert!(found.text.contains("a file is read whole with `explore`"), "{}", found.text);
        assert!(!found.text.contains("wide.js"), "{}", found.text);
        let found = search(dir.path(), r#"{"pattern": "hit", "path": "wide.js"}"#);
        assert!(found.text.contains("[line cut]") && found.text.len() < 1_000, "{}", found.text);
        assert_eq!(search(dir.path(), r#"{"pattern": "hit", "path": "blob.bin"}"#).files, 0);
        let found = search(dir.path(), r#"{"pattern": "hit", "max_count": 2, "path": "many.txt"}"#);
        assert_eq!(found.matches, 2, "{}", found.text);
        let found = run(dir.path(), &args(r#"{"pattern": "hit"}"#).unwrap(), 200);
        assert!(found.matches < 30 && found.matches + found.more == 301, "{}", found.text);
        assert!(found.text.contains(&format!("… {} more matching lines", found.more)), "{}", found.text);
        // Under the limits, nothing is said to be left out.
        let found = search(dir.path(), r#"{"pattern": "hit 29\\b"}"#);
        assert_eq!((found.matches, found.more), (1, 0), "{}", found.text);
        assert!(!found.text.contains("more matching"), "{}", found.text);
        // Files that match past the room are counted too.
        let found = run(dir.path(), &args(r#"{"pattern": "hit", "files_with_matches": true}"#).unwrap(), 5);
        assert_eq!((found.files, found.more), (1, 1), "{}", found.text);
        assert!(found.text.contains("… 1 more file matches, not shown"), "{}", found.text);
    }

    /// A project whose secrets all hold `hunter2`, as keys and passwords
    /// would, beside code that names them: what neither tool may ever give.
    fn secrets() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let full = dir.path().join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, text).unwrap();
        };
        write("src/lib.rs", "// reads API_KEY from .env\npub fn key() {}\n");
        write(".env.example", "API_KEY=\n");
        for secret in [
            ".env",
            ".env.local",
            "deploy/prod.env",
            "certs/server.pem",
            "certs/tls.KEY",
            "certs/client.p12",
            "id_rsa",
            "id_ed25519.pub",
            "credentials-prod.json",
            ".npmrc",
            ".netrc",
            ".git-credentials",
            "infra/terraform.tfstate",
            ".git/config",
            "vendor/dep/.git/config",
            ".ssh/id_rsa",
            "config/.aws/credentials",
            ".docker/config.json",
            ".kube/config",
            ".env_dev",
            ".env-prod",
            ".envrc",
            "id_ecdsa",
            "infra/prod.tfvars",
            "deploy/secrets.yaml",
            "certs/putty.ppk",
            "certs/AuthKey_X.p8",
            ".vault-token",
            ".s3cfg",
            ".boto",
            "kubeconfig",
            "gcloud/application_default_credentials.json",
            "service-account.json",
        ] {
            write(secret, "API_KEY=hunter2\n");
        }
        // A worktree's `.git` is a file pointing at the repository.
        write("worktree/.git", "gitdir: /src/repo/.git/worktrees/w\nAPI_KEY=hunter2\n");
        write("worktree/main.rs", "fn main() {}\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(dir.path().join(".env"), dir.path().join("notes.txt")).unwrap();
            symlink(dir.path().join(".ssh"), dir.path().join("keys")).unwrap();
            symlink(dir.path().join("certs/server.pem"), dir.path().join("src/fixture.rs")).unwrap();
        }
        dir
    }

    #[test]
    fn no_search_gives_a_secret_however_its_asked_for() {
        let dir = secrets();
        let full = |path: &str| dir.path().join(path).to_string_lossy().into_owned();
        let mut calls: Vec<serde_json::Value> = Vec::new();
        // The whole folder, by patterns that match anything, and every way
        // of widening the search.
        for pattern in ["hunter2", "API_KEY", ".", "(?s).*"] {
            calls.push(serde_json::json!({"pattern": pattern}));
            calls.push(serde_json::json!({"pattern": pattern, "ignore_case": true, "-C": 5}));
            calls.push(serde_json::json!({"pattern": pattern, "multiline": true}));
            calls.push(serde_json::json!({"pattern": pattern, "files_with_matches": true}));
        }
        // Globs that name the secrets, every file, or everything but code.
        for glob in [
            ".env", "**/.env", "*.env", ".env*", "*.pem", "*.KEY", "**/*.p12", "id_*", "credentials*", ".npmrc",
            ".git/**", "**/.git/**", ".ssh/*", "**/.aws/**", "*.tfstate", "*", "**", "!*.rs", "**/config*",
        ] {
            calls.push(serde_json::json!({"pattern": "hunter2", "glob": [glob]}));
        }
        // A secret, the folder it's in, or one inside it, named by path:
        // relative, dotted, slashed, in full, in another case, or through
        // a link with an innocent name.
        for path in [
            ".env", "./.env", ".//.env", ".env/", "deploy/prod.env", "certs", "certs/./server.pem", "certs/server.pem",
            "certs/tls.KEY", "id_rsa", ".git", ".git/config", "vendor/dep/.git", "vendor/dep/.git/config", "vendor",
            ".ssh", ".ssh/id_rsa", "config", "config/.aws", "config/.aws/credentials", ".docker", ".kube/config",
            ".ENV", "CERTS/SERVER.PEM", "notes.txt", "keys", "keys/id_rsa", "src/fixture.rs", "src/../.env", "../",
            "worktree", "worktree/.git", ".env_dev", ".envrc", "infra", "infra/prod.tfvars", "deploy/secrets.yaml",
            "gcloud", "kubeconfig",
        ] {
            calls.push(serde_json::json!({"pattern": "hunter2", "path": path}));
            calls.push(serde_json::json!({"pattern": ".", "path": path, "glob": ["*"]}));
        }
        calls.push(serde_json::json!({"pattern": "hunter2", "path": full(".env")}));
        calls.push(serde_json::json!({"pattern": "hunter2", "path": full("certs")}));
        for call in calls {
            let found = search(dir.path(), &call.to_string());
            assert!(!found.text.contains("=hunter2"), "{}: {}", call, found.text);
            // Nor are a secret's lines counted, as matches not shown.
            if call["pattern"] == "hunter2" {
                assert_eq!((found.matches, found.more), (0, 0), "{}: {}", call, found.text);
            }
        }
        // What's left open is still found: code, and an example `.env`.
        let found = search(dir.path(), r#"{"pattern": "API_KEY"}"#);
        assert!(found.text.contains("src/lib.rs") && found.text.contains(".env.example"), "{}", found.text);
    }

    #[test]
    fn no_read_gives_a_secret_however_its_asked_for() {
        let dir = secrets();
        let mut asked: Vec<String> = [
            ".env", "./.env", ".env:1-1", ".env/", ".env.local", "deploy/prod.env", "certs/server.pem",
            "certs/server.pem:1-9", "certs/tls.KEY", "certs/client.p12", "id_rsa", "id_ed25519.pub",
            "credentials-prod.json", ".npmrc", ".netrc", ".git-credentials", "infra/terraform.tfstate", ".git",
            ".git/config", "vendor/dep/.git/config", ".ssh", ".ssh/id_rsa", "config/.aws", "config/.aws/credentials",
            ".docker/config.json", ".kube/config", ".ENV", "CERTS/SERVER.PEM", "notes.txt", "keys", "keys/id_rsa",
            "src/fixture.rs", "src/../.env", "../.env", "worktree/.git", ".env_dev", ".env-prod", ".envrc", "id_ecdsa",
            "infra/prod.tfvars", "deploy/secrets.yaml", "certs/putty.ppk", "certs/AuthKey_X.p8", ".vault-token", ".s3cfg",
            ".boto", "kubeconfig", "gcloud/application_default_credentials.json", "service-account.json",
        ]
        .iter()
        .map(|p| p.to_string())
        .collect();
        asked.push(dir.path().join(".env").to_string_lossy().into_owned());
        asked.push(dir.path().join(".ssh/id_rsa").to_string_lossy().into_owned());
        // Each alone, so none is cut by the budget, then all at once.
        for path in &asked {
            let read = files::explore_files(dir.path(), std::slice::from_ref(path), files::DEFAULT_BUDGET);
            assert!(!read.text.contains("=hunter2"), "{}: {}", path, read.text);
            assert!(read.whole.is_empty(), "{}: {:?}", path, read.whole);
        }
        let read = files::explore_files(dir.path(), &asked, files::DEFAULT_BUDGET);
        assert!(!read.text.contains("=hunter2"), "{}", read.text);
        // Folders that hold secrets list their names, never their lines.
        for folder in ["certs", "config", "vendor", "worktree", "infra", "deploy", "gcloud", "."] {
            let read = files::explore_files(dir.path(), &[folder.to_string()], files::DEFAULT_BUDGET);
            assert!(!read.text.contains("=hunter2"), "{}: {}", folder, read.text);
        }
        let read = files::explore_overview(dir.path());
        assert!(!read.contains("=hunter2"), "{}", read);
        // An example `.env` names the keys and holds none: it's read.
        let read = files::explore_files(dir.path(), &[".env.example".to_string()], files::DEFAULT_BUDGET);
        assert!(read.text.contains("API_KEY="), "{}", read.text);
    }

    #[test]
    fn searches_the_projects_own_docent_folder_as_explore_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let full = dir.path().join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, text).unwrap();
        };
        write("main.rs", "fn main() {}\n");
        write(".docent/skills/review/SKILL.md", "---\nname: review\n---\nRead the diff first.\n");
        write(".docent/README.md", "What docent keeps here.\n");
        // What's this machine's is kept out of git, and out of a search.
        write(".docent/manifest.json", "{\"diff\": \"local\"}\n");
        write(".docent/.gitignore", "manifest.json\n");
        // One under a subfolder is no part of this project's own.
        write("sub/.docent/notes.md", "the diff\n");

        let found = search(dir.path(), r#"{"pattern": "diff"}"#);
        assert!(found.text.contains(".docent/skills/review/SKILL.md\n4:Read the diff first."), "{}", found.text);
        assert!(!found.text.contains("manifest.json") && !found.text.contains("sub/.docent"), "{}", found.text);
        assert_eq!(found.files, 1, "{}", found.text);
        // As the whole folder, `.` and by its own path alike.
        for path in [".", "./", ".docent", ".docent/skills"] {
            let found = search(dir.path(), &format!(r#"{{"pattern": "diff", "path": "{}"}}"#, path));
            assert!(found.text.contains("SKILL.md\n4:Read the diff first."), "{}: {}", path, found.text);
            assert!(!found.text.contains("manifest.json"), "{}: {}", path, found.text);
        }
        // A subfolder's is still searched when it's asked for.
        let found = search(dir.path(), r#"{"pattern": "diff", "path": "sub/.docent"}"#);
        assert!(found.text.contains("sub/.docent/notes.md"), "{}", found.text);
        // A secret in it stays shut, and a link out of it isn't followed.
        write(".docent/.env", "API_KEY=hunter2\n");
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            fs::write(outside.path().join("memory.md"), "the diff, API_KEY=hunter2\n").unwrap();
            std::os::unix::fs::symlink(outside.path(), dir.path().join(".docent/data")).unwrap();
            let found = search(dir.path(), r#"{"pattern": "diff", "path": ".docent/data"}"#);
            assert!(found.text.contains("leads outside"), "{}", found.text);
        }
        let found = search(dir.path(), r#"{"pattern": "hunter2|diff"}"#);
        assert!(!found.text.contains("=hunter2") && !found.text.contains("memory.md"), "{}", found.text);
    }
}
