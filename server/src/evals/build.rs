//! The build job: a task's image (the repository at its base commit, from GitHub) and the gate
//! that fills `FAIL_TO_PASS` / `PASS_TO_PASS`: the tests run on the old code, on the old code
//! with the new tests, and on the real fix with the new tests, several times to drop flaky
//! tests. Every run is a batch job with no network.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use nasiko_evals::gate::{self, GateRuns, GateVerdict, RunOutcome};
use nasiko_evals::spec::{
    self, EXIT_BUILD, EXIT_MODEL_PATCH, EXIT_OOM, EXIT_TEST_PATCH, EnvSpec, Language,
};
use nasiko_evals::{TaskInstance, TaskStatus, diff, images, testlog};
use nasiko_runtime::{BatchFile, BatchJob, BatchLimits, BatchNetwork, BatchOutcome, BatchRunner};
use serde_json::json;

use super::forge::Forge;
use super::jobs::{Job, JobKind};
use super::steps::{need, next_task_job};
use super::store;
use crate::state::AppState;

/// Disk a gate or grading container may write: building a crate's test binaries takes room,
/// and a correct fix must never fail because the grader ran out of it.
pub const GRADE_DISK_MIB: u64 = 8192;
/// Log tail kept per gate run.
const GATE_LOG_BYTES: usize = 16 * 1024;

pub async fn run(state: &AppState, job: &Job) -> Result<()> {
    let row = store::task(&state.db, need(job.task_id)?)
        .await?
        .context("task gone")?;
    let dataset = store::dataset(&state.db, row.dataset_id)
        .await?
        .context("dataset gone")?;
    let mut task = row.instance.0;
    if task.x_nasiko.status != TaskStatus::Candidate {
        return Ok(());
    }
    let spec = store::spec(&state.db, job.user_id, &row.repo)
        .await?
        .context("the repository has no build settings")?;
    let forge = match Forge::open(state, job.user_id, &row.repo).await? {
        Ok(forge) => forge,
        Err(refusal) => bail!("the repository cannot be read: {}", refusal.code()),
    };
    let Some(scope) = test_scope(&forge, &spec, &task).await? else {
        task.x_nasiko.status = TaskStatus::Rejected;
        task.x_nasiko.reject_reason =
            Some("build: no tests match the task's files, so it has no tests to run".into());
        store::save_task(&state.db, row.id, &task, "done").await?;
        return Ok(());
    };
    task.image = build_image(state, &forge, &spec, &task.base_commit, &scope).await?;
    task.eval_script = spec::eval_script(&spec, &scope);
    task.log_parser = spec.log_parser.swebench_name().to_string();
    task.eval_type = "pass_and_fail".to_string();
    task.x_nasiko.test_scope = scope;

    let runs = dataset.gate_runs.max(1) as u32;
    let label = format!("eval-gate-{}", row.id);
    let mut logs = Vec::new();
    let gate_run = |setup: Setup, n: u32| {
        let (state, spec, label) = (state, &spec, label.clone());
        let mut run_task = task.clone();
        async move {
            run_task.eval_script = spec::gate_eval_script(
                spec,
                matches!(setup, Setup::Pristine),
                &run_task.test_patch,
                &run_task.x_nasiko.test_scope,
                &run_task.eval_script,
            )?;
            let (model, tests) = match setup {
                Setup::Pristine => ("", ""),
                Setup::Before => ("", run_task.test_patch.as_str()),
                Setup::After => (run_task.patch.as_str(), run_task.test_patch.as_str()),
            };
            let name = format!("{label}-{}-{n}", setup.name());
            let outcome = test_run(
                state.batch_runner.as_ref(),
                &run_task,
                spec,
                &name,
                &label,
                model,
                tests,
            )
            .await?;
            Ok::<_, anyhow::Error>((setup, n, outcome))
        }
    };
    let mut judged = |(setup, n, outcome): (Setup, u32, BatchOutcome)| -> Result<RunOutcome> {
        logs.push(json!({
            "run": format!("{}-{n}", setup.name()),
            "exit_code": outcome.exit_code,
            "log": nasiko_runtime::batch::tail(&outcome.logs, GATE_LOG_BYTES),
        }));
        read_gate_run(setup, &outcome, &spec)
    };
    let pristine = judged(gate_run(Setup::Pristine, 1).await?)?;
    let mut before = Vec::new();
    let mut after = Vec::new();
    for n in 1..=runs {
        before.push(judged(gate_run(Setup::Before, n).await?)?);
        after.push(judged(gate_run(Setup::After, n).await?)?);
    }
    let verdict = gate::judge(&GateRuns {
        pristine,
        before,
        after,
    });
    apply_verdict(&mut task, &verdict);
    store::save_gate(
        &state.db,
        row.id,
        &json!({"verdict": verdict, "runs": logs}),
    )
    .await?;
    let next = match task.x_nasiko.status {
        TaskStatus::Reproducible if !dataset.reviewer_config_ids.is_empty() => "screen",
        TaskStatus::Reproducible => "review",
        _ => "done",
    };
    store::save_task(&state.db, row.id, &task, next).await?;
    if next == "screen" {
        next_task_job(state, job, JobKind::TaskScreen).await?;
    }
    Ok(())
}

