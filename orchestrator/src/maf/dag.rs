//! Step dependency graph for MAF runs — pure logic, no IO.
//!
//! A step may declare `"depends_on": [<step position>, ...]` in its extension
//! fields (`MafStep::ext`). Positions index `MafDefinition::steps`. A step
//! without `depends_on` depends on every earlier step, so existing workflows
//! keep their exact linear behaviour and context.

use super::types::MafStep;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DagError {
    /// `depends_on` is present but not an array of non-negative integers.
    Malformed { step: usize },
    /// A dependency points at itself or a later step (would allow cycles).
    ForwardDependency { step: usize, dep: usize },
}

impl std::fmt::Display for DagError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DagError::Malformed { step } => {
                write!(f, "step {step}: depends_on must be an array of step positions")
            }
            DagError::ForwardDependency { step, dep } => {
                write!(f, "step {step}: depends_on {dep} must name an earlier step")
            }
        }
    }
}

impl std::error::Error for DagError {}

/// Dependencies per step, sorted and deduplicated. Only earlier steps are
/// allowed, which makes the graph acyclic by construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepDag {
    deps: Vec<Vec<usize>>,
}

impl StepDag {
    pub fn from_steps(steps: &[MafStep]) -> Result<Self, DagError> {
        let deps = steps
            .iter()
            .enumerate()
            .map(|(i, s)| parse_deps(i, s.ext.get("depends_on")))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { deps })
    }

    /// Builds a graph directly from dependency lists (tests, callers with
    /// their own source).
    pub fn from_deps(deps: Vec<Vec<usize>>) -> Result<Self, DagError> {
        let mut out = Vec::with_capacity(deps.len());
        for (i, mut d) in deps.into_iter().enumerate() {
            if let Some(&bad) = d.iter().find(|&&x| x >= i) {
                return Err(DagError::ForwardDependency { step: i, dep: bad });
            }
            d.sort_unstable();
            d.dedup();
            out.push(d);
        }
        Ok(Self { deps: out })
    }

    pub fn len(&self) -> usize {
        self.deps.len()
    }

    pub fn is_empty(&self) -> bool {
        self.deps.is_empty()
    }

    /// Steps whose context should be fed to `step`.
    pub fn deps_of(&self, step: usize) -> &[usize] {
        &self.deps[step]
    }

    /// Steps that may start now: not done, not running, all deps done.
    /// Capped at `max_parallel - running.len()` (at least the order is kept:
    /// lowest positions first, so behaviour is deterministic).
    pub fn ready(&self, done: &[bool], running: &[bool], max_parallel: usize) -> Vec<usize> {
        let in_flight = running.iter().filter(|r| **r).count();
        let slots = max_parallel.max(1).saturating_sub(in_flight);
        (0..self.deps.len())
            .filter(|&i| !done[i] && !running[i])
            .filter(|&i| self.deps[i].iter().all(|&d| done[d]))
            .take(slots)
            .collect()
    }

    /// Topological layers: every step in layer k depends only on layers < k.
    /// With unlimited fan-out, wall time ≈ sum over layers of the slowest step.
    pub fn layers(&self) -> Vec<Vec<usize>> {
        let mut depth = vec![0usize; self.deps.len()];
        for i in 0..self.deps.len() {
            depth[i] = self.deps[i].iter().map(|&d| depth[d] + 1).max().unwrap_or(0);
        }
        let n_layers = depth.iter().max().map_or(0, |m| m + 1);
        let mut layers = vec![Vec::new(); n_layers];
        for (i, d) in depth.into_iter().enumerate() {
            layers[d].push(i);
        }
        layers
    }
}

