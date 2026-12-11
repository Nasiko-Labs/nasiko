//! Finds the literal a fix changes inside the code a finding points at.
//!
//! A finding's range is a whole node: the server call, the flag definition.
//! The file is parsed again with its language's grammar and only the string
//! and number literals inside that node are looked at, so a fix never edits a
//! lookalike elsewhere in the file.

use tree_sitter::{Node, Parser};

/// A string or number literal, and where its value is in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Literal {
    /// The whole literal, quotes included.
    pub start: usize,
    pub end: usize,
    /// The value without quotes: the string's content, or the number's digits.
    pub value_start: usize,
    pub value_end: usize,
    pub is_string: bool,
}

/// String node kinds across the grammars, whose first and last children are
/// the quotes. An interpolated string is not a literal.
const STRING_KINDS: &[&str] = &[
    "string",
    "interpreted_string_literal",
    "raw_string_literal",
    "string_literal",
];

const NUMBER_KINDS: &[&str] = &["integer", "number", "int_literal", "integer_literal"];

/// Children that make a string computed rather than written.
const INTERPOLATIONS: &[&str] = &["interpolation", "template_substitution", "escape_sequence"];

fn grammar(file: &str) -> Option<tree_sitter::Language> {
    let extension = file.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match extension.as_str() {
        "py" => tree_sitter_python::LANGUAGE.into(),
        "js" | "mjs" | "cjs" | "jsx" => tree_sitter_javascript::LANGUAGE.into(),
        "ts" | "mts" | "cts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
        "go" => tree_sitter_go::LANGUAGE.into(),
        "rs" => tree_sitter_rust::LANGUAGE.into(),
        _ => return None,
    })
}

/// Every literal inside `start..end` of `source`, in order. `None` when the
/// file's language is not one X-ray reads or it does not parse.
pub(crate) fn literals_within(
    file: &str,
    source: &str,
    start: usize,
    end: usize,
) -> Option<Vec<Literal>> {
    let mut parser = Parser::new();
    parser.set_language(&grammar(file)?).ok()?;
    let tree = parser.parse(source, None)?;
    let scope = tree.root_node().descendant_for_byte_range(start, end)?;
    let mut found = Vec::new();
    collect(scope, start, end, &mut found);
    Some(found)
}

fn collect(node: Node, start: usize, end: usize, found: &mut Vec<Literal>) {
    if node.start_byte() >= start
        && node.end_byte() <= end
        && let Some(literal) = as_literal(node)
    {
        found.push(literal);
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.end_byte() > start && child.start_byte() < end {
            collect(child, start, end, found);
        }
    }
}

fn as_literal(node: Node) -> Option<Literal> {
    if NUMBER_KINDS.contains(&node.kind()) {
        return Some(Literal {
            start: node.start_byte(),
            end: node.end_byte(),
            value_start: node.start_byte(),
            value_end: node.end_byte(),
            is_string: false,
        });
    }
    if !STRING_KINDS.contains(&node.kind()) || node.child_count() < 2 {
        return None;
    }
    let mut cursor = node.walk();
    if node
        .children(&mut cursor)
        .any(|child| INTERPOLATIONS.contains(&child.kind()))
    {
        return None;
    }
    let open = node.child(0)?;
    let close = node.child(node.child_count() - 1)?;
    Some(Literal {
        start: node.start_byte(),
        end: node.end_byte(),
        value_start: open.end_byte(),
        value_end: close.start_byte(),
        is_string: true,
    })
}

/// The one place inside `start..end` where `wanted` is written as a value: a
/// string whose content is `wanted`, or `wanted` before a `:port`, or (for a
/// number) after a `host:`, or a number literal equal to it. `None` when
/// there is no such place or more than one, since a fix must be certain.
pub(crate) fn sole_value(
    file: &str,
    source: &str,
    start: usize,
    end: usize,
    wanted: &Wanted,
) -> Option<(usize, usize)> {
    let mut places = literals_within(file, source, start, end)?
        .into_iter()
        .filter_map(|literal| wanted.place_in(source, literal));
    let first = places.next()?;
    places.next().is_none().then_some(first)
}

