//! Recovering a step's reply that was cut while the agent's task was still open.
//!
//! A durable agent keeps its task in a shared task store, so when the pod answering a step dies,
//! a replacement pod finishes the task. The step asks the agent for it with A2A `GetTask` until
//! it settles (`nasiko_hitl::task_recovery`, shared with direct chat) and takes the settled task
//! as the step's reply, instead of failing a step whose work was done. The step's flow stays
//! `running` meanwhile, so the resumed agent's MCP and model calls are still accepted.
//!
//! Recovery is opt-in per agent ([`can_resume`]) and asked only once a reply was actually cut
//! mid-task, so a healthy step or an agent that did not opt in never queries anything more.

use nasiko_hitl::task_recovery::{AgentHop, Unreachable, await_task, budget_spent, can_resume};
use sqlx::PgPool;
use tokio::time::Instant;
use uuid::Uuid;

use super::executor::{AgentCallError, AgentCallOutcome, read_reply, step_endpoint};
use super::types::MafStep;
use crate::target::AgentTargetResolver;

/// A streamed reply that stopped while its task was still open: the agent's pod may have died
/// mid-task.
#[derive(Debug, PartialEq)]
pub(super) struct CutReply {
    /// The agent's task the reply was about.
    pub task_id: String,
    /// Where the call was answered, relative to the agent's address (`/jsonrpc`, `/`, or empty
    /// for an address that already is the A2A mount), so the task is asked for where the message
    /// went even when the agent comes back at a new address.
    pub path: String,
    /// How the stream stopped.
    pub stopped: StreamStop,
    /// The reply text that arrived before the stream stopped.
    pub collected: String,
}

/// How a streamed reply stopped before an event ended the call.
#[derive(Debug, PartialEq)]
pub(super) enum StreamStop {
    /// The agent closed the stream.
    Closed,
    /// The stream broke off with this error.
    Broken(String),
    /// A read timed out after the call had run this long. That is the call's budget running out
    /// only once the step's deadline has passed: a killed pod vanishes without closing its
    /// connection, and the client learns of it when its TCP keepalive probes go unanswered, which
    /// also surfaces as a timeout, long before the deadline.
    TimedOut(std::time::Duration),
}

impl CutReply {
    /// The call as it was received, which is what it comes to when nothing is recovered.
    pub fn into_received(self) -> Result<AgentCallOutcome, AgentCallError> {
        stream_as_received(self.stopped, self.collected)
    }

    /// The call as received after a recovery that settled nothing. A timeout before the step's
    /// deadline (`budget_spent` false) was a lost connection, not the step running out of time.
    fn into_unrecovered(self, budget_spent: bool) -> Result<AgentCallOutcome, AgentCallError> {
        match self.stopped {
            StreamStop::TimedOut(after) if !budget_spent => Err(AgentCallError::Failed(format!(
                "lost the connection to the agent after {}s and could not recover its task",
                after.as_secs()
            ))),
            _ => self.into_received(),
        }
    }
}

/// What a stream that stopped before its end comes to when nothing is recovered: complete with
/// the `collected` text when the agent closed it, failed when it broke off, timed out when a read
/// timed out.
pub(super) fn stream_as_received(
    stopped: StreamStop,
    collected: String,
) -> Result<AgentCallOutcome, AgentCallError> {
    match stopped {
        StreamStop::Closed => Ok(AgentCallOutcome::Completed(collected)),
        StreamStop::Broken(reason) => Err(AgentCallError::Failed(reason)),
        StreamStop::TimedOut(after) => Err(AgentCallError::TimedOut(after)),
    }
}

/// Who a step's cut reply is recovered from, and until when.
pub(super) struct CutRecovery<'a> {
    pub client: &'a reqwest::Client,
    pub db: &'a PgPool,
    pub targets: &'a dyn AgentTargetResolver,
    pub step: &'a MafStep,
    pub user_id: Uuid,
    pub execution_id: Uuid,
    /// The step's flow, which stays `running` until the recovered reply is in.
    pub flow_id: &'a str,
    pub traceparent: &'a str,
    /// The end of the step's flow window: past it the resumed agent's calls are refused anyway.
    pub deadline: Instant,
}

