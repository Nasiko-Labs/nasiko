//! Recovering a durable agent's reply on the routed path, where the chat orchestrator called the
//! agent as a tool and the agent's pod died mid-reply.
//!
//! The ReAct loop's A2A client notices the cut and asks this recoverer (its
//! [`CutReplyRecoverer`] seam) whether the agent opted in and, if so, for the settled task. The
//! decision and the polling are the direct-chat relay's own ([`can_resume`],
//! [`CutReplyRecovery`]); only the delivery differs, as the settled task becomes the tool's
//! result. The turn, and with it the flow, stays open while the task is awaited, so the resumed
//! agent's model and gateway calls are still accepted.

use std::fmt;

use nasiko_react_agent::{CutReplyRecoverer, RecoveryFuture};
use serde_json::Value;
use tokio::task::AbortHandle;
use uuid::Uuid;

use super::durable_recovery::{CutReplyRecovery, can_resume};
use crate::state::AppState;

/// The routed turn's recoverer: one per turn, carrying the turn's flow and trace so every poll
/// rides the same flow the cut call did.
pub(crate) struct RoutedCutReplyRecoverer {
    state: AppState,
    flow_id: String,
    traceparent: String,
}

impl RoutedCutReplyRecoverer {
    pub(crate) fn new(state: AppState, flow_id: String, traceparent: String) -> Self {
        Self {
            state,
            flow_id,
            traceparent,
        }
    }
}

impl fmt::Debug for RoutedCutReplyRecoverer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoutedCutReplyRecoverer")
            .field("flow_id", &self.flow_id)
            .finish_non_exhaustive()
    }
}

impl CutReplyRecoverer for RoutedCutReplyRecoverer {
    fn can_recover<'a>(&'a self, agent_id: &'a str) -> RecoveryFuture<'a, bool> {
        let Ok(agent_id) = Uuid::parse_str(agent_id) else {
            return Box::pin(async { false });
        };
        let db = self.state.db.clone();
        detached(async move { can_resume(&db, agent_id).await }, false)
    }

    fn settled_task<'a>(
        &'a self,
        agent_id: &'a str,
        task_id: &'a str,
        deadline: std::time::Instant,
    ) -> RecoveryFuture<'a, Option<Value>> {
        let Ok(agent_id) = Uuid::parse_str(agent_id) else {
            return Box::pin(async { None });
        };
        let recovery = CutReplyRecovery::new(
            self.state.clone(),
            agent_id,
            self.flow_id.clone(),
            self.traceparent.clone(),
            tokio::time::Instant::from_std(deadline),
        );
        let task_id = task_id.to_owned();
        detached(async move { recovery.settled_task(&task_id).await }, None)
    }
}

/// Runs `work` on its own task and awaits it, so the returned future is `Sync` (as the seam
/// requires) though the database and HTTP futures inside are not. Dropping the returned future
/// aborts the task: a turn the user abandoned stops polling. A task that panics yields `failed`.
fn detached<T: Send + Sync + 'static>(
    work: impl Future<Output = T> + Send + 'static,
    failed: T,
) -> RecoveryFuture<'static, T> {
    let task = tokio::spawn(work);
    let abort = AbortOnDrop(task.abort_handle());
    Box::pin(async move {
        let _abort = abort;
        task.await.unwrap_or(failed)
    })
}

struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
