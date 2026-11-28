//! Matching a session to the commit it produced.
//!
//! Each candidate commit gets a score from 0 to 1: how many of its files the session edited,
//! how many of its added lines the session wrote, whether it carries an AI co-author trailer,
//! and whether it is on the session's branch. The best one wins only if it is good enough and
//! clearly better than the next.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::session::SessionRecord;

/// What git says about one commit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommitFacts {
    pub sha: String,
    /// First parent; empty for a root commit.
    pub parent: String,
    pub committed_at: DateTime<Utc>,
    pub subject: String,
    /// Paths relative to the repo root.
    pub files: Vec<String>,
    pub added_lines: Vec<String>,
    /// Lines of the message that look like `Key: value` trailers.
    pub trailers: Vec<String>,
    pub branches: Vec<String>,
    pub is_merge: bool,
}

/// One candidate's score and its parts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinkScore {
    pub sha: String,
    pub total: f64,
    pub file_overlap: f64,
    pub line_overlap: f64,
    pub has_ai_trailer: bool,
    pub same_branch: bool,
}

/// The outcome of linking one session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum LinkDecision {
    /// One commit is the work.
    Single {
        link: LinkScore,
    },
    /// Several back-to-back commits are the work, oldest first.
    Range {
        first: LinkScore,
        last: LinkScore,
    },
    /// Two candidates are too close to call.
    Ambiguous {
        best: LinkScore,
        runner_up: LinkScore,
    },
    NoMatch,
}

pub const WEIGHT_FILES: f64 = 0.45;
pub const WEIGHT_LINES: f64 = 0.35;
pub const WEIGHT_TRAILER: f64 = 0.10;
pub const WEIGHT_BRANCH: f64 = 0.10;
/// Lowest score a commit may have and still be linked.
pub const ACCEPT_AT: f64 = 0.60;
/// How far the best candidate must lead the next one.
pub const MIN_LEAD: f64 = 0.15;
/// Commits touching more files than this are too big to be one task.
pub const MAX_FILES: usize = 40;
/// Most back-to-back commits merged into one task.
pub const MAX_RANGE: usize = 5;
/// How long after the session's last line a commit may still be its work.
pub fn window_after_end() -> Duration {
    Duration::hours(2)
}

/// Trailer prefixes that mark AI-assisted commits (lower-cased).
const AI_TRAILERS: [&str; 3] = [
    "co-authored-by: claude",
    "co-authored-by: codex",
    "co-authored-by: openai codex",
];

/// Whether `commit` falls in the session's time window.
pub fn in_window(session: &SessionRecord, commit: &CommitFacts) -> bool {
    commit.committed_at >= session.started_at
        && commit.committed_at <= session.ended_at + window_after_end()
}

/// Scores one candidate. `repo_roots` are the repo's absolute folders (main + worktrees) that
/// the session's edit paths may start with.
pub fn score(session: &SessionRecord, repo_roots: &[String], commit: &CommitFacts) -> LinkScore {
    let edited = session.edited_paths_in(repo_roots);
    let file_overlap = share(&commit.files, |f| edited.iter().any(|e| e == f));
    let written: Vec<String> = session
        .edits
        .iter()
        .flat_map(|e| e.added_lines.iter().map(|l| normalise(l)))
        .collect();
    let meaningful: Vec<String> = commit
        .added_lines
        .iter()
        .map(|l| normalise(l))
        .filter(|l| l.len() > 3)
        .collect();
    // cargo fmt may wrap one written line over several committed ones: a long enough
    // committed line also counts when, spaces removed, it appears in what the session wrote.
    let written_compact: String = written.iter().map(String::as_str).map(compact).collect();
    let line_overlap = share(&meaningful, |l| {
        let c = compact(l);
        written.iter().any(|w| w == l)
            || (c.len() >= MIN_WRAPPED_LEN && written_compact.contains(c.as_str()))
    });
    let has_ai_trailer = commit
        .trailers
        .iter()
        .any(|t| AI_TRAILERS.iter().any(|p| t.to_lowercase().starts_with(p)));
    let same_branch = session
        .git_branch
        .iter()
        .chain(&session.git_branches)
        .any(|b| commit.branches.iter().any(|c| c == b));
    let total = WEIGHT_FILES * file_overlap
        + WEIGHT_LINES * line_overlap
        + WEIGHT_TRAILER * f64::from(u8::from(has_ai_trailer))
        + WEIGHT_BRANCH * f64::from(u8::from(same_branch));
    LinkScore {
        sha: commit.sha.clone(),
        total,
        file_overlap,
        line_overlap,
        has_ai_trailer,
        same_branch,
    }
}

