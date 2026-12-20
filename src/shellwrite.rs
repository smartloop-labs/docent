//! Shell commands that write the project's files.
//!
//! Files are changed from the reply: an edit block for a file that's there,
//! a heredoc for a new one, each shown as a diff and written when the reply
//! ends. A model trained to work in a loop of edit, then test, all in one
//! turn, changes them through the `bash` tool instead, as that's the one way
//! to run the tests on its change before its reply ends: Qwen4-35B, asked to
//! change docent's own `src/tui.rs`, read it with `grep` and `sed -n`, wrote
//! the change with `python3 - <<'EOF'` and `s.replace(…)`, then ran
//! `cargo test`, in three runs out of three, the tool's description telling
//! it not to notwithstanding. Answered that the command wasn't run and why,
//! it gave the same change as edit blocks the next time, three runs out of
//! three. `writes` finds such a command, so it's answered so rather than run.
//!
//! What it finds: a redirect to a file (`> f`, `>> f`, `&> f`), `tee`,
//! `sed -i` and `perl -i`, `dd of=`, and a script given inline to Python,
//! Node, Ruby or Perl (`-c`, `-e`, or a heredoc) that opens a file to write.
//! A file outside the project, such as one under `/tmp` or in another
//! repository, is the user's to allow, as before, and so is moving, copying
//! or deleting files, which an edit block doesn't do.

use std::path::{Component, Path, PathBuf};

/// The file of the project at `root` that `command`, run there, writes,
/// relative to `root`; `"a file"` for a script whose file isn't named
/// plainly. None for a command that writes none of the project's files.
pub fn writes(command: &str, root: &Path) -> Option<String> {
    let root = normal(root);
    let mut dir = root.clone();
    for simple in simple_commands(command) {
        if let Some(file) = simple_writes(&simple, &root, &mut dir) {
            return Some(file);
        }
    }
    None
}

/// A word of a command line, or an operator between them.
#[derive(Debug, Clone, PartialEq)]
enum Token {
    Word(String),
    /// A redirect to a file: `>`, `>>`, `>|`, `&>`, `&>>`, after any fd.
    Out,
    /// A redirect that only joins one output to another: `2>&1`, `>&2`.
    Dup,
    /// `<<WORD` or `<<-WORD`: its lines follow the command's line.
    Heredoc(String),
    /// What ends a simple command: `|`, `;`, `&&`, `||`, `&`, a newline.
    End,
}

/// One command of a line, with its redirects and the text of its heredocs.
#[derive(Debug, Default)]
struct Simple {
    words: Vec<String>,
    /// The files its output goes to.
    out: Vec<String>,
    /// What its heredocs hold, as its input.
    input: String,
}

/// `command`'s simple commands, in order, each with its heredocs' text.
fn simple_commands(command: &str) -> Vec<Simple> {
    let lines: Vec<&str> = command.lines().collect();
    let mut all = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let mut line = lines[i].to_string();
        i += 1;
        // A line ending in `\` goes on on the next.
        while line.ends_with('\\') && i < lines.len() {
            line.pop();
            line.push_str(lines[i]);
            i += 1;
        }
        let mut simples: Vec<Simple> = vec![Simple::default()];
        let mut docs: Vec<(usize, String)> = Vec::new();
        let tokens = tokens(&line);
        let mut t = 0;
        while t < tokens.len() {
            let current = simples.last_mut().expect("one at least");
            match &tokens[t] {
                Token::Word(w) => current.words.push(w.clone()),
                Token::Out => {
                    if let Some(Token::Word(target)) = tokens.get(t + 1) {
                        current.out.push(target.clone());
                        t += 1;
                    }
                }
                Token::Dup => {
                    // `>&` takes a word: an fd, or `-`.
                    if let Some(Token::Word(_)) = tokens.get(t + 1) {
                        t += 1;
                    }
                }
                Token::Heredoc(word) => docs.push((simples.len() - 1, word.clone())),
                Token::End => simples.push(Simple::default()),
            }
            t += 1;
        }
        // Each heredoc's lines follow, in order, up to its end word.
        for (at, word) in docs {
            let mut body = String::new();
            while i < lines.len() && lines[i].trim() != word {
                body.push_str(lines[i]);
                body.push('\n');
                i += 1;
            }
            i += 1;
            simples[at].input.push_str(&body);
        }
        all.extend(simples.into_iter().filter(|s| !s.words.is_empty() || !s.out.is_empty()));
    }
    all
}

