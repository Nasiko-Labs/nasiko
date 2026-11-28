//! `nasiko eval local recommend`: which model to use for a request, learned from every finished
//! local eval run. File reads only: no router call, no network, no Docker.

use anyhow::{Result, bail};
use nasiko_evals::recommend::{self, PastTask, Request, Settings, WorkType};

use super::dataset;
use super::run::{self, attempt_files};
use super::store::Store;

/// What every finished local run learned, for the recommender.
#[derive(Default)]
pub struct History {
    pub past: Vec<PastTask>,
    /// Finished runs that were read.
    pub runs: u32,
    /// Runs that could not be read, as "<run id>: <error>".
    pub skipped_runs: Vec<String>,
}

/// Reads every finished run's records and its frozen dataset's tasks (never the mutable
/// `tasks/` folder). A run that cannot be read is skipped and named in `skipped_runs`.
pub fn load_history(store: &Store) -> Result<History> {
    let found = run::finished_runs(store)?;
    let mut skipped_runs = found.unreadable;
    let (mut tasks, mut records) = (Vec::new(), Vec::new());
    let mut runs = 0;
    for (info, dir) in &found.runs {
        let reference = format!("{}@{}", info.dataset, info.dataset_version);
        let read = dataset::load(store, &reference).and_then(|(_, t)| Ok((t, attempt_files(dir)?)));
        match read {
            Ok((run_tasks, files)) => {
                runs += 1;
                tasks.extend(run_tasks);
                records.extend(files.into_iter().map(|(_, f)| f.record));
            }
            Err(e) => skipped_runs.push(format!("{}: {e:#}", info.run_id)),
        }
    }
    Ok(History {
        past: recommend::history(&tasks, &records),
        runs,
        skipped_runs,
    })
}

/// `nasiko eval local recommend --repo --text [--work-type] [--target] [--human-cost]`.
pub struct RecommendArgs {
    pub repo: String,
    pub text: String,
    pub work_type: Option<WorkType>,
    pub target: Option<f64>,
    pub human_cost: Option<f64>,
}

/// The recommendation for one request as pretty JSON. Skipped runs are warned about on stderr.
pub fn recommend(store: &Store, args: &RecommendArgs) -> Result<String> {
    let history = load_history(store)?;
    for skipped in &history.skipped_runs {
        eprintln!("warning: skipped run {skipped}");
    }
    if history.runs == 0 {
        bail!(
            "no finished runs under {}",
            store.layout().runs_dir().display()
        );
    }
    let request = Request {
        repo: stored_repo(&history.past, &args.repo),
        statement: args.text.clone(),
        work_type: args.work_type,
    };
    let settings = Settings {
        target_success: args.target,
        human_cost_usd: args.human_cost,
        ..Settings::default()
    };
    let recommendation = recommend::recommend(&request, &history.past, &settings)?;
    Ok(serde_json::to_string_pretty(&recommendation)?)
}

/// The stored repository `typed` names, by full name or by its last `/` segment; else `typed`.
fn stored_repo(past: &[PastTask], typed: &str) -> String {
    past.iter()
        .map(|p| p.request.repo.as_str())
        .find(|repo| *repo == typed || repo.rsplit('/').next() == Some(typed))
        .unwrap_or(typed)
        .to_string()
}

/// Builds eval roots for tests: frozen datasets and stored runs.
#[cfg(test)]
pub(crate) mod testkit {
    use chrono::{DateTime, Duration, Utc};
    use nasiko_evals::grade::{AgentExit, FailureClass, Grade, Resolution};
    use nasiko_evals::report::AttemptRecord;
    use nasiko_evals::{TaskInstance, TaskStatus};

    use super::super::dataset;
    use super::super::run::{AttemptFile, RunInfo};
    use super::super::store::Store;

    /// A verified task `day` days into November 2026.
    pub(crate) fn task(id: &str, repo: &str, statement: &str, day: i64) -> TaskInstance {
        let mut t: TaskInstance =
            serde_json::from_str(include_str!("testdata/task.json")).expect("fixture task");
        t.instance_id = id.into();
        t.repo = repo.into();
        t.problem_statement = statement.into();
        t.created_at = DateTime::<Utc>::from_timestamp(1_793_491_200, 0).expect("valid time")
            + Duration::days(day);
        t.x_nasiko.status = TaskStatus::Verified;
        t
    }

    /// Saves `tasks` and freezes every verified task into the next version of `name`.
    pub(crate) fn freeze(store: &Store, name: &str, tasks: &[TaskInstance]) -> u32 {
        for t in tasks {
            store.save_task(t).expect("saves task");
        }
        dataset::freeze(store, name).expect("freezes").version
    }

