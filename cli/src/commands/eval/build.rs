//! `nasiko eval spec detect` and `nasiko eval build`: Docker images per task, and the sanity
//! check that fills FAIL_TO_PASS / PASS_TO_PASS (`nasiko_evals::gate`).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use nasiko_evals::gate::{self, GateRuns, GateVerdict, RunOutcome};
use nasiko_evals::integrity::{self, Canary, TaskIntegrity};
use nasiko_evals::spec::{self, EXIT_BUILD, EXIT_MODEL_PATCH, EXIT_TEST_PATCH, EnvSpec};
use nasiko_evals::{TaskInstance, TaskStatus, diff, testlog};

use super::containers::{Containers, ImageBuild, JobLimits, JobOutcome, JobSpec, Mount, Network};
use super::git::Repo;
use super::images;
use super::store::Store;

/// `nasiko eval spec detect`: proposes and saves the build/test spec of a repo.
pub fn spec_detect(store: &Store, repo_dir: &Path) -> Result<EnvSpec> {
    let repo = Repo::open(repo_dir)?;
    let slug = repo.slug();
    let root = repo.root_files("HEAD")?;
    let toolchain = ["rust-toolchain.toml", "rust-toolchain"]
        .iter()
        .find_map(|f| repo.file_at("HEAD", f).ok().flatten());
    let mut spec = spec::propose(&repo.full_name(), &root, toolchain.as_deref())
        .context("only Cargo (Rust) repositories are supported so far")?;
    spec.local_path = Some(repo.root().to_string_lossy().into_owned());
    store.save_spec(&slug, &spec)?;
    Ok(spec)
}

/// Inputs of `nasiko eval build`.
pub struct BuildArgs {
    /// Only these task ids; empty = every candidate task.
    pub only: Vec<String>,
    /// How many times `before` and `after` are run, to catch flaky tests.
    pub runs: u32,
}

/// What `build` did per task.
pub struct BuildReport {
    pub instance_id: String,
    pub verdict: std::result::Result<GateVerdict, String>,
}

/// Limits for one gate test run.
pub fn test_limits(spec: &EnvSpec, disk_mib: u32) -> JobLimits {
    JobLimits {
        wall: Duration::from_secs(spec.timeout_secs),
        cpus: 4.0,
        memory_mib: spec.memory_mib,
        pids: 4096,
        disk_mib,
    }
}

pub fn build(
    store: &Store,
    containers: &dyn Containers,
    args: &BuildArgs,
) -> Result<Vec<BuildReport>> {
    let disk_mib = match store.load_config()? {
        Some(c) => c.grade_storage_mib,
        None => serde_json::from_str::<super::store::EvalConfig>("{}")?.grade_storage_mib,
    };
    let tasks: Vec<TaskInstance> = store
        .tasks()?
        .into_iter()
        .filter(|t| {
            if args.only.is_empty() {
                t.x_nasiko.status == TaskStatus::Candidate
            } else {
                args.only.contains(&t.instance_id)
            }
        })
        .collect();
    let mut reports = Vec::new();
    for mut task in tasks {
        let id = task.instance_id.clone();
        eprintln!("building {id}");
        let verdict = build_task(store, containers, &mut task, args.runs.max(1), disk_mib);
        let verdict = match verdict {
            Ok(v) => {
                apply_verdict(&mut task, &v);
                if matches!(v, GateVerdict::Reproducible(_)) {
                    let found = canary_integrity(store, containers, &task, disk_mib);
                    apply_canary(&mut task, found);
                }
                store.save_task(&task)?;
                Ok(v)
            }
            Err(e) => Err(format!("{e:#}")),
        };
        reports.push(BuildReport {
            instance_id: id,
            verdict,
        });
    }
    Ok(reports)
}

fn repo_slug(full_name: &str) -> &str {
    full_name.rsplit('/').next().unwrap_or(full_name)
}

