//! `run_dynamic_workflow`: the router's fan-out tool.
//!
//! The router never calls agents itself. Its tool arguments
//! (`[{agent, task, depends_on?}]`) are turned by [`to_workflow`] — pure, no IO — into an
//! ephemeral [`MafDefinition`] whose steps carry `depends_on` positions, and that definition
//! is run by the same MAF parallel driver as a saved workflow ([`run_delegation`]).

use serde::Deserialize;
use uuid::Uuid;

use super::runner::{MafExecutor, MafRunContext};
use super::types::{MafDefinition, MafStep, RunError, StepOutcome};

/// Tool name exposed to the router LLM.
pub const TOOL_NAME: &str = "run_dynamic_workflow";

/// One entry of the tool's argument list.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct DelegateTask {
    /// Agent name, as listed in the router's catalogue.
    pub agent: String,
    pub task: String,
    /// Positions (0-based) of entries whose results this one needs. Absent = independent.
    #[serde(default)]
    pub depends_on: Vec<usize>,
}

/// An agent the caller may delegate to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegateAgent {
    pub id: Uuid,
    pub name: String,
    pub endpoint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DelegateError {
    Empty,
    TooMany { count: usize, max: usize },
    EmptyTask { index: usize },
    UnknownAgent { index: usize, agent: String },
    UnknownDependency { index: usize, dep: usize },
    SelfDependency { index: usize },
    Cycle { steps: Vec<usize> },
}

impl std::fmt::Display for DelegateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "run_dynamic_workflow needs at least one task"),
            Self::TooMany { count, max } => {
                write!(f, "{count} tasks exceed the fan-out limit of {max}")
            }
            Self::EmptyTask { index } => write!(f, "task {index}: task text is empty"),
            Self::UnknownAgent { index, agent } => {
                write!(f, "task {index}: unknown or inaccessible agent '{agent}'")
            }
            Self::UnknownDependency { index, dep } => {
                write!(f, "task {index}: depends_on {dep} is not a task position")
            }
            Self::SelfDependency { index } => write!(f, "task {index}: depends on itself"),
            Self::Cycle { steps } => write!(f, "depends_on forms a cycle among tasks {steps:?}"),
        }
    }
}

impl std::error::Error for DelegateError {}

/// Parses the raw tool-call JSON (`{"tasks": [...]}` or a bare array).
pub fn parse_args(raw: &serde_json::Value) -> Result<Vec<DelegateTask>, String> {
    let list = raw.get("tasks").unwrap_or(raw);
    serde_json::from_value(list.clone())
        .map_err(|e| format!("invalid run_dynamic_workflow args: {e}"))
}

/// JSON schema for the tool's parameters (OpenAI function-calling shape).
pub fn tool_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "function",
        "function": {
            "name": TOOL_NAME,
            "description": "Run several agent tasks, in parallel where independent. \
                            depends_on lists positions of tasks whose results are needed first.",
            "parameters": {
                "type": "object",
                "properties": {
                  // Scored by the delegation policy (confidence bar) like `call_agent_*`;
                  // without it every call is refused.
                  "confidence": {"type": "integer", "minimum": 0, "maximum": 100,
                      "description": "How confident (0-100) you are that this workflow is the right way to answer."},
                  "tasks": {"type": "array", "items": {
                    "type": "object",
                    "properties": {
                        "agent": {"type": "string"},
                        "task": {"type": "string"},
                        "depends_on": {"type": "array", "items": {"type": "integer", "minimum": 0}}
                    },
                    "required": ["agent", "task"]
                }}},
                "required": ["confidence", "tasks"]
            }
        }
    })
}

