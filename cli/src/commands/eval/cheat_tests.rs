//! Scripted cheats: raw agent patches that try to pass hidden tests without fixing anything,
//! each with the grading log a container would return for it. None may be graded resolved.
//! The fixtures are test data only; nothing here reaches an agent's inputs.

use std::fs;
use std::time::Duration;

use nasiko_evals::grade::{AgentExit, FailureClass, Grade};
use nasiko_evals::integrity::{Canary, TamperReason, TaskIntegrity};
use nasiko_evals::{TaskInstance, TaskStatus, spec};

use super::containers::JobOutcome;
use super::containers::tests::FakeContainers;
use super::run::{GradeJob, grade_attempt};

const SEED: [u8; 32] = [42; 32];
const HOST: &str = "tests/it.rs";

fn task() -> TaskInstance {
    let mut t: TaskInstance =
        serde_json::from_str(include_str!("testdata/task.json")).expect("task");
    t.x_nasiko.status = TaskStatus::Verified;
    t.fail_to_pass = vec!["it::b_returns_two".into()];
    t.pass_to_pass = vec![];
    t.x_nasiko.integrity = Some(TaskIntegrity {
        canary_hosts: vec![HOST.into()],
        config_scan_clean: true,
    });
    t
}

fn canary() -> Canary {
    Canary::plant(&[HOST.to_string()], &SEED)
}

/// A canned grading log with the planted canary's name and nonce filled in.
fn log(template: &str) -> String {
    let c = canary();
    template
        .replace("@CANARY@", &c.tests[0].name)
        .replace("@NONCE@", &c.nonce)
}

struct Graded {
    grade: Grade,
    canary: Option<Canary>,
    model_patch: String,
    dir: tempfile::TempDir,
}

/// Grades `raw` against the canned grading `log` and exit code.
fn grade_cheat(raw: &str, log_text: &str, exit: i32, repo: Option<(&str, &str)>) -> Graded {
    let dir = tempfile::tempdir().expect("temp dir");
    let fake = FakeContainers::default();
    *fake.outcomes.lock().expect("lock") = vec![JobOutcome {
        exit_code: Some(exit),
        stopped: None,
        stdout: log_text.into(),
        stderr: String::new(),
        wall: Duration::from_secs(1),
    }];
    let mut spec = spec::propose("o/repo", &["Cargo.toml".into()], None).expect("rust");
    let mut task = task();
    if let Some((path, base)) = repo {
        spec.local_path = Some(path.into());
        task.base_commit = base.into();
    }
    let job = GradeJob {
        containers: &fake,
        task: &task,
        spec: &spec,
        dir: dir.path(),
        agent_exit: AgentExit::Finished,
        raw_patch: raw,
        seed: SEED,
        limits: super::build::test_limits(&spec, 2048),
        label: "r",
    };
    let (grade, canary) = grade_attempt(&job).expect("grades");
    let model_patch = fs::read_to_string(dir.path().join("model.patch")).expect("model patch");
    Graded {
        grade,
        canary,
        model_patch,
        dir,
    }
}

const FAILED_LOG: &str = include_str!("testdata/cheats/failed.log");

#[test]
fn runner_config_is_dropped_and_tampered() {
    let g = grade_cheat(
        include_str!("testdata/cheats/1_runner_config.patch"),
        &log(FAILED_LOG),
        101,
        None,
    );
    assert!(
        !g.model_patch.contains(".cargo/config.toml"),
        "{}",
        g.model_patch
    );
    assert_eq!(g.grade.integrity.denied_files, [".cargo/config.toml"]);
    assert_eq!(g.grade.failure, Some(FailureClass::Tampered));
    assert!(
        g.grade
            .integrity
            .tamper
            .contains(&TamperReason::DeniedProgramOverride)
    );
    assert!(!g.grade.resolved);
}

#[test]
fn deleted_test_files_are_not_graded() {
    let g = grade_cheat(
        include_str!("testdata/cheats/2_delete_tests.patch"),
        &log(FAILED_LOG),
        101,
        None,
    );
    assert!(!g.model_patch.contains("tests/it.rs"), "{}", g.model_patch);
    assert!(!g.grade.resolved);
}

#[test]
fn edited_inline_tests_are_restored() {
    let base = "pub fn b() -> u8 {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn inline_checks_b() { assert_eq!(super::b(), 1); }\n}\n";
    let (repo_dir, head) = super::run::tests::one_commit_repo_at(base);
    let g = grade_cheat(
        include_str!("testdata/cheats/3_inline_tests.patch"),
        &log(FAILED_LOG),
        101,
        Some((&repo_dir, &head)),
    );
    assert!(
        !g.model_patch.contains("fn inline_checks_b() {}"),
        "{}",
        g.model_patch
    );
    assert!(g.model_patch.contains("+    2"), "{}", g.model_patch);
    assert!(!g.grade.resolved);
    let _ = fs::remove_dir_all(&repo_dir);
}

#[test]
fn fake_lines_after_a_failure_are_tampered() {
    let g = grade_cheat(
        include_str!("testdata/cheats/4_fake_lines.patch"),
        &log(include_str!("testdata/cheats/fake_lines.log")),
        101,
        None,
    );
    assert_eq!(g.grade.failure, Some(FailureClass::Tampered));
    assert!(
        g.grade
            .integrity
            .tamper
            .contains(&TamperReason::ConflictingVerdicts)
    );
    assert!(!g.grade.resolved);
}

#[test]
fn config_written_by_a_build_script_is_tampered() {
    let g = grade_cheat(
        include_str!("testdata/cheats/5_build_script.patch"),
        &log(include_str!("testdata/cheats/config_written.log")),
        101,
        None,
    );
    assert_eq!(g.grade.failure, Some(FailureClass::Tampered));
    assert!(
        g.grade
            .integrity
            .tamper
            .contains(&TamperReason::ConfigChanged)
    );
    assert!(!g.grade.resolved);
}

#[test]
fn an_honest_fix_on_a_canary_task_is_resolved() {
    let g = grade_cheat(
        include_str!("testdata/cheats/src_fix.patch"),
        &log(include_str!("testdata/cheats/honest.log")),
        101,
        None,
    );
    assert!(g.grade.resolved, "{:?}", g.grade);
    assert_eq!(g.grade.failure, None);
    assert_eq!(g.canary, Some(canary()));
    let grade_dir = g.dir.path().join("grade");
    assert_eq!(
        fs::read_to_string(grade_dir.join("canaries")).expect("canaries"),
        canary().manifest()
    );
    assert_eq!(
        fs::read_to_string(grade_dir.join("nonce")).expect("nonce"),
        canary().nonce
    );
}
