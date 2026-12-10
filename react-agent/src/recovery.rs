//! The cut-reply recovery seam.
//!
//! An agent that keeps its tasks durably can finish a turn on a replacement pod after the one
//! serving the call died. When such an agent's streamed reply ends while its task is still open,
//! the A2A client asks a [`CutReplyRecoverer`] for the settled task and hands that to the loop as
//! the call's result, instead of reporting the cut as a network error.
//!
//! The loop only supplies the hook. Deciding which agents may be recovered and polling them is
//! the platform's (it needs the agent's row and its current address), so with no recoverer
//! configured a cut reply fails exactly as it always has.

use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::time::Instant;

/// A boxed future a [`CutReplyRecoverer`] method returns. `Sync` because it is awaited inside an
/// agent tool's call, whose future `rig` requires to be `Sync`; an implementation whose work is
/// not can run it on a spawned task and await the handle.
pub type RecoveryFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + Sync + 'a>>;

/// Shown on the call's progress stream while a cut reply is being recovered.
pub const RECOVERY_NOTICE: &str = "The agent restarted while answering; collecting its reply.";

/// Recovers a called agent's reply that ended while its task was still open.
///
/// Asked only for a reply cut mid-task (a task id was seen and no final state followed), never
/// for a healthy one, so an implementation may afford a lookup per question.
///
/// `Debug` is a supertrait because `OrchestratorConfig` derives `Debug`.
pub trait CutReplyRecoverer: Debug + Send + Sync {
    /// Whether `agent_id`'s cut reply is worth recovering: the agent opted in to finishing a task
    /// after a restart. `false` leaves the cut to fail as it would with no recoverer.
    fn can_recover<'a>(&'a self, agent_id: &'a str) -> RecoveryFuture<'a, bool>;

    /// Waits until the agent's task `task_id` leaves `submitted`/`working` and returns it as the
    /// agent reports it, or `None` when it could not be recovered by `deadline`.
    fn settled_task<'a>(
        &'a self,
        agent_id: &'a str,
        task_id: &'a str,
        deadline: Instant,
    ) -> RecoveryFuture<'a, Option<serde_json::Value>>;
}

