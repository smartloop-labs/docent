//! A file's lines as the agent is shown them, each with its number, and
//! those numbers taken back off the lines it copies from them into an
//! edit.

/// Line `number` of a file, `line`, as `explore` shows it: the number
/// padded, then a colon, as `rg -n` marks a line, so the line's own
/// indent starts plainly after it and a blank line has nothing to trim.
pub fn numbered(number: usize, line: &str) -> String {
    format!("{:>5}:{}\n", number, line)
}

/// Said under lines shown numbered: the numbers aren't the file's.
pub const NUMBERS_NOTE: &str = "The number and colon at the start of each line are for reference, not part of \
                                the file: leave them out of an edit's SEARCH and REPLACE lines.";

/// How a line's number is set ahead of it, in the ways the agent sees a
/// file's lines: from `explore`, or from commands it runs.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Style {
    /// Padded, then two spaces (`   12  code`): what `explore` showed
    /// before, and what models still write.
    Spaced,
    /// `cat -n`'s: padded, then a tab.
    Tab,
    /// `rg -n` and `grep -n`: `12:code` for a match, `12-code` for the
    /// lines around it, piped with the path ahead (`src/a.rs:12:code`);
    /// padded, `explore`'s own.
    Grep,
}

/// How a text's lines were numbered: the style, and for `Grep` the path
/// ahead of each line, if any.
#[derive(Debug, Clone, PartialEq)]
struct Numbering {
    style: Style,
    path: String,
}

impl Numbering {
    /// Line `line`'s number and the file's line after it, when it's
    /// numbered so. A number alone is a blank line, its spaces trimmed.
    fn split<'a>(&self, line: &'a str) -> Option<(usize, &'a str)> {
        let rest = if self.path.is_empty() {
            line.trim_start()
        } else {
            line.strip_prefix(self.path.as_str())?.strip_prefix([':', '-'])?
        };
        let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        if digits == 0 {
            return None;
        }
        let number = rest[..digits].parse().ok()?;
        let after = &rest[digits..];
        if after.trim().is_empty() {
            return Some((number, ""));
        }
        let line = match self.style {
            Style::Spaced => after.strip_prefix("  ")?,
            Style::Tab => after.strip_prefix('\t')?,
            Style::Grep => after.strip_prefix([':', '-'])?,
        };
        Some((number, line))
    }

    /// `text` with the numbers off its lines, when every line that isn't
    /// blank has one, each past the one before; else none.
    fn strip(&self, text: &str) -> Option<String> {
        let mut out = Vec::new();
        let mut last = 0;
        for line in text.lines() {
            match self.split(line) {
                Some((number, rest)) if number > last => {
                    last = number;
                    out.push(rest);
                }
                Some(_) => return None,
                None if line.trim().is_empty() => out.push(""),
                None => return None,
            }
        }
        let ends = if text.ends_with('\n') { "\n" } else { "" };
        (last > 0).then(|| out.join("\n") + ends)
    }

    /// `text` with the number off each line numbered so, the others kept
    /// as they are: a REPLACE copied from numbered lines, with new lines
    /// written in among them unnumbered.
    fn strip_each(&self, text: &str) -> String {
        let out: Vec<&str> = text.lines().map(|line| self.split(line).map_or(line, |(_, rest)| rest)).collect();
        let ends = if text.ends_with('\n') { "\n" } else { "" };
        out.join("\n") + ends
    }
}

/// The path piped `rg -n` and `grep -n` put ahead of a match's number:
/// what comes before the first `:12:` of a line that has one.
fn grep_path(text: &str) -> Option<&str> {
    text.lines().find_map(|line| {
        line.match_indices(':').find_map(|(i, _)| {
            let rest = &line[i + 1..];
            let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(0);
            let path = &line[..i];
            (digits > 0 && rest[digits..].starts_with(':') && !path.is_empty() && !path.contains(char::is_whitespace))
                .then_some(path)
        })
    })
}

/// `text` with the numbers a file's lines were shown with taken off, in
/// `explore`'s style, `cat -n`'s, or `rg -n`'s and `grep -n`'s, with how
/// they were numbered; none when they weren't, every line in one style.
fn numbering(text: &str) -> Option<(String, Numbering)> {
    let styles = [Style::Spaced, Style::Tab, Style::Grep].map(|style| Numbering { style, path: String::new() });
    let piped = grep_path(text).map(|path| Numbering { style: Style::Grep, path: path.to_string() });
    styles.into_iter().chain(piped).find_map(|how| how.strip(text).map(|plain| (plain, how)))
}