/// The tokens of one line, its quotes taken off; nothing after a `#` that
/// starts a word.
fn tokens(line: &str) -> Vec<Token> {
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut word = String::new();
    // A word was started, though it may be empty, as `''` is.
    let mut started = false;
    let mut i = 0;
    let flush = |word: &mut String, started: &mut bool, out: &mut Vec<Token>| {
        if *started {
            out.push(Token::Word(std::mem::take(word)));
            *started = false;
        }
    };
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' => {
                started = true;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    word.push(chars[i]);
                    i += 1;
                }
            }
            '"' => {
                started = true;
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        i += 1;
                    }
                    word.push(chars[i]);
                    i += 1;
                }
            }
            '\\' => {
                started = true;
                if i + 1 < chars.len() {
                    word.push(chars[i + 1]);
                    i += 1;
                }
            }
            '#' if !started => break,
            ' ' | '\t' => flush(&mut word, &mut started, &mut out),
            '|' | ';' | '(' | ')' => {
                flush(&mut word, &mut started, &mut out);
                // `|&` and `||` are one operator.
                if c == '|' && matches!(chars.get(i + 1), Some('|' | '&')) {
                    i += 1;
                }
                out.push(Token::End);
            }
            '&' => {
                if chars.get(i + 1) == Some(&'>') {
                    // `&>` and `&>>`: both outputs to a file.
                    flush(&mut word, &mut started, &mut out);
                    i += 1;
                    if chars.get(i + 1) == Some(&'>') {
                        i += 1;
                    }
                    out.push(Token::Out);
                } else {
                    flush(&mut word, &mut started, &mut out);
                    if chars.get(i + 1) == Some(&'&') {
                        i += 1;
                    }
                    out.push(Token::End);
                }
            }
            '>' => {
                // An fd written just ahead of it, as `2>`, is the redirect's.
                if started && !word.is_empty() && word.chars().all(|d| d.is_ascii_digit()) {
                    word.clear();
                    started = false;
                } else {
                    flush(&mut word, &mut started, &mut out);
                }
                match chars.get(i + 1) {
                    Some('&') => {
                        i += 1;
                        out.push(Token::Dup);
                    }
                    Some('>' | '|') => {
                        i += 1;
                        out.push(Token::Out);
                    }
                    _ => out.push(Token::Out),
                }
            }
            '<' => {
                flush(&mut word, &mut started, &mut out);
                if chars.get(i + 1) == Some(&'<') && chars.get(i + 2) != Some(&'<') {
                    i += 2;
                    if chars.get(i) == Some(&'-') {
                        i += 1;
                    }
                    while chars.get(i).is_some_and(|c| *c == ' ') {
                        i += 1;
                    }
                    let mut end = String::new();
                    while i < chars.len() && !matches!(chars[i], ' ' | '\t' | ';' | '|' | '&' | '>' | '<' | ')') {
                        if !matches!(chars[i], '\'' | '"' | '\\') {
                            end.push(chars[i]);
                        }
                        i += 1;
                    }
                    if !end.is_empty() {
                        out.push(Token::Heredoc(end));
                    }
                    continue;
                }
                // `<<<` and `<` read; the word after is no file written.
                while chars.get(i + 1) == Some(&'<') {
                    i += 1;
                }
            }
            '\n' => {
                flush(&mut word, &mut started, &mut out);
                out.push(Token::End);
            }
            _ => {
                started = true;
                word.push(c);
            }
        }
        i += 1;
    }
    flush(&mut word, &mut started, &mut out);
    out
}