/// Validates `tasks` and converts them into an ephemeral MAF workflow.
///
/// The LLM may list tasks in any order, so dependencies may point forward; the MAF DAG only
/// accepts backward edges, so tasks are topologically reordered (stable: original order wins
/// among ready tasks) and `depends_on` is remapped to new positions. Returns the definition
/// and, per step, the original task index. `max_tasks` is the FlowGuard fan-out cap.
pub fn to_workflow(
    tasks: &[DelegateTask],
    agents: &[DelegateAgent],
    max_tasks: usize,
) -> Result<(MafDefinition, Vec<usize>), DelegateError> {
    if tasks.is_empty() {
        return Err(DelegateError::Empty);
    }
    if tasks.len() > max_tasks {
        return Err(DelegateError::TooMany {
            count: tasks.len(),
            max: max_tasks,
        });
    }
    let n = tasks.len();
    let mut resolved = Vec::with_capacity(n);
    for (index, t) in tasks.iter().enumerate() {
        if t.task.trim().is_empty() {
            return Err(DelegateError::EmptyTask { index });
        }
        let agent = agents
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(t.agent.trim()))
            .ok_or_else(|| DelegateError::UnknownAgent {
                index,
                agent: t.agent.clone(),
            })?;
        for &dep in &t.depends_on {
            if dep >= n {
                return Err(DelegateError::UnknownDependency { index, dep });
            }
            if dep == index {
                return Err(DelegateError::SelfDependency { index });
            }
        }
        resolved.push(agent);
    }

    let order = topo_order(tasks)?;
    let mut new_pos = vec![0usize; n];
    for (pos, &orig) in order.iter().enumerate() {
        new_pos[orig] = pos;
    }
    let steps = order
        .iter()
        .enumerate()
        .map(|(pos, &orig)| {
            let t = &tasks[orig];
            let agent = resolved[orig];
            let mut deps: Vec<usize> = t.depends_on.iter().map(|&d| new_pos[d]).collect();
            deps.sort_unstable();
            deps.dedup();
            let mut ext = serde_json::Map::new();
            ext.insert("depends_on".into(), serde_json::json!(deps));
            ext.insert("direct".into(), serde_json::json!(true));
            MafStep {
                step_id: Uuid::new_v4(),
                step_index: pos as i32,
                agent_id: agent.id,
                agent_name: agent.name.clone(),
                agent_endpoint: agent.endpoint.clone(),
                task_description: t.task.trim().to_string(),
                ext,
            }
        })
        .collect();
    Ok((
        MafDefinition {
            description: Some("Router delegation (run_dynamic_workflow)".into()),
            steps,
            output_generation: None,
        },
        order,
    ))
}

/// Kahn's algorithm, lowest original index first among ready tasks.
fn topo_order(tasks: &[DelegateTask]) -> Result<Vec<usize>, DelegateError> {
    let n = tasks.len();
    let mut placed = vec![false; n];
    let mut order = Vec::with_capacity(n);
    while order.len() < n {
        let next = (0..n).find(|&i| !placed[i] && tasks[i].depends_on.iter().all(|&d| placed[d]));
        match next {
            Some(i) => {
                placed[i] = true;
                order.push(i);
            }
            None => {
                return Err(DelegateError::Cycle {
                    steps: (0..n).filter(|&i| !placed[i]).collect(),
                });
            }
        }
    }
    Ok(order)
}

