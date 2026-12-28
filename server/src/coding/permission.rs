//! The HITL-backed ACP permission delegate (NAS-842).
//!
//! When a coding agent is `hitl_enabled`, the turn drives it with this delegate
//! instead of auto-approving. For each `session/request_permission` the agent
//! sends mid-turn, the delegate records a pending `hitl_requests` row (origin
//! `coding_agent`, kind `tool_approval`), waits for a human to resolve it via the
//! HITL API (`POST /api/hitl/{id}/resolve`), then answers the agent: approve →
//! select an allow option, reject/expire/cancel → `cancelled`.
//!
//! It runs **off** the ACP event loop — the connection spawns `decide` onto a
//! task holding the responder (see `nasiko_acp_client`) — so the poll-until-
//! resolved wait never stalls the turn's streamed updates, and the turn's lease
//! heartbeat keeps the session alive meanwhile. A person gets at most [`MAX_WAIT`]
//! to answer one request, within the turn's own deadline.
//!
//! A subagent's request (one on a subagent's session, ACP `subagents`) is asked about exactly as
//! the turn's own is; its question names the subagent (`subagent: {id, title}`), and its call goes
//! by the subagent's key (`subagents::tool_key`) on the stream and in the approval guard.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nasiko_acp_client::{
    PermissionDelegate, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, select_allow_option, select_reject_option,
};
use nasiko_hitl::{HitlError, HitlStatus, HitlStore, NewHitlRequest};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::approval_guard::ApprovalGuard;
use super::args;
use super::events::{ApprovalSettled, ApprovalStatus, ApprovalWarning};
use super::modes::gate::{AskPerson, AskReason};
use super::subagents::{Asker, TurnSubagents, tool_key};
use super::turn::CodingTurnEvent;

/// How often a pending permission row is re-checked.
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// The longest one request waits before it is auto-denied: an hour. An exec turn's own deadline
/// (`AGENT_CALL_TIMEOUT_SECS`, 600 s by default) ends it, and the wait with it, sooner; a harness
/// turn's (`HARNESS_TURN_TIMEOUT_SECS`) can run for hours, and its background phase has none, so
/// this is what bounds a wait there. A request nobody answered in an hour is refused, and the
/// agent may ask again.
const MAX_WAIT: Duration = Duration::from_secs(3600);

/// When the turn behind a permission wait ends, which ends the wait too: shown on each approval
/// card as when it expires. Shared by the turn's delegate, which reads it, and the turn's driver,
/// which marks the turn over when a background phase carries its connection on: a wait then has
/// [`MAX_WAIT`] alone. Cloning shares it.
#[derive(Clone, Debug)]
pub struct TurnDeadline(Arc<std::sync::Mutex<Option<chrono::DateTime<chrono::Utc>>>>);

impl TurnDeadline {
    /// A turn that ends `timeout` from now.
    pub fn after(timeout: Duration) -> Self {
        let at = chrono::Utc::now()
            + chrono::Duration::from_std(timeout).unwrap_or_else(|_| chrono::Duration::days(1));
        Self(Arc::new(std::sync::Mutex::new(Some(at))))
    }

    /// The turn is over, and its connection goes on in a background phase.
    pub fn turn_over(&self) {
        *self.lock() = None;
    }

    /// When a wait that starts `now` ends unanswered: the turn's end, or [`MAX_WAIT`] from now
    /// when that is sooner or the turn is over.
    pub fn wait_ends_by(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> chrono::DateTime<chrono::Utc> {
        let cap = now
            + chrono::Duration::from_std(MAX_WAIT).unwrap_or_else(|_| chrono::Duration::hours(1));
        self.lock().map_or(cap, |turn_ends| turn_ends.min(cap))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<chrono::DateTime<chrono::Utc>>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Where a turn records that it is blocked on a human, so a restart or a resume can see the
/// wait (`chat_sessions.pending_permission`). Implemented by the session layer, so this module
/// stays ignorant of the table.
///
/// Only one pending request is tracked per session: an agent asks for one permission at a time,
/// and the record is a pointer (`{hitl_id, tool_call_id}`) to the `hitl_requests` row, not a
/// copy of it. The delegate clears it when the wait ends for any reason, including its future
/// being dropped because the connection was lost; the clear is keyed on `hitl_id`, so it never
/// wipes a newer wait's pointer.
#[async_trait]
pub trait PendingPermissionSink: Send + Sync {
    /// The turn is now waiting on `hitl_id`.
    async fn set_pending(&self, hitl_id: Uuid, tool_call_id: &str);
    /// The wait on `hitl_id` ended.
    async fn clear_pending(&self, hitl_id: Uuid);
}

/// Clears the pending record when the wait ends, even if the waiting future is dropped
/// mid-await (the ACP connection closing drops it): `Drop` cannot await, so it hands the clear
/// to the runtime. [`finish`](Self::finish) is the normal path and awaits the clear in place.
struct PendingGuard {
    sink: Arc<dyn PendingPermissionSink>,
    hitl_id: Uuid,
    cleared: bool,
}

impl PendingGuard {
    async fn finish(mut self) {
        self.sink.clear_pending(self.hitl_id).await;
        self.cleared = true;
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if self.cleared {
            return;
        }
        let (sink, hitl_id) = (self.sink.clone(), self.hitl_id);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { sink.clear_pending(hitl_id).await });
        }
    }
}

/// Routes each ACP permission request to the Nasiko HITL surface for a human
/// decision. One per turn — it carries that turn's agent/user/session identity so
/// the recorded row is attributed and shown to the right person.
pub struct HitlPermissionDelegate {
    store: Arc<dyn HitlStore>,
    agent_id: Uuid,
    owner_user_id: Uuid,
    session_id: String,
    /// Where to announce a newly-created pending request so the turn's SSE stream
    /// can surface it as `TASK_STATE_INPUT_REQUIRED`. `None` when the turn isn't
    /// streaming to a client (e.g. hermetic tests).
    notice_tx: Option<mpsc::UnboundedSender<CodingTurnEvent>>,
    /// Persists the pending request across the wait; `None` for the exec-based coding path.
    pending_sink: Option<Arc<dyn PendingPermissionSink>>,
    /// Fired when the task is cancelled (`tasks/cancel`): a wait in progress ends at once, answered
    /// `Cancelled`, and its `hitl_requests` row is closed as `canceled`.
    cancel: Option<tokio_util::sync::CancellationToken>,
    /// Where each question this turn asks is noted, so the turn's driver can close the ones still
    /// open when the turn ends.
    questions: Option<super::questions::TurnQuestions>,
    /// When the turn's own deadline ends a wait: shown on the approval card as its expiry.
    turn_deadline: Option<TurnDeadline>,
    /// What each card was shown with. A yes is held to it: see [`Self::approved`].
    approvals: Option<Arc<ApprovalGuard>>,
    /// Which subagent a request came from, named on its question.
    subagents: Option<TurnSubagents>,
    /// Whether a request may be one an earlier connection already showed a card for, which is then
    /// taken up again (`carried_cards`): a harness session's shim hands a request the agent still
    /// waits on to the next connection. Holds the database the card taken up is claimed in.
    takes_up_cards: Option<sqlx::PgPool>,
}

/// A permission request, and the id its tool call goes by off the ACP wire: a subagent's is keyed
/// with the subagent (`subagents::tool_key`), as the stream and the approval guard key it.
struct Asked<'a> {
    request: &'a RequestPermissionRequest,
    tool_id: String,
}

