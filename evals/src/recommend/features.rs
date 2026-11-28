//! The recommender's only input from a task: its repository and its request text.

use serde::{Deserialize, Serialize};

use crate::instance::TaskInstance;

/// What kind of change a request asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkType {
    Bug,
    Feature,
    Refactor,
}

/// Everything the recommender may know about a request. It has no field for the gold patch,
/// the hidden tests, the test lists, the hints or the difficulty label.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub repo: String,
    pub statement: String,
    pub work_type: Option<WorkType>,
}

impl Request {
    /// The only way from a task to a request. Every field is named so that a new field on
    /// `TaskInstance` stops this compiling until someone decides whether it may be read.
    pub fn from_task(task: &TaskInstance) -> Request {
        let TaskInstance {
            instance_id: _,
            repo,
            base_commit: _,
            environment_setup_commit: _,
            version: _,
            created_at: _,
            problem_statement,
            hints_text: _,
            patch: _,
            test_patch: _,
            fail_to_pass: _,
            pass_to_pass: _,
            image: _,
            eval_script: _,
            log_parser: _,
            eval_type: _,
            difficulty: _,
            x_nasiko: _,
        } = task;
        Request {
            repo: repo.clone(),
            statement: problem_statement.clone(),
            work_type: None,
        }
    }
}

/// What the recommender extracts from a request, shown with its advice.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Features {
    pub repo: String,
    pub work_type: Option<WorkType>,
    /// Words that look like paths: they contain a `/` or end in a source-file suffix.
    pub named_paths: Vec<String>,
    /// The first segment of the first named path that contains a `/`.
    pub area: Option<String>,
    pub terms: Vec<String>,
}

const FILE_SUFFIXES: [&str; 8] = [
    ".rs", ".toml", ".md", ".json", ".yml", ".yaml", ".sql", ".sh",
];

pub fn features(request: &Request) -> Features {
    let named_paths = named_paths(&request.statement);
    let area = named_paths
        .iter()
        .find(|p| p.contains('/'))
        .and_then(|p| p.split('/').find(|s| !s.is_empty()))
        .map(str::to_string);
    Features {
        repo: request.repo.clone(),
        work_type: request.work_type,
        named_paths,
        area,
        terms: crate::text::tokens(&request.statement),
    }
}

/// Quotes and brackets around a word.
fn is_wrapper(c: char) -> bool {
    matches!(
        c,
        '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>'
    )
}

fn named_paths(statement: &str) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for word in statement.split_whitespace() {
        let word = word
            .trim_matches(is_wrapper)
            .trim_end_matches(['.', ',', ';', ':'])
            .trim_matches(is_wrapper);
        let looks_like_path =
            word.contains('/') || FILE_SUFFIXES.iter().any(|suffix| word.ends_with(suffix));
        if looks_like_path && !paths.iter().any(|p| p == word) {
            paths.push(word.to_string());
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recommend::test_support::{LEAK, leaky, task};

    #[test]
    fn a_request_is_built_from_repo_and_statement_only() {
        let t = task("r__1", "o/r", "Fix the retry loop", 0);
        let request = Request::from_task(&t);
        assert_eq!(request.repo, "o/r");
        assert_eq!(request.statement, "Fix the retry loop");
        assert_eq!(request.work_type, None);
    }

    #[test]
    fn features_never_read_the_solution() {
        let clean = task("r__1", "o/r", "Fix the retry loop", 0);
        let dirty = leaky(clean.clone());
        assert_ne!(clean, dirty);
        let (a, b) = (Request::from_task(&clean), Request::from_task(&dirty));
        assert_eq!(a, b);
        assert_eq!(features(&a), features(&b));
        let json = serde_json::to_string(&features(&b)).expect("features serialise");
        assert!(!json.contains(LEAK), "{json}");
    }

    #[test]
    fn features_name_paths_and_the_area() {
        let request = Request {
            repo: "o/r".into(),
            statement: "Fix retry in `llm-router/src/fallback.rs` and update Cargo.toml".into(),
            work_type: None,
        };
        let f = features(&request);
        assert_eq!(f.named_paths, ["llm-router/src/fallback.rs", "Cargo.toml"]);
        assert_eq!(f.area.as_deref(), Some("llm-router"));
    }
}