fn parse_deps(i: usize, raw: Option<&serde_json::Value>) -> Result<Vec<usize>, DagError> {
    let Some(raw) = raw else {
        return Ok((0..i).collect());
    };
    let arr = raw.as_array().ok_or(DagError::Malformed { step: i })?;
    let mut deps = Vec::with_capacity(arr.len());
    for v in arr {
        let d = v.as_u64().ok_or(DagError::Malformed { step: i })? as usize;
        if d >= i {
            return Err(DagError::ForwardDependency { step: i, dep: d });
        }
        deps.push(d);
    }
    deps.sort_unstable();
    deps.dedup();
    Ok(deps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use uuid::Uuid;

    fn step(i: i32, depends_on: Option<serde_json::Value>) -> MafStep {
        let mut ext = serde_json::Map::new();
        if let Some(d) = depends_on {
            ext.insert("depends_on".into(), d);
        }
        MafStep {
            step_id: Uuid::nil(),
            step_index: i,
            agent_id: Uuid::nil(),
            agent_name: format!("a{i}"),
            agent_endpoint: String::new(),
            task_description: String::new(),
            ext,
        }
    }

    #[test]
    fn steps_without_depends_on_stay_linear() {
        let dag = StepDag::from_steps(&[step(0, None), step(1, None), step(2, None)]).unwrap();
        assert_eq!(dag.deps_of(2), &[0, 1]);
        assert_eq!(dag.layers(), vec![vec![0], vec![1], vec![2]]);
    }

    #[test]
    fn fan_out_then_merge_has_three_layers() {
        // planner -> 4 workers -> synthesizer
        let steps = vec![
            step(0, None),
            step(1, Some(json!([0]))),
            step(2, Some(json!([0]))),
            step(3, Some(json!([0]))),
            step(4, Some(json!([0]))),
            step(5, Some(json!([1, 2, 3, 4]))),
        ];
        let dag = StepDag::from_steps(&steps).unwrap();
        assert_eq!(dag.layers(), vec![vec![0], vec![1, 2, 3, 4], vec![5]]);
        assert_eq!(dag.deps_of(3), &[0]);
    }

    #[test]
    fn ready_respects_deps_and_fan_out_cap() {
        let dag = StepDag::from_deps(vec![vec![], vec![0], vec![0], vec![0], vec![1, 2, 3]]).unwrap();
        let mut done = vec![false; 5];
        let mut running = vec![false; 5];
        assert_eq!(dag.ready(&done, &running, 8), vec![0]);
        done[0] = true;
        assert_eq!(dag.ready(&done, &running, 2), vec![1, 2]);
        running[1] = true;
        assert_eq!(dag.ready(&done, &running, 2), vec![2]);
        running[2] = true;
        assert!(dag.ready(&done, &running, 2).is_empty());
        done[1] = true;
        done[2] = true;
        running[1] = false;
        running[2] = false;
        assert_eq!(dag.ready(&done, &running, 8), vec![3]);
        done[3] = true;
        assert_eq!(dag.ready(&done, &running, 8), vec![4]);
    }

    #[test]
    fn zero_cap_still_allows_one_step() {
        let dag = StepDag::from_deps(vec![vec![], vec![]]).unwrap();
        assert_eq!(dag.ready(&[false, false], &[false, false], 0), vec![0]);
    }

    #[test]
    fn resumed_steps_count_as_done() {
        let dag = StepDag::from_deps(vec![vec![], vec![], vec![0, 1]]).unwrap();
        assert_eq!(dag.ready(&[true, false, false], &[false; 3], 8), vec![1]);
    }

    #[test]
    fn duplicate_deps_are_collapsed() {
        let dag = StepDag::from_steps(&[step(0, None), step(1, Some(json!([0, 0])))]).unwrap();
        assert_eq!(dag.deps_of(1), &[0]);
    }

    #[test]
    fn forward_or_self_dependency_is_rejected() {
        let err = StepDag::from_steps(&[step(0, Some(json!([0])))]).unwrap_err();
        assert_eq!(err, DagError::ForwardDependency { step: 0, dep: 0 });
        let err = StepDag::from_deps(vec![vec![1], vec![]]).unwrap_err();
        assert_eq!(err, DagError::ForwardDependency { step: 0, dep: 1 });
    }

    #[test]
    fn malformed_depends_on_is_rejected() {
        let err = StepDag::from_steps(&[step(0, None), step(1, Some(json!("0")))]).unwrap_err();
        assert_eq!(err, DagError::Malformed { step: 1 });
        let err = StepDag::from_steps(&[step(0, None), step(1, Some(json!([-1])))]).unwrap_err();
        assert_eq!(err, DagError::Malformed { step: 1 });
    }

    #[test]
    fn empty_depends_on_makes_independent_steps() {
        let steps = vec![step(0, None), step(1, Some(json!([]))), step(2, Some(json!([])))];
        let dag = StepDag::from_steps(&steps).unwrap();
        assert_eq!(dag.layers(), vec![vec![0, 1, 2]]);
    }
}