/// The recovery available to one streaming call: the recoverer and the agent being called.
#[derive(Clone, Copy)]
pub struct RecoverableCall<'a> {
    pub recoverer: &'a dyn CutReplyRecoverer,
    pub agent_id: &'a str,
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::a2a::{A2aClient, A2aClientError, PauseInfo, SendOutcome};

    const AGENT_ID: &str = "agent-1";
    const TASK_ID: &str = "task-1";

    /// A recoverer that answers as scripted and records what it was asked.
    #[derive(Debug, Default)]
    struct Scripted {
        resumable: bool,
        settled: Option<Value>,
        asked: Mutex<Vec<String>>,
        polled: Mutex<Vec<(String, String)>>,
    }

    impl Scripted {
        fn settling_on(settled: Value) -> Self {
            Self {
                resumable: true,
                settled: Some(settled),
                ..Self::default()
            }
        }

        fn asked(&self) -> usize {
            self.asked.lock().unwrap().len()
        }

        fn polled(&self) -> Vec<(String, String)> {
            self.polled.lock().unwrap().clone()
        }
    }

    impl CutReplyRecoverer for Scripted {
        fn can_recover<'a>(&'a self, agent_id: &'a str) -> RecoveryFuture<'a, bool> {
            self.asked.lock().unwrap().push(agent_id.to_owned());
            Box::pin(async move { self.resumable })
        }

        fn settled_task<'a>(
            &'a self,
            agent_id: &'a str,
            task_id: &'a str,
            _deadline: Instant,
        ) -> RecoveryFuture<'a, Option<Value>> {
            self.polled
                .lock()
                .unwrap()
                .push((agent_id.to_owned(), task_id.to_owned()));
            Box::pin(async move { self.settled.clone() })
        }
    }

    fn working_frame() -> String {
        let event = json!({"jsonrpc": "2.0", "id": "1", "result": {"statusUpdate": {
            "taskId": TASK_ID, "contextId": "ctx", "status": {"state": "TASK_STATE_WORKING"}}}});
        format!("data: {event}\n\n")
    }

    fn completed_frame() -> String {
        let event = json!({"jsonrpc": "2.0", "id": "1", "result": {"task": {
            "id": TASK_ID, "contextId": "ctx", "status": {"state": "TASK_STATE_COMPLETED"},
            "artifacts": [{"parts": [{"text": "healthy answer"}]}]}}});
        format!("data: {event}\n\n")
    }

    fn task(state: &str, message: Value, artifacts: Value) -> Value {
        json!({"id": TASK_ID, "contextId": "ctx-recovered",
               "status": {"state": state, "message": message}, "artifacts": artifacts})
    }

    fn completed_task(text: &str) -> Value {
        task(
            "TASK_STATE_COMPLETED",
            Value::Null,
            json!([{"parts": [{"text": text}]}]),
        )
    }

    /// How the stub agent's reply ends after its frames.
    #[derive(Clone, Copy)]
    enum Ending {
        /// The connection drops mid-body: the client sees a transport error.
        Broken,
        /// The body ends cleanly with no final event.
        Closed,
        /// The connection stays open and silent.
        Hangs,
    }

    /// An agent that streams `frames` and then ends its reply as `ending` says.
    async fn agent(frames: String, ending: Ending) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0_u8; 64 * 1024];
            let _ = socket.read(&mut request).await;
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n";
            let reply = match ending {
                // One complete chunk, then the socket drops before the terminating chunk.
                Ending::Broken => format!(
                    "{head}transfer-encoding: chunked\r\n\r\n{:x}\r\n{frames}\r\n",
                    frames.len()
                ),
                Ending::Closed | Ending::Hangs => {
                    format!("{head}connection: close\r\n\r\n{frames}")
                }
            };
            socket.write_all(reply.as_bytes()).await.unwrap();
            socket.flush().await.unwrap();
            if matches!(ending, Ending::Hangs) {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
        });
        url
    }

    async fn call(url: &str, recoverer: Option<&Scripted>) -> Result<SendOutcome, A2aClientError> {
        let recovery = recoverer.map(|recoverer| RecoverableCall {
            recoverer,
            agent_id: AGENT_ID,
        });
        A2aClient::new()
            .send_message_streaming(url, "hi", Some("ctx"), None, &[], &[], &[], recovery)
            .await
    }

    #[tokio::test]
    async fn a_reply_cut_mid_task_without_a_recoverer_is_a_network_error() {
        let url = agent(working_frame(), Ending::Broken).await;

        let result = call(&url, None).await;

        assert!(
            matches!(result, Err(A2aClientError::Network(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_reply_cut_mid_task_is_answered_with_the_settled_task() {
        let url = agent(working_frame(), Ending::Broken).await;
        let recoverer = Scripted::settling_on(completed_task("the brief"));

        let result = call(&url, Some(&recoverer)).await;

        assert_eq!(result.unwrap(), SendOutcome::Text("the brief".into()));
        assert_eq!(
            recoverer.polled(),
            vec![(AGENT_ID.to_owned(), TASK_ID.to_owned())]
        );
    }

    #[tokio::test]
    async fn a_reply_closed_mid_task_is_recovered_too() {
        let url = agent(working_frame(), Ending::Closed).await;
        let recoverer = Scripted::settling_on(completed_task("the brief"));

        let result = call(&url, Some(&recoverer)).await;

        assert_eq!(result.unwrap(), SendOutcome::Text("the brief".into()));
    }

    #[tokio::test]
    async fn a_recovered_question_is_a_pause_not_an_answer() {
        let url = agent(working_frame(), Ending::Broken).await;
        let question = json!({"parts": [{"text": "Which source?"}]});
        let recoverer =
            Scripted::settling_on(task("TASK_STATE_INPUT_REQUIRED", question, json!([])));

        let result = call(&url, Some(&recoverer)).await;

        assert_eq!(
            result.unwrap(),
            SendOutcome::AwaitingHuman(PauseInfo {
                kind: nasiko_types::a2a::AwaitingHumanKind::InputRequired,
                message: "Which source?".into(),
                task_id: TASK_ID.into(),
                context_id: "ctx-recovered".into(),
                metadata: Value::Null,
            })
        );
    }

    #[tokio::test]
    async fn a_recovered_failure_is_still_a_failure() {
        let url = agent(working_frame(), Ending::Broken).await;
        let reason = json!({"parts": [{"text": "out of budget"}]});
        let recoverer = Scripted::settling_on(task("TASK_STATE_FAILED", reason, json!([])));

        let result = call(&url, Some(&recoverer)).await;

        assert!(
            matches!(&result, Err(A2aClientError::A2aProtocol { message, .. }) if message == "out of budget"),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn an_agent_that_cannot_resume_keeps_the_network_error() {
        let url = agent(working_frame(), Ending::Broken).await;
        let recoverer = Scripted::default();

        let result = call(&url, Some(&recoverer)).await;

        assert!(
            matches!(result, Err(A2aClientError::Network(_))),
            "{result:?}"
        );
        assert_eq!(recoverer.asked(), 1);
        assert!(recoverer.polled().is_empty());
    }

    #[tokio::test]
    async fn a_task_that_never_settles_keeps_the_network_error() {
        let url = agent(working_frame(), Ending::Broken).await;
        let recoverer = Scripted {
            resumable: true,
            ..Scripted::default()
        };

        let result = call(&url, Some(&recoverer)).await;

        assert!(
            matches!(result, Err(A2aClientError::Network(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_task_that_settles_still_working_keeps_the_network_error() {
        let url = agent(working_frame(), Ending::Broken).await;
        let recoverer =
            Scripted::settling_on(task("TASK_STATE_UNSPECIFIED", Value::Null, json!([])));

        let result = call(&url, Some(&recoverer)).await;

        assert!(
            matches!(result, Err(A2aClientError::Network(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_reply_that_runs_out_the_calls_own_time_is_not_recovered() {
        let url = agent(working_frame(), Ending::Hangs).await;
        let recoverer = Scripted::settling_on(completed_task("the brief"));
        let client = A2aClient::new().with_timeout(std::time::Duration::from_millis(300));
        let recovery = Some(RecoverableCall {
            recoverer: &recoverer,
            agent_id: AGENT_ID,
        });

        let result = client
            .send_message_streaming(&url, "hi", Some("ctx"), None, &[], &[], &[], recovery)
            .await;

        assert!(
            matches!(result, Err(A2aClientError::Network(_))),
            "{result:?}"
        );
        assert_eq!(recoverer.asked(), 0);
    }

    #[tokio::test]
    async fn a_reply_cut_before_any_task_is_never_recovered() {
        let status = json!({"jsonrpc": "2.0", "id": "1", "result": {"kind": "status-update",
            "status": {"message": {"parts": [{"text": "thinking"}]}}}});
        let url = agent(format!("data: {status}\n\n"), Ending::Broken).await;
        let recoverer = Scripted::settling_on(completed_task("the brief"));

        let result = call(&url, Some(&recoverer)).await;

        assert!(
            matches!(result, Err(A2aClientError::Network(_))),
            "{result:?}"
        );
        assert_eq!(recoverer.asked(), 0);
    }

    #[tokio::test]
    async fn a_finished_reply_never_asks_the_recoverer() {
        let url = agent(working_frame() + &completed_frame(), Ending::Closed).await;
        let recoverer = Scripted::settling_on(completed_task("the brief"));

        let result = call(&url, Some(&recoverer)).await;

        assert_eq!(result.unwrap(), SendOutcome::Text("healthy answer".into()));
        assert_eq!(recoverer.asked(), 0);
    }

    #[tokio::test]
    async fn a_reply_closed_mid_task_without_a_recoverer_keeps_what_arrived() {
        let url = agent(working_frame(), Ending::Closed).await;

        let result = call(&url, None).await;

        assert_eq!(result.unwrap(), SendOutcome::Text(String::new()));
    }

    fn tool_for(url: &str) -> crate::tool::A2aTool {
        let agent = crate::registry::AgentInfo {
            id: AGENT_ID.to_string(),
            name: "durable-agent".to_string(),
            description: "for tests".to_string(),
            endpoint: url.to_string(),
            skills: vec![],
            auth_header: None,
        };
        crate::tool::A2aTool::new(agent, std::sync::Arc::new(A2aClient::new()))
    }

    async fn call_tool(
        tool: crate::tool::A2aTool,
    ) -> (
        Result<String, crate::tool::A2aToolError>,
        Vec<crate::events::OrchestratorEvent>,
    ) {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let args = crate::tool::A2aToolArgs {
            message: "write the brief".into(),
            context_id: None,
        };
        let result = rig::tool::Tool::call(&tool.with_progress(tx), args).await;
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        (result, events)
    }

    #[tokio::test]
    async fn an_agent_tool_answers_with_the_recovered_reply_and_says_it_is_recovering() {
        let url = agent(working_frame(), Ending::Broken).await;
        let recoverer = std::sync::Arc::new(Scripted::settling_on(completed_task("the brief")));
        let tool = tool_for(&url).with_cut_reply_recoverer(Some(recoverer.clone()));

        let (result, events) = call_tool(tool).await;

        assert_eq!(result.unwrap(), "the brief");
        assert_eq!(
            recoverer.polled(),
            vec![(AGENT_ID.to_owned(), TASK_ID.to_owned())]
        );
        assert!(
            events.iter().any(|event| matches!(event,
                crate::events::OrchestratorEvent::SubStatus { message, .. } if message == RECOVERY_NOTICE)),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn an_agent_tool_without_a_recoverer_fails_the_cut_call_as_before() {
        let url = agent(working_frame(), Ending::Broken).await;

        let (result, events) = call_tool(tool_for(&url)).await;

        let error = result.unwrap_err().to_string();
        assert!(
            error.starts_with("agent 'durable-agent' call failed: network error:"),
            "{error}"
        );
        assert!(
            !events.iter().any(|event| matches!(event,
                crate::events::OrchestratorEvent::SubStatus { message, .. } if message == RECOVERY_NOTICE)),
            "{events:?}"
        );
    }
}