pub(super) fn build_task(
    store: &Store,
    containers: &dyn Containers,
    task: &mut TaskInstance,
    runs: u32,
    disk_mib: u32,
) -> Result<GateVerdict> {
    if diff::touches_build_config(&diff::parse_unified(&task.patch)?) {
        return Ok(GateVerdict::Rejected {
            reason: gate::GateRejection::GoldChangesBuildConfig,
        });
    }
    let slug = repo_slug(&task.repo);
    let spec = store.load_spec(slug)?.with_context(|| {
        format!("no spec for {slug}; run `nasiko eval spec detect --repo <path>`")
    })?;
    let repo_path = spec
        .local_path
        .as_deref()
        .context("the spec has no local_path; re-run `nasiko eval spec detect`")?;
    let repo = Repo::open(Path::new(repo_path))?;
    let scope = test_scope(&repo, task)?;
    let env_tag = images::env_image_tag(&spec);
    if !containers.image_exists(&env_tag)? {
        let dir = scratch_dir(store, &task.instance_id, "env-image")?;
        fs::write(dir.join("Dockerfile"), images::env_dockerfile(&spec))?;
        containers.build(&ImageBuild {
            tag: env_tag.clone(),
            context: dir,
        })?;
    }
    let task_tag = images::task_image_tag(&spec, &task.base_commit, &scope);
    if !containers.image_exists(&task_tag)? {
        let dir = scratch_dir(store, &task.instance_id, "task-image")?;
        repo.archive(&task.base_commit, &dir.join("source.tar"))?;
        fs::write(
            dir.join("Dockerfile"),
            images::task_dockerfile(&env_tag, &spec, &scope),
        )?;
        containers.build(&ImageBuild {
            tag: task_tag.clone(),
            context: dir,
        })?;
    }
    task.image = task_tag.clone();
    task.eval_script = spec::eval_script(&spec, &scope);
    task.log_parser = spec.log_parser.swebench_name().to_string();
    task.eval_type = "pass_and_fail".to_string();
    task.x_nasiko.test_scope = scope;
    let ctx = GateCtx {
        store,
        containers,
        task,
        spec: &spec,
        limits: test_limits(&spec, disk_mib),
    };
    let pristine = ctx.run(Setup::Pristine, 1)?;
    let mut before = Vec::new();
    let mut after = Vec::new();
    for n in 1..=runs {
        before.push(ctx.run(Setup::Before, n)?);
        after.push(ctx.run(Setup::After, n)?);
    }
    Ok(gate::judge(&GateRuns {
        pristine,
        before,
        after,
    }))
}

/// The task's test scope, from the Cargo packages owning the files the fix and its tests change
/// ([`spec::task_test_scope`]).
fn test_scope(repo: &Repo, task: &TaskInstance) -> Result<Vec<String>> {
    let mut files = Vec::new();
    for (text, in_tests) in [(&task.patch, false), (&task.test_patch, true)] {
        for file in diff::parse_unified(text)? {
            if let Some((package, manifest)) =
                repo.cargo_package_of(&task.x_nasiko.gold_commit, file.path())?
            {
                files.push(spec::OwnedFile {
                    path: file.path().to_string(),
                    package,
                    manifest,
                    in_tests,
                });
            }
        }
    }
    spec::task_test_scope(&files)
        .context("no Cargo package owns the task's files, so it has no tests to run")
}

/// The three gate set-ups.
#[derive(Clone, Copy)]
enum Setup {
    /// Old code, old tests.
    Pristine,
    /// Old code + the new tests.
    Before,
    /// The real fix + the new tests.
    After,
}

impl Setup {
    fn name(self) -> &'static str {
        match self {
            Setup::Pristine => "pristine",
            Setup::Before => "before",
            Setup::After => "after",
        }
    }
}

/// What every gate run of one task shares.
struct GateCtx<'a> {
    store: &'a Store,
    containers: &'a dyn Containers,
    task: &'a TaskInstance,
    spec: &'a EnvSpec,
    limits: JobLimits,
}

