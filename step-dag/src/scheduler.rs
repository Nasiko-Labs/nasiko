//! Parallel step driver for multi-step agent runs.
//!
//! Generic over the step runner so the scheduling logic is tested with fake
//! runners (no DB, no HTTP). Uses `FuturesUnordered`, so step futures may
//! borrow from the caller — no `'static` bound, no spawned tasks.

use std::future::Future;

use futures::stream::{FuturesUnordered, StreamExt};

use crate::dag::StepDag;

/// How one step ended, as reported by the runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepEnd<S> {
    /// Step succeeded; dependants may start.
    Done,
    /// Run must stop (failure, human pause, ...). Carries the reason.
    Stop(S),
}

/// Result of driving a whole DAG.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriveOutcome<S> {
    /// Every step is done.
    Completed,
    /// A step stopped the run. In-flight steps were allowed to finish (agent
    /// calls are not idempotent, so they are not cancelled mid-call); no new
    /// steps were started after the stop.
    Stopped { step: usize, reason: S },
}

/// Runs every not-yet-done step of `dag`, at most `max_parallel` at a time,
/// starting each as soon as all its dependencies are done. `done[i] == true`
/// marks a step carried over from an earlier attempt; it is never run.
///
/// Launch order is deterministic (lowest ready position first). With
/// `max_parallel == 1` this is exactly the old linear loop.
pub async fn drive<S, F, Fut>(
    dag: &StepDag,
    mut done: Vec<bool>,
    max_parallel: usize,
    mut run_step: F,
) -> DriveOutcome<S>
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = (usize, StepEnd<S>)>,
{
    assert_eq!(done.len(), dag.len(), "done flags must match step count");
    let mut running = vec![false; dag.len()];
    let mut in_flight = FuturesUnordered::new();
    let mut stop: Option<(usize, S)> = None;

    loop {
        if stop.is_none() {
            for i in dag.ready(&done, &running, max_parallel) {
                running[i] = true;
                in_flight.push(run_step(i));
            }
        }
        let Some((i, end)) = in_flight.next().await else {
            break;
        };
        running[i] = false;
        match end {
            StepEnd::Done => done[i] = true,
            StepEnd::Stop(reason) => {
                // Keep the first stop; later ones are side effects of draining.
                if stop.is_none() {
                    stop = Some((i, reason));
                }
            }
        }
    }

    match stop {
        Some((step, reason)) => DriveOutcome::Stopped { step, reason },
        None => {
            debug_assert!(done.iter().all(|d| *d), "drive ended with unfinished steps");
            DriveOutcome::Completed
        }
    }
}

/// Default fan-out cap; matches FlowGuard's `NASIKO_FLOW_MAX_FAN_OUT` default
/// (`nasiko_flow::FlowConfig`, `nasiko_config`).
pub const DEFAULT_MAX_PARALLEL: usize = 20;

/// Fan-out cap for one run: `NASIKO_FLOW_MAX_FAN_OUT`, defaulting to [`DEFAULT_MAX_PARALLEL`], never 0.
pub fn max_parallel_from_env() -> usize {
    parse_max_parallel(std::env::var("NASIKO_FLOW_MAX_FAN_OUT").ok().as_deref())
}

fn parse_max_parallel(raw: Option<&str>) -> usize {
    raw.and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_MAX_PARALLEL)
}

