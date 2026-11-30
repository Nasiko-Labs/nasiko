//! What kind of work a session was, estimated from its commits' subjects and its first request,
//! for grouping sessions. A guess: anything unclear is [`WorkType::Unknown`].

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkType {
    BugFix,
    Feature,
    Review,
    Refactor,
    Tests,
    Unknown,
}

/// Conventional-commit prefixes decide when the session's commits have them (the most common
/// wins, ties to the first); otherwise words in the first request do.
pub fn estimate(first_request: &str, commit_subjects: &[String]) -> WorkType {
    let mut counts: Vec<(WorkType, usize)> = Vec::new();
    for kind in commit_subjects.iter().filter_map(|s| from_commit(s)) {
        match counts.iter_mut().find(|(k, _)| *k == kind) {
            Some((_, n)) => *n += 1,
            None => counts.push((kind, 1)),
        }
    }
    if let Some(max) = counts.iter().map(|(_, n)| *n).max() {
        return counts
            .iter()
            .find(|(_, n)| *n == max)
            .map(|(k, _)| *k)
            .unwrap_or(WorkType::Unknown);
    }
    from_request(first_request)
}

fn from_commit(subject: &str) -> Option<WorkType> {
    let head = subject.split(':').next()?.trim().to_ascii_lowercase();
    if head.len() == subject.trim().len() {
        return None;
    }
    let kind = head.split(['(', '!']).next().unwrap_or_default();
    match kind {
        "fix" | "bugfix" | "hotfix" => Some(WorkType::BugFix),
        "feat" | "feature" => Some(WorkType::Feature),
        "refactor" | "perf" | "style" => Some(WorkType::Refactor),
        "test" | "tests" => Some(WorkType::Tests),
        _ => None,
    }
}

fn from_request(text: &str) -> WorkType {
    let text = text.to_ascii_lowercase();
    let words: Vec<&str> = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let has = |list: &[&str]| words.iter().any(|w| list.contains(w));
    if has(&["review", "reviewing", "pr"]) && !has(&["fix", "add", "implement"]) {
        WorkType::Review
    } else if has(&[
        "fix",
        "bug",
        "broken",
        "error",
        "crash",
        "fails",
        "failing",
        "panic",
        "regression",
    ]) {
        WorkType::BugFix
    } else if has(&[
        "refactor",
        "rename",
        "cleanup",
        "simplify",
        "extract",
        "restructure",
    ]) {
        WorkType::Refactor
    } else if has(&["test", "tests", "coverage"]) && !has(&["add", "implement", "support"]) {
        WorkType::Tests
    } else if has(&[
        "add",
        "implement",
        "support",
        "build",
        "create",
        "new",
        "introduce",
    ]) {
        WorkType::Feature
    } else {
        WorkType::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_prefixes_decide_when_present() {
        let subjects = vec![
            "fix(evals): retry later".to_string(),
            "feat: add a page".to_string(),
            "fix: the other one".to_string(),
        ];
        assert_eq!(estimate("add a feature", &subjects), WorkType::BugFix);
        assert_eq!(
            estimate("", &["refactor!: split the module".to_string()]),
            WorkType::Refactor
        );
    }

    #[test]
    fn the_request_decides_without_conventional_commits() {
        let none = ["Merge branch main".to_string()];
        assert_eq!(
            estimate("The build is broken on CI", &none),
            WorkType::BugFix
        );
        assert_eq!(estimate("Review PR 736 please", &[]), WorkType::Review);
        assert_eq!(estimate("Rename the store module", &[]), WorkType::Refactor);
        assert_eq!(estimate("Implement the evals API", &[]), WorkType::Feature);
        assert_eq!(
            estimate("Write more tests for grade.rs", &[]),
            WorkType::Tests
        );
        assert_eq!(estimate("What does this do?", &[]), WorkType::Unknown);
    }
}
