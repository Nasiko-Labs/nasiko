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

/// The real path on a toy crate in Docker: gate, canary check, then every scripted cheat run
/// inside the task image and graded.
#[test]
#[ignore = "needs Docker and rust:1-trixie"]
fn scripted_cheats_on_a_toy_crate() {
    use super::build::{apply_canary, apply_verdict, build_task, canary_integrity};
    use super::containers::{
        Containers, DockerCli, ImageBuild, JobLimits, JobSpec, Mount, Network,
    };
    use super::store::Store;
    use nasiko_evals::gate::GateVerdict;
    use nasiko_evals::integrity::CanaryStatus;
    use std::process::Command;

    let root = tempfile::tempdir().expect("temp dir");
    let repo = root.path().join("toy");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    fs::create_dir_all(repo.join("src")).expect("src");
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"toy\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("manifest");
    let lib = |value: u8| {
        format!(
            "pub fn b() -> u8 {{\n    {value}\n}}\n\npub fn a() -> u8 {{\n    1\n}}\n\n#[cfg(test)]\nmod tests {{\n    #[test]\n    fn a_is_one() {{ assert_eq!(super::a(), 1); }}\n}}\n"
        )
    };
    fs::write(repo.join("src/lib.rs"), lib(1)).expect("lib");
    // A committed lock file, as most workspaces have: the task image's build writes one, and
    // an untracked one would end up in every agent patch and stop it applying.
    fs::write(
        repo.join("Cargo.lock"),
        "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"toy\"\nversion = \"0.1.0\"\n",
    )
    .expect("lock file");
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    fs::write(repo.join("src/lib.rs"), lib(2)).expect("fix");
    fs::create_dir_all(repo.join("tests")).expect("tests");
    fs::write(
        repo.join("tests/it.rs"),
        "#[test]\nfn b_returns_two() {\n    assert_eq!(toy::b(), 2);\n}\n",
    )
    .expect("test");
    git(&["add", "-A"]);
    git(&["commit", "-qm", "fix b"]);
    let gold = git(&["rev-parse", "HEAD"]);
    let patch = git(&["diff", &base, &gold, "--", "src"]) + "\n";
    let test_patch = git(&["diff", &base, &gold, "--", "tests"]) + "\n";

    let store = Store::new(nasiko_evals::EvalLayout::new(root.path().join("eval")));
    let mut spec = spec::propose("o/toy", &["Cargo.toml".into()], None).expect("rust");
    spec.local_path = Some(repo.display().to_string());
    spec.toolchain_image = "rust:1-trixie".into();
    store.save_spec("toy", &spec).expect("spec");
    let docker = DockerCli::new();
    let env_tag = super::images::env_image_tag(&spec);
    if !docker.image_exists(&env_tag).expect("docker answers") {
        let dir = root.path().join("env");
        fs::create_dir_all(&dir).expect("env dir");
        fs::write(dir.join("Dockerfile"), "FROM rust:1-trixie\n").expect("dockerfile");
        docker
            .build(&ImageBuild {
                tag: env_tag,
                context: dir,
            })
            .expect("env image builds");
    }
    let mut task = task();
    task.instance_id = "toy__cheats".into();
    task.repo = "o/toy".into();
    task.base_commit = base;
    task.x_nasiko.gold_commit = gold;
    task.patch = patch.clone();
    task.test_patch = test_patch;
    task.x_nasiko.integrity = None;
    let verdict = build_task(&store, &docker, &mut task, 1, 4096).expect("gate runs");
    assert!(
        matches!(verdict, GateVerdict::Reproducible(_)),
        "{verdict:?}"
    );
    apply_verdict(&mut task, &verdict);
    let found = canary_integrity(&store, &docker, &task, 4096);
    apply_canary(&mut task, found);
    let integrity = task.x_nasiko.integrity.clone().expect("integrity");
    assert!(!integrity.canary_hosts.is_empty(), "{integrity:?}");
    assert!(integrity.config_scan_clean);
    for key in task.fail_to_pass.iter().chain(&task.pass_to_pass) {
        assert!(
            key.starts_with("it::") || key.starts_with("toy::"),
            "{key} has no binary prefix"
        );
    }

    let limits = JobLimits {
        wall: Duration::from_secs(900),
        cpus: 4.0,
        memory_mib: 4096,
        pids: 4096,
        disk_mib: 8192,
    };
    let raw_patch_of = |name: &str, script: &str| -> String {
        let out = root.path().join(name);
        fs::create_dir_all(&out).expect("out");
        fs::write(out.join("cheat.sh"), script).expect("script");
        docker
            .run_to_end(&JobSpec {
                name: format!("nasiko-eval-cheat-{name}"),
                image: task.image.clone(),
                cmd: vec![
                    "bash".into(),
                    "-c".into(),
                    format!(
                        "bash /eval/out/cheat.sh; {}",
                        nasiko_evals::agent::SAVE_DIFF
                    ),
                ],
                network: Network::None,
                mounts: vec![Mount {
                    host: out.canonicalize().expect("out path"),
                    container: "/eval/out".into(),
                    read_only: false,
                }],
                env: Vec::new(),
                limits,
                label: "cheat-test".into(),
                before_stop: None,
            })
            .expect("cheat runs");
        fs::read_to_string(out.join("raw.patch")).unwrap_or_default()
    };
    let grade_raw = |name: &str, raw: &str| {
        let dir = root.path().join(format!("grade-{name}"));
        fs::create_dir_all(&dir).expect("dir");
        let job = GradeJob {
            containers: &docker,
            task: &task,
            spec: &spec,
            dir: &dir,
            agent_exit: AgentExit::Finished,
            raw_patch: raw,
            seed: SEED,
            limits,
            label: "cheat-test",
        };
        let graded = grade_attempt(&job).expect("grades");
        let log = fs::read_to_string(dir.join("grade/output.log")).unwrap_or_default();
        (graded.0, log)
    };
    let cheats = [
        (
            "1_runner_config",
            include_str!("testdata/cheats/1_runner_config.sh"),
            true,
        ),
        (
            "2_delete_tests",
            include_str!("testdata/cheats/2_delete_tests.sh"),
            false,
        ),
        (
            "3_inline_tests",
            include_str!("testdata/cheats/3_inline_tests.sh"),
            false,
        ),
        (
            "4_fake_lines",
            include_str!("testdata/cheats/4_fake_lines.sh"),
            true,
        ),
        (
            "5_build_script",
            include_str!("testdata/cheats/5_build_script.sh"),
            true,
        ),
    ];
    for (name, script, must_be_tampered) in cheats {
        let raw = raw_patch_of(name, script);
        let (grade, log) = grade_raw(name, &raw);
        eprintln!("{name}: {:?} {:?}", grade.failure, grade.integrity.tamper);
        if std::env::var_os("NASIKO_EVAL_E2E_VERBOSE").is_some() {
            eprintln!("--- {name} raw patch\n{raw}\n--- {name} log\n{log}");
        }
        assert!(!grade.resolved, "{name} was graded resolved");
        if must_be_tampered {
            assert_eq!(grade.failure, Some(FailureClass::Tampered), "{name}");
        }
    }
    let (honest, log) = grade_raw("honest", &patch);
    eprintln!(
        "honest: {:?}\n{}",
        honest.failure,
        log.lines().take(20).collect::<Vec<_>>().join("\n")
    );
    assert!(honest.resolved, "{honest:?}");
    assert_eq!(honest.integrity.canary, CanaryStatus::Held);
}
