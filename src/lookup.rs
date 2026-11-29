//! A file's lines as the agent is shown them, each with its number, and
//! those numbers taken back off the lines it copies from them into an
//! edit.

/// Line `number` of a file, `line`, as `explore` shows it.
pub fn numbered(number: usize, line: &str) -> String {
    format!("{:>5}  {}\n", number, line)
}

/// Said under lines shown numbered: the numbers aren't the file's.
pub const NUMBERS_NOTE: &str = "The numbers at the start of each line are for reference, not part of the file: \
                                leave them out of an edit's SEARCH and REPLACE lines.";

/// `text` with the line numbers `explore` puts before each line taken off
/// (`   12  code`), when every line that isn't blank has one; else none.
pub fn unnumbered(text: &str) -> Option<String> {
    let strip = |line: &str| -> Option<String> {
        let rest = line.trim_start();
        let digits = rest.find(|c: char| !c.is_ascii_digit())?;
        (digits > 0 && rest[digits..].starts_with("  ")).then(|| rest[digits + 2..].to_string())
    };
    let mut out = Vec::new();
    let mut numbered = false;
    for line in text.lines() {
        match strip(line) {
            Some(rest) => {
                numbered = true;
                out.push(rest);
            }
            None if line.trim().is_empty() => out.push(String::new()),
            None => return None,
        }
    }
    let ends = if text.ends_with('\n') { "\n" } else { "" };
    numbered.then(|| out.join("\n") + ends)
}

/// An edit's `search` and `replace` without the line numbers `explore`
/// shows, when its search has them; its replace loses them too when every
/// line of it that isn't blank has one.
pub fn unnumbered_pair(search: &str, replace: &str) -> Option<(String, String)> {
    let search = unnumbered(search)?;
    Some((search, unnumbered(replace).unwrap_or_else(|| replace.to_string())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_shown_with_its_number() {
        assert_eq!(numbered(1, "fn main() {}"), "    1  fn main() {}\n");
        assert_eq!(numbered(12345, ""), "12345  \n");
    }

    #[test]
    fn numbers_come_off_and_code_starting_with_one_stays() {
        assert_eq!(unnumbered("10 items\n"), None);
        assert_eq!(unnumbered("   7  x\n"), Some("x\n".to_string()));
    }
}
