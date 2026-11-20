//! Pure text helpers: line numbering, truncation, edit application, glob matching.

use crate::ToolError;

/// Default cap on tool output, in bytes.
pub const OUTPUT_CAP: usize = 30_000;

/// Truncates `s` to at most `cap` bytes (on a char boundary), appending a marker that
/// says how many bytes were dropped.
pub fn truncate_output(s: &str, cap: usize) -> String {
    if s.len() <= cap {
        return s.to_string();
    }
    let mut end = cap;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[... truncated {} bytes]", &s[..end], s.len() - end)
}

/// Renders lines `offset..offset+limit` (1-based `offset`) as `"{n:>6}\t{line}"`.
pub fn number_lines(content: &str, offset: usize, limit: usize) -> String {
    let start = offset.max(1);
    content
        .lines()
        .enumerate()
        .skip(start - 1)
        .take(limit)
        .map(|(i, l)| format!("{:>6}\t{}", i + 1, l))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Replaces `old` with `new` in `content`. Without `replace_all`, `old` must occur exactly
/// once. Returns the new content and the number of replacements.
pub fn apply_edit(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<(String, usize), ToolError> {
    if old.is_empty() {
        return Err(ToolError::Edit("old_string must not be empty".into()));
    }
    if old == new {
        return Err(ToolError::Edit(
            "old_string and new_string are identical".into(),
        ));
    }
    let count = content.matches(old).count();
    match count {
        0 => Err(ToolError::Edit("old_string not found".into())),
        n if n > 1 && !replace_all => Err(ToolError::Edit(format!(
            "old_string found {n} times; add context to make it unique or set replace_all"
        ))),
        n if replace_all => Ok((content.replace(old, new), n)),
        _ => Ok((content.replacen(old, new, 1), 1)),
    }
}

/// Converts a glob (`*`, `**`, `?`, `{a,b}`) to an anchored regex over `/`-separated
/// relative paths. `**/` matches zero or more directories.
pub fn glob_to_regex(glob: &str) -> Result<regex::Regex, ToolError> {
    let mut re = String::from("^");
    let chars: Vec<char> = glob.chars().collect();
    let mut i = 0;
    let mut in_brace = false;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '*' if chars.get(i + 1) == Some(&'*') => {
                if chars.get(i + 2) == Some(&'/') {
                    re.push_str("(?:.*/)?");
                    i += 3;
                } else {
                    re.push_str(".*");
                    i += 2;
                }
                continue;
            }
            '*' => re.push_str("[^/]*"),
            '?' => re.push_str("[^/]"),
            '{' => {
                in_brace = true;
                re.push_str("(?:");
            }
            '}' if in_brace => {
                in_brace = false;
                re.push(')');
            }
            ',' if in_brace => re.push('|'),
            c => re.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    re.push('$');
    regex::Regex::new(&re).map_err(|e| ToolError::Pattern(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_short_unchanged() {
        assert_eq!(truncate_output("abc", 10), "abc");
    }

    #[test]
    fn truncate_long_marks_dropped() {
        let out = truncate_output("abcdef", 4);
        assert!(out.starts_with("abcd\n"));
        assert!(out.contains("truncated 2 bytes"));
    }

    #[test]
    fn truncate_respects_char_boundary() {
        let out = truncate_output("aé", 2);
        assert!(out.starts_with("a\n"));
    }

    #[test]
    fn numbering_offset_limit() {
        let s = "a\nb\nc\nd";
        assert_eq!(number_lines(s, 1, 2), "     1\ta\n     2\tb");
        assert_eq!(number_lines(s, 3, 10), "     3\tc\n     4\td");
        assert_eq!(number_lines(s, 0, 1), "     1\ta");
        assert_eq!(number_lines(s, 9, 1), "");
    }

    #[test]
    fn edit_unique() {
        assert_eq!(
            apply_edit("foo bar", "bar", "baz", false).unwrap(),
            ("foo baz".into(), 1)
        );
    }

    #[test]
    fn edit_not_found() {
        assert!(
            apply_edit("foo", "x", "y", false)
                .unwrap_err()
                .to_string()
                .contains("not found")
        );
    }

    #[test]
    fn edit_not_unique_unless_replace_all() {
        assert!(
            apply_edit("a a", "a", "b", false)
                .unwrap_err()
                .to_string()
                .contains("2 times")
        );
        assert_eq!(
            apply_edit("a a", "a", "b", true).unwrap(),
            ("b b".into(), 2)
        );
    }

    #[test]
    fn edit_rejects_empty_and_identical() {
        assert!(apply_edit("a", "", "b", false).is_err());
        assert!(apply_edit("a", "a", "a", false).is_err());
    }

    #[test]
    fn glob_patterns() {
        let g = glob_to_regex("**/*.rs").unwrap();
        assert!(g.is_match("main.rs"));
        assert!(g.is_match("src/a/lib.rs"));
        assert!(!g.is_match("src/lib.rsx"));
        let g = glob_to_regex("src/*.rs").unwrap();
        assert!(g.is_match("src/lib.rs"));
        assert!(!g.is_match("src/a/lib.rs"));
        let g = glob_to_regex("*.{rs,toml}").unwrap();
        assert!(g.is_match("Cargo.toml"));
        assert!(g.is_match("a.rs"));
        assert!(!g.is_match("a.md"));
        let g = glob_to_regex("a?.txt").unwrap();
        assert!(g.is_match("ab.txt"));
        assert!(!g.is_match("a/.txt"));
    }
}