impl GateCtx<'_> {
    fn run(&self, setup: Setup, n: u32) -> Result<RunOutcome> {
        let GateCtx {
            store, task, spec, ..
        } = *self;
        let dir = store
            .layout()
            .task_dir(&task.instance_id)
            .join("gate")
            .join(format!("{}-{n}", setup.name()));
        fs::create_dir_all(&dir)?;
        let (model, tests) = match setup {
            Setup::Pristine => ("", ""),
            Setup::Before => ("", task.test_patch.as_str()),
            Setup::After => (task.patch.as_str(), task.test_patch.as_str()),
        };
        fs::write(dir.join("model.patch"), model)?;
        fs::write(dir.join("test.patch"), tests)?;
        let (outcome, log) = self.run_job(&dir, &format!("{}-{n}", setup.name()))?;
        // New tests that cannot even be applied to the old code cannot exist before the fix:
        // count it like a build failure, and the pristine run decides what passed before.
        if matches!(setup, Setup::Before) && outcome.exit_code == Some(EXIT_TEST_PATCH) {
            return Ok(RunOutcome {
                built: false,
                results: Default::default(),
            });
        }
        if matches!(outcome.exit_code, Some(EXIT_MODEL_PATCH | EXIT_TEST_PATCH)) {
            bail!(
                "the {} patch did not apply in the task image (see {})",
                setup.name(),
                dir.join("output.log").display()
            );
        }
        let built = outcome.stopped.is_none() && outcome.exit_code != Some(EXIT_BUILD);
        Ok(RunOutcome {
            built,
            results: testlog::parse(spec.log_parser, &log),
        })
    }

    /// Runs the task's grading script on the inputs in `dir` (mounted read-only at `/eval`)
    /// with no network, and saves its log there.
    fn run_job(&self, dir: &Path, name: &str) -> Result<(JobOutcome, String)> {
        let task = self.task;
        fs::write(dir.join("run.sh"), &task.eval_script)?;
        let outcome = self.containers.run_to_end(&JobSpec {
            name: format!("nasiko-eval-gate-{}-{name}", sanitize(&task.instance_id)),
            image: task.image.clone(),
            cmd: vec!["bash".into(), "/eval/run.sh".into()],
            network: Network::None,
            mounts: vec![Mount {
                host: dir.canonicalize()?,
                container: "/eval".into(),
                read_only: true,
            }],
            env: Vec::new(),
            limits: self.limits,
            label: format!("gate-{}", task.instance_id),
            before_stop: None,
        })?;
        let log = format!("{}\n--- stderr ---\n{}", outcome.stdout, outcome.stderr);
        fs::write(dir.join("output.log"), &log)?;
        Ok((outcome, log))
    }

    /// One more run of the real fix with its tests and a canary on every candidate host:
    /// where a planted canary really runs and is reported failed, and whether the config scan
    /// is clean.
    fn run_canary(&self) -> Result<TaskIntegrity> {
        self.run_canary_with(&fresh_seed())
    }

    fn run_canary_with(&self, seed: &[u8; 32]) -> Result<TaskIntegrity> {
        let task = self.task;
        let hosts = integrity::candidate_hosts(&diff::parse_unified(&task.test_patch)?);
        let canary = Canary::plant(&hosts, seed);
        let dir = self
            .store
            .layout()
            .task_dir(&task.instance_id)
            .join("gate")
            .join("canary-1");
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("model.patch"), &task.patch)?;
        fs::write(dir.join("test.patch"), &task.test_patch)?;
        fs::write(dir.join(integrity::CANARY_FILE), canary.manifest())?;
        fs::write(dir.join(integrity::NONCE_FILE), &canary.nonce)?;
        let (outcome, log) = self.run_job(&dir, "canary-1")?;
        let exit = if outcome.stopped.is_some() {
            None
        } else {
            outcome.exit_code
        };
        let parsed = testlog::parse_checked(self.spec.log_parser, &log);
        let must_pass: Vec<String> = task
            .fail_to_pass
            .iter()
            .chain(&task.pass_to_pass)
            .cloned()
            .collect();
        let report = integrity::script_report(&log, &canary.nonce);
        Ok(TaskIntegrity {
            canary_hosts: integrity::verified_hosts(&canary, &parsed, exit, &must_pass),
            config_scan_clean: report.scanned && report.config_changes.is_empty(),
        })
    }
}