    /// A first attempt: resolved when `failure` is `None`.
    pub(crate) fn record(
        id: &str,
        model: &str,
        failure: Option<FailureClass>,
        cost: Option<f64>,
    ) -> AttemptRecord {
        let resolved = failure.is_none();
        AttemptRecord {
            instance_id: id.into(),
            model: model.into(),
            attempt: 1,
            difficulty: None,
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

    pub(crate) struct RunSpec<'a> {
        pub id: &'a str,
        pub dataset: &'a str,
        pub version: u32,
        pub control: Option<&'a str>,
        pub finished: bool,
    }

    /// Writes `run.json` and one `attempt.json` per record.
    pub(crate) fn write_run(store: &Store, spec: &RunSpec, records: &[AttemptRecord]) {
        let mut models: Vec<String> = records.iter().map(|r| r.model.clone()).collect();
        models.sort();
        models.dedup();
        let started = DateTime::<Utc>::from_timestamp(1_795_000_000, 0).expect("valid time");
        let info = RunInfo {
            run_id: spec.id.into(),
            dataset: spec.dataset.into(),
            dataset_version: spec.version,
            models,
            control: spec.control.map(str::to_string),
            builders_tested: Vec::new(),
            attempts: 1,
            prompt_version: "p".into(),
            opencode_version: "1.19.5".into(),
            started_at: started,
            finished_at: spec.finished.then_some(started + Duration::hours(1)),
            entries: Vec::new(),
        };
        let dir = store.layout().run_dir(spec.id);
        store
            .save_json(&dir.join("run.json"), &info)
            .expect("saves run");
        for r in records {
            let path = dir
                .join("attempts")
                .join(&r.instance_id)
                .join(&r.model)
                .join(r.attempt.to_string())
                .join("attempt.json");
            let file = AttemptFile {
                tag: format!("{}:{}:{}:{}", spec.id, r.model, r.instance_id, r.attempt),
                agent_tokens: None,
                record: r.clone(),
                canary: None,
            };
            store.save_json(&path, &file).expect("saves attempt");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::{RunSpec, freeze, record, task, write_run};
    use super::*;
    use nasiko_evals::EvalLayout;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Store::new(EvalLayout::new(dir.path()));
        (dir, store)
    }

    fn args(repo: &str) -> RecommendArgs {
        RecommendArgs {
            repo: repo.into(),
            text: "fix the retry loop".into(),
            work_type: None,
            target: None,
            human_cost: None,
        }
    }

    #[test]
    fn recommend_prints_json_for_a_stored_history() {
        let (_dir, store) = store();
        let v = freeze(
            &store,
            "ds",
            &[task("a", "Nasiko-Labs/nasiko", "fix the retry loop", 1)],
        );
        let run = RunSpec {
            id: "r1",
            dataset: "ds",
            version: v,
            control: None,
            finished: true,
        };
        write_run(&store, &run, &[record("a", "m", None, Some(0.1))]);
        let json = recommend(&store, &args("nasiko")).expect("recommends");
        let rec: recommend::Recommendation = serde_json::from_str(&json).expect("parses");
        assert_eq!(rec.features.repo, "Nasiko-Labs/nasiko");
        assert_eq!(rec.history_tasks, 1);
    }

    #[test]
    fn recommend_without_runs_says_so() {
        let (_dir, store) = store();
        let err = recommend(&store, &args("nasiko")).expect_err("no history");
        assert!(
            format!("{err:#}").contains("no finished runs under"),
            "{err:#}"
        );
    }

    #[test]
    fn history_reads_only_finished_runs() {
        let (_dir, store) = store();
        let v1 = freeze(&store, "one", &[task("a", "o/r", "fix a", 1)]);
        let v2 = freeze(&store, "two", &[task("b", "o/r", "fix b", 2)]);
        let finished = RunSpec {
            id: "done",
            dataset: "one",
            version: v1,
            control: None,
            finished: true,
        };
        write_run(&store, &finished, &[record("a", "m", None, Some(0.1))]);
        let unfinished = RunSpec {
            id: "running",
            dataset: "two",
            version: v2,
            control: None,
            finished: false,
        };
        write_run(&store, &unfinished, &[record("b", "m", None, Some(0.1))]);
        let history = load_history(&store).expect("loads");
        assert_eq!(history.runs, 1);
        assert!(history.skipped_runs.is_empty());
        let ids: Vec<&str> = history
            .past
            .iter()
            .map(|p| p.instance_id.as_str())
            .collect();
        assert_eq!(ids, ["a"]);
    }

    #[test]
    fn an_unreadable_run_is_skipped_with_a_warning() {
        let (_dir, store) = store();
        let v1 = freeze(&store, "one", &[task("a", "o/r", "fix a", 1)]);
        let good = RunSpec {
            id: "good",
            dataset: "one",
            version: v1,
            control: None,
            finished: true,
        };
        write_run(&store, &good, &[record("a", "m", None, Some(0.1))]);
        let bad = RunSpec {
            id: "bad",
            dataset: "missing",
            version: 1,
            control: None,
            finished: true,
        };
        write_run(&store, &bad, &[record("a", "m", None, Some(0.1))]);
        let history = load_history(&store).expect("loads");
        assert_eq!(history.runs, 1);
        assert_eq!(history.skipped_runs.len(), 1);
        assert!(
            history.skipped_runs[0].starts_with("bad: "),
            "{:?}",
            history.skipped_runs
        );
        assert_eq!(history.past.len(), 1);
    }
}