/// The project's file that `simple` writes, run in `dir`, which a `cd`
/// moves for the commands after it.
fn simple_writes(simple: &Simple, root: &Path, dir: &mut PathBuf) -> Option<String> {
    for target in &simple.out {
        if let Some(file) = in_project(target, root, dir) {
            return Some(file);
        }
    }
    // Leading assignments and wrappers name no program of their own.
    let mut words: &[String] = &simple.words;
    while let Some(first) = words.first() {
        let wrapper = matches!(first.as_str(), "sudo" | "env" | "command" | "nohup" | "time" | "exec" | "builtin");
        let assignment =
            first.find('=').is_some_and(|at| at > 0 && first[..at].chars().all(|c| c.is_alphanumeric() || c == '_'));
        if wrapper || assignment {
            words = &words[1..];
        } else {
            break;
        }
    }
    let (program, args) = words.split_first()?;
    let program = program.rsplit('/').next().unwrap_or(program);
    match program {
        "cd" => {
            let to = args.first().map_or("~", String::as_str);
            *dir = resolve(to, dir);
            None
        }
        "tee" => args.iter().filter(|a| !a.starts_with('-')).find_map(|a| in_project(a, root, dir)),
        "dd" => args.iter().find_map(|a| a.strip_prefix("of=")).and_then(|f| in_project(f, root, dir)),
        "sed" | "gsed" if args.iter().any(|a| sed_in_place(a)) => in_place_target(args, root, dir),
        "perl" if args.iter().any(|a| perl_in_place(a)) => in_place_target(args, root, dir),
        _ if interpreter(program) => {
            let script = inline_script(args).unwrap_or(&simple.input);
            if !opens_to_write(script) || (!dir.starts_with(root) && !script.contains(&*root.to_string_lossy())) {
                return None;
            }
            // A script naming files of other folders by their whole paths,
            // and none of the project's, writes those.
            let absolute = absolute_paths(script);
            if !absolute.is_empty() && absolute.iter().all(|p| !resolve(p, dir).starts_with(root)) {
                return None;
            }
            Some(script_target(script, root, dir).unwrap_or_else(|| "a file".to_string()))
        }
        _ => None,
    }
}

/// Whether `arg` is an option of `sed` that edits in place: `-i`, `-i.bak`,
/// `--in-place`, or `-i` among other letters, as `-Ei`.
fn sed_in_place(arg: &str) -> bool {
    arg.starts_with("--in-place")
        || arg
            .strip_prefix('-')
            .is_some_and(|flags| !flags.starts_with('-') && flags.split('.').next().unwrap_or("").contains('i'))
}

/// Whether `arg` is an option of `perl` that edits in place: `-i`, `-pi`,
/// `-i.bak`, but not `-e`'s script.
fn perl_in_place(arg: &str) -> bool {
    arg.strip_prefix('-').is_some_and(|flags| {
        !flags.starts_with('-') && flags.chars().take_while(|c| c.is_ascii_alphabetic()).any(|c| c == 'i')
    })
}