/// What a fix looks for in a literal.
pub(crate) enum Wanted {
    /// A listen address, alone or before `:port`.
    Host(&'static str),
    /// A port number, alone, quoted, or after `host:`.
    Port(i64),
}

impl Wanted {
    fn place_in(&self, source: &str, literal: Literal) -> Option<(usize, usize)> {
        let text = source.get(literal.value_start..literal.value_end)?;
        match self {
            Wanted::Host(host) if literal.is_string => {
                let rest = text.strip_prefix(host)?;
                (rest.is_empty() || rest.starts_with(':'))
                    .then_some((literal.value_start, literal.value_start + host.len()))
            }
            Wanted::Port(port) => {
                let digits = port.to_string();
                let digits_at = if text == digits {
                    Some(literal.value_start)
                } else if literal.is_string {
                    text.strip_suffix(&digits)
                        .filter(|head| head.ends_with(':'))
                        .map(|head| literal.value_start + head.len())
                } else {
                    // A Rust number with its type: `7000u16`.
                    text.strip_prefix(&digits)
                        .filter(|suffix| suffix.starts_with(['u', 'i']))
                        .map(|_| literal.value_start)
                };
                digits_at.map(|at| (at, at + digits.len()))
            }
            Wanted::Host(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place<'a>(file: &str, source: &'a str, wanted: Wanted) -> Option<&'a str> {
        sole_value(file, source, 0, source.len(), &wanted).map(|(s, e)| &source[s..e])
    }

    #[test]
    fn python_host_and_port_are_found_inside_the_call() {
        let src = "uvicorn.run(app, host=\"127.0.0.1\", port=5000)\n";
        assert_eq!(
            place("main.py", src, Wanted::Host("127.0.0.1")),
            Some("127.0.0.1")
        );
        assert_eq!(place("main.py", src, Wanted::Port(5000)), Some("5000"));
    }

    #[test]
    fn a_quoted_port_and_a_host_port_pair_are_found() {
        assert_eq!(
            place("main.py", "f(default=\"5000\")\n", Wanted::Port(5000)),
            Some("5000")
        );
        let go = "package main\nfunc main() { http.ListenAndServe(\"127.0.0.1:5000\", nil) }\n";
        assert_eq!(place("main.go", go, Wanted::Port(5000)), Some("5000"));
        assert_eq!(
            place("main.go", go, Wanted::Host("127.0.0.1")),
            Some("127.0.0.1")
        );
    }

    #[test]
    fn javascript_typescript_and_rust_are_read() {
        assert_eq!(
            place(
                "index.js",
                "app.listen(5000, \"localhost\");\n",
                Wanted::Host("localhost")
            ),
            Some("localhost")
        );
        assert_eq!(
            place(
                "index.ts",
                "app.listen(5000 as number);\n",
                Wanted::Port(5000)
            ),
            Some("5000")
        );
        assert_eq!(
            place(
                "main.rs",
                "fn main() { bind((\"127.0.0.1\", 7000u16)); }\n",
                Wanted::Port(7000)
            ),
            Some("7000")
        );
    }

    #[test]
    fn two_matches_are_not_certain() {
        assert_eq!(
            place("main.py", "f(5000, 5000)\n", Wanted::Port(5000)),
            None
        );
    }

    #[test]
    fn a_longer_number_or_an_interpolated_string_does_not_match() {
        assert_eq!(place("main.py", "f(15000)\n", Wanted::Port(5000)), None);
        assert_eq!(
            place("main.py", "f(f\"{h}:5000\")\n", Wanted::Port(5000)),
            None
        );
    }

    #[test]
    fn only_the_given_range_is_searched() {
        let src = "a = \"127.0.0.1\"\nrun(host=\"127.0.0.1\")\n";
        let start = src.find("run").unwrap();
        let found = sole_value("main.py", src, start, src.len(), &Wanted::Host("127.0.0.1"));
        assert_eq!(found.map(|(s, _)| s > start), Some(true));
    }

    #[test]
    fn an_unknown_language_has_no_literals() {
        assert!(literals_within("main.rb", "x = 1", 0, 5).is_none());
    }
}