impl<'a> Asked<'a> {
    /// `request`, asked by `asker` (`None`: the turn's own session).
    fn new(request: &'a RequestPermissionRequest, asker: Option<&Asker>) -> Self {
        let tool_id = tool_key(
            asker.map(|asker| asker.id.as_str()),
            &request.tool_call.tool_call_id.0,
        );
        Self { request, tool_id }
    }
}

impl HitlPermissionDelegate {
    pub fn new(
        store: Arc<dyn HitlStore>,
        agent_id: Uuid,
        owner_user_id: Uuid,
        session_id: String,
        notice_tx: Option<mpsc::UnboundedSender<CodingTurnEvent>>,
    ) -> Self {
        Self {
            store,
            agent_id,
            owner_user_id,
            session_id,
            notice_tx,
            pending_sink: None,
            cancel: None,
            questions: None,
            turn_deadline: None,
            approvals: None,
            subagents: None,
            takes_up_cards: None,
        }
    }

    /// Take up again the card an earlier connection showed for a request the agent sends anew,
    /// rather than ask a person twice (see `carried_cards`).
    pub fn taking_up_earlier_cards(mut self, db: sqlx::PgPool) -> Self {
        self.takes_up_cards = Some(db);
        self
    }

    /// Name the subagent behind a request on its question, as `subagents` knows it.
    pub fn with_subagents(mut self, subagents: TurnSubagents) -> Self {
        self.subagents = Some(subagents);
        self
    }

    /// Hold each yes to the files its diff was shown for, as `approvals` knows them.
    pub fn with_approval_guard(mut self, approvals: Arc<ApprovalGuard>) -> Self {
        self.approvals = Some(approvals);
        self
    }

    /// Show `deadline`, the turn's end, as each approval's expiry.
    pub fn with_turn_deadline(mut self, deadline: TurnDeadline) -> Self {
        self.turn_deadline = Some(deadline);
        self
    }

