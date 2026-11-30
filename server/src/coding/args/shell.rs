//! Reading a shell command line as far as risk needs: where one command ends and the next begins,
//! each command's words, and the command substitutions it holds.
//!
//! This is a lexer, not a shell. It knows quotes, escapes, the separators `;` newline `&&` `||` `&`
//! `|` and `( )`, and `$(…)`, backticks and `<(…)` / `>(…)`. It keeps what a caller needs to follow
//! a command line in execution order: what ended each command, and how many `( )` groups it sits
//! inside. It does not know variables, globs, heredoc bodies (their lines are read as commands,
//! which only errs toward a warning), aliases or functions. Text it reads badly is cut where a
//! shell would most often cut it; what that leaves out is for the caller to doubt, not for this to
//! guess.

use std::collections::HashSet;

/// One simple command: its words with quotes and escapes resolved, and the text inside each
/// command substitution it holds (a substitution also stays in its word, as written).
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Stage {
    pub words: Vec<String>,
    pub substitutions: Vec<String>,
}

impl Stage {
    fn is_empty(&self) -> bool {
        self.words.is_empty() && self.substitutions.is_empty()
    }
}

/// One or more stages joined by `|`, with what follows it in the line.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Pipeline {
    pub stages: Vec<Stage>,
    pub ends: Ends,
    /// How many `( )` groups the pipeline sits inside. A group is a subshell: what it changes in
    /// the shell (the directory, say) ends with it.
    pub depth: usize,
}

/// What ended a pipeline, which says whether the next one runs and in which shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ends {
    /// `;`, a newline, `&&`, a parenthesis, or the end of the line: the next one follows it.
    Then,
    /// `||`: the next one runs only if this one failed.
    Or,
    /// `&`: this one ran in the background, in a subshell of its own.
    Background,
}

/// The pipelines of `line`, in the order a shell would run them.
pub(super) fn pipelines(line: &str) -> Vec<Pipeline> {
    let chars: Vec<char> = line.chars().collect();
    let mut lexer = Lexer::new(&chars);
    while lexer.at < chars.len() {
        lexer.step();
    }
    lexer.finish()
}

/// Every word of `line`, and of every script or substitution inside it, down to `depth` levels:
/// the words a command may be shown with when its masked copy is what leaves the server.
pub(super) fn words_deep(line: &str, depth: usize) -> HashSet<String> {
    let mut words = HashSet::new();
    collect_words(line, depth, &mut words);
    words
}

fn collect_words(line: &str, depth: usize, into: &mut HashSet<String>) {
    for stage in pipelines(line).into_iter().flat_map(|p| p.stages) {
        for substitution in &stage.substitutions {
            if depth > 0 {
                collect_words(substitution, depth - 1, into);
            }
        }
        for word in stage.words {
            // A word that holds spaces may be a script handed to a shell.
            if depth > 0 && word.contains(char::is_whitespace) {
                collect_words(&word, depth - 1, into);
            }
            into.insert(word);
        }
    }
}

struct Lexer<'a> {
    chars: &'a [char],
    at: usize,
    pipelines: Vec<Pipeline>,
    stages: Vec<Stage>,
    stage: Stage,
    word: Option<String>,
    /// How many `(` are open.
    groups: usize,
}

impl<'a> Lexer<'a> {
    fn new(chars: &'a [char]) -> Self {
        Self {
            chars,
            at: 0,
            pipelines: Vec::new(),
            stages: Vec::new(),
            stage: Stage::default(),
            word: None,
            groups: 0,
        }
    }

    fn finish(mut self) -> Vec<Pipeline> {
        self.end_pipeline(Ends::Then);
        self.pipelines
    }

    fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.at + ahead).copied()
    }

    /// One step: reads the character at `at` and whatever it opens, and moves past it.
    fn step(&mut self) {
        let c = self.chars[self.at];
        match c {
            '\\' => self.escape(),
            '\'' => self.single_quoted(),
            '"' => self.double_quoted(),
            '`' => self.substitution(1, Closer::Backtick),
            '$' | '<' | '>' if self.peek(1) == Some('(') => self.substitution(2, Closer::Paren),
            '&' => self.ampersand(),
            '|' => self.bar(),
            '\n' | ';' => self.separator(1, Ends::Then),
            '(' => self.open_group(),
            ')' => self.close_group(),
            c if c.is_whitespace() => {
                self.end_word();
                self.at += 1;
            }
            c => self.push(c),
        }
    }

    fn push(&mut self, c: char) {
        self.word.get_or_insert_with(String::new).push(c);
        self.at += 1;
    }

    fn push_text(&mut self, text: &[char]) {
        self.word
            .get_or_insert_with(String::new)
            .extend(text.iter());
    }

    /// `\` makes the next character a plain one; before a newline it continues the line.
    fn escape(&mut self) {
        match self.peek(1) {
            Some('\n') => self.at += 2,
            Some(next) => {
                self.push(next);
                self.at += 1;
            }
            None => self.push('\\'),
        }
    }

    fn single_quoted(&mut self) {
        self.word.get_or_insert_with(String::new);
        self.at += 1;
        while let Some(c) = self.chars.get(self.at).copied() {
            self.at += 1;
            if c == '\'' {
                return;
            }
            self.word.get_or_insert_with(String::new).push(c);
        }
    }

    /// Inside double quotes a substitution still runs, and only `\$`, `` \` ``, `\"`, `\\` and
    /// `\` before a newline are escapes.
    fn double_quoted(&mut self) {
        self.word.get_or_insert_with(String::new);
        self.at += 1;
        while let Some(c) = self.chars.get(self.at).copied() {
            match c {
                '"' => {
                    self.at += 1;
                    return;
                }
                '\\' => self.escape_in_quotes(),
                '`' => self.substitution(1, Closer::Backtick),
                '$' if self.peek(1) == Some('(') => self.substitution(2, Closer::Paren),
                c => self.push(c),
            }
        }
    }

    fn escape_in_quotes(&mut self) {
        match self.peek(1) {
            Some('\n') => self.at += 2,
            Some(next @ ('$' | '`' | '"' | '\\')) => {
                self.push(next);
                self.at += 1;
            }
            _ => self.push('\\'),
        }
    }

    /// A substitution opened by `opener` characters at `at`: it goes into the word as written, and
    /// its inside is kept for the caller to read as a command line of its own.
    fn substitution(&mut self, opener: usize, closer: Closer) {
        let start = self.at;
        let (inside, next) = closer.scan(self.chars, start + opener);
        self.push_text(&self.chars[start..next]);
        self.stage.substitutions.push(inside);
        self.at = next;
    }

    /// `&&` and a lone `&` end a command. `&` inside a redirection (`2>&1`, `>&2`, `&>file`) does
    /// not: it belongs to the word.
    fn ampersand(&mut self) {
        let redirects = self.peek(1) == Some('>')
            || self
                .at
                .checked_sub(1)
                .is_some_and(|before| matches!(self.chars[before], '>' | '<'));
        match self.peek(1) {
            Some('&') => self.separator(2, Ends::Then),
            _ if redirects => self.push('&'),
            _ => self.separator(1, Ends::Background),
        }
    }

    /// `||` ends a command, `|` and `|&` end a stage of the pipeline.
    fn bar(&mut self) {
        match self.peek(1) {
            Some('|') => self.separator(2, Ends::Or),
            Some('&') => self.end_stage_and_skip(2),
            _ => self.end_stage_and_skip(1),
        }
    }

    fn separator(&mut self, width: usize, ends: Ends) {
        self.end_pipeline(ends);
        self.at += width;
    }

    fn open_group(&mut self) {
        self.separator(1, Ends::Then);
        self.groups += 1;
    }

    fn close_group(&mut self) {
        self.separator(1, Ends::Then);
        self.groups = self.groups.saturating_sub(1);
    }

    fn end_stage_and_skip(&mut self, width: usize) {
        self.end_stage();
        self.at += width;
    }

    fn end_word(&mut self) {
        if let Some(word) = self.word.take() {
            self.stage.words.push(word);
        }
    }

    fn end_stage(&mut self) {
        self.end_word();
        if !self.stage.is_empty() {
            self.stages.push(std::mem::take(&mut self.stage));
        }
    }

    fn end_pipeline(&mut self, ends: Ends) {
        self.end_stage();
        if !self.stages.is_empty() {
            self.pipelines.push(Pipeline {
                stages: std::mem::take(&mut self.stages),
                ends,
                depth: self.groups,
            });
        }
    }
}