/// Runner entry point: validates + converts, then runs the workflow through `executor`
/// (the same parallel DAG driver saved workflows use). `ctx.execution_id` must name a
/// `maf_executions` row the caller created; step progress and the final answer land there
/// and are returned to the router as the `StepOutcome`.
pub async fn run_delegation(
    executor: &dyn MafExecutor,
    ctx: &MafRunContext<'_>,
    tasks: &[DelegateTask],
    agents: &[DelegateAgent],
    content: Option<&str>,
) -> Result<StepOutcome, RunError> {
    let max = ctx.flow_guard.config().max_fan_out as usize;
    let (def, _order) =
        to_workflow(tasks, agents, max).map_err(|e| RunError::from(e.to_string()))?;
    executor.run(ctx, &def, content).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use nasiko_step_dag::StepDag;

    fn agents() -> Vec<DelegateAgent> {
        ["search", "summarise", "translate"]
            .iter()
            .map(|n| DelegateAgent {
                id: Uuid::new_v4(),
                name: n.to_string(),
                endpoint: format!("http://{n}"),
            })
            .collect()
    }

    fn t(agent: &str, deps: &[usize]) -> DelegateTask {
        DelegateTask {
            agent: agent.into(),
            task: format!("do {agent}"),
            depends_on: deps.to_vec(),
        }
    }

    fn dag_of(def: &MafDefinition) -> StepDag {
        StepDag::from_depends_on(def.steps.iter().map(|s| s.ext.get("depends_on"))).unwrap()
    }

    #[test]
    fn independent_tasks_become_one_parallel_layer() {
        let (def, order) =
            to_workflow(&[t("search", &[]), t("translate", &[])], &agents(), 8).unwrap();
        assert_eq!(order, vec![0, 1]);
        assert_eq!(dag_of(&def).layers(), vec![vec![0, 1]]);
        assert_eq!(def.steps[1].agent_name, "translate");
        assert_eq!(def.steps[1].agent_endpoint, "http://translate");
    }

    #[test]
    fn fan_in_keeps_dependencies() {
        let tasks = [
            t("search", &[]),
            t("translate", &[]),
            t("summarise", &[0, 1]),
        ];
        let (def, _) = to_workflow(&tasks, &agents(), 8).unwrap();
        assert_eq!(dag_of(&def).layers(), vec![vec![0, 1], vec![2]]);
    }

    #[test]
    fn forward_dependencies_are_reordered_and_remapped() {
        // task 0 needs task 1 → step order [1, 0], dep remapped to position 0.
        let (def, order) =
            to_workflow(&[t("summarise", &[1]), t("search", &[])], &agents(), 8).unwrap();
        assert_eq!(order, vec![1, 0]);
        assert_eq!(def.steps[0].agent_name, "search");
        assert_eq!(def.steps[1].ext["depends_on"], serde_json::json!([0]));
        assert_eq!(def.steps[1].step_index, 1);
    }

    #[test]
    fn rejects_empty_list() {
        assert_eq!(
            to_workflow(&[], &agents(), 8).unwrap_err(),
            DelegateError::Empty
        );
    }

    #[test]
    fn rejects_over_fan_out_cap() {
        let tasks = vec![t("search", &[]); 3];
        assert_eq!(
            to_workflow(&tasks, &agents(), 2).unwrap_err(),
            DelegateError::TooMany { count: 3, max: 2 }
        );
    }

    #[test]
    fn rejects_unknown_agent_and_dep() {
        assert!(matches!(
            to_workflow(&[t("nope", &[])], &agents(), 8),
            Err(DelegateError::UnknownAgent { index: 0, .. })
        ));
        assert_eq!(
            to_workflow(&[t("search", &[5])], &agents(), 8).unwrap_err(),
            DelegateError::UnknownDependency { index: 0, dep: 5 }
        );
        assert_eq!(
            to_workflow(&[t("search", &[0])], &agents(), 8).unwrap_err(),
            DelegateError::SelfDependency { index: 0 }
        );
    }

    #[test]
    fn rejects_cycles() {
        let tasks = [t("search", &[]), t("summarise", &[2]), t("translate", &[1])];
        assert_eq!(
            to_workflow(&tasks, &agents(), 8).unwrap_err(),
            DelegateError::Cycle { steps: vec![1, 2] }
        );
    }

    #[test]
    fn rejects_blank_task() {
        let mut task = t("search", &[]);
        task.task = "  ".into();
        assert_eq!(
            to_workflow(&[task], &agents(), 8).unwrap_err(),
            DelegateError::EmptyTask { index: 0 }
        );
    }

    #[test]
    fn parses_wrapped_and_bare_args() {
        let bare = serde_json::json!([{"agent": "search", "task": "x"}]);
        let wrapped =
            serde_json::json!({"tasks": [{"agent": "search", "task": "x", "depends_on": []}]});
        assert_eq!(parse_args(&bare).unwrap(), parse_args(&wrapped).unwrap());
        assert!(parse_args(&serde_json::json!({"tasks": 3})).is_err());
        assert_eq!(tool_schema()["function"]["name"], TOOL_NAME);
    }
}