    /// End a wait in progress when `cancel` fires (the turn's task was cancelled).
    pub fn with_cancel(mut self, cancel: tokio_util::sync::CancellationToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Record each pending request through `sink` for the duration of its wait.
    pub fn with_pending_sink(mut self, sink: Arc<dyn PendingPermissionSink>) -> Self {
        self.pending_sink = Some(sink);
        self
    }

    /// Note each question this delegate asks in `questions`, the turn's record of them.
    pub fn with_questions(mut self, questions: super::questions::TurnQuestions) -> Self {
        self.questions = Some(questions);
        self
    }

    /// The decision, or a `HitlError` if the request can't be recorded or read —
    /// which [`decide`](Self::decide) turns into a fail-closed denial. `why` is set when the mode
    /// gate is the one asking, and is shown on the card.
    async fn decide_inner(
        &self,
        request: &RequestPermissionRequest,
        why: Option<&AskReason>,
    ) -> Result<RequestPermissionResponse, HitlError> {
        let asker = self
            .subagents
            .as_ref()
            .and_then(|subagents| subagents.asker(&request.session_id));
        let asked = Asked::new(request, asker.as_ref());
        let (id, question) = match self.earlier_card(request, asker.as_ref()).await {
            Some(card) => {
                tracing::info!(hitl_id = %card.id, "coding HITL: a request asked on an earlier connection takes its card up again");
                (card.id, card.question)
            }
            None => self.new_card(request, why, asker.as_ref()).await?,
        };
        if let Some(questions) = &self.questions {
            questions.record_wait(id, &request.session_id.0, &asked.tool_id);
        }
        tracing::info!(hitl_id = %id, agent_id = %self.agent_id, "coding HITL: awaiting human decision");

        // Surface the pending approval on the turn's SSE stream, carrying the
        // question so the chat UI renders the approve/reject card inline. Best-
        // effort: a closed receiver (client hung up) just means no one is watching
        // — the request is still answerable via the HITL API.
        if let Some(tx) = &self.notice_tx {
            let _ = tx.send(CodingTurnEvent::AwaitingApproval {
                hitl_id: id,
                question: question.clone(),
                expires_at: self.wait_ends_by(),
            });
        }

        // Armed before the write is awaited: if that await is cut short the pointer is cleared
        // anyway.
        let guard = self.pending_sink.as_ref().map(|sink| PendingGuard {
            sink: sink.clone(),
            hitl_id: id,
            cleared: false,
        });
        if let Some(sink) = &self.pending_sink {
            sink.set_pending(id, &request.tool_call.tool_call_id.0)
                .await;
        }
        let decision = self.wait_for_decision(id, &asked).await;
        if let Some(questions) = &self.questions {
            questions.wait_over(id);
        }
        if let Some(guard) = guard {
            guard.finish().await;
        }
        let (response, settled) = decision?;
        if let Some(tx) = &self.notice_tx {
            let _ = tx.send(CodingTurnEvent::ApprovalSettled(ApprovalSettled {
                hitl_id: id,
                tool_id: asked.tool_id.clone(),
                status: settled.status,
                scope: settled.scope,
                note: settled.note,
                warnings: settled.warnings,
            }));
        }
        Ok(response)
    }

    /// The card an earlier connection showed for `request`, taken up again, when this delegate
    /// takes them up and there is one (`carried_cards`).
    async fn earlier_card(
        &self,
        request: &RequestPermissionRequest,
        asker: Option<&Asker>,
    ) -> Option<nasiko_hitl::HitlRequest> {
        let db = self.takes_up_cards.as_ref()?;
        let card = super::carried_cards::find(
            db,
            self.store.as_ref(),
            &self.session_id,
            self.owner_user_id,
            asker.map(|asker| asker.id.as_str()),
            &request.tool_call.tool_call_id.0,
        )
        .await?;
        super::carried_cards::take_up(&card, self.approvals.as_deref());
        Some(card)
    }

    /// A new card for `request`: its id and question.
    async fn new_card(
        &self,
        request: &RequestPermissionRequest,
        why: Option<&AskReason>,
        asker: Option<&Asker>,
    ) -> Result<(Uuid, serde_json::Value), HitlError> {
        let mut question = permission_question(request, why);
        name_asker(&mut question, asker);
        let row = self
            .store
            .create(NewHitlRequest::coding_agent(
                self.agent_id,
                self.owner_user_id,
                self.session_id.clone(),
                tool_label(request),
                question.clone(),
            ))
            .await?;
        Ok((row.id, question))
    }

    /// When a wait that starts now ends unanswered, for its card.
    fn wait_ends_by(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        let deadline = self.turn_deadline.as_ref()?;
        Some(deadline.wait_ends_by(chrono::Utc::now()))
    }

    /// Poll until the row leaves `pending`, or the cap elapses. The turn's lease heartbeat
    /// runs on its own task, so this wait never jeopardizes it.
    async fn wait_for_decision(
        &self,
        id: Uuid,
        asked: &Asked<'_>,
    ) -> Result<(RequestPermissionResponse, Settlement), HitlError> {
        let request = asked.request;
        let deadline = tokio::time::Instant::now() + MAX_WAIT;
        loop {
            let row = self.store.get(id).await?;
            let answer = row.as_ref().and_then(|r| r.human_response.as_ref());
            match row.as_ref().map(|r| r.status) {
                Some(HitlStatus::Resolved) => {
                    return Ok(self.approved(asked, answer).await);
                }
                // Any other terminal status (rejected/expired/canceled) is a denial.
                Some(HitlStatus::Rejected) => {
                    return Ok((
                        deny(request),
                        Settlement::answered(ApprovalStatus::Rejected, answer),
                    ));
                }
                Some(HitlStatus::Expired) => {
                    return Ok((deny(request), Settlement::ended(ApprovalStatus::Expired)));
                }
                Some(HitlStatus::Canceled) => {
                    return Ok((deny(request), Settlement::ended(ApprovalStatus::Canceled)));
                }
                // Still pending, or not yet readable: keep waiting until the cap.
                Some(HitlStatus::Pending) | None => {}
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok((deny(request), Settlement::ended(ApprovalStatus::Expired)));
            }
            let cancelled = async {
                match &self.cancel {
                    Some(token) => token.cancelled().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = tokio::time::sleep(POLL_INTERVAL) => {}
                () = cancelled => {
                    // The task was cancelled while a human was being asked: close the request so
                    // nobody is left approving something that no longer runs, and tell the agent
                    // the turn is over.
                    if let Err(e) = self.store.cancel(id, self.owner_user_id).await {
                        tracing::warn!(error = %e, hitl_id = %id, "coding HITL: could not cancel the request");
                    }
                    return Ok((
                        RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled),
                        Settlement::ended(ApprovalStatus::Canceled),
                    ));
                }
            }
        }
    }
}

impl HitlPermissionDelegate {
    /// A person said yes: see [`answer_yes`].
    async fn approved(
        &self,
        asked: &Asked<'_>,
        answer: Option<&serde_json::Value>,
    ) -> (RequestPermissionResponse, Settlement) {
        let (response, settlement) = answer_yes(self.approvals.as_deref(), asked, answer).await;
        if !settlement.warnings.is_empty() {
            tracing::warn!(
                agent_id = %self.agent_id, session_id = %self.session_id,
                tool_id = %asked.tool_id,
                "coding HITL: a file changed after its approval card was shown; the approval was not applied"
            );
        }
        (response, settlement)
    }
}

/// What the agent is answered, and what the approval reports, when a person said yes. The agent
/// hears yes only if the files the diff was shown for still hold what they did: otherwise the
/// answer is no, and the person is told why on the settled approval, because what they approved is
/// no longer the change that would be made. A file that cannot be read does not count as changed
/// (see [`ApprovalGuard`]); without a guard nothing is held to anything.
async fn answer_yes(
    approvals: Option<&ApprovalGuard>,
    asked: &Asked<'_>,
    answer: Option<&serde_json::Value>,
) -> (RequestPermissionResponse, Settlement) {
    let changed = match approvals {
        Some(approvals) => {
            let changed = approvals.changed_since_shown(&asked.tool_id).await;
            approvals.forget(&asked.tool_id);
            changed
        }
        None => Vec::new(),
    };
    if changed.is_empty() {
        return (
            approve(asked.request),
            Settlement::answered(ApprovalStatus::Approved, answer),
        );
    }
    (deny(asked.request), Settlement::not_applied(&changed))
}

#[async_trait]
impl PermissionDelegate for HitlPermissionDelegate {
    async fn decide(&self, request: &RequestPermissionRequest) -> RequestPermissionResponse {
        self.decide_or_deny(request, None).await
    }
}

/// The mode gate puts an `Ask` to a person through the same delegate, telling it why.
#[async_trait]
impl AskPerson for HitlPermissionDelegate {
    async fn ask(
        &self,
        request: &RequestPermissionRequest,
        why: &AskReason,
    ) -> RequestPermissionResponse {
        self.decide_or_deny(request, Some(why)).await
    }
}

impl HitlPermissionDelegate {
    /// The person's decision, or a denial: any error recording or reading the request fails closed.
    async fn decide_or_deny(
        &self,
        request: &RequestPermissionRequest,
        why: Option<&AskReason>,
    ) -> RequestPermissionResponse {
        self.decide_inner(request, why).await.unwrap_or_else(|e| {
            tracing::warn!(error = %e, agent_id = %self.agent_id, "coding HITL: denying (delegate error)");
            deny(request)
        })
    }
}

/// How a wait ended, for the approval event: the outcome, and the human's scope and note.
struct Settlement {
    status: ApprovalStatus,
    scope: Option<String>,
    note: Option<String>,
    warnings: Vec<ApprovalWarning>,
}

impl Settlement {
    /// A human's answer; `scope` and `note` come from the stored response (`router/hitl.rs`).
    fn answered(status: ApprovalStatus, answer: Option<&serde_json::Value>) -> Self {
        let field = |name: &str| {
            answer
                .and_then(|a| a.get(name))
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        };
        Self {
            status,
            scope: field("scope"),
            note: field("note"),
            warnings: Vec::new(),
        }
    }