/// 32 bytes of fresh randomness drawn on the host (two v4 UUIDs), for canary names.
pub(super) fn fresh_seed() -> [u8; 32] {
    let mut seed = [0u8; 32];
    seed[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    seed[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    seed
}

/// The canary run for a task the gate found reproducible (its lists are already applied).
pub(super) fn canary_integrity(
    store: &Store,
    containers: &dyn Containers,
    task: &TaskInstance,
    disk_mib: u32,
) -> Result<TaskIntegrity> {
    let slug = repo_slug(&task.repo);
    let spec = store
        .load_spec(slug)?
        .with_context(|| format!("no spec for {slug}"))?;
    GateCtx {
        store,
        containers,
        task,
        spec: &spec,
        limits: test_limits(&spec, disk_mib),
    }
    .run_canary()
}

/// Stores what the canary run found. A failed run or one with no host leaves the task
/// reproducible, without canaries, and says so.
pub(super) fn apply_canary(task: &mut TaskInstance, found: Result<TaskIntegrity>) {
    let integrity = match found {
        Ok(found) => found,
        Err(e) => {
            eprintln!(
                "warning: {}: the canary check failed ({e:#}); it will be graded without a canary",
                task.instance_id
            );
            TaskIntegrity::default()
        }
    };
    if integrity.canary_hosts.is_empty() {
        eprintln!(
            "warning: {}: no file could host a canary; it will be graded without one",
            task.instance_id
        );
    }
    task.x_nasiko.integrity = Some(integrity);
}

pub(super) fn apply_verdict(task: &mut TaskInstance, verdict: &GateVerdict) {
    match verdict {
        GateVerdict::Reproducible(lists) => {
            task.fail_to_pass = lists.fail_to_pass.clone();
            task.pass_to_pass = lists.pass_to_pass.clone();
            task.x_nasiko.status = TaskStatus::Reproducible;
            task.x_nasiko.reject_reason = None;
        }
        GateVerdict::Rejected { reason } => {
            task.x_nasiko.status = TaskStatus::Rejected;
            task.x_nasiko.reject_reason = Some(format!("gate: {reason:?}"));
        }
    }
}

/// A fresh build-context folder under the task's folder.
fn scratch_dir(store: &Store, id: &str, name: &str) -> Result<PathBuf> {
    let dir = store.layout().task_dir(id).join("build").join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Container names allow `[a-zA-Z0-9_.-]`.
pub fn sanitize(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "_.-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::eval::containers::tests::FakeContainers;
    use nasiko_evals::EvalLayout;

    fn outcome(code: i32, out: &str) -> JobOutcome {
        JobOutcome {
            exit_code: Some(code),
            stopped: None,
            stdout: out.into(),
            stderr: String::new(),
            wall: Duration::from_secs(1),
        }
    }

    #[test]
    fn gate_runs_pristine_before_and_after_and_reads_results() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Store::new(EvalLayout::new(dir.path()));
        let fake = FakeContainers::default();
        let running = "     Running unittests src/lib.rs (target/debug/deps/c-0a1b)\n";
        *fake.outcomes.lock().expect("lock") = vec![
            outcome(0, &format!("{running}test old ... ok\n")),
            outcome(EXIT_BUILD, "error: could not compile"),
            outcome(0, &format!("{running}test old ... ok\ntest new ... ok\n")),
        ];
        let spec = spec::propose("o/r", &["Cargo.toml".into()], None).expect("rust");
        let task: TaskInstance =
            serde_json::from_str(include_str!("testdata/task.json")).expect("task");
        let limits = test_limits(&spec, 2048);
        let ctx = GateCtx {
            store: &store,
            containers: &fake,
            task: &task,
            spec: &spec,
            limits,
        };
        let run = |s, n| ctx.run(s, n).expect("runs");
        let runs = GateRuns {
            pristine: run(Setup::Pristine, 1),
            before: vec![run(Setup::Before, 1)],
            after: vec![run(Setup::After, 1)],
        };
        let GateVerdict::Reproducible(lists) = gate::judge(&runs) else {
            panic!("reproducible");
        };
        assert_eq!(lists.fail_to_pass, vec!["c::new"]);
        assert_eq!(lists.pass_to_pass, vec!["c::old"]);
        let jobs = fake.jobs.lock().expect("lock");
        assert!(
            jobs.iter()
                .all(|j| j.network == Network::None && j.limits.disk_mib == 2048)
        );
    }

    fn canary_task() -> TaskInstance {
        let mut task: TaskInstance =
            serde_json::from_str(include_str!("testdata/task.json")).expect("task");
        task.fail_to_pass = vec!["it::new".into()];
        task.pass_to_pass = vec![];
        task
    }

    #[test]
    fn gold_that_edits_cargo_config_is_rejected() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Store::new(EvalLayout::new(dir.path()));
        let fake = FakeContainers::default();
        let mut task = canary_task();
        task.patch = "diff --git a/.cargo/config.toml b/.cargo/config.toml\nnew file mode 100644\n--- /dev/null\n+++ b/.cargo/config.toml\n@@ -0,0 +1 @@\n+[build]\n".into();
        let verdict = build_task(&store, &fake, &mut task, 1, 2048).expect("judged");
        assert_eq!(
            verdict,
            GateVerdict::Rejected {
                reason: gate::GateRejection::GoldChangesBuildConfig
            }
        );
        assert!(fake.jobs.lock().expect("lock").is_empty());
        assert!(fake.built.lock().expect("lock").is_empty());
    }

    fn canary_ctx_run(code: i32, log: impl Fn(&Canary) -> String) -> TaskIntegrity {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Store::new(EvalLayout::new(dir.path()));
        let fake = FakeContainers::default();
        let spec = spec::propose("o/r", &["Cargo.toml".into()], None).expect("rust");
        let task = canary_task();
        let seed = [7u8; 32];
        let canary = Canary::plant(&["tests/it.rs".to_string()], &seed);
        *fake.outcomes.lock().expect("lock") = vec![outcome(code, &log(&canary))];
        let ctx = GateCtx {
            store: &store,
            containers: &fake,
            task: &task,
            spec: &spec,
            limits: test_limits(&spec, 2048),
        };
        let found = ctx.run_canary_with(&seed).expect("runs");
        let jobs = fake.jobs.lock().expect("lock");
        let mount = &jobs[0].mounts[0];
        let manifest = fs::read_to_string(mount.host.join("canaries")).expect("canaries");
        assert_eq!(manifest, canary.manifest());
        assert_eq!(
            fs::read_to_string(mount.host.join("nonce")).expect("nonce"),
            canary.nonce
        );
        found
    }

    #[test]
    fn the_gate_records_hosts_whose_canary_failed() {
        let found = canary_ctx_run(101, |c| {
            format!(
                "     Running tests/it.rs (target/debug/deps/it-0a1b)\ntest new ... ok\ntest {} ... FAILED\n\n{} scanned\n",
                c.tests[0].name, c.nonce
            )
        });
        assert_eq!(found.canary_hosts, ["tests/it.rs"]);
        assert!(found.config_scan_clean);
    }

    #[test]
    fn a_canary_that_breaks_the_build_leaves_the_task_reproducible() {
        let found = canary_ctx_run(EXIT_BUILD, |_| "error: could not compile".into());
        assert!(found.canary_hosts.is_empty());
        assert!(!found.config_scan_clean);
        let mut task = canary_task();
        task.x_nasiko.status = TaskStatus::Reproducible;
        apply_canary(&mut task, Ok(found));
        assert_eq!(task.x_nasiko.status, TaskStatus::Reproducible);
        assert_eq!(task.x_nasiko.integrity, Some(TaskIntegrity::default()));
        apply_canary(&mut task, Err(anyhow::anyhow!("docker went away")));
        assert_eq!(task.x_nasiko.status, TaskStatus::Reproducible);
        assert_eq!(task.x_nasiko.integrity, Some(TaskIntegrity::default()));
    }

    #[test]
    fn names_are_safe_for_docker() {
        assert_eq!(sanitize("repo__a1/b c"), "repo__a1-b-c");
    }
}