/// The first of an in-place edit's files that's in the project: its
/// arguments past the options and the script, which is `-e`'s or, with no
/// `-e`, the first of the rest.
fn in_place_target(args: &[String], root: &Path, dir: &Path) -> Option<String> {
    let mut files = Vec::new();
    let mut script_given = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if matches!(arg.as_str(), "-e" | "-f" | "--expression" | "--file") {
            script_given = true;
            i += 2;
            continue;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            // `-pe` and `-pie` take the script next.
            if arg.ends_with('e') && !arg.starts_with("--") {
                script_given = true;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        files.push(arg.as_str());
        i += 1;
    }
    let files = if script_given { &files[..] } else { files.get(1..).unwrap_or(&[]) };
    // Only a file that's there is edited in place, which also passes over
    // macOS's `sed -i ''`, its empty suffix taken for the script.
    files.iter().filter(|f| resolve(f, dir).is_file()).find_map(|f| in_project(f, root, dir))
}

/// Whether `program` runs a script it's given inline.
fn interpreter(program: &str) -> bool {
    let name = program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    matches!(name, "python" | "node" | "ruby" | "perl" | "deno" | "bun")
}

/// The script given with `-c` or `-e`, if one is.
fn inline_script(args: &[String]) -> Option<&String> {
    let at = args.iter().position(|a| matches!(a.as_str(), "-c" | "-e" | "--eval"))?;
    args.get(at + 1)
}

/// Whether `script` opens a file to write: Python's `open(…, 'w')` or
/// `write_text`, Node's `writeFile`, Ruby's `File.write`, Perl's `open(…, '>')`.
fn opens_to_write(script: &str) -> bool {
    const CALLS: [&str; 9] = [
        "write_text(",
        "write_bytes(",
        "writeFile",
        "appendFile",
        "createWriteStream",
        "File.write(",
        "IO.write(",
        "inplace=True",
        "inplace = True",
    ];
    if CALLS.iter().any(|call| script.contains(call)) {
        return true;
    }
    // An `open(` whose arguments, up to its `)`, give a mode that writes.
    script.match_indices("open(").any(|(at, _)| {
        let rest = &script[at + 5..];
        let args = &rest[..rest.find(')').unwrap_or(rest.len()).min(200)];
        // The mode comes after the path, which may be a variable.
        let after_path = args.find(',').map_or("", |comma| &args[comma..]);
        quoted(after_path).iter().any(|mode| writing_mode(mode))
            // Perl's `open(my $f, '>', $path)` or `open(F, ">$path")`.
            || quoted(args).iter().any(|s| s.starts_with('>') || s.starts_with("+<"))
    })
}

/// Whether `mode`, a quoted string, is a mode of `open` that writes.
fn writing_mode(mode: &str) -> bool {
    !mode.is_empty()
        && mode.len() <= 3
        && mode.chars().all(|c| "rwaxbt+".contains(c))
        && mode.contains(['w', 'a', 'x', '+'])
}

/// The quoted strings in `text`, in order.
fn quoted(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find(['\'', '"']) {
        let quote = &rest[open..open + 1];
        let after = &rest[open + 1..];
        let Some(close) = after.find(quote) else {
            break;
        };
        found.push(&after[..close]);
        rest = &after[close + 1..];
    }
    found
}

/// The whole paths quoted in `script`: `/…` or `~/…`.
fn absolute_paths(script: &str) -> Vec<&str> {
    quoted(script)
        .into_iter()
        .filter(|s| (s.starts_with('/') || s.starts_with("~/")) && s.len() > 1 && !s.contains(' '))
        .collect()
}

/// The first quoted string in `script` naming a file of the project that's
/// there, as a script that edits reads the file it writes.
fn script_target(script: &str, root: &Path, dir: &Path) -> Option<String> {
    quoted(script).into_iter().filter(|s| !s.is_empty() && !s.contains('\n')).find_map(|s| {
        let path = resolve(s, dir);
        (path.is_file()).then(|| in_project(s, root, dir)).flatten()
    })
}

/// `target`, written from `dir`, relative to `root` when it's in it; None
/// for a device, a variable, or a file elsewhere, as under `/tmp`.
fn in_project(target: &str, root: &Path, dir: &Path) -> Option<String> {
    if target.is_empty() || target.starts_with("/dev/") || target.starts_with('$') && !target.starts_with("$HOME") {
        return None;
    }
    let relative = resolve(target, dir).strip_prefix(root).ok()?.to_path_buf();
    let shown = relative.to_string_lossy().replace('\\', "/");
    Some(if shown.is_empty() { ".".to_string() } else { shown })
}

/// `target` as a path, from `dir`: `~` and `$HOME` are the home folder.
fn resolve(target: &str, dir: &Path) -> PathBuf {
    let home = || std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let path = if target == "~" || target == "$HOME" {
        home()
    } else if let Some(rest) = target.strip_prefix("~/").or_else(|| target.strip_prefix("$HOME/")) {
        home().join(rest)
    } else {
        dir.join(target)
    };
    normal(&path)
}

/// `path` with its `.` and `..` worked out, and the folder it's in made
/// real when it's there (`/tmp` is `/private/tmp` on a Mac).
fn normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    // The longest part of it that's there, made real; the rest kept.
    let mut there = out.clone();
    let mut tail = Vec::new();
    while !there.exists() {
        match (there.file_name().map(|n| n.to_os_string()), there.parent().map(Path::to_path_buf)) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                there = parent;
            }
            _ => return out,
        }
    }
    let mut real = there.canonicalize().unwrap_or(there);
    for name in tail.into_iter().rev() {
        real.push(name);
    }
    real
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/tui.rs"), "const TOOL_KEPT: usize = 6000;\n").unwrap();
        std::fs::write(dir.path().join("README.md"), "# demo\n").unwrap();
        dir
    }

    #[test]
    fn a_redirect_or_tee_into_the_project_writes_it() {
        let dir = project();
        let root = dir.path();
        assert_eq!(writes("cat > src/app.js <<'EOF'\nconst a = 1 > 0;\nEOF", root).as_deref(), Some("src/app.js"));
        assert_eq!(writes("echo '# more' >> README.md", root).as_deref(), Some("README.md"));
        assert_eq!(writes("printf 'x' &> out.txt", root).as_deref(), Some("out.txt"));
        assert_eq!(writes("npm test 2>&1 | tee test.log", root).as_deref(), Some("test.log"));
        assert_eq!(
            writes("mkdir -p src && cat <<EOF > src/new.rs\nfn x() {}\nEOF", root).as_deref(),
            Some("src/new.rs")
        );
        let whole = format!("cat > {}/src/x.rs <<'EOF'\nEOF", root.display());
        assert_eq!(writes(&whole, root).as_deref(), Some("src/x.rs"));
        assert_eq!(writes("dd if=/dev/zero of=blob bs=1 count=1", root).as_deref(), Some("blob"));
    }

    #[test]
    fn reading_building_and_testing_write_nothing() {
        let dir = project();
        let root = dir.path();
        for command in [
            "grep -n \"TOOL_KEPT\" src/tui.rs; sed -n 1,20p src/tui.rs",
            "cargo test 2>&1 | tail -20",
            "cargo build 2>/dev/null >/dev/null; echo done >&2",
            "cat src/tui.rs README.md",
            "grep -rn 'a > b' src | head",
            "echo \"x -> y\"",
            "git commit -m 'make a > b work'",
            "rg '=>' src # see > file",
            "python3 -c 'print(open(\"README.md\").read())'",
            "npm run dev &",
            "wc -c < README.md",
        ] {
            assert_eq!(writes(command, root), None, "{command}");
        }
    }

    #[test]
    fn writing_outside_the_project_is_the_users_to_allow() {
        let dir = project();
        let root = dir.path();
        assert_eq!(writes("cargo test > /tmp/t.log 2>&1", root), None);
        assert_eq!(writes("echo hi > /dev/null", root), None);
        let elsewhere = tempfile::tempdir().unwrap();
        let other = format!("cat > {}/api/models.ts <<'EOF'\nEOF", elsewhere.path().display());
        assert_eq!(writes(&other, root), None);
        let moved = format!("cd {} && echo x > notes.md", elsewhere.path().display());
        assert_eq!(writes(&moved, root), None);
        // Back in the project, it's the project's again.
        assert_eq!(
            writes(&format!("cd {} && cd {} && echo x > a.md", elsewhere.path().display(), root.display()), root)
                .as_deref(),
            Some("a.md")
        );
    }

    #[test]
    fn sed_and_perl_in_place_write_their_files() {
        let dir = project();
        let root = dir.path();
        assert_eq!(writes("sed -i '' 's/6000/12000/' src/tui.rs", root).as_deref(), Some("src/tui.rs"));
        assert_eq!(writes("sed -i.bak -e 's/a/b/' README.md", root).as_deref(), Some("README.md"));
        assert_eq!(writes("sed -Ei 's/a/b/' README.md", root).as_deref(), Some("README.md"));
        assert_eq!(writes("perl -pi -e 's/6000/12000/' src/tui.rs", root).as_deref(), Some("src/tui.rs"));
        assert_eq!(writes("sed -n 's/a/b/p' README.md", root), None);
        assert_eq!(writes("perl -ne 'print if /x/' README.md", root), None);
    }

    #[test]
    fn an_inline_script_that_writes_writes_the_file_it_names() {
        let dir = project();
        let root = dir.path();
        // What Qwen4-35B ran, in docent's own folder.
        let qwen = "cd ROOT && python3 - <<'EOF'\np='src/tui.rs'\ns=open(p).read()\ns=s.replace(\"const TOOL_KEPT: usize = 6000;\",\"const TOOL_KEPT: usize = 12_000;\")\nopen(p,'w').write(s)\nEOF\n"
            .replace("ROOT", &root.display().to_string());
        assert_eq!(writes(&qwen, root).as_deref(), Some("src/tui.rs"));
        assert_eq!(
            writes("python3 -c \"import pathlib; pathlib.Path('README.md').write_text('x')\"", root).as_deref(),
            Some("README.md")
        );
        assert_eq!(writes("node -e \"require('fs').writeFileSync('gen.js', 'x')\"", root).as_deref(), Some("a file"));
        assert_eq!(
            writes("python3 - <<'PY'\nwith open('out.json', mode='w') as f: f.write('{}')\nPY", root).as_deref(),
            Some("a file")
        );
        // A script that only reads, or writes only another folder's files.
        assert_eq!(writes("python3 - <<'PY'\nprint(open('README.md').read())\nPY", root), None);
        let elsewhere = tempfile::tempdir().unwrap();
        let other = format!(
            "python3 - <<'PY'\nimport pathlib\nroot = pathlib.Path('{}')\n(root / 'm.ts').write_text('x')\nPY",
            elsewhere.path().display()
        );
        assert_eq!(writes(&other, root), None);
    }
}