    /// The wait ended without an answer.
    fn ended(status: ApprovalStatus) -> Self {
        Self {
            status,
            scope: None,
            note: None,
            warnings: Vec::new(),
        }
    }

    /// A yes that was not applied, because `changed` files differ from what the person was shown.
    /// It reaches the agent as the reject it is, and the person as the reason.
    fn not_applied(changed: &[String]) -> Self {
        Self {
            warnings: changed
                .iter()
                .map(|path| ApprovalWarning::approval_not_applied(path))
                .collect(),
            ..Self::ended(ApprovalStatus::Rejected)
        }
    }
}

/// A short label for the gated tool, stored as `tool_name` for display. Prefers
/// the tool call's own title, falling back to a generic label. Secrets are masked: for Codex
/// the title of an `execute` call is the command line.
fn tool_label(request: &RequestPermissionRequest) -> String {
    request
        .tool_call
        .fields
        .title
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .map_or_else(|| "coding-agent tool".to_owned(), args::mask_title)
}

/// The human-facing question payload. Carries three things the chat UI reads to
/// render an approval card the approver can actually judge: `tool_name` (the
/// heading), `action` (a normalized summary of *what it will do* — the file diff,
/// the shell command, or the raw input), and the full `tool_call` + `options` for
/// anything that wants the untouched ACP detail. Normalizing server-side keeps the
/// UI from having to know each agent's tool shapes.
///
/// When the mode gate is the one asking, `decision` says why a person is being asked (the mode and
/// what the call does); a legacy HITL ask has none, and the field is absent.
///
/// The question is stored, served and streamed as built here, so it is masked here, once: the tool
/// call and what is derived from it (`tool_name`, `action`) carry no secret, and the option
/// names are masked. `request` is not touched, and the agent is answered from it, never from this.
fn permission_question(
    request: &RequestPermissionRequest,
    why: Option<&AskReason>,
) -> serde_json::Value {
    let tool_call = masked_tool_call(request);
    let mut question = serde_json::json!({
        "kind": "acp_tool_permission",
        "tool_name": tool_display_name(&tool_call),
        "action": permission_action(&tool_call),
        "tool_call": tool_call,
        "options": masked_options(request),
    });
    if let (Some(why), Some(fields)) = (why, question.as_object_mut()) {
        fields.insert(
            "decision".to_owned(),
            serde_json::json!({ "verdict": "ask", "mode": why.mode, "action": why.action }),
        );
    }
    question
}

/// Name `asker`, the subagent behind the request, on its question (`subagent: {id, title}`): the
/// stored request, the card and the stream all read it from there.
fn name_asker(question: &mut serde_json::Value, asker: Option<&Asker>) {
    if let (Some(asker), Some(fields)) = (asker, question.as_object_mut()) {
        fields.insert("subagent".to_owned(), serde_json::json!(asker));
    }
}

/// Keys of the ACP tool call that identify and classify it; clients and the stream match on them,
/// so they are never masked.
const TOOL_CALL_IDENTITY: [&str; 3] = ["toolCallId", "kind", "status"];

/// The request's tool call as JSON with secrets masked (by field name and by value, in the input,
/// the content's diffs and text, the output and `_meta`), and its title masked as a command line.
/// A text longer than a diff's whole text rides is cut, after masking: the question is stored and
/// streamed, and a large write would otherwise put the file in it three times over.
fn masked_tool_call(request: &RequestPermissionRequest) -> serde_json::Value {
    let original = serde_json::to_value(&request.tool_call).unwrap_or(serde_json::Value::Null);
    let mut masked = original.clone();
    args::mask_json(&mut masked, &mut Vec::new());
    args::cut_long_strings(&mut masked);
    if let (Some(masked), Some(original)) = (masked.as_object_mut(), original.as_object()) {
        for key in TOOL_CALL_IDENTITY {
            if let Some(value) = original.get(key) {
                masked.insert(key.to_owned(), value.clone());
            }
        }
        if let Some(title) = original.get("title").and_then(|t| t.as_str()) {
            masked.insert("title".to_owned(), args::mask_title(title).into());
        }
    }
    masked
}

/// The options as offered, their names masked (a name may quote a command). Option ids and kinds
/// are what the agent is answered with and what the card matches, and stay exact.
fn masked_options(request: &RequestPermissionRequest) -> serde_json::Value {
    let mut options = serde_json::to_value(&request.options).unwrap_or(serde_json::Value::Null);
    for option in options.as_array_mut().into_iter().flatten() {
        if let Some(name) = option.get_mut("name")
            && let Some(text) = name.as_str()
        {
            *name = args::mask_text(text).into();
        }
    }
    options
}

/// The tool's display name for the card heading: its ACP `title` (e.g. the file
/// path being edited, or the shell command), else a generic label.
fn tool_display_name(tool_call: &serde_json::Value) -> String {
    tool_call
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("coding-agent tool")
        .to_owned()
}

/// Normalize a tool call into *what it will do*, so the approver sees the effect
/// before approving: a file diff (`type` `"diff"`/`"edit"`), a shell command
/// (`"command"`), or the raw input (`"raw"`). Keyed off the fields OpenCode and
/// Codex actually send — a ready-made unified diff, a structured content diff, or
/// a shell command carried in the tool-call title.
fn permission_action(tool_call: &serde_json::Value) -> serde_json::Value {
    let raw = tool_call.get("rawInput");
    // 1. A ready-made unified diff (OpenCode edits carry `rawInput.diff`).
    if let Some(diff) = raw.and_then(|r| r.get("diff")).and_then(|d| d.as_str()) {
        let path = raw
            .and_then(|r| r.get("filepath"))
            .and_then(|p| p.as_str())
            .or_else(|| tool_call.get("title").and_then(|t| t.as_str()));
        return serde_json::json!({ "type": "diff", "path": path, "diff": diff });
    }
    // 2. A structured content diff (path + old/new text).
    if let Some(entry) = tool_call
        .get("content")
        .and_then(|c| c.as_array())
        .and_then(|a| {
            a.iter()
                .find(|e| e.get("type").and_then(|t| t.as_str()) == Some("diff"))
        })
    {
        return serde_json::json!({
            "type": "edit",
            "path": entry.get("path"),
            "oldText": entry.get("oldText"),
            "newText": entry.get("newText"),
        });
    }
    // 3. A shell command (Codex `execute`): the title is the human-readable form.
    let kind = tool_call.get("kind").and_then(|k| k.as_str()).unwrap_or("");
    if (kind == "execute" || raw.and_then(|r| r.get("command")).is_some())
        && let Some(cmd) = tool_call
            .get("title")
            .and_then(|t| t.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return serde_json::json!({ "type": "command", "command": cmd });
    }
    // 4. Fallback: the raw input (or the whole tool call) as-is.
    serde_json::json!({ "type": "raw", "value": raw.cloned().unwrap_or_else(|| tool_call.clone()) })
}

/// Approve by selecting an allow option (prefer "allow once"). Shared with the
/// auto-approve policy via the ACP client, so the two paths can't diverge.
fn approve(request: &RequestPermissionRequest) -> RequestPermissionResponse {
    select_allow_option(request)
}

/// Deny by selecting a reject option (prefer "reject once"), falling back to a
/// whole-turn `Cancelled` only when the agent offers no reject option — refusing
/// one tool should not abort the turn.
fn deny(request: &RequestPermissionRequest) -> RequestPermissionResponse {
    select_reject_option(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_expires_at_the_turns_end_or_the_waits_cap_and_after_the_turn_at_the_cap() {
        let now = chrono::Utc::now();
        let cap = now + chrono::Duration::hours(1);
        let short = TurnDeadline::after(Duration::from_secs(600));
        assert!(
            short.wait_ends_by(now) < cap,
            "an exec turn's end comes first"
        );
        let long = TurnDeadline::after(Duration::from_secs(8 * 3600));
        assert_eq!(
            long.wait_ends_by(now),
            cap,
            "a long harness turn: the wait's own cap"
        );
        short.turn_over();
        assert_eq!(
            short.wait_ends_by(now),
            cap,
            "in a background phase the turn's end bounds nothing"
        );
    }
    use nasiko_acp_client::sdk::v1::schema::{ToolCallUpdate, ToolCallUpdateFields};
    use nasiko_acp_client::{PermissionOption, PermissionOptionKind, RequestPermissionOutcome};

    fn request(title: Option<&str>, options: Vec<PermissionOption>) -> RequestPermissionRequest {
        // `ToolCallUpdateFields` is #[non_exhaustive]: build via Default + field set.
        let mut fields = ToolCallUpdateFields::default();
        fields.title = title.map(str::to_owned);
        RequestPermissionRequest::new(
            "ses_1".to_owned(),
            ToolCallUpdate::new("call_1".to_owned(), fields),
            options,
        )
    }

    fn opt(id: &str, kind: PermissionOptionKind) -> PermissionOption {
        PermissionOption::new(id.to_owned(), id.to_owned(), kind)
    }

    #[test]
    fn approve_prefers_an_allow_once_option_regardless_of_order() {
        let req = request(
            None,
            vec![
                opt("always", PermissionOptionKind::AllowAlways),
                opt("once", PermissionOptionKind::AllowOnce),
                opt("reject", PermissionOptionKind::RejectOnce),
            ],
        );
        match approve(&req).outcome {
            RequestPermissionOutcome::Selected(sel) => {
                assert_eq!(sel.option_id.to_string(), "once")
            }
            other => panic!("expected the allow-once option, got {other:?}"),
        }
    }

    #[test]
    fn approve_falls_back_to_the_first_option_when_none_is_allow_once() {
        let req = request(None, vec![opt("always", PermissionOptionKind::AllowAlways)]);
        match approve(&req).outcome {
            RequestPermissionOutcome::Selected(sel) => {
                assert_eq!(sel.option_id.to_string(), "always")
            }
            other => panic!("expected the first option, got {other:?}"),
        }
    }

    #[test]
    fn approve_with_no_options_is_cancelled() {
        let req = request(None, vec![]);
        assert!(matches!(
            approve(&req).outcome,
            RequestPermissionOutcome::Cancelled
        ));
    }

    #[test]
    fn deny_selects_a_reject_option_rather_than_cancelling_the_turn() {
        let req = request(
            None,
            vec![
                opt("allow", PermissionOptionKind::AllowOnce),
                opt("reject", PermissionOptionKind::RejectOnce),
            ],
        );
        match deny(&req).outcome {
            RequestPermissionOutcome::Selected(sel) => {
                assert_eq!(sel.option_id.to_string(), "reject")
            }
            other => panic!("expected the reject option, got {other:?}"),
        }
    }

    #[test]
    fn deny_with_no_reject_option_cancels_the_turn() {
        let req = request(None, vec![opt("allow", PermissionOptionKind::AllowOnce)]);
        assert!(matches!(
            deny(&req).outcome,
            RequestPermissionOutcome::Cancelled
        ));
    }

    #[test]
    fn tool_label_uses_the_title_then_a_generic_fallback() {
        assert_eq!(tool_label(&request(Some("Edit /x"), vec![])), "Edit /x");
        assert_eq!(tool_label(&request(None, vec![])), "coding-agent tool");
        assert_eq!(
            tool_label(&request(Some("  "), vec![])),
            "coding-agent tool"
        );
    }

    #[test]
    fn tool_display_name_uses_title_then_a_fallback() {
        assert_eq!(
            tool_display_name(&serde_json::json!({ "title": "Edit /x" })),
            "Edit /x"
        );
        assert_eq!(
            tool_display_name(&serde_json::json!({ "title": "  " })),
            "coding-agent tool"
        );
        assert_eq!(
            tool_display_name(&serde_json::json!({})),
            "coding-agent tool"
        );
    }

    #[test]
    fn action_summarizes_an_opencode_edit_as_a_diff() {
        // OpenCode edits carry a ready-made unified diff in `rawInput`.
        let tc = serde_json::json!({
            "kind": "edit",
            "title": "/workspace/ganesh.txt",
            "rawInput": { "filepath": "/workspace/ganesh.txt", "diff": "@@ -0,0 +1 @@\n+hi\n" },
        });
        let action = permission_action(&tc);
        assert_eq!(action["type"], "diff");
        assert_eq!(action["path"], "/workspace/ganesh.txt");
        assert!(action["diff"].as_str().unwrap().contains("+hi"));
    }

    #[test]
    fn action_summarizes_a_content_diff_edit() {
        // Some agents send the diff as structured content (old/new text) instead.
        let tc = serde_json::json!({
            "kind": "edit",
            "title": "/f.txt",
            "content": [{ "type": "diff", "path": "/f.txt", "oldText": "a", "newText": "b" }],
        });
        let action = permission_action(&tc);
        assert_eq!(action["type"], "edit");
        assert_eq!(action["oldText"], "a");
        assert_eq!(action["newText"], "b");
    }

    #[test]
    fn action_summarizes_a_codex_execute_as_a_command() {
        // Codex `execute` carries the human-readable command as the title.
        let tc = serde_json::json!({
            "kind": "execute",
            "title": "echo 'hi' > f.txt",
            "rawInput": { "command": ["/bin/bash", "-lc", "echo 'hi' > f.txt"] },
        });
        let action = permission_action(&tc);
        assert_eq!(action["type"], "command");
        assert_eq!(action["command"], "echo 'hi' > f.txt");
    }

    #[test]
    fn a_gate_ask_says_why_and_a_legacy_ask_does_not() {
        let req = request(Some("Edit /x"), vec![]);
        let legacy = permission_question(&req, None);
        assert!(legacy.get("decision").is_none());

        let why = AskReason {
            mode: nasiko_types::session_mode::SessionMode::Ask,
            action: "edit",
        };
        let gated = permission_question(&req, Some(&why));
        assert_eq!(
            gated["decision"],
            serde_json::json!({ "verdict": "ask", "mode": "ask", "action": "edit" })
        );
        // The reason is the only difference: the card an approver sees is otherwise the same.
        assert_eq!(gated["tool_name"], legacy["tool_name"]);
        assert_eq!(gated["action"], legacy["action"]);
        assert_eq!(gated["options"], legacy["options"]);
    }

    #[test]
    fn action_falls_back_to_raw_for_an_unknown_tool() {
        let tc = serde_json::json!({ "kind": "other", "rawInput": { "foo": "bar" } });
        let action = permission_action(&tc);
        assert_eq!(action["type"], "raw");
        assert_eq!(action["value"]["foo"], "bar");
    }

    const KEY: &str = "sk-proj-AbCdEfGhIjKlMnOpQrStUvWx";
    const CURL: &str = "curl -u admin:hunter2 https://x.test/api";

    /// A request whose input, diff, output and title all carry secrets.
    fn secret_request(execute: bool) -> RequestPermissionRequest {
        use nasiko_acp_client::sdk::v1::schema::{Diff, ToolCallContent, ToolCallStatus, ToolKind};
        let mut fields = ToolCallUpdateFields::default();
        fields.title = Some(CURL.to_owned());
        fields.kind = Some(if execute {
            ToolKind::Execute
        } else {
            ToolKind::Edit
        });
        fields.status = Some(ToolCallStatus::Pending);
        fields.raw_input = Some(serde_json::json!({
            "command": CURL,
            "env": {"API_KEY": "plain"},
            "note": format!("use {KEY}"),
        }));
        fields.raw_output = Some(serde_json::json!({"log": format!("token {KEY}")}));
        if !execute {
            fields.content = Some(vec![ToolCallContent::Diff(
                Diff::new("/w/.env", format!("API_KEY={KEY}\n")).old_text("HOST=old\n".to_owned()),
            )]);
        }
        RequestPermissionRequest::new(
            "ses_1".to_owned(),
            ToolCallUpdate::new("call_1".to_owned(), fields),
            vec![
                opt("once", PermissionOptionKind::AllowOnce),
                opt("always", PermissionOptionKind::AllowAlways),
                opt("no", PermissionOptionKind::RejectOnce),
            ],
        )
    }

    #[test]
    fn the_question_carries_no_secret_and_keeps_its_shape() {
        for execute in [false, true] {
            let req = secret_request(execute);
            let question = permission_question(&req, None);

            let text = serde_json::to_string(&question).unwrap();
            for secret in ["hunter2", KEY, "AbCdEfGh"] {
                assert!(!text.contains(secret), "{secret} in {text}");
            }
            // What clients and the stream match on is exactly what the agent sent.
            let raw = serde_json::to_value(&req.tool_call).unwrap();
            assert_eq!(question["kind"], "acp_tool_permission");
            assert_eq!(question["tool_call"]["toolCallId"], raw["toolCallId"]);
            assert_eq!(question["tool_call"]["kind"], raw["kind"]);
            assert_eq!(question["tool_call"]["status"], raw["status"]);
            assert_eq!(
                question["options"],
                serde_json::to_value(&req.options).unwrap()
            );
            assert_eq!(question["action"]["type"], permission_action(&raw)["type"]);
            assert_eq!(
                question["action"]["type"],
                if execute { "command" } else { "edit" }
            );
            assert_eq!(
                question["tool_name"],
                "curl -u admin:•••• https://x.test/api"
            );
        }
        let question = permission_question(&secret_request(false), None);
        assert_eq!(question["action"]["newText"], "API_KEY=••••\n");
        assert_eq!(question["action"]["oldText"], "HOST=old\n");
        assert_eq!(question["tool_call"]["rawInput"]["env"]["API_KEY"], "••••");
        assert_eq!(
            question["tool_call"]["rawInput"]["command"],
            "curl -u admin:•••• https://x.test/api"
        );
        let command = permission_question(&secret_request(true), None);
        assert_eq!(
            command["action"]["command"],
            "curl -u admin:•••• https://x.test/api"
        );
    }

    /// A write of `bytes` of text, that the agent also gave as its raw input.
    fn huge_write_request(bytes: usize) -> RequestPermissionRequest {
        use nasiko_acp_client::sdk::v1::schema::{Diff, ToolCallContent, ToolKind};
        let text = "w".repeat(bytes);
        let mut fields = ToolCallUpdateFields::default();
        fields.title = Some("Write /w/big.txt".to_owned());
        fields.kind = Some(ToolKind::Edit);
        fields.raw_input = Some(serde_json::json!({"file_path": "/w/big.txt", "content": text}));
        fields.content = Some(vec![ToolCallContent::Diff(Diff::new("/w/big.txt", text))]);
        RequestPermissionRequest::new(
            "ses_1".to_owned(),
            ToolCallUpdate::new("call_1".to_owned(), fields),
            vec![opt("once", PermissionOptionKind::AllowOnce)],
        )
    }

    #[test]
    fn a_huge_write_does_not_make_a_huge_question() {
        let question = permission_question(&huge_write_request(20 * 1024 * 1024), None);
        let weight = serde_json::to_string(&question).unwrap().len();
        assert!(weight < 400 * 1024, "{weight} bytes stored and streamed");
        // What the card shows is the start of the text, with its marker.
        let shown = question["action"]["newText"].as_str().unwrap();
        assert!(shown.starts_with("www") && shown.ends_with('…'));
        assert_eq!(question["tool_call"]["toolCallId"], "call_1");
    }

    #[test]
    fn a_secret_across_the_questions_cut_is_masked_before_it() {
        // `KEY=` names the secret; the long value, secret first, is masked whole, then cut.
        let mut req = huge_write_request(10);
        let text = format!("API_KEY={KEY}{}", "w".repeat(200 * 1024));
        req.tool_call.fields.raw_input =
            Some(serde_json::json!({"file_path": "/w/.env", "content": text}));
        let question = permission_question(&req, None);
        let sent = serde_json::to_string(&question).unwrap();
        assert!(!sent.contains("AbCdEf"), "no part of the key");
    }

    mod held_to_the_card {
        use super::*;
        use crate::coding::approval_guard::changing_files::Files;
        use crate::coding::args::FileRead;

        fn edit_request() -> RequestPermissionRequest {
            request(
                Some("Edit a.rs"),
                vec![
                    opt("once", PermissionOptionKind::AllowOnce),
                    opt("no", PermissionOptionKind::RejectOnce),
                ],
            )
        }

        fn chosen(response: RequestPermissionResponse) -> String {
            match response.outcome {
                RequestPermissionOutcome::Selected(sel) => sel.option_id.to_string(),
                other => panic!("expected an option, got {other:?}"),
            }
        }

        /// A guard that remembers `a.rs` holding `one` for the request's call (`call_1`).
        fn guard_over(files: &Arc<Files>) -> Arc<ApprovalGuard> {
            files.set("a.rs", FileRead::Text("one".into()));
            let guard = ApprovalGuard::new();
            guard.bind(files.clone());
            let seen = std::collections::HashMap::from([(
                "a.rs".to_owned(),
                FileRead::Text("one".into()),
            )]);
            guard.shown_with("call_1", &seen);
            guard
        }

        #[tokio::test]
        async fn an_unchanged_file_lets_the_yes_through() {
            let files = Arc::new(Files::default());
            let guard = guard_over(&files);
            let (response, settlement) =
                answer_yes(Some(&guard), &Asked::new(&edit_request(), None), None).await;
            assert_eq!(chosen(response), "once");
            assert_eq!(settlement.status, ApprovalStatus::Approved);
            assert!(settlement.warnings.is_empty());
        }

        #[tokio::test]
        async fn a_file_that_changed_since_the_card_makes_the_yes_a_no_and_says_which() {
            let files = Arc::new(Files::default());
            let guard = guard_over(&files);
            files.set("a.rs", FileRead::Text("two".into()));
            let (response, settlement) =
                answer_yes(Some(&guard), &Asked::new(&edit_request(), None), None).await;
            assert_eq!(chosen(response), "no", "the agent is told no");
            assert_eq!(settlement.status, ApprovalStatus::Rejected);
            assert_eq!(settlement.warnings.len(), 1);
            assert_eq!(settlement.warnings[0].code, "approval_not_applied");
            assert_eq!(settlement.warnings[0].path.as_deref(), Some("a.rs"));
            assert_eq!(settlement.scope, None);
        }

        #[tokio::test]
        async fn a_file_that_is_gone_makes_the_yes_a_no() {
            let files = Arc::new(Files::default());
            let guard = guard_over(&files);
            files.set("a.rs", FileRead::Missing);
            let (response, settlement) =
                answer_yes(Some(&guard), &Asked::new(&edit_request(), None), None).await;
            assert_eq!(chosen(response), "no");
            assert_eq!(settlement.status, ApprovalStatus::Rejected);
        }

        #[tokio::test]
        async fn a_file_that_cannot_be_read_does_not_stop_the_yes() {
            let files = Arc::new(Files::default());
            let guard = guard_over(&files);
            files.set("a.rs", FileRead::Unreadable);
            let (response, settlement) =
                answer_yes(Some(&guard), &Asked::new(&edit_request(), None), None).await;
            assert_eq!(
                chosen(response),
                "once",
                "fails open: the person's answer stands"
            );
            assert_eq!(settlement.status, ApprovalStatus::Approved);
        }

        #[tokio::test]
        async fn with_no_guard_the_yes_goes_through_as_it_always_did() {
            let answer = serde_json::json!({"scope": "once", "note": "ok"});
            let (response, settlement) =
                answer_yes(None, &Asked::new(&edit_request(), None), Some(&answer)).await;
            assert_eq!(chosen(response), "once");
            assert_eq!(settlement.scope.as_deref(), Some("once"));
        }

        #[tokio::test]
        async fn a_refused_yes_reports_as_a_rejection_the_stream_can_show() {
            let files = Arc::new(Files::default());
            let guard = guard_over(&files);
            files.set("a.rs", FileRead::Text("two".into()));
            let (_, settlement) =
                answer_yes(Some(&guard), &Asked::new(&edit_request(), None), None).await;
            let settled = ApprovalSettled {
                hitl_id: Uuid::from_u128(5),
                tool_id: "call_1".into(),
                status: settlement.status,
                scope: settlement.scope,
                note: settlement.note,
                warnings: settlement.warnings,
            };
            let mut stream =
                crate::coding::events::EventStream::new("s".into(), "t".into(), "a".into());
            let events = stream.approval_settled(settled);
            let approval = serde_json::to_value(&events[0]).unwrap();
            assert_eq!(approval["status"], "rejected");
            assert_eq!(approval["chosen"], "reject");
            assert_eq!(approval["warnings"][0]["code"], "approval_not_applied");
            assert!(
                approval["warnings"][0]["message"]
                    .as_str()
                    .unwrap()
                    .contains("not applied")
            );
        }
    }

    #[test]
    fn the_agent_is_still_answered_with_the_original_option_ids() {
        let req = secret_request(false);
        let _ = permission_question(&req, None);
        let chosen = |response: RequestPermissionResponse| match response.outcome {
            RequestPermissionOutcome::Selected(sel) => sel.option_id.to_string(),
            other => panic!("expected an option, got {other:?}"),
        };
        assert_eq!(chosen(approve(&req)), "once");
        assert_eq!(chosen(deny(&req)), "no");
        let raw_input = req.tool_call.fields.raw_input.as_ref().unwrap().to_string();
        assert!(
            raw_input.contains(KEY) && raw_input.contains("hunter2"),
            "the request is not masked"
        );
    }

    #[test]
    fn the_stored_tool_name_is_masked() {
        assert_eq!(
            tool_label(&secret_request(true)),
            "curl -u admin:•••• https://x.test/api"
        );
    }

    #[test]
    fn option_names_are_masked_and_their_ids_and_kinds_are_not() {
        let mut req = secret_request(true);
        req.options = vec![PermissionOption::new(
            "always".to_owned(),
            format!("Always allow `{CURL}`"),
            PermissionOptionKind::AllowAlways,
        )];
        let question = permission_question(&req, None);
        assert_eq!(
            question["options"][0],
            serde_json::json!({
                "optionId": "always",
                "name": "Always allow `curl -u admin:•••• https://x.test/api`",
                "kind": "allow_always",
            })
        );
    }

    #[test]
    fn a_question_with_nothing_secret_is_unchanged() {
        use nasiko_acp_client::sdk::v1::schema::{Diff, ToolCallContent, ToolCallStatus, ToolKind};
        let mut fields = ToolCallUpdateFields::default();
        fields.title = Some("Edit /workspace/a.rs".to_owned());
        fields.kind = Some(ToolKind::Edit);
        fields.status = Some(ToolCallStatus::Pending);
        fields.raw_input =
            Some(serde_json::json!({"filepath": "/workspace/a.rs", "tokenizer": "bpe"}));
        fields.content = Some(vec![ToolCallContent::Diff(
            Diff::new("/workspace/a.rs", "fn b() {}\n").old_text("fn a() {}\n".to_owned()),
        )]);
        let req = RequestPermissionRequest::new(
            "ses_1".to_owned(),
            ToolCallUpdate::new("call_1".to_owned(), fields),
            vec![opt("once", PermissionOptionKind::AllowOnce)],
        );
        let tc = serde_json::to_value(&req.tool_call).unwrap();
        assert_eq!(
            permission_question(&req, None),
            serde_json::json!({
                "kind": "acp_tool_permission",
                "tool_name": tool_display_name(&tc),
                "action": permission_action(&tc),
                "tool_call": req.tool_call,
                "options": req.options,
            })
        );
    }

    #[test]
    fn a_subagents_request_is_named_on_its_question_and_keyed_with_it() {
        let subagents = TurnSubagents::default();
        subagents.set_root(&nasiko_acp_client::SessionId::new("root"));
        let announced = serde_json::from_value(serde_json::json!({
            "sessionId": "agent-1", "title": "Find the router"
        }))
        .unwrap();
        subagents.learn(&announced);
        let mut fields = ToolCallUpdateFields::default();
        fields.title = Some("Edit a.rs".to_owned());
        let from_child = RequestPermissionRequest::new(
            "agent-1".to_owned(),
            ToolCallUpdate::new("call_1".to_owned(), fields),
            vec![opt("once", PermissionOptionKind::AllowOnce)],
        );
        let asker = subagents.asker(&from_child.session_id);
        let mut question = permission_question(&from_child, None);
        name_asker(&mut question, asker.as_ref());
        assert_eq!(
            question["subagent"],
            serde_json::json!({ "id": "agent-1", "title": "Find the router" })
        );
        assert_eq!(
            question["tool_call"]["toolCallId"], "call_1",
            "the agent's own id"
        );
        assert_eq!(
            Asked::new(&from_child, asker.as_ref()).tool_id,
            "agent-1:call_1"
        );
        assert_eq!(
            crate::coding::events::approval_tool_id(&question),
            "agent-1:call_1",
            "the stream keys the card's call as the delegate does"
        );

        let from_root = request(Some("Edit a.rs"), vec![]);
        let root_asker = subagents.asker(&nasiko_acp_client::SessionId::new("root"));
        let mut root_question = permission_question(&from_root, None);
        name_asker(&mut root_question, root_asker.as_ref());
        assert!(root_question.get("subagent").is_none());
        assert_eq!(Asked::new(&from_root, None).tool_id, "call_1");
    }

    #[derive(Default)]
    struct RecordingSink(std::sync::Mutex<Vec<(&'static str, Uuid)>>);

    #[async_trait]
    impl PendingPermissionSink for RecordingSink {
        async fn set_pending(&self, hitl_id: Uuid, _tool_call_id: &str) {
            self.0.lock().unwrap().push(("set", hitl_id));
        }
        async fn clear_pending(&self, hitl_id: Uuid) {
            self.0.lock().unwrap().push(("clear", hitl_id));
        }
    }

    #[tokio::test]
    async fn the_pending_record_is_cleared_when_the_wait_is_abandoned() {
        let sink = Arc::new(RecordingSink::default());
        let id = Uuid::from_u128(7);
        let guard = PendingGuard {
            sink: sink.clone(),
            hitl_id: id,
            cleared: false,
        };
        // The waiting future is dropped mid-await, as when the ACP connection closes.
        let waiting = tokio::spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        });
        waiting.abort();
        let _ = waiting.await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(*sink.0.lock().unwrap(), vec![("clear", id)]);
    }

    #[tokio::test]
    async fn a_finished_wait_clears_the_record_once() {
        let sink = Arc::new(RecordingSink::default());
        let id = Uuid::from_u128(8);
        PendingGuard {
            sink: sink.clone(),
            hitl_id: id,
            cleared: false,
        }
        .finish()
        .await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(*sink.0.lock().unwrap(), vec![("clear", id)]);
    }
}
