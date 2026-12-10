//! A turn ended by force, its deadline passed, answers the permission requests still waiting on a
//! person before it closes the connection, as a cancel does: the agent hears `cancelled` instead of
//! being left blocked on a request nothing will answer. The agent is a fake driven by hand as raw
//! JSON-RPC; the questions live in memory, the database is never reached.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use futures::StreamExt;
use nasiko_acp_client::sdk::v1::schema::{InitializeResponse, NewSessionResponse, SessionId};
use nasiko_acp_client::sdk::{Channel, RawJsonRpcId, RawJsonRpcMessage, TransportFrame};
use nasiko_acp_client::{
    AcpConnectConfig, AcpConnection, AcpError, NewSessionParams, PermissionPolicy, ProtocolVersion,
    TurnEvent,
};
use nasiko_hitl::{
    FailureKind, HitlError, HitlIdentity, HitlKind, HitlOrigin, HitlRequest, HitlStatus, HitlStore,
    NewHitlRequest, ResolveOutcome, ResumeStatus,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::lifecycle::TurnLease;
use super::permission::HitlPermissionDelegate;
use super::questions::TurnQuestions;
use super::subagents::TurnSubagents;
use super::turn::{CodingTurnEvent, DriveTurn};

/// How long anything in these tests may take before it counts as hung.
const TEST_TIMEOUT: Duration = Duration::from_secs(10);
/// The turn's budget: past it, the driver ends the turn by force.
const TURN_BUDGET: Duration = Duration::from_millis(100);
/// The id of the agent's permission request.
const PERMISSION_REQUEST_ID: i64 = 900;
/// The agent's session id, as the fake hands it out.
const AGENT_SESSION: &str = "fake-session";

#[tokio::test]
async fn a_turn_past_its_deadline_answers_the_pending_permission_request_before_closing() {
    let (transport, peer) = Channel::duplex();
    let agent = tokio::spawn(ask_permission_then_wait_for_close(peer));
    let store = Arc::new(MemoryHitlStore::default());
    let questions = TurnQuestions::default();
    let permission_waits = CancellationToken::new();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let delegate = HitlPermissionDelegate::new(
        store.clone(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        "ses_forced_end".to_owned(),
        Some(out_tx.clone()),
    )
    .with_cancel(permission_waits.clone())
    .with_questions(questions.clone());
    let conn = AcpConnection::connect(
        transport,
        AcpConnectConfig {
            permission_policy: PermissionPolicy::Delegate(Arc::new(delegate)),
            ..Default::default()
        },
    )
    .await
    .expect("connect");
    let session = conn
        .new_session(NewSessionParams::new("/workspace"))
        .await
        .expect("session/new")
        .id;
    let turn = conn.prompt(session.clone(), "edit a.rs").expect("prompt");
    // The deadline must find the request waiting on a person, not on its way there.
    eventually(|| !questions.asked().is_empty()).await;

    let driver = tokio::spawn(
        DriveTurn {
            conn,
            turn,
            out_tx,
            db: unreachable_db(),
            lease: TurnLease {
                session_id: "ses_forced_end".to_owned(),
                owner: "test-replica".to_owned(),
                fence: 1,
            },
            lease_secs: 60,
            // No heartbeat falls inside the test: only the deadline ends the turn.
            heartbeat_secs: 3600,
            telemetry: None,
            session_token_id: None,
            cancel_session: session,
            turn_timeout: TURN_BUDGET,
            turn_id: "turn-forced-end".to_owned(),
            cancel: Some(permission_waits),
            keep_alive: None,
            shim_restart: None,
            questions: questions.clone(),
            terminals: None,
            rejections: Vec::new(),
            subagents: TurnSubagents::default(),
            background: None,
            requests: None,
        }
        .run(),
    );

    let answer = tokio::time::timeout(TEST_TIMEOUT, agent)
        .await
        .expect("the agent task did not finish")
        .expect("the agent task panicked")
        .expect("the connection closed before the agent's permission request was answered");
    assert_eq!(
        answer["result"]["outcome"]["outcome"], "cancelled",
        "{answer}"
    );
    tokio::time::timeout(TEST_TIMEOUT, driver)
        .await
        .expect("the driver did not finish")
        .expect("the driver panicked");

    let asked = questions.asked();
    assert_eq!(asked.len(), 1);
    assert_eq!(
        store.status_of(asked[0]),
        Some(HitlStatus::Canceled),
        "the question is closed as a cancel closes it"
    );
    let mut failed_for_budget = false;
    while let Ok(event) = out_rx.try_recv() {
        if let CodingTurnEvent::Turn(TurnEvent::Failed(AcpError::Cancelled(message))) = &event {
            failed_for_budget = message.contains("budget");
        }
    }
    assert!(failed_for_budget, "the turn still ends as over its budget");
}

/// The fake agent: open a session, take the prompt, ask for a permission, and wait. Returns the
/// client's answer to the permission request, or `None` if the connection closed without one.
/// Either way it then waits for the connection to close.
async fn ask_permission_then_wait_for_close(mut peer: Channel) -> Option<Value> {
    let initialize = expect_request(&mut peer, "initialize").await;
    respond(
        &peer,
        initialize,
        serde_json::to_value(InitializeResponse::new(ProtocolVersion::V1)).unwrap(),
    );
    let new_session = expect_request(&mut peer, "session/new").await;
    respond(
        &peer,
        new_session,
        serde_json::to_value(NewSessionResponse::new(SessionId::new(AGENT_SESSION))).unwrap(),
    );
    // The prompt is never answered: the agent is blocked on its permission request.
    let _prompt = expect_request(&mut peer, "session/prompt").await;
    let request = RawJsonRpcMessage::request(
        "session/request_permission".to_owned(),
        json!({
            "sessionId": AGENT_SESSION,
            "toolCall": { "toolCallId": "call_1", "title": "Edit a.rs" },
            "options": [
                { "optionId": "once", "name": "Allow once", "kind": "allow_once" },
                { "optionId": "no", "name": "Reject", "kind": "reject_once" }
            ]
        }),
        RawJsonRpcId::Number(PERMISSION_REQUEST_ID),
    )
    .expect("a valid JSON-RPC request");
    peer.tx
        .unbounded_send(TransportFrame::Single(request))
        .expect("the client takes the request");
    let answer = next_response(&mut peer).await;
    while peer.rx.next().await.is_some() {}
    answer
}

/// The next response the client sends, skipping its notifications (`session/cancel`); `None` once
/// the connection is closed.
async fn next_response(peer: &mut Channel) -> Option<Value> {
    loop {
        match peer.rx.next().await? {
            TransportFrame::Single(message @ RawJsonRpcMessage::Response(_)) => {
                return Some(serde_json::to_value(&message).unwrap());
            }
            _ => continue,
        }
    }
}

/// Expect the client's next message to be a request for `method`; return its id.
async fn expect_request(peer: &mut Channel, method: &str) -> RawJsonRpcId {
    match peer.rx.next().await {
        Some(TransportFrame::Single(RawJsonRpcMessage::Request(request))) => {
            assert_eq!(request.method.to_string(), method);
            request.id.clone()
        }
        _ => panic!("expected a {method} request"),
    }
}

/// Answer the client's request `id` with `result`.
fn respond(peer: &Channel, id: RawJsonRpcId, result: Value) {
    peer.tx
        .unbounded_send(TransportFrame::Single(RawJsonRpcMessage::response(
            id,
            Ok(result),
        )))
        .expect("the client takes the response");
}

/// Wait until `check` holds, polling briefly, or fail the test.
async fn eventually(mut check: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + TEST_TIMEOUT;
    while !check() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition not reached in time"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A pool that is never connected: the driver's bookkeeping writes fail fast and are ignored.
fn unreachable_db() -> sqlx::PgPool {
    sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(100))
        .connect_lazy("postgres://127.0.0.1:1/does-not-exist")
        .expect("a lazy pool is built without connecting")
}

/// The questions a permission wait records, in memory. Only what a wait uses (`create`, `get`,
/// `cancel`) does anything; nothing else is reachable from a turn's permission delegate.
#[derive(Default)]
pub(crate) struct MemoryHitlStore(Mutex<HashMap<Uuid, HitlRequest>>);

impl MemoryHitlStore {
    pub(crate) fn status_of(&self, id: Uuid) -> Option<HitlStatus> {
        self.rows().get(&id).map(|row| row.status)
    }

    /// A person says yes to every question still waiting.
    pub(crate) fn approve_all_pending(&self) {
        for row in self.rows().values_mut() {
            if row.status == HitlStatus::Pending {
                row.status = HitlStatus::Resolved;
            }
        }
    }

    fn rows(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, HitlRequest>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A pending coding-agent question, as the store hands it back.
pub(crate) fn pending_question() -> HitlRequest {
    let now = Utc::now();
    HitlRequest {
        id: Uuid::new_v4(),
        kind: HitlKind::ToolApproval,
        origin: HitlOrigin::CodingAgent,
        status: HitlStatus::Pending,
        resume_status: ResumeStatus::NotStarted,
        agent_id: Uuid::nil(),
        owner_user_id: Uuid::nil(),
        resolved_by: None,
        task_id: None,
        context_id: None,
        chat_session_id: None,
        maf_execution_id: None,
        maf_step_index: None,
        connector_id: None,
        tool_name: None,
        arguments_hash: None,
        consumed_at: None,
        question: Value::Null,
        human_response: None,
        resume_state: Value::Null,
        resume_claimed_at: None,
        resume_dispatch_attempts: 0,
        resume_last_error: None,
        created_at: now,
        updated_at: now,
        expires_at: None,
        resolved_at: None,
    }
}

#[async_trait]
impl HitlStore for MemoryHitlStore {
    async fn create(&self, _request: NewHitlRequest) -> Result<HitlRequest, HitlError> {
        let row = pending_question();
        self.rows().insert(row.id, row.clone());
        Ok(row)
    }
    async fn get(&self, id: Uuid) -> Result<Option<HitlRequest>, HitlError> {
        Ok(self.rows().get(&id).cloned())
    }
    async fn cancel(&self, id: Uuid, _canceled_by: Uuid) -> Result<ResolveOutcome, HitlError> {
        let mut rows = self.rows();
        let row = rows.get_mut(&id).ok_or(HitlError::NotFound(id))?;
        row.status = HitlStatus::Canceled;
        Ok(ResolveOutcome::Applied(row.clone()))
    }
    async fn list_pending_for(&self, _: &HitlIdentity) -> Result<Vec<HitlRequest>, HitlError> {
        unimplemented!("not used by a permission wait")
    }
    async fn list_for_chat_session(&self, _: &str, _: Uuid) -> Result<Vec<HitlRequest>, HitlError> {
        unimplemented!("not used by a permission wait")
    }
    async fn list_for_maf_execution(
        &self,
        _: Uuid,
        _: Uuid,
    ) -> Result<Vec<HitlRequest>, HitlError> {
        unimplemented!("not used by a permission wait")
    }
    async fn resolve(
        &self,
        _: Uuid,
        _: Value,
        _: Uuid,
        _: HitlStatus,
    ) -> Result<ResolveOutcome, HitlError> {
        unimplemented!("not used by a permission wait")
    }
    async fn claim_for_resume(&self, _: i64) -> Result<Option<HitlRequest>, HitlError> {
        unimplemented!("not used by a permission wait")
    }
    async fn mark_resume_completed(&self, _: Uuid) -> Result<(), HitlError> {
        unimplemented!("not used by a permission wait")
    }
    async fn mark_resume_failed(
        &self,
        _: Uuid,
        _: &str,
        _: FailureKind,
    ) -> Result<ResumeStatus, HitlError> {
        unimplemented!("not used by a permission wait")
    }
    async fn expire_stale(&self) -> Result<u64, HitlError> {
        unimplemented!("not used by a permission wait")
    }
    async fn mark_resume_unknown(&self, _: Uuid, _: &str) -> Result<(), HitlError> {
        unimplemented!("not used by a permission wait")
    }
    async fn mark_resume_agent_lost_task(
        &self,
        _: Uuid,
        _: i32,
        _: &str,
    ) -> Result<bool, HitlError> {
        unimplemented!("not used by a permission wait")
    }
    async fn record_auth_start(&self, _: Uuid) -> Result<Option<HitlRequest>, HitlError> {
        unimplemented!("not used by a permission wait")
    }
}