/// What closes a substitution.
#[derive(Clone, Copy)]
enum Closer {
    Paren,
    Backtick,
}

impl Closer {
    /// The text from `from` up to the matching closer, and the index after it. An unterminated
    /// substitution runs to the end of the line.
    fn scan(self, chars: &[char], from: usize) -> (String, usize) {
        let end = match self {
            Self::Paren => matching_paren(chars, from),
            Self::Backtick => matching_backtick(chars, from),
        };
        let inside: String = chars[from..end.unwrap_or(chars.len())].iter().collect();
        (inside, end.map_or(chars.len(), |closer| closer + 1))
    }
}

/// The index of the `)` that closes a `(` already opened before `from`, skipping quoted text.
fn matching_paren(chars: &[char], from: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut at = from;
    while at < chars.len() {
        match chars[at] {
            '\\' => at += 1,
            '\'' => at = after_quote(chars, at, '\'', false),
            '"' => at = after_quote(chars, at, '"', true),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
        at += 1;
    }
    None
}

/// The index of the closing backtick of a pair opened before `from`.
fn matching_backtick(chars: &[char], from: usize) -> Option<usize> {
    let mut at = from;
    while at < chars.len() {
        match chars[at] {
            '\\' => at += 1,
            '`' => return Some(at),
            _ => {}
        }
        at += 1;
    }
    None
}

/// The index of the quote that closes the one at `open`, or the last index when it never closes.
/// `escapes` is whether a backslash protects the next character (double quotes, not single).
fn after_quote(chars: &[char], open: usize, quote: char, escapes: bool) -> usize {
    let mut at = open + 1;
    while at < chars.len() {
        match chars[at] {
            '\\' if escapes => at += 1,
            c if c == quote => return at,
            _ => {}
        }
        at += 1;
    }
    chars.len().saturating_sub(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<Vec<Vec<String>>> {
        pipelines(line)
            .into_iter()
            .map(|p| p.stages.into_iter().map(|s| s.words).collect())
            .collect()
    }

    fn one(line: &str) -> Vec<String> {
        let mut found = words(line);
        assert_eq!(found.len(), 1, "{line}: {found:?}");
        let mut stages = found.remove(0);
        assert_eq!(stages.len(), 1, "{line}: {stages:?}");
        stages.remove(0)
    }

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    #[test]
    fn every_separator_ends_a_command_and_a_bar_ends_a_stage() {
        for sep in [";", "\n", "&&", "||", "&", " & ", "(", ")"] {
            let found = words(&format!("a b{sep}c d"));
            assert_eq!(found.len(), 2, "{sep:?}: {found:?}");
            assert_eq!(found[0], [strings(&["a", "b"])], "{sep:?}");
            assert_eq!(found[1], [strings(&["c", "d"])], "{sep:?}");
        }
        let found = words("a | b |& c && d");
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].len(), 3, "a pipeline of three stages");
        assert_eq!(found[1], [strings(&["d"])]);
    }

    #[test]
    fn a_redirect_with_an_ampersand_stays_in_its_word() {
        assert_eq!(one("cargo test 2>&1"), strings(&["cargo", "test", "2>&1"]));
        assert_eq!(
            one("make &> build.log"),
            strings(&["make", "&>", "build.log"])
        );
        assert_eq!(one("echo x >&2"), strings(&["echo", "x", ">&2"]));
        assert_eq!(one("make &>> log"), strings(&["make", "&>>", "log"]));
    }

    #[test]
    fn quotes_hold_separators_and_spaces_and_are_removed() {
        assert_eq!(
            one(r#"echo "a; b && c" 'd | e & f'"#),
            strings(&["echo", "a; b && c", "d | e & f"])
        );
        assert_eq!(one(r#"x"y"'z' w"#), strings(&["xyz", "w"]));
        assert_eq!(one("echo '' \"\""), strings(&["echo", "", ""]));
    }

    #[test]
    fn a_backslash_makes_the_next_character_plain() {
        assert_eq!(
            one(r"echo a\;b \& c\ d"),
            strings(&["echo", "a;b", "&", "c d"])
        );
        assert_eq!(one("echo a\\\nb"), strings(&["echo", "ab"]));
        assert_eq!(one(r#"echo "a\"b\$c\n""#), strings(&["echo", "a\"b$c\\n"]));
        assert_eq!(
            one("find . -exec rm {} \\;"),
            strings(&["find", ".", "-exec", "rm", "{}", ";"])
        );
    }

    #[test]
    fn substitutions_are_kept_inside_their_word_and_listed() {
        let found = pipelines("echo $(a b) `c d` \"$(e f)\" '$(g)' <(h) >(i)");
        let stage = &found[0].stages[0];
        assert_eq!(stage.substitutions, ["a b", "c d", "e f", "h", "i"]);
        assert_eq!(
            stage.words,
            strings(&["echo", "$(a b)", "`c d`", "$(e f)", "$(g)", "<(h)", ">(i)"])
        );
    }

    #[test]
    fn a_substitution_holds_its_own_parentheses_quotes_and_separators() {
        let found = pipelines(r#"x $(echo ")" ; (y) 'z)') w"#);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].stages[0].substitutions, [r#"echo ")" ; (y) 'z)'"#]);
        assert_eq!(
            found[0].stages[0].words.len(),
            3,
            "{:?}",
            found[0].stages[0].words
        );
        let arithmetic = pipelines("echo $((1 + 2))");
        assert_eq!(arithmetic[0].stages[0].substitutions, ["(1 + 2)"]);
    }

    #[test]
    fn unfinished_text_is_read_to_the_end_without_panicking() {
        for line in [
            "",
            "   ",
            ";;;",
            "&&|",
            "echo 'abc",
            "echo \"abc",
            "echo $(abc",
            "echo `abc",
            "echo \\",
            "$(",
            "<(",
            "((",
            "))",
            "'\"",
            "\"'",
            "\\\n",
        ] {
            let _ = pipelines(line);
            let _ = words_deep(line, 3);
        }
        assert_eq!(one("echo $(abc"), strings(&["echo", "$(abc"]));
        assert_eq!(pipelines("echo $(abc")[0].stages[0].substitutions, ["abc"]);
        assert_eq!(one("echo 'abc def"), strings(&["echo", "abc def"]));
    }

    #[test]
    fn words_deep_reaches_a_script_a_substitution_and_nothing_further_than_depth() {
        let found = words_deep("bash -c 'sh -c \"rm -rf ~\"' $(curl x)", 3);
        for word in ["bash", "-c", "sh", "rm", "-rf", "~", "curl", "x"] {
            assert!(found.contains(word), "{word}: {found:?}");
        }
        let shallow = words_deep("bash -c 'sh -c \"rm -rf ~\"'", 0);
        assert!(shallow.contains("sh -c \"rm -rf ~\"") && !shallow.contains("rm"));
    }

    #[test]
    fn a_long_line_is_read_in_one_pass() {
        let line = format!("echo {}", "'a b' ".repeat(100_000));
        assert_eq!(pipelines(&line)[0].stages[0].words.len(), 100_001);
    }

    #[test]
    fn a_pipeline_says_what_ended_it() {
        let ends = |line: &str| -> Vec<Ends> { pipelines(line).iter().map(|p| p.ends).collect() };
        assert_eq!(
            ends("a; b && c || d & e"),
            [
                Ends::Then,
                Ends::Then,
                Ends::Or,
                Ends::Background,
                Ends::Then
            ]
        );
        assert_eq!(ends("a\nb"), [Ends::Then, Ends::Then]);
        assert_eq!(
            ends("a | b | c"),
            [Ends::Then],
            "a bar joins stages, it ends nothing"
        );
        assert_eq!(
            ends("cargo test 2>&1"),
            [Ends::Then],
            "a redirect is not a background"
        );
        assert_eq!(ends("make &> log"), [Ends::Then]);
    }

    #[test]
    fn a_pipeline_says_how_many_groups_it_sits_in() {
        let depths =
            |line: &str| -> Vec<usize> { pipelines(line).iter().map(|p| p.depth).collect() };
        assert_eq!(depths("a; (b; (c); d); e"), [0, 1, 2, 1, 0]);
        assert_eq!(depths("(a) && (b)"), [1, 1]);
        assert_eq!(depths("a; ((b))"), [0, 2]);
        assert_eq!(depths(")))a"), [0], "a stray close is not a negative depth");
        assert_eq!(depths("(a"), [1]);
        assert_eq!(depths("echo $(a; b)"), [0], "a substitution is read apart");
    }
}