/// Selects the results a step may see: only its declared dependencies.
/// Linear workflows (no `depends_on`) get every earlier step, as before.
pub fn scoped<'a, T>(dag: &StepDag, step: usize, results: &'a [T]) -> Vec<&'a T> {
    dag.deps_of(step).iter().map(|&d| &results[d]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::time::Instant;

    fn fan_out(n: usize) -> StepDag {
        // 0 -> 1..=n -> n+1
        let mut deps = vec![vec![]];
        deps.extend((0..n).map(|_| vec![0]));
        deps.push((1..=n).collect());
        StepDag::from_deps(deps).unwrap()
    }

    async fn sleep_runner(i: usize, log: Arc<Mutex<Vec<String>>>) -> (usize, StepEnd<String>) {
        log.lock().unwrap().push(format!("start{i}"));
        tokio::time::sleep(Duration::from_millis(100)).await;
        log.lock().unwrap().push(format!("end{i}"));
        (i, StepEnd::Done)
    }

    #[tokio::test(start_paused = true)]
    async fn independent_steps_run_concurrently() {
        let dag = fan_out(4);
        let log = Arc::new(Mutex::new(Vec::new()));
        let t0 = Instant::now();
        let out = drive(&dag, vec![false; 6], 8, |i| sleep_runner(i, log.clone())).await;
        assert_eq!(out, DriveOutcome::Completed);
        // planner + one parallel layer + merge = 3 x 100ms, not 6 x 100ms.
        assert_eq!(t0.elapsed(), Duration::from_millis(300));
    }

    #[tokio::test(start_paused = true)]
    async fn wall_time_tracks_layers_not_step_count() {
        for n in [1, 2, 4, 16, 32] {
            let dag = fan_out(n);
            let t0 = Instant::now();
            let out = drive(&dag, vec![false; n + 2], 64, |i| {
                sleep_runner(i, Default::default())
            })
            .await;
            assert_eq!(out, DriveOutcome::Completed);
            assert_eq!(t0.elapsed(), Duration::from_millis(300), "n={n}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn fan_out_cap_bounds_concurrency() {
        let dag = fan_out(4);
        let t0 = Instant::now();
        drive(&dag, vec![false; 6], 2, |i| {
            sleep_runner(i, Default::default())
        })
        .await;
        // 4 workers, 2 at a time = 2 waves.
        assert_eq!(t0.elapsed(), Duration::from_millis(400));
    }

    #[tokio::test(start_paused = true)]
    async fn cap_of_one_is_the_old_linear_loop() {
        let dag = StepDag::from_deps(vec![vec![], vec![0], vec![0, 1]]).unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        drive(&dag, vec![false; 3], 1, |i| sleep_runner(i, log.clone())).await;
        assert_eq!(
            *log.lock().unwrap(),
            vec!["start0", "end0", "start1", "end1", "start2", "end2"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dependants_wait_for_all_deps() {
        let dag = fan_out(2);
        let log = Arc::new(Mutex::new(Vec::new()));
        drive(&dag, vec![false; 4], 8, |i| sleep_runner(i, log.clone())).await;
        let log = log.lock().unwrap();
        let pos = |s: &str| log.iter().position(|x| x == s).unwrap();
        assert!(pos("start3") > pos("end1"));
        assert!(pos("start3") > pos("end2"));
    }

    #[tokio::test(start_paused = true)]
    async fn resumed_steps_are_skipped() {
        let dag = fan_out(2);
        let log = Arc::new(Mutex::new(Vec::new()));
        drive(&dag, vec![true, true, false, false], 8, |i| {
            sleep_runner(i, log.clone())
        })
        .await;
        let log = log.lock().unwrap();
        assert!(!log.contains(&"start0".to_string()));
        assert!(!log.contains(&"start1".to_string()));
        assert!(log.contains(&"start3".to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn stop_drains_in_flight_and_starts_nothing_new() {
        let dag = fan_out(3);
        let log = Arc::new(Mutex::new(Vec::new()));
        let out = drive(&dag, vec![false; 5], 8, |i| {
            let log = log.clone();
            async move {
                log.lock().unwrap().push(format!("start{i}"));
                // step 1 fails fast; 2 and 3 are slower and must still finish.
                let ms = if i == 1 { 10 } else { 100 };
                tokio::time::sleep(Duration::from_millis(ms)).await;
                log.lock().unwrap().push(format!("end{i}"));
                let end = if i == 1 {
                    StepEnd::Stop("boom".to_string())
                } else {
                    StepEnd::Done
                };
                (i, end)
            }
        })
        .await;
        assert_eq!(
            out,
            DriveOutcome::Stopped {
                step: 1,
                reason: "boom".into()
            }
        );
        let log = log.lock().unwrap();
        assert!(log.contains(&"end2".to_string()));
        assert!(log.contains(&"end3".to_string()));
        assert!(!log.contains(&"start4".to_string()));
    }

    #[tokio::test]
    async fn empty_dag_completes() {
        let dag = StepDag::from_deps(vec![]).unwrap();
        let out: DriveOutcome<()> =
            drive(&dag, vec![], 4, |i| async move { (i, StepEnd::Done) }).await;
        assert_eq!(out, DriveOutcome::Completed);
    }

    #[test]
    fn scoped_picks_only_deps() {
        let dag = StepDag::from_deps(vec![vec![], vec![], vec![1]]).unwrap();
        let results = ["a", "b", "c"];
        assert_eq!(scoped(&dag, 2, &results), vec![&"b"]);
        assert!(scoped(&dag, 1, &results).is_empty());
    }

    #[test]
    fn max_parallel_parsing() {
        assert_eq!(parse_max_parallel(None), DEFAULT_MAX_PARALLEL);
        assert_eq!(parse_max_parallel(Some("4")), 4);
        assert_eq!(parse_max_parallel(Some("0")), DEFAULT_MAX_PARALLEL);
        assert_eq!(parse_max_parallel(Some("x")), DEFAULT_MAX_PARALLEL);
    }
}
