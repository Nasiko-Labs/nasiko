//! Tasks for the recommender's tests.

use chrono::{DateTime, Duration, Utc};

use crate::cost::TokenUsage;
use crate::instance::{
    Difficulty, NasikoExtras, OriginalRun, SessionSource, TaskInstance, TaskStatus, TestSource,
};

/// A task in `repo` created `day` days after the epoch, with nothing secret in it.
pub(crate) fn task(id: &str, repo: &str, statement: &str, day: i64) -> TaskInstance {
    TaskInstance {
        instance_id: id.into(),
        repo: repo.into(),
        base_commit: "a".into(),
        environment_setup_commit: "a".into(),
        version: "1".into(),
        created_at: DateTime::<Utc>::from_timestamp(0, 0).expect("epoch is valid")
            + Duration::days(day),
        problem_statement: statement.into(),
        hints_text: String::new(),
        patch: "diff --git a/src/lib.rs b/src/lib.rs".into(),
        test_patch: "diff --git a/tests/t.rs b/tests/t.rs".into(),
        fail_to_pass: vec!["t::a".into()],
        pass_to_pass: vec!["t::b".into()],
        image: String::new(),
        eval_script: String::new(),
        log_parser: "parse_log_cargo".into(),
        eval_type: String::new(),
        difficulty: Some(Difficulty::Under15Min),
        x_nasiko: NasikoExtras {
            status: TaskStatus::Verified,
            source: SessionSource::ClaudeCode,
            source_session_id: "s".into(),
            gold_commit: "b".into(),
            link_score: 0.9,
            test_source: TestSource::Commit,
            orig: OriginalRun {
                model: "opus".into(),
                usage: TokenUsage::default(),
                user_turns: 1,
            },
            mixed_files: vec![],
            reject_reason: None,
            statement_rewritten: true,
            test_scope: vec![],
            integrity: None,
        },
    }
}

pub(crate) const LEAK: &str = "LEAK-7f3a";

/// The same task with the sentinel in every field the recommender must not read.
pub(crate) fn leaky(mut t: TaskInstance) -> TaskInstance {
    t.patch = format!("+// {LEAK}");
    t.test_patch = format!("+// {LEAK}");
    t.fail_to_pass = vec![format!("t::{LEAK}")];
    t.pass_to_pass = vec![format!("t::{LEAK}_p2p")];
    t.hints_text = LEAK.into();
    t.difficulty = Some(Difficulty::Over4H);
    t.x_nasiko.gold_commit = LEAK.into();
    t.x_nasiko.source_session_id = LEAK.into();
    t.x_nasiko.reject_reason = Some(LEAK.into());
    t.x_nasiko.orig.model = LEAK.into();
    t.x_nasiko.test_scope = vec![LEAK.into()];
    t
}

/// One attempt of `model` on task `id`: resolved, or failed with `failure`.
pub(crate) fn attempt(
    id: &str,
    model: &str,
    n: u32,
    failure: Option<crate::grade::FailureClass>,
    cost: Option<f64>,
) -> crate::report::AttemptRecord {
    use crate::grade::{AgentExit, Grade, Resolution};
    let resolved = failure.is_none();
    crate::report::AttemptRecord {
        instance_id: id.into(),
        model: model.into(),
        attempt: n,
        difficulty: Some(Difficulty::Under15Min),
        grade: Grade {
            resolution: if resolved {
                Resolution::Full
            } else {
                Resolution::No
            },
            resolved,
            f2p_passed: u32::from(resolved),
            f2p_total: 1,
            p2p_passed: 0,
            p2p_total: 0,
            failure,
            integrity: Default::default(),
        },
        usage: None,
        cost_usd: cost,
        worst_price: None,
        wall_secs: 1,
        original_cost_usd: None,
        agent_exit: Some(AgentExit::Finished),
        setup: None,
    }
}