impl CutRecovery<'_> {
    /// `reply` itself, unless it was cut mid-task by an agent that can resume: then the task as
    /// the agent settled it, or the reply as received when it does not settle in time.
    pub async fn settle(
        &self,
        reply: Result<AgentCallOutcome, AgentCallError>,
    ) -> Result<AgentCallOutcome, AgentCallError> {
        let Err(AgentCallError::Cut(cut)) = reply else {
            return reply;
        };
        // Whatever the cut's error type: only the step's own deadline says its time is up.
        if budget_spent(self.deadline) {
            return cut.into_received();
        }
        // Last, so only a reply that ended mid-task in time ever queries.
        if !can_resume(self.db, self.step.agent_id).await {
            return cut.into_received();
        }
        tracing::info!(
            execution_id = %self.execution_id,
            step_index = self.step.step_index,
            agent_id = %self.step.agent_id,
            agent_task_id = %cut.task_id,
            stopped = ?cut.stopped,
            "maf step: agent reply ended mid-task; recovering the task with GetTask"
        );
        let next_hop = || self.hop(&cut.path);
        match await_task(self.client, next_hop, &cut.task_id, self.deadline).await {
            Some(task) => read_reply(serde_json::json!({ "result": task }), &cut.task_id),
            None => cut.into_unrecovered(budget_spent(self.deadline)),
        }
    }

    /// Where the agent is now: resolved afresh for every poll, since a replacement pod need not
    /// listen where the cut one did.
    async fn hop(&self, path: &str) -> Result<AgentHop, Unreachable> {
        let target = step_endpoint(
            self.targets,
            self.step,
            self.user_id,
            self.flow_id,
            self.execution_id,
        )
        .await
        .map_err(|failure| Unreachable::from(&failure))?;
        Ok(AgentHop {
            url: format!("{}{path}", target.url.trim_end_matches('/')),
            headers: target.headers,
            traceparent: self.traceparent.to_owned(),
        })
    }
}

/// `url`'s part past `base` (the address the call was sent to): the A2A path it was answered at.
/// Empty when `url` is not under `base`, so the task is then asked for at the address itself.
pub(super) fn path_past(base: &str, url: &reqwest::Url) -> String {
    url.as_str()
        .strip_prefix(base.trim_end_matches('/'))
        .unwrap_or_default()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn url(s: &str) -> reqwest::Url {
        reqwest::Url::parse(s).unwrap()
    }

    #[test]
    fn the_path_a_call_was_answered_at_is_kept_relative_to_the_address() {
        assert_eq!(
            path_past("http://a:8000", &url("http://a:8000/jsonrpc")),
            "/jsonrpc"
        );
        assert_eq!(path_past("http://a:8000/", &url("http://a:8000/")), "/");
        assert_eq!(
            path_past(
                "http://a:8000/a2a/jsonrpc",
                &url("http://a:8000/a2a/jsonrpc")
            ),
            ""
        );
        assert_eq!(path_past("http://a:8000", &url("http://b:9000/x")), "");
    }

    #[test]
    fn a_cut_reply_with_nothing_recovered_is_the_call_as_received() {
        assert_eq!(
            cut(StreamStop::Broken("error decoding response body".into())).into_received(),
            Err(AgentCallError::Failed(
                "error decoding response body".into()
            ))
        );
        assert_eq!(
            cut(StreamStop::Closed).into_received(),
            Ok(AgentCallOutcome::Completed("partial".into()))
        );
        assert_eq!(
            cut(StreamStop::TimedOut(Duration::from_secs(600))).into_received(),
            Err(AgentCallError::TimedOut(Duration::from_secs(600)))
        );
    }

    fn cut(stopped: StreamStop) -> CutReply {
        CutReply {
            task_id: "t".into(),
            path: String::new(),
            stopped,
            collected: "partial".into(),
        }
    }

    #[test]
    fn a_timeout_that_was_not_recovered_is_a_timeout_only_once_the_deadline_has_passed() {
        let timed_out = || cut(StreamStop::TimedOut(Duration::from_secs(45)));
        assert_eq!(
            timed_out().into_unrecovered(true),
            Err(AgentCallError::TimedOut(Duration::from_secs(45)))
        );
        assert!(matches!(
            timed_out().into_unrecovered(false),
            Err(AgentCallError::Failed(reason)) if reason.starts_with("lost the connection")
        ));
    }
}