/// The task's test scope: Cargo package/target scope for Rust (`None` when no package owns
/// the task's files), pytest test scope for Python, or Node.js test file scope.
async fn test_scope(
    forge: &Forge,
    spec: &EnvSpec,
    task: &TaskInstance,
) -> Result<Option<Vec<String>>> {
    match spec.language {
        Language::Rust => rust_test_scope(forge, task).await,
        Language::Python => {
            let scope = spec::python_test_scope(&task.test_patch)?;
            Ok((!scope.is_empty()).then_some(scope))
        }
        Language::Node => Ok(Some(spec::node_test_scope_for(spec, &task.test_patch)?)),
    }
}

async fn rust_test_scope(forge: &Forge, task: &TaskInstance) -> Result<Option<Vec<String>>> {
    let mut files = Vec::new();
    for (text, in_tests) in [(&task.patch, false), (&task.test_patch, true)] {
        for file in diff::parse_unified(text)? {
            if let Some((package, manifest)) = forge
                .cargo_package_of(&task.x_nasiko.gold_commit, file.path())
                .await?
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
    Ok(spec::task_test_scope(&files))
}

/// The task image: the env and task recipes in one Dockerfile, with the repository at
/// `base_commit` next to it. Skipped when an image with the tag exists (tags name contents).
async fn build_image(
    state: &AppState,
    forge: &Forge,
    spec: &EnvSpec,
    base_commit: &str,
    scope: &[String],
) -> Result<String> {
    let tag = images::task_image_tag(spec, base_commit, scope);
    let source = forge.archive(base_commit).await?;
    let context = build_context(&images::combined_dockerfile(spec, scope), &source)?;
    Ok(state.batch_runner.build_image(&context, &tag).await?)
}

/// A build context: a tar holding the `Dockerfile` and `source.tar`.
fn build_context(dockerfile: &str, source: &[u8]) -> Result<Vec<u8>> {
    let mut builder = tar::Builder::new(Vec::new());
    for (name, bytes) in [
        ("Dockerfile", dockerfile.as_bytes()),
        ("source.tar", source),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(bytes.len() as u64);
        header.set_cksum();
        builder.append_data(&mut header, name, bytes)?;
    }
    Ok(builder.into_inner()?)
}

/// One test run of `task`'s image: `model_patch` and `test_patch` applied, built, tested, with
/// no network. Used by the gate and by grading.
pub async fn test_run(
    runner: &dyn BatchRunner,
    task: &TaskInstance,
    spec: &EnvSpec,
    name: &str,
    label: &str,
    model_patch: &str,
    test_patch: &str,
) -> Result<BatchOutcome> {
    let file = |path: &str, text: &str| BatchFile {
        path: path.to_string(),
        contents: text.as_bytes().to_vec(),
    };
    Ok(runner
        .run(BatchJob {
            name: name.to_string(),
            image: task.image.clone(),
            // The grading script reads its patches from `/eval`.
            command: vec![
                "bash".into(),
                "-c".into(),
                "cp /eval/in/model.patch /eval/in/test.patch /eval/ && exec bash /eval/in/run.sh"
                    .into(),
            ],
            env: test_run_env(spec),
            inputs: vec![
                file("model.patch", model_patch),
                file("test.patch", test_patch),
                file("run.sh", &task.eval_script),
            ],
            collect_outputs: false,
            network: BatchNetwork::None,
            limits: test_limits(spec),
            label: label.to_string(),
            before_stop: None,
        })
        .await?)
}

fn test_run_env(spec: &EnvSpec) -> Vec<(String, String)> {
    if spec.language == Language::Rust {
        vec![(
            "CARGO_BUILD_JOBS".into(),
            nasiko_evals::agent::CARGO_JOBS.into(),
        )]
    } else {
        Vec::new()
    }
}

pub fn test_limits(spec: &EnvSpec) -> BatchLimits {
    BatchLimits {
        wall: Duration::from_secs(spec.timeout_secs),
        cpus: 4.0,
        memory_mib: spec.memory_mib.into(),
        pids: 4096,
        disk_mib: GRADE_DISK_MIB,
    }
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

fn read_gate_run(setup: Setup, outcome: &BatchOutcome, spec: &EnvSpec) -> Result<RunOutcome> {
    // New tests that cannot even be applied to the old code cannot exist before the fix:
    // count it like a build failure, and the pristine run decides what passed before.
    if matches!(setup, Setup::Before) && outcome.exit_code == Some(EXIT_TEST_PATCH) {
        return Ok(RunOutcome {
            built: false,
            results: Default::default(),
        });
    }
    if matches!(outcome.exit_code, Some(EXIT_MODEL_PATCH | EXIT_TEST_PATCH)) {
        bail!("the {} patch did not apply in the task image", setup.name());
    }
    Ok(RunOutcome {
        built: outcome.stopped.is_none()
            && !matches!(outcome.exit_code, Some(EXIT_BUILD | EXIT_OOM)),
        results: testlog::parse(spec.log_parser, &outcome.logs),
    })
}

fn apply_verdict(task: &mut TaskInstance, verdict: &GateVerdict) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_build_context_holds_the_recipe_and_the_source() {
        let ctx = build_context("FROM x\n", b"src").unwrap();
        let mut archive = tar::Archive::new(ctx.as_slice());
        let names: Vec<String> = archive
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().display().to_string())
            .collect();
        assert_eq!(names, vec!["Dockerfile", "source.tar"]);
    }

    #[test]
    fn python_collection_failure_maps_exit_build_to_unbuilt() {
        let spec = spec::propose("o/py", &["pyproject.toml".into()], None).expect("python");
        let outcome = BatchOutcome {
            exit_code: Some(EXIT_BUILD),
            stopped: None,
            logs: "ERROR collecting tests/test_app.py\n".into(),
            outputs: Default::default(),
            wall: Duration::from_secs(1),
        };
        let run = read_gate_run(Setup::Before, &outcome, &spec).expect("reads");
        assert!(!run.built);
        let oom = BatchOutcome {
            exit_code: Some(EXIT_OOM),
            stopped: None,
            logs: String::new(),
            outputs: Default::default(),
            wall: Duration::from_secs(1),
        };
        assert!(
            !read_gate_run(Setup::After, &oom, &spec)
                .expect("reads")
                .built
        );
        assert_eq!(
            spec::python_test_scope(
                "diff --git a/tests/test_app.py b/tests/test_app.py\n--- a/tests/test_app.py\n+++ b/tests/test_app.py\n@@ -1 +1 @@\n+pass\n"
            )
            .unwrap(),
            vec!["tests/test_app.py"]
        );
    }

    #[test]
    fn python_pristine_gate_excludes_newly_added_tests() {
        let spec = spec::propose("o/py", &["pyproject.toml".into()], None).expect("python");
        let test_patch = "diff --git a/tests/test_new.py b/tests/test_new.py\nnew file mode 100644\n--- /dev/null\n+++ b/tests/test_new.py\n@@ -0,0 +1 @@\n+def test_n(): pass\n";
        let scope = spec::python_test_scope(test_patch).unwrap();
        let default = spec::eval_script(&spec, &scope);

        let pristine = spec::gate_eval_script(&spec, true, test_patch, &scope, &default).unwrap();
        assert!(pristine.contains("pytest --version"));
        assert!(!pristine.contains("pytest --collect-only -q ."));

        let before = spec::gate_eval_script(&spec, false, test_patch, &scope, &default).unwrap();
        assert!(before.contains("pytest --collect-only -q tests/test_new.py || exit 12"));
    }

    #[test]
    fn node_test_run_omits_cargo_build_jobs_and_parses_tap() {
        let rust = spec::propose("o/rs", &["Cargo.toml".into()], None).expect("rust");
        let py = spec::propose("o/py", &["pyproject.toml".into()], None).expect("python");
        let node = spec::propose_node(
            "o/node",
            &["package.json".into(), "tsconfig.json".into()],
            &spec::NodeProjectMetadata {
                package_json: Some(r#"{"name":"app","scripts":{"test":"node --test"}}"#),
                tsconfig_json: Some(r#"{"compilerOptions":{"strict":true}}"#),
                ..Default::default()
            },
        )
        .expect("node ts");

        assert!(
            test_run_env(&rust)
                .iter()
                .any(|(k, v)| k == "CARGO_BUILD_JOBS" && v == nasiko_evals::agent::CARGO_JOBS)
        );
        assert!(test_run_env(&py).is_empty());
        assert!(test_run_env(&node).is_empty());

        let test_patch = "\
diff --git a/test/existing.test.ts b/test/existing.test.ts
--- a/test/existing.test.ts
+++ b/test/existing.test.ts
@@ -1 +1 @@
+test('old', () => {});
diff --git a/__tests__/new.test.ts b/__tests__/new.test.ts
new file mode 100644
--- /dev/null
+++ b/__tests__/new.test.ts
@@ -0,0 +1 @@
+test('new', () => {});
diff --git a/test/helper.ts b/test/helper.ts
new file mode 100644
--- /dev/null
+++ b/test/helper.ts
@@ -0,0 +1 @@
+export const helper = true;
";
        let scope = spec::node_test_scope_for(&node, test_patch).expect("scope");
        assert_eq!(
            scope,
            vec!["__tests__/new.test.ts", "test/existing.test.ts"]
        );

        let dunder_only_patch = "\
diff --git a/__tests__/sole.ts b/__tests__/sole.ts
new file mode 100644
--- /dev/null
+++ b/__tests__/sole.ts
@@ -0,0 +1 @@
+test('sole', () => {});
";
        assert_eq!(
            spec::node_test_scope_for(&node, dunder_only_patch).expect("dunder sole"),
            vec!["__tests__/sole.ts"]
        );

        let default = spec::eval_script(&node, &scope);
        assert!(default.contains(
            "node --experimental-strip-types --test --test-reporter=tap __tests__/new.test.ts test/existing.test.ts\n"
        ));
        let pristine =
            spec::gate_eval_script(&node, true, test_patch, &scope, &default).expect("pristine");
        assert!(pristine.contains(
            "node --experimental-strip-types --test --test-reporter=tap test/existing.test.ts\n"
        ));
        assert!(!pristine.contains("__tests__/new.test.ts"));

        let tap_outcome = BatchOutcome {
            exit_code: Some(1),
            stopped: None,
            logs:
                "TAP version 13\nok 1 - old works\nnot ok 2 - new fails\nok 3 - todo # SKIP\n1..3\n"
                    .into(),
            outputs: Default::default(),
            wall: Duration::from_secs(1),
        };
        let parsed = read_gate_run(Setup::Before, &tap_outcome, &node).expect("read tap");
        assert!(parsed.built);
        assert_eq!(
            parsed.results.get("old works"),
            Some(&testlog::TestStatus::Passed)
        );
        assert_eq!(
            parsed.results.get("new fails"),
            Some(&testlog::TestStatus::Failed)
        );
        assert_eq!(
            parsed.results.get("todo"),
            Some(&testlog::TestStatus::Ignored)
        );
    }
}