/// `text` without the numbers its lines were shown with: see `numbering`.
#[cfg(test)]
fn unnumbered(text: &str) -> Option<String> {
    numbering(text).map(|(plain, _)| plain)
}

/// An edit's `search` and `replace` without the line numbers they were
/// copied with, when its search has them; each line of its replace
/// numbered the same way loses its number too.
pub fn unnumbered_pair(search: &str, replace: &str) -> Option<(String, String)> {
    let (search, how) = numbering(search)?;
    Some((search, how.strip_each(replace)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_shown_with_its_number() {
        assert_eq!(numbered(1, "fn main() {}"), "    1:fn main() {}\n");
        assert_eq!(numbered(4, "  return x;"), "    4:  return x;\n");
        assert_eq!(numbered(12345, ""), "12345:\n");
    }

    /// The sample file the formats below number.
    const APP: &str = "const speed = 3;\n\nfunction tick(x) {\n  return x + speed;\n}\n";

    #[test]
    fn explores_numbers_come_off_its_own_lines() {
        let shown: String = APP.lines().enumerate().map(|(i, l)| numbered(i + 1, l)).collect();
        assert_eq!(unnumbered(&shown).as_deref(), Some(APP));
        // Its old style, a blank line's spaces trimmed, as models do: the
        // number alone.
        let trimmed = "    1  const speed = 3;\n    2\n    3  function tick(x) {\n";
        assert_eq!(unnumbered(trimmed).as_deref(), Some("const speed = 3;\n\nfunction tick(x) {\n"));
    }

    #[test]
    fn cat_ns_numbers_come_off() {
        let shown = "     1\tconst speed = 3;\n     2\t\n     3\tfunction tick(x) {\n     4\t  return x + speed;\n     5\t}\n";
        assert_eq!(unnumbered(shown).as_deref(), Some(APP));
        assert_eq!(unnumbered("     1\tconst speed = 3;\n     2\n").as_deref(), Some("const speed = 3;\n\n"));
    }

    #[test]
    fn rgs_and_grep_ns_numbers_come_off() {
        // `rg --heading`: a match's number then `:`, context's then `-`.
        let heading = "1:const speed = 3;\n2-\n3-function tick(x) {\n4:  return x + speed;\n5-}\n";
        assert_eq!(unnumbered(heading).as_deref(), Some(APP));
        // Piped, each line has the path ahead of it too.
        let piped = "src/app.js:1:const speed = 3;\nsrc/app.js-2-\nsrc/app.js-3-function tick(x) {\n\
                     src/app.js:4:  return x + speed;\nsrc/app.js-5-}\n";
        assert_eq!(unnumbered(piped).as_deref(), Some(APP));
        assert_eq!(unnumbered("src/app.js:4:  return x + speed;").as_deref(), Some("  return x + speed;"));
        // A path with dashes and digits of its own.
        let dashed = "my-app/v-2.js:3:a\nmy-app/v-2.js-4-b\n";
        assert_eq!(unnumbered(dashed).as_deref(), Some("a\nb\n"));
        // Padded, as the numbers line up.
        assert_eq!(unnumbered("    9:x\n   10-  y\n").as_deref(), Some("x\n  y\n"));
    }

    #[test]
    fn numbers_come_off_only_when_every_line_has_one_rising() {
        assert_eq!(unnumbered("    1  a\nb\n"), None);
        // One way of numbering to a text, not two.
        assert_eq!(unnumbered("    1  a\n2:b\n"), None);
        // Numbers going down, or the same twice, aren't a file's lines.
        assert_eq!(unnumbered("3:a\n1:b\n"), None);
        assert_eq!(unnumbered("    1  a\n    1  b\n"), None);
        // A group's break isn't a line of the file.
        assert_eq!(unnumbered("1:a\n--\n7:b\n"), None);
        assert_eq!(unnumbered("\n\n"), None);
    }

    #[test]
    fn a_replace_loses_the_numbers_its_search_was_shown_with() {
        let pair = unnumbered_pair("    3  a\n    4  b", "    3  a\n  new\n    4  b");
        assert_eq!(pair, Some(("a\nb".to_string(), "a\n  new\nb".to_string())));
        // Another style's numbers aren't its search's, and stay.
        let pair = unnumbered_pair("1:a\n2:b", "1:a\n    7  c");
        assert_eq!(pair, Some(("a\nb".to_string(), "a\n    7  c".to_string())));
        assert_eq!(unnumbered_pair("a", "    1  b"), None);
    }

    #[test]
    fn numbers_come_off_and_code_starting_with_one_stays() {
        assert_eq!(unnumbered("10 items\n"), None);
        assert_eq!(unnumbered("   7  x\n"), Some("x\n".to_string()));
    }
}