fn share<T>(items: &[T], hit: impl Fn(&T) -> bool) -> f64 {
    if items.is_empty() {
        return 0.0;
    }
    items.iter().filter(|i| hit(i)).count() as f64 / items.len() as f64
}

fn normalise(line: &str) -> String {
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Shortest committed line (spaces removed) that may be matched inside a wrapped one;
/// shorter lines such as `Ok(())` are too common to prove anything.
const MIN_WRAPPED_LEN: usize = 10;

fn compact(line: &str) -> String {
    line.split_whitespace().collect()
}

/// Whether a commit can be a task at all.
pub fn is_eligible(commit: &CommitFacts) -> bool {
    !commit.is_merge && !commit.files.is_empty() && commit.files.len() <= MAX_FILES
}

/// Picks the link from scores given oldest commit first.
pub fn decide(scored: &[LinkScore]) -> LinkDecision {
    let accepted: Vec<usize> = (0..scored.len())
        .filter(|&i| scored[i].total >= ACCEPT_AT)
        .collect();
    if let Some(run) = consecutive_run(&accepted)
        && run.len() >= 2
        && run.len() <= MAX_RANGE
        && run.len() == accepted.len()
    {
        return LinkDecision::Range {
            first: scored[run[0]].clone(),
            last: scored[run[run.len() - 1]].clone(),
        };
    }
    let mut ranked: Vec<&LinkScore> = scored.iter().collect();
    ranked.sort_by(|a, b| b.total.total_cmp(&a.total));
    match ranked.as_slice() {
        [] => LinkDecision::NoMatch,
        [best, ..] if best.total < ACCEPT_AT => LinkDecision::NoMatch,
        [best, next, ..] if next.total >= ACCEPT_AT && best.total - next.total < MIN_LEAD => {
            LinkDecision::Ambiguous {
                best: (*best).clone(),
                runner_up: (*next).clone(),
            }
        }
        [best, ..] => LinkDecision::Single {
            link: (*best).clone(),
        },
    }
}

/// The commits that are each a task of their own, given scores oldest commit first: every
/// accepted commit, when several are and they are not one short unbroken run. That is a long
/// session holding several pieces of work, which [`decide`] would call ambiguous or narrow to
/// one. `None` when [`decide`] applies.
pub fn separate_tasks(scored: &[LinkScore]) -> Option<Vec<usize>> {
    let accepted: Vec<usize> = (0..scored.len())
        .filter(|&i| scored[i].total >= ACCEPT_AT)
        .collect();
    let one_run = consecutive_run(&accepted).is_some_and(|run| run.len() <= MAX_RANGE);
    (accepted.len() >= 2 && !one_run).then_some(accepted)
}

/// `indices` if they are one unbroken run (e.g. 3,4,5), else `None`.
fn consecutive_run(indices: &[usize]) -> Option<&[usize]> {
    let unbroken = indices.windows(2).all(|w| w[1] == w[0] + 1);
    (unbroken && !indices.is_empty()).then_some(indices)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::SessionSource;
    use crate::session::FileEdit;

    fn at(min: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_700_000_000 + min * 60, 0).expect("valid time")
    }

    fn session() -> SessionRecord {
        SessionRecord {
            session_id: "s".into(),
            source: SessionSource::ClaudeCode,
            cwd: "/r".into(),
            git_branch: Some("fix/x".into()),
            git_branches: vec!["fix/x".into()],
            started_at: at(0),
            ended_at: at(30),
            user_messages: vec![],
            edits: vec![FileEdit {
                at: at(5),
                path: "/r/src/a.rs".into(),
                added_lines: vec!["let retry = 3;".into(), "fn go() {}".into()],
            }],
            usage: vec![],
        }
    }

    fn commit(sha: &str, files: &[&str], lines: &[&str]) -> CommitFacts {
        CommitFacts {
            sha: sha.into(),
            parent: "p".into(),
            committed_at: at(20),
            subject: "s".into(),
            files: files.iter().map(|s| s.to_string()).collect(),
            added_lines: lines.iter().map(|s| s.to_string()).collect(),
            trailers: vec!["Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>".into()],
            branches: vec!["fix/x".into()],
            is_merge: false,
        }
    }

    #[test]
    fn the_commit_with_the_session_s_code_scores_high() {
        let good = score(
            &session(),
            &["/r".into()],
            &commit("a", &["src/a.rs"], &["let  retry = 3;", "fn go() {}"]),
        );
        assert!((good.total - 1.0).abs() < 1e-9, "{good:?}");
        let other = score(
            &session(),
            &["/r".into()],
            &commit("b", &["src/z.rs"], &["unrelated();"]),
        );
        assert!(other.total < ACCEPT_AT);
        assert!(matches!(decide(&[other, good]), LinkDecision::Single { link } if link.sha == "a"));
    }

    #[test]
    fn two_close_candidates_are_ambiguous() {
        let a = LinkScore {
            sha: "a".into(),
            total: 0.8,
            file_overlap: 1.0,
            line_overlap: 0.5,
            has_ai_trailer: true,
            same_branch: true,
        };
        let mut b = a.clone();
        b.sha = "b".into();
        b.total = 0.7;
        let mut low = a.clone();
        low.sha = "c".into();
        low.total = 0.1;
        assert!(matches!(
            decide(&[a.clone(), low, b.clone()]),
            LinkDecision::Ambiguous { .. }
        ));
    }

    #[test]
    fn back_to_back_matches_become_a_range() {
        let mk = |sha: &str, total| LinkScore {
            sha: sha.into(),
            total,
            file_overlap: 1.0,
            line_overlap: 1.0,
            has_ai_trailer: true,
            same_branch: true,
        };
        let d = decide(&[mk("a", 0.2), mk("b", 0.9), mk("c", 0.8)]);
        assert!(
            matches!(d, LinkDecision::Range { first, last } if first.sha == "b" && last.sha == "c")
        );
    }

    #[test]
    fn nothing_good_enough_is_no_match() {
        assert_eq!(decide(&[]), LinkDecision::NoMatch);
    }

    #[test]
    fn window_includes_two_hours_after_end() {
        let mut c = commit("a", &["x"], &[]);
        c.committed_at = at(30 + 119);
        assert!(in_window(&session(), &c));
        c.committed_at = at(30 + 121);
        assert!(!in_window(&session(), &c));
    }

    // Priya's example: her real commit passes the 0.60 mark; a teammate's typo fix
    // to the same file fails it. Only one commit qualifies, so the session should link.
    // Today's code returns Ambiguous instead and the session is thrown away.
    #[test]
    fn a_failing_rival_does_not_make_a_link_ambiguous() {
        let roots = ["/r".to_string()];
        // The session's real work, committed with Cargo.lock, no AI trailer.
        let mut real = commit(
            "real",
            &["src/a.rs", "Cargo.lock"],
            &["let retry = 3;", "fn go() {}"],
        );
        real.trailers.clear();
        // A teammate's typo fix to the same file: none of the session's code.
        let mut typo = commit("typo", &["src/a.rs"], &["// fix a typo in a comment"]);
        typo.trailers.clear();

        let real_score = score(&session(), &roots, &real); // 0.225 + 0.35 + 0 + 0.10 = 0.675
        let typo_score = score(&session(), &roots, &typo); // 0.45 + 0 + 0 + 0.10 = 0.55
        assert!(real_score.total >= ACCEPT_AT, "{real_score:?}");
        assert!(typo_score.total < ACCEPT_AT, "{typo_score:?}");

        let decision = decide(&[real_score, typo_score]);
        assert!(
            matches!(&decision, LinkDecision::Single { link } if link.sha == "real"),
            "only one commit passed, yet the decision was {decision:?}"
        );
    }
    // ===================== PART 1: THE TEST =====================
    // Paste inside `mod tests { ... }` at the end of evals/src/link.rs,
    // just before the file's last closing `}`.

    // The session wrote one long line; cargo fmt wrapped it over five lines
    // before the commit. It is the session's own code, so it should still link.
    #[test]
    fn code_reformatted_by_cargo_fmt_still_matches() {
        let mut s = session();
        s.edits[0].added_lines =
            vec!["let result = compute(first_argument, second_argument, third_argument);".into()];
        let mut c = commit(
            "fmt",
            &["src/a.rs"],
            &[
                "let result = compute(",
                "    first_argument,",
                "    second_argument,",
                "    third_argument,",
                ");",
            ],
        );
        c.trailers.clear();
        let scored = score(&s, &["/r".to_string()], &c);
        assert!(
            scored.total >= ACCEPT_AT,
            "the session's own code, reformatted, scored {scored:?}"
        );
    }
}
