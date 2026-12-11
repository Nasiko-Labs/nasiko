//! HITL resume dispatcher. Delivers a human's
//! answer back onto the same A2A `taskId`/`contextId` the agent paused on. Shape mirrors
//! `agents/build_worker.rs`: poll/notify, atomically claim one row, execute in a panic-isolated
//! spawned task.
//!
//! A claimed delivery either releases the claim for a retry or ends in a terminal `resume_status`:
//! `completed`, `failed`, `delivery_outcome_unknown`, or `agent_lost_task` when the agent no longer
//! holds the paused task (see `lost_task`). Each terminal write is metered right after it, through
//! `nasiko_hitl::observer`, onto the `nasiko.hitl.*` metrics (`telemetry/genai.rs`). Pauses are
//! counted where rows are inserted (`nasiko-hitl`'s store and `repo`), which also covers the MCP
//! gateway's `mcp_tool` rows; those resume through `nasiko-hitl`'s own dispatcher, not this one,
//! and that dispatcher meters its own outcomes through the same observer.

pub mod continuation;
mod lost_task;
pub(crate) mod typed_answer;

use std::time::Duration;

use futures::StreamExt;
use nasiko_flow::FlowContext;
use nasiko_hitl::{
    AUTH_OUTCOME_CONFIRMED, AUTH_OUTCOME_DENIED, AUTH_REPLY_AUTHORIZED, FailureKind, HitlOrigin,
    HitlRequest, NewHitlRequest, ResumeStatus,
};
use nasiko_types::a2a::{self as a2a, StreamDisposition};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::agent_resolver::{Caller, ResolveError, resolve_target};
use crate::agent_wake::AgentWake;
use crate::hitl::continuation::ContinuationGuard;
use crate::hitl::lost_task::is_task_not_found;
use crate::router::a2a_dispatch::{
    CLEAN_CLOSE_REASON, OrchestratorTurn, build_hitl_stream_data, build_pause_question,
    normalize_agent_event, orchestrator_stream, pause_kind, stream_cut_reason,
};
use crate::router::durable_recovery::{CutReplyRecovery, RECOVERY_NOTICE};
use crate::state::AppState;
use crate::telemetry::agent_request::RequestOutcome;

/// Delivery attempts before a resume gives up and `resume_status` becomes the terminal `failed`
/// (§3.2) — a pre-flight failure (connection refused, DNS, timeout) releases the lease and
/// retries via the next poll until this cap is hit.
const MAX_RESUME_ATTEMPTS: i32 = 5;
/// Shorthand for every retryable `mark_resume_failed` call site below — see
/// [`FailureKind`]'s own doc comment for why this replaced a bare `MAX_RESUME_ATTEMPTS` argument.
const RETRYABLE: FailureKind = FailureKind::Retryable {
    max_attempts: MAX_RESUME_ATTEMPTS,
};
/// `deliver()`'s own agent request timeout — see `build_req`'s doc comment below. The claim
/// lease (`lease_secs`) must always exceed this by a safety margin, or a slow-but-healthy agent
/// turn lets a second replica steal the lease mid-delivery and re-send the human's answer a
/// second time, double-executing whatever the agent does with it.
const AGENT_RESUME_REQUEST_TIMEOUT_SECS: i64 = 300;
/// `flow_steps.status` of a paused step whose answer reached the agent.
const RESUMED_FLOW_STEP_STATUS: &str = "resumed";
/// `flow_steps.status` of a paused step whose agent no longer held the task: the step never ran
/// on, which `failed` says and `resumed` would contradict.
const LOST_TASK_FLOW_STEP_STATUS: &str = "failed";
/// Pause before re-sending a resume the agent answered with "task not found" - long enough for a
/// restarting replica or a round-robin Service to settle, short enough that a genuinely lost task
/// is concluded within seconds.
const LOST_TASK_REDELIVERY_BACKOFF: Duration = Duration::from_millis(500);
/// How long a claim is honored before another dispatcher process may steal it (§3.2's exact
/// claim query, implemented in `HitlStore::claim_for_resume`). Sourced from the same
/// `HITL_RESUME_LEASE_MINUTES` knob the sibling `mcp_tool` dispatcher uses
/// (`nasiko_hitl::dispatcher::DispatcherConfig::effective_lease_minutes`) — this dispatcher
/// claims exactly once per delivery attempt (unlike that one, which holds a single claim across
/// its own in-process retry loop). Within one claim only the "task not found" re-sends repeat the
/// request, so the floor is `HITL_LOST_TASK_RETRIES + 1` request timeouts plus their backoffs and
/// a margin.
fn lease_secs(config: &nasiko_config::Config) -> i64 {
    let posts = i64::from(config.hitl_lost_task_retries) + 1;
    let worst_delivery = posts * AGENT_RESUME_REQUEST_TIMEOUT_SECS
        + (posts - 1) * LOST_TASK_REDELIVERY_BACKOFF.as_secs().max(1) as i64;
    (config.hitl_resume_lease_minutes * 60).max(worst_delivery + 60)
}
/// Concurrent in-flight deliveries, mirroring `build_worker::run`'s own `tasks` cap on the same
/// claim/spawn shape. `deliver()` can drive an entire ReAct turn for an `orchestrator`-origin row
/// (tens of seconds), so awaiting each claimed row before claiming the next — as the drain loop
/// used to — let one user's slow resume block every other pending HITL answer, and delayed the
/// `expire_stale` sweep in the same loop iteration.
const MAX_CONCURRENT_DELIVERIES: usize = 8;

/// RAII close for the `flows` row `deliver()` opens for its own resume `flow_ctx` — same shape as
/// `ContinuationGuard` above: created right after the row is inserted, so every exit path out of
/// `deliver()` closes it, not just the ones an author remembered to. `record_resume_trail` closes
/// the row with the precise disposition-derived status on the normal path; this guard's `Drop` is
/// only ever a backstop for an early return that never reaches that point (a pre-flight HTTP
/// failure, a non-2xx response, an unclassifiable reply) — the `WHERE status = 'running'` makes it
/// a no-op once `record_resume_trail` has already closed the row. Without this, `flows.status =
/// 'running'` (plus its `flow_participants` row) is exactly what authorizes the resumed agent to
/// call `/api/mcp` with this traceparent (`mcp/handlers/gateway.rs`) — an early return used to
/// leave that window open indefinitely.
struct ResumeFlowCloser {
    db: sqlx::PgPool,
    flow_id: String,
}

impl Drop for ResumeFlowCloser {
    fn drop(&mut self) {
        let db = self.db.clone();
        let flow_id = std::mem::take(&mut self.flow_id);
        tokio::spawn(async move {
            let _ = sqlx::query(
                r#"UPDATE flows SET status = 'failed',
                   duration_ms = EXTRACT(EPOCH FROM (now() - created_at))::bigint * 1000,
                   completed_at = now()
                   WHERE flow_id = $1 AND status = 'running'"#,
            )
            .bind(&flow_id)
            .execute(&db)
            .await;
        });
    }
}

/// Spawned once at server startup (`state.rs::from_config_with_db`), same as the build worker.
pub async fn run(state: AppState, mut notify: mpsc::Receiver<()>) {
    tracing::info!("hitl dispatcher: started");
    // Tracks in-flight `deliver()` calls across poll cycles so a slow delivery never blocks
    // claiming (or delivering) everything else — see `MAX_CONCURRENT_DELIVERIES`'s doc comment.
    let mut deliveries: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
    let lease_secs = lease_secs(&state.config);
    loop {
        tokio::select! {
            msg = notify.recv() => {
                if msg.is_none() {
                    // Sender was dropped — server is shutting down.
                    tracing::info!("hitl dispatcher: notification channel closed, exiting");
                    return;
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }

        match state.hitl_store.expire_stale().await {
            Ok(0) => {}
            Ok(n) => tracing::info!(count = n, "hitl dispatcher: expired stale pending rows"),
            Err(e) => tracing::error!(%e, "hitl dispatcher: expire_stale error"),
        }

        // Drain: keep claiming while a delivery slot is free and the queue has a claimable row,
        // same pattern as `build_worker::run`. Claim runs here in the worker loop (minimal, no
        // panic risk); delivery runs in a spawned task tracked by `deliveries`, concurrently with
        // every other in-flight one, so a panicking or merely slow delivery can't take the
        // dispatcher down or stall the rest of the queue.
        while deliveries.len() < MAX_CONCURRENT_DELIVERIES {
            let claimed = match state.hitl_store.claim_for_resume(lease_secs).await {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(e) => {
                    tracing::error!(%e, "hitl dispatcher: claim error");
                    break;
                }
            };

            let state_clone = state.clone();
            deliveries.spawn(async move { deliver(state_clone, claimed).await });
        }

        // Reap whatever has finished without blocking this tick — a still-running delivery is
        // simply left in `deliveries` and picked up on a later iteration. The row's lease is
        // still held on a panic; §3.2's MVP-scope note: a crash mid-window sticks visibly until
        // Phase 9's recovery sweep ships — not silently lost.
        while let Some(result) = deliveries.try_join_next() {
            if let Err(e) = result
                && e.is_panic()
            {
                tracing::error!("hitl dispatcher: delivery task panicked");
            }
        }
    }
}

/// Reports a terminal outcome the moment it has been written, so it is counted before any
/// follow-up work (an orchestrator turn can run for tens of seconds) and so its resume duration
/// ends at the write, not at the end of that work.
fn meter_outcome(row: &HitlRequest, outcome: ResumeStatus) {
    nasiko_hitl::observer::resume_finished(row, outcome, chrono::Utc::now());
}

/// Records a failed delivery and, when that failure was the terminal one (the cap was reached or
/// it was permanent), meters it. A retryable failure that leaves the row `not_started` is not an
/// outcome yet.
async fn fail_resume(state: &AppState, row: &HitlRequest, error: &str, failure: FailureKind) {
    match state
        .hitl_store
        .mark_resume_failed(row.id, error, failure)
        .await
    {
        Ok(ResumeStatus::Failed) => meter_outcome(row, ResumeStatus::Failed),
        Ok(_) => {}
        Err(e) => tracing::error!(
            id = %row.id, %e,
            "hitl dispatcher: could not record the failed delivery; the claim lapses with its lease"
        ),
    }
}

/// Takes the row out of the claimable pool as `delivery_outcome_unknown` because the agent may
/// already have acted on the answer, so a retry could double-deliver it. `reason` is stored in
/// `resume_last_error` so an operator can see why the outcome is unknown.
async fn quarantine_unknown(state: &AppState, row: &HitlRequest, reason: &str) {
    if let Err(e) = state.hitl_store.mark_resume_unknown(row.id, reason).await {
        tracing::error!(
            id = %row.id, %e,
            "hitl dispatcher: mark_resume_unknown itself failed - row stays reclaimable once its \
             lease expires, reopening the double-delivery this call exists to prevent"
        );
        return;
    }
    meter_outcome(row, ResumeStatus::DeliveryOutcomeUnknown);
}

/// Records that the agent received the answer. If the write fails the agent already has the
/// resume, so retrying would deliver it a second time (a duplicate MAF job for that origin):
/// the row is quarantined as unknown instead.
async fn complete_resume(state: &AppState, row: &HitlRequest) {
    match state.hitl_store.mark_resume_completed(row.id).await {
        Ok(()) => meter_outcome(row, ResumeStatus::Completed),
        Err(e) => {
            tracing::error!(
                id = %row.id, %e,
                "hitl dispatcher: resume delivered but mark_resume_completed failed - marking \
                 delivery outcome unknown to avoid re-delivering to the agent"
            );
            quarantine_unknown(
                state,
                row,
                &format!("resume delivered but recording completion failed: {e}"),
            )
            .await;
        }
    }
}

async fn deliver(state: AppState, row: HitlRequest) {
    // Ties the continuation buffer's lifetime to this whole call frame, from the very first line —
    // every return path below, including the early-return guards ahead of the task_id/context_id
    // check, marks it terminal on drop (see `ContinuationGuard`'s own doc comment). A reconnect
    // that finds a buffer for `row.id` still non-terminal, with none of these early returns having
    // fired, cannot yet distinguish "still in flight" from "never dispatched at all" purely from
    // the buffer's own existence — `reconnect_stream` rejects a still-`pending` row before ever
    // calling `watch()`, so that ambiguity never actually reaches a client.
    let continuation = ContinuationGuard::open(&state.continuation_events, row.id).await;

    // If this row mirrors a real `mcp_tool` pause (`question.metadata.hitl_request_id` — set
    // when an agent maps an MCP-gateway-detected auth_required/tool_approval onto its own A2A
    // pause, e.g. a `create_issue_via_connector`-style escalation), alias that id onto this
    // row's own buffer too. A reconnecting client uses whichever id `resolve_display_row`
    // showed it — the *real* mcp_tool row's id — but `deliver()` only ever runs on *this* row;
    // without this, that reconnect finds no buffer at all. Doing it here, unconditionally,
    // covers both ways the mcp_tool row can get resolved: the manual `/resolve` endpoint
    // (`router/hitl.rs::auto_resolve_linked_direct_chat_row` already aliases there too — a
    // harmless redundant alias in that case, just earlier) and Nasiko's own OAuth-callback
    // auto-resolve (`oss/hitl/src/repo.rs::resolve_linked_direct_chat_mirror`), which runs
    // inside `nasiko-mcp-gateway` with no access to `continuation_events` at all and could
    // never alias anything itself — that path previously left this row correctly resolved
    // (the agent really does resume) but permanently unreconnectable.
    if let Some(mcp_row_id) = row
        .question
        .pointer("/metadata/hitl_request_id")
        .and_then(|v| v.as_str())
        .and_then(|s| Uuid::parse_str(s).ok())
    {
        // Same guard `resolve_display_row` (`oss/hitl/src/store.rs`) applies before trusting this
        // same agent-controlled pointer — `row.question` is an untrusted A2A response echoed
        // straight from the agent, so without this an agent can stamp any UUID here and alias
        // another user's `hitl_requests.id` onto this row's buffer, letting that user's own
        // reconnect read this agent's output (the #383 mirror-hijack family).
        let linked = state.hitl_store.get(mcp_row_id).await;
        if matches!(
            linked,
            Ok(Some(ref mirror)) if nasiko_hitl::is_valid_mcp_mirror_link(mirror, row.owner_user_id, row.agent_id)
        ) {
            state.continuation_events.alias(mcp_row_id, row.id).await;
        }
    }

    // `claim_for_resume` has no attempts cap of its own — a row only reaches this many attempts
    // by surviving past every prior attempt's own cap check without a clean completed/failed
    // outcome, i.e. the dispatcher process itself crashed mid-delivery on each one. A clean
    // HTTP/parse failure already self-terminates via `mark_resume_failed`'s cap check, so this
    // guard only ever fires for that crash case — surface it distinctly rather than retrying
    // forever. Strictly `>`, not `>=`: `claim_for_resume` already incremented
    // `resume_dispatch_attempts` for *this* claim, so `>= MAX_RESUME_ATTEMPTS` would bail out
    // on the final legitimate attempt before ever trying it. An ordinary (non-crash) failure on
    // that final attempt still self-terminates via `mark_resume_failed`'s own `>=` cap check,
    // which flips `resume_status` to `failed` and makes the row unclaimable — so attempts can
    // only exceed the cap here via the crash path this guard exists for.
    if row.resume_dispatch_attempts > MAX_RESUME_ATTEMPTS {
        tracing::warn!(
            id = %row.id,
            attempts = row.resume_dispatch_attempts,
            "hitl dispatcher: giving up after repeated crash-interrupted attempts"
        );
        quarantine_unknown(
            &state,
            &row,
            &format!(
                "gave up after {} crash-interrupted resume attempts",
                row.resume_dispatch_attempts
            ),
        )
        .await;
        return;
    }
    if row.origin == HitlOrigin::Maf {
        return deliver_maf(&state, row).await;
    }
    if !matches!(
        row.origin,
        HitlOrigin::DirectChat | HitlOrigin::AgentProxy | HitlOrigin::Orchestrator
    ) {
        // Unreachable today — NOT because nothing creates `mcp_tool` rows (it does:
        // `repo::create_pending_tool_approval`/`create_pending_auth_required`), but because this
        // dispatcher's own `claim_for_resume` (`store.rs`) is scoped to exclude `origin =
        // 'mcp_tool'` in the first place — `oss/hitl`'s own separate dispatcher claims those
        // instead. Defensive, not a real path; stays correct only as long as that query's origin
        // list is never widened to include `mcp_tool` without updating this arm too.
        tracing::warn!(id = %row.id, origin = ?row.origin, "hitl dispatcher: unsupported origin");
        fail_resume(
            &state,
            &row,
            "origin not yet supported by the resume dispatcher",
            FailureKind::Permanent,
        )
        .await;
        return;
    }
    let (Some(task_id), Some(context_id)) = (row.task_id.clone(), row.context_id.clone()) else {
        fail_resume(
            &state,
            &row,
            "row is missing task_id/context_id",
            FailureKind::Permanent,
        )
        .await;
        return;
    };

    // `Err` (a transient DB blip) and `Ok(None)` (the agent row is genuinely gone) are distinct
    // outcomes — collapsing them via `.ok().flatten()` used to record "agent no longer exists" for
    // a momentary connection failure too, a false and undiagnosable reason for what's really a
    // retryable transport problem.
    let agent_name = match sqlx::query_scalar::<_, String>("SELECT name FROM agents WHERE id = $1")
        .bind(row.agent_id)
        .fetch_optional(&state.db)
        .await
    {
        Ok(name) => name,
        Err(e) => {
            fail_resume(
                &state,
                &row,
                &format!("database error resolving agent name: {e}"),
                RETRYABLE,
            )
            .await;
            return;
        }
    };
    let Some(agent_name) = agent_name else {
        fail_resume(&state, &row, "agent no longer exists", RETRYABLE).await;
        return;
    };

    // Reuse the original flow if it was stashed in `resume_state` at pause time — the
    // agent's OTel auto-instrumentation already carries this trace_id on every outbound
    // call, so reopening the same flow means the agent's MCP and LLM-router calls pass
    // the `traceparent → live flow` check with zero agent-side changes. Falls back to a
    // fresh root flow for rows created before this stash was added.
    let flow_ctx = row
        .resume_state
        .get("flow_id")
        .and_then(|v| v.as_str())
        .map(|fid| FlowContext {
            flow_id: fid.to_string(),
            parent_span_id: FlowContext::generate_span_id(),
        })
        .unwrap_or_else(FlowContext::new_root);
    let agent_id_str = row.agent_id.to_string();
    state.flow_guard.init_flow(&flow_ctx, &agent_name).await;
    if let Err(rejection) = state.flow_guard.check(&flow_ctx, &agent_id_str).await {
        fail_resume(
            &state,
            &row,
            &format!("flow guard rejected resume: {rejection}"),
            RETRYABLE,
        )
        .await;
        return;
    }
    if let Err(rejection) = state
        .flow_guard
        .record_invocation(&flow_ctx, &agent_id_str)
        .await
    {
        fail_resume(
            &state,
            &row,
            &format!("flow guard rejected resume: {rejection}"),
            RETRYABLE,
        )
        .await;
        return;
    }

    // Woken, then resolved by kind, so resuming a pause on a parked agent wakes it first. After
    // the flow guard, so a resume it rejects never wakes anything.
    if let Err(refusal) = state
        .agent_wake
        .before_forward_or_decline(row.agent_id, Some(&flow_ctx.flow_id))
        .await
    {
        // A declined start is not a failed delivery: the human's answer waits for it to pass
        // instead of running down the attempts.
        let failure = if refusal.declined {
            FailureKind::Declined
        } else {
            RETRYABLE
        };
        fail_resume(
            &state,
            &row,
            &format!(
                "agent '{agent_name}' cannot be reached: {}",
                refusal.message
            ),
            failure,
        )
        .await;
        return;
    }
    let caller = Caller {
        flow_id: Some(flow_ctx.flow_id.clone()),
    };
    let target = match resolve_target(&state, row.agent_id, &caller).await {
        Ok(resolved) => match resolved.into_forward_target() {
            Some(target) => target,
            None => {
                fail_resume(
                    &state,
                    &row,
                    "a harness agent has no endpoint to resume against",
                    FailureKind::Permanent,
                )
                .await;
                return;
            }
        },
        // The agent is gone: no retry brings it back.
        Err(e @ ResolveError::NotFound) => {
            fail_resume(&state, &row, &e.client_message(), FailureKind::Permanent).await;
            return;
        }
        Err(e) => {
            fail_resume(&state, &row, &e.client_message(), RETRYABLE).await;
            return;
        }
    };

    // Register this resume as a live flow in the MCP-gateway sense (Postgres `flows` +
    // `flow_participants`) — a completely separate bookkeeping system from the FlowGuard
    // cascade-limit check just above, which never touches these tables. Without this, the
    // resumed agent's own MCP tool calls (e.g. retrying the exact call a human just approved)
    // 403 with "traceparent does not resolve to a live flow": `flow_ctx` is a brand-new root
    // flow that no dispatch path had ever registered here (confirmed live — HITL_PR342-style
    // regression). Mirrors every other dispatch site's flows insert (`agent_proxy.rs`,
    // `a2a_dispatch.rs`, `maf/executor.rs::register_flow`).
    //
    // `metadata.context_id` carries `row.context_id` (the agent's OWN, private A2A context —
    // never a `chat_sessions` row) purely for observability/debugging, mirroring
    // `agent_proxy.rs`'s convention of stamping the sticky key onto `flows.metadata`.
    // Retry-matching works via `flows.session_id`. `nasiko_mcp_gateway::session::resolve_context_id`
    // resolves a tools/call's session by looking up `flows.session_id` for the CALLING trace_id
    // (flow_id), falling back to the trace_id itself only when no row exists.
    //
    // `row.chat_session_id` is the real, existing `chat_sessions` row every `Orchestrator`-origin
    // mirror in this chain carries forward (`NewHitlRequest::orchestrator`/
    // `persist_direct_chat_pause`) — mapping that resume's fresh flow_id to THAT is what lets
    // retries resolve to the SAME session the original ask did. `AgentProxy`/`DirectChat` rows
    // carry no separate `chat_session_id` at all: for those there's no distinct
    // orchestrator-level session, so `context_id` already IS the stable id.
    let stable_session_id = stable_session_id(&row).unwrap_or(&context_id);
    if let Err(e) = sqlx::query(
        r#"INSERT INTO flows (flow_id, user_id, root_agent_id, root_agent_name, title, status, metadata, session_id)
           VALUES ($1, $2, $3, $4, $5, 'running', $6, $7)
           ON CONFLICT (flow_id) DO UPDATE
              SET status = 'running', completed_at = NULL"#,
    )
    .bind(&flow_ctx.flow_id)
    .bind(row.owner_user_id)
    .bind(row.agent_id)
    .bind(&agent_name)
    .bind("HITL resume")
    .bind(serde_json::json!({ "context_id": context_id }))
    .bind(stable_session_id)
    .execute(&state.db)
    .await
    {
        tracing::warn!(
            error = %e, id = %row.id, flow_id = %flow_ctx.flow_id,
            "hitl resume: failed to register the resume flow — the agent's own MCP calls during \
             this resume may 403"
        );
    }
    // See `ResumeFlowCloser`'s own doc comment — must be created right after the insert above so
    // every return between here and the end of this function closes the row it just opened.
    let _flow_closer = ResumeFlowCloser {
        db: state.db.clone(),
        flow_id: flow_ctx.flow_id.clone(),
    };
    crate::flows::record_participant(&state.db, &flow_ctx.flow_id, row.agent_id).await;

    let answer = answer_text(&row);
    let req_body = nasiko_types::a2a::build_stream_request_for_task(&answer, &context_id, &task_id);

    // Reused for the initial send and (non-streaming path only) the one-shot `message/send`
    // retry — `AGENT_RESUME_REQUEST_TIMEOUT_SECS`, not the shared client's 60s default: agent
    // turns can be slow (mirrors `maf/executor.rs::post_a2a_request`, the other call site that
    // talks to an agent on a human's behalf).
    //
    // No per-request MCP credential is forwarded: the agent authenticates to `/api/mcp` with its
    // own deploy-time MCP_GATEWAY_TOKEN (docs/MCP_GATEWAY_AGENT_AUTH.md).
    //
    // Forwards `traceparent` from `flow_ctx` — every other inter-agent call site
    // (`agent_proxy.rs`, `a2a_dispatch.rs`) does the same. Without it, an agent whose own
    // downstream tool calls key retry-approval matching off the request's trace id (MCP's
    // `resolve_tool_approval_retry`, keyed by `traceparent`'s trace id) never sees the resumed
    // call as a continuation of the original one that was just approved — every retry looks
    // like a brand new, never-before-seen call, so a human approving a tool call for the
    // orchestrator's sub-agent sees the exact same tool-approval prompt again on the very next
    // step, forever.
    let build_req = |body: &nasiko_types::a2a::JsonRpcRequest| {
        let mut req = state
            .agent_client
            .post(&target.url)
            .timeout(Duration::from_secs(
                AGENT_RESUME_REQUEST_TIMEOUT_SECS as u64,
            ))
            .header("A2A-Version", nasiko_types::a2a::A2A_VERSION_HEADER_VALUE)
            .header(
                nasiko_agent_proxy::headers::HEADER_TRACEPARENT,
                crate::telemetry::traceparent_for(&flow_ctx),
            )
            .json(body);
        // Whatever `forwarding_endpoint()` asked to have attached (the injection proxy's own
        // `Authorization` credential when memory is enabled; empty otherwise).
        for (name, value) in &target.headers {
            req = req.header(name, value);
        }
        req
    };

    // A "task not found" answer is re-sent a bounded number of times before it concludes anything:
    // a round-robin Service can route the resume to a replica that never saw the task while
    // another replica holds it (see `lost_task`).
    let mut redeliveries = 0u32;
    let attempt = loop {
        // Each delivery is one request in flight to the agent; the backoff between redeliveries
        // is not.
        let mut in_flight = state.genai_metrics.begin_agent_request(&agent_id_str);
        // A durable agent's reply cut off mid-task is recovered within this send's own budget.
        let mut recovery = CutReplyRecovery::new(
            state.clone(),
            row.agent_id,
            flow_ctx.flow_id.clone(),
            crate::telemetry::traceparent_for(&flow_ctx),
            tokio::time::Instant::now()
                + Duration::from_secs(AGENT_RESUME_REQUEST_TIMEOUT_SECS as u64),
        )
        .with_context(&context_id, chrono::Utc::now());
        let attempt = post_resume(
            &build_req,
            &req_body,
            &task_id,
            &context_id,
            &answer,
            &continuation,
            &mut recovery,
        )
        .await;
        in_flight.set_outcome(resume_attempt_outcome(&attempt));
        drop(in_flight);
        let exhausted = redeliveries >= state.config.hitl_lost_task_retries;
        if !matches!(attempt, ResumeAttempt::TaskNotFound) || exhausted {
            break attempt;
        }
        redeliveries += 1;
        tracing::info!(
            id = %row.id, agent_id = %row.agent_id, redeliveries,
            "hitl dispatcher: the agent reported the paused task as not found; re-sending the resume"
        );
        tokio::time::sleep(LOST_TASK_REDELIVERY_BACKOFF).await;
    };
    let posts = redeliveries + 1;
    // Matches `agent_proxy.rs`'s own placement: one invocation in, one return out, regardless
    // of the agent's own business outcome (paused/failed/completed) below.
    if !matches!(attempt, ResumeAttempt::SendFailed(_)) {
        state.flow_guard.record_return(&flow_ctx).await;
    }
    let (disposition, last_data, reply_text) = match attempt {
        ResumeAttempt::Reply(terminal) => terminal,
        ResumeAttempt::SendFailed(error) => {
            // Pre-flight failure - never left Nasiko. Retried via the lease under the cap.
            fail_resume(
                &state,
                &row,
                &format!("agent request failed: {error}"),
                RETRYABLE,
            )
            .await;
            return;
        }
        ResumeAttempt::HttpFailure(status) => {
            fail_resume(&state, &row, &format!("agent HTTP {status}"), RETRYABLE).await;
            return;
        }
        ResumeAttempt::TaskNotFound => {
            // The agent no longer knows the task, so it is not open work for the reaper either.
            crate::agents::open_tasks::clear(&state.db, row.agent_id, &task_id).await;
            return finish_agent_lost_task(&state, &row, &flow_ctx, &agent_name, posts).await;
        }
        ResumeAttempt::Unclassified(reason) => {
            // By this point the HTTP response was already received - the agent has the resumed
            // message and may already have acted on it before the transport broke mid-body
            // (`consume_sse_to_terminal`'s stream error) or the reply failed to parse
            // (`consume_json_to_terminal`'s JSON parse error). Unlike the true
            // pre-flight failures above, retrying here would re-POST the human's answer to an
            // agent that may have already consumed and acted on it once, double-executing it.
            // Same reasoning as `mark_resume_completed`'s own failure handling just below:
            // `mark_resume_unknown` takes the row out of the claimable pool instead of leaving it
            // reclaimable once the lease expires.
            tracing::error!(
                id = %row.id, %reason,
                "hitl dispatcher: agent response could not be classified after the request was \
                 already sent - marking delivery outcome unknown rather than retrying, to avoid \
                 re-delivering to the agent"
            );
            quarantine_unknown(&state, &row, &reason).await;
            return;
        }
    };

    // The resumed task's last state: a finished one clears its open-task row, a follow-up pause
    // keeps the agent from being parked while it waits.
    if let Some(event) = last_data
        .as_deref()
        .and_then(|data| serde_json::from_str::<serde_json::Value>(data).ok())
    {
        crate::agents::open_tasks::note_response(&state.db, row.agent_id, &event).await;
    }

    // Delivery succeeded — a response was received and classified — regardless of the agent's
    // own business outcome (§3.2: "peer confirmed receipt").
    complete_resume(&state, &row).await;
    record_resume_trail(&state, disposition, &flow_ctx).await;
    // Unconditional on `disposition`: the agent received the answer, which is what ends the pause.
    // A follow-up pause gets its own row and its own step in its own flow.
    close_resumed_flow_step(&state, &row, &agent_name, RESUMED_FLOW_STEP_STATUS).await;

    if disposition != StreamDisposition::Paused {
        if row.origin == HitlOrigin::Orchestrator {
            // Unlike direct_chat/agent_proxy, the sub-agent's reply isn't the final answer here —
            // it needs to go back through the ReAct loop for the LLM to reason over, not be shown
            // to the user directly.
            trigger_new_orchestrator_turn(&state, &row, &agent_name, reply_text, &continuation)
                .await;
        } else {
            // A follow-up pause (below) gets its own row and its own future resolution instead —
            // nothing final to show in chat history yet.
            persist_resume_reply(&state, &row, &context_id, reply_text).await;
        }
    }

    if disposition == StreamDisposition::Paused {
        // Sequential HITL (§3.5): the resumed task paused again. New row, same task/context.
        // `last_data` is structurally guaranteed `Some` here — both `consume_sse_to_terminal` and
        // `consume_json_to_terminal` only ever return a `Paused` disposition alongside the exact
        // payload that produced it. Defaulting a genuinely missing payload to `{}` used to build a
        // contentless approval card — an empty prompt shown to the human with a defaulted kind
        // (found in review); skipping the follow-up pause and logging is strictly better than
        // asking a human an empty question.
        let Some(data) = last_data.as_deref() else {
            tracing::error!(
                id = %row.id,
                "hitl dispatcher: Paused disposition with no last_data — this should be \
                 impossible by construction; skipping the follow-up pause rather than showing the \
                 human an empty question"
            );
            return;
        };
        let question = build_pause_question(data);
        let kind = pause_kind(data);
        let new_row = match row.origin {
            HitlOrigin::AgentProxy => Some(NewHitlRequest::agent_proxy(
                kind,
                row.agent_id,
                row.owner_user_id,
                task_id,
                context_id,
                question,
            )),
            HitlOrigin::Orchestrator => match row.chat_session_id.clone() {
                Some(chat_session_id) => Some(NewHitlRequest::orchestrator(
                    kind,
                    row.agent_id,
                    row.owner_user_id,
                    task_id,
                    context_id,
                    chat_session_id,
                    question,
                )),
                // Guaranteed `Some` by construction (`NewHitlRequest::orchestrator` always sets
                // it) — but converting that impossibility into `unwrap_or_default()`'s `""` used
                // to guarantee a *different*, real failure: `hitl_requests.chat_session_id` has an
                // FK to `chat_sessions(session_id)`, so `create` below would fail outright on
                // every single call if this branch were ever actually reached (found in review).
                // An early, logged skip is strictly better than turning an unreachable case into a
                // broken one.
                None => {
                    tracing::error!(
                        id = %row.id,
                        "hitl dispatcher: orchestrator-origin row has no chat_session_id — this \
                         should be impossible by construction; skipping the follow-up pause \
                         rather than writing a row that would violate the chat_sessions FK"
                    );
                    None
                }
            },
            // Propagate `chat_session_id` from the row that just resolved: it belongs to the
            // same web-chat session as the whole multi-turn exchange, and only the very first
            // pause in a chain has it threaded in from `a2a_dispatch.rs` — every later round in
            // the same chain is built here, not there, so this is the only place it can carry
            // forward from.
            _ => Some(
                NewHitlRequest::direct_chat(
                    kind,
                    row.agent_id,
                    row.owner_user_id,
                    task_id,
                    context_id,
                    question,
                )
                .with_chat_session_id(row.chat_session_id.clone()),
            ),
        };
        let Some(new_row) = new_row else {
            return;
        };
        match state.hitl_store.create(new_row).await {
            Ok(created) => {
                // Stash the resume's flow_id so a second resume can reopen the same
                // flow (same rationale as `persist_direct_chat_pause`).
                let _ = sqlx::query(
                    "UPDATE hitl_requests SET resume_state = resume_state || $2 WHERE id = $1",
                )
                .bind(created.id)
                .bind(serde_json::json!({ "flow_id": &flow_ctx.flow_id }))
                .execute(&state.db)
                .await;
                // The frontend discovers HITL #2 from the reconnected A2A stream itself, not by
                // polling `/messages` — same synthetic-frame shape `build_hitl_stream_event`
                // already layers onto a live turn's own SSE (§11.2), reused here via
                // `build_hitl_stream_data` rather than duplicated. Reads `task_id`/`context_id`
                // back off `created` (not the locals above, already moved into the constructor
                // call) — same values either way, the row was built from them.
                let created_task_id = created.task_id.clone().unwrap_or_default();
                let created_context_id = created.context_id.clone().unwrap_or_default();
                // Matches `a2a_dispatch.rs`'s original-pause convention: only the orchestrator
                // origin names the agent (it can delegate to several; direct_chat/agent_proxy are
                // always a conversation with the one agent already on screen, so naming it again
                // would be redundant there, not wrong — but consistency with the first pause in
                // the chain is what this is restoring).
                let agent_for_frame =
                    (row.origin == HitlOrigin::Orchestrator).then_some(agent_name.as_str());
                let data = build_hitl_stream_data(
                    &state.hitl_store,
                    &created_task_id,
                    &created_context_id,
                    &created,
                    agent_for_frame,
                )
                .await;
                continuation.push(data);
            }
            Err(e) => {
                tracing::error!(id = %row.id, %e, "hitl dispatcher: failed to persist the follow-up pause");
            }
        }
    }
}

/// The agent answered every one of `posts` resume attempts with "no such task" (see `lost_task`):
/// its paused task is gone, so the human's answer reached nothing. Records the terminal `agent_lost_task` and closes
/// out the resume's trail the way an ordinary failed reply would.
///
/// Not retried: re-sending the answer cannot find a task that is gone, so unlike an unclassifiable
/// reply (`mark_resume_unknown`) there is no double delivery to avoid. Not treated as a reply
/// either: nothing is saved to the chat and nothing is fed back to the orchestrator, because there
/// is nothing to relay. Clients learn of it from `resume_status` and tell the requester that the
/// answer was not delivered and they can ask again.
async fn finish_agent_lost_task(
    state: &AppState,
    row: &HitlRequest,
    flow_ctx: &FlowContext,
    agent_name: &str,
    posts: u32,
) {
    tracing::warn!(
        id = %row.id, agent_id = %row.agent_id, task_id = ?row.task_id, posts,
        "hitl dispatcher: the agent no longer holds the paused task, so the human's answer could \
         not be delivered"
    );
    let recorded = match state
        .hitl_store
        .mark_resume_agent_lost_task(
            row.id,
            row.resume_dispatch_attempts,
            &lost_task::describe(posts),
        )
        .await
    {
        Ok(recorded) => recorded,
        Err(e) => {
            // Left to retry: the claim lapses with its lease and the answer is sent again, which
            // is harmless here (the agent has no task for it to land on) and ends up back in this
            // function.
            tracing::error!(
                id = %row.id, %e,
                "hitl dispatcher: could not record agent_lost_task; the row stays claimed until \
                 its lease lapses, then is retried"
            );
            return;
        }
    };
    if !recorded {
        // Another claim owns the row now (this attempt's lease lapsed): it reports the outcome,
        // and closing the trail or the flow step here could contradict what it recorded.
        tracing::warn!(
            id = %row.id,
            "hitl dispatcher: agent_lost_task not recorded, the row is no longer this claim's"
        );
        return;
    }
    meter_outcome(row, ResumeStatus::AgentLostTask);
    record_resume_trail(state, StreamDisposition::Failed, flow_ctx).await;
    // The paused step never ran on, so it is `failed`, not `resumed`.
    close_resumed_flow_step(state, row, agent_name, LOST_TASK_FLOW_STEP_STATUS).await;
}

/// MAF resume. Unlike `deliver()`'s direct-chat
/// path above, this never talks to the agent itself — it hands off to the existing MAF worker
/// (`oss/orchestrator/src/maf/worker.rs`) by re-`XADD`ing to the same Redis stream it already
/// reads, carrying a continuation marker (`resume_step_index`/`resume_task_id`/`resume_answer`).
/// The worker owns the actual agent call, LLM extraction, and continuation logic — "delivered"
/// here means "the continuation job was durably enqueued" (the Redis `XADD` was acked), the
/// stated confirmation-of-receipt for this origin.
async fn deliver_maf(state: &AppState, row: HitlRequest) {
    let (Some(task_id), Some(execution_id)) = (row.task_id.clone(), row.maf_execution_id) else {
        fail_resume(
            state,
            &row,
            "row is missing task_id/maf_execution_id",
            FailureKind::Permanent,
        )
        .await;
        return;
    };
    let Some(step_index) = row.maf_step_index else {
        fail_resume(
            state,
            &row,
            "row is missing maf_step_index",
            FailureKind::Permanent,
        )
        .await;
        return;
    };

    // The exact snapshot the original run started with — never the mutable `mafs.maf_json`,
    // which may have changed since (§2.3 #6). Persisted at `POST /maf/workflow/{id}/run` time
    // (`oss/server/src/maf.rs::run_workflow`). `Err` (transient DB blip) is kept distinct from
    // `Ok(None)` (the execution/snapshot is genuinely gone) for the same reason as `deliver()`'s
    // own agent-name lookup above — collapsing them mislabels a retryable connection failure as a
    // permanent, false reason.
    let maf_json = match sqlx::query_scalar::<_, String>(
        "SELECT maf_json::text FROM maf_executions WHERE id = $1",
    )
    .bind(execution_id)
    .fetch_optional(&state.db)
    .await
    {
        Ok(json) => json,
        Err(e) => {
            fail_resume(
                state,
                &row,
                &format!("database error resolving maf execution snapshot: {e}"),
                RETRYABLE,
            )
            .await;
            return;
        }
    };
    let Some(maf_json) = maf_json else {
        fail_resume(
            state,
            &row,
            "maf execution or its snapshot no longer exists",
            RETRYABLE,
        )
        .await;
        return;
    };

    let answer = answer_text(&row);

    let mut conn = match state.redis.connection().await {
        Ok(c) => c,
        Err(e) => {
            fail_resume(
                state,
                &row,
                &format!("redis connection failed: {e}"),
                RETRYABLE,
            )
            .await;
            return;
        }
    };

    let enqueue: redis::RedisResult<String> = redis::cmd("XADD")
        .arg(nasiko_orchestrator::maf::STREAM_KEY)
        .arg("*")
        .arg("execution_id")
        .arg(execution_id.to_string())
        .arg("maf_json")
        .arg(&maf_json)
        .arg("user_id")
        .arg(row.owner_user_id.to_string())
        .arg("resume_step_index")
        .arg(step_index.to_string())
        .arg("resume_task_id")
        .arg(&task_id)
        .arg("resume_answer")
        .arg(&answer)
        .query_async(&mut conn)
        .await;

    match enqueue {
        Ok(_) => {
            // Interim status while the continuation job is in flight, mirroring
            // `worker.rs::re_enqueue`'s own `status='pending'` convention on a retryable
            // failure. Flipped only now, after a confirmed `XADD`, not before it: doing it
            // earlier meant a Redis outage (or any other pre-enqueue failure) left the execution
            // stuck at `pending` — indistinguishable from "queued" to the API/CLI — with no job
            // ever landing in the stream to move it forward. Only from `awaiting_human`: a
            // worker can pick the job up before this runs (it accepts a resume while the row
            // still says `awaiting_human`, `worker.rs::claimable_statuses`), and must not have
            // its `running` turned back into `pending`.
            let _ = sqlx::query(
                "UPDATE maf_executions SET status = 'pending' WHERE id = $1 AND status = $2",
            )
            .bind(execution_id)
            .bind(nasiko_types::maf::AWAITING_HUMAN)
            .execute(&state.db)
            .await;
            complete_resume(state, &row).await;
        }
        Err(e) => {
            fail_resume(
                state,
                &row,
                &format!("failed to enqueue MAF resume job: {e}"),
                RETRYABLE,
            )
            .await;
        }
    }
}

/// The text sent back to the agent as the human's reply. `input_required` carries `answer`
/// directly; `auth_required` has no free-text answer. A genuine external-credential `auth_required`
/// (the "reply authorized" convention) only ever reaches this
/// dispatcher via a "confirm" resolve (a "start" resolve leaves the row `pending`,
/// `router/hitl.rs::resolve`) — there's no reject path for that kind, so its `auth_outcome` is
/// always `"confirmed"`, and the literal reply must stay `"authorized"`, not a paraphrase: a
/// deterministic agent may match that reply literally rather than semantically, so the platform
/// echoes back exactly the word it told the human to send. But a `direct_chat`/`agent_proxy`/
/// `maf`/`orchestrator` mirror of an MCP `tool_approval` (also `HitlKind::AuthRequired`, per
/// `pause_kind()`'s mapping) CAN be rejected — `auto_resolve_linked_direct_chat_row`
/// (`router/hitl.rs`) writes `auth_outcome: "denied"` for that case — and reaches this same
/// dispatcher once `claim_for_resume` claims `rejected` rows too. Collapsing that into
/// `"authorized"` would tell the agent the opposite of what happened, so `"denied"` is echoed back
/// literally instead, on the same "echo the word, let the agent determine the real outcome from
/// its own next response" principle (§7's "intent ≠ success").
/// Selectable-options extension (additive to `input_required`, `router/hitl.rs::
/// resolve_structured_answer`): a multi-select `human_response.answer` is a JSON array of the
/// selected option labels, never a plain string — this branch is unreachable for any row that
/// predates the feature or whose question was never structured, since `resolve()` only ever writes
/// an array under `answer` for a `question.multi_select = true` row. Flattened as one label per
/// line rather than comma-joined, since a label itself may contain a comma (§11 of the request) —
/// a newline can't collide with option text the same way, and this keeps the agent's continuation
/// a single plain-text message, exactly like every other resume, with no new wire structure.
/// `custom_answer` (multi-select's "Something else" text) is appended as its own trailing line when
/// present, so a custom-only answer (zero predefined selections) degrades to a single-line
/// message — indistinguishable from a plain single-select or free-text answer to the agent, which
/// is a deliberate, not incidental, property: no agent has to special-case "was this multi-select."
/// The stable, `chat_sessions`-registered session identity for `row`, regardless of origin:
/// `chat_session_id` for an `Orchestrator`-origin row (the top-level session — `context_id`
/// there is the sub-agent's own unstable per-dispatch context, minted fresh on every resume, see
/// `deliver()`'s own `stable_session_id` comment above), or `context_id` itself for
/// `AgentProxy`/`DirectChat`, which have no separate orchestrator-level session and use it as
/// the stable id directly. `None` only for an origin with neither set (defensive — not expected
/// in practice for any row this is called on).
pub(crate) fn stable_session_id(row: &HitlRequest) -> Option<&str> {
    row.chat_session_id.as_deref().or(row.context_id.as_deref())
}

pub(crate) fn answer_text(row: &HitlRequest) -> String {
    let response = row.human_response.as_ref();
    if let Some(items) = response
        .and_then(|r| r.get("answer"))
        .and_then(|v| v.as_array())
    {
        let mut lines: Vec<String> = items
            .iter()
            .filter_map(|v| v.as_str())
            .map(str::to_string)
            .collect();
        if let Some(custom) = response
            .and_then(|r| r.get("custom_answer"))
            .and_then(|v| v.as_str())
        {
            lines.push(custom.to_string());
        }
        return lines.join("\n");
    }
    if let Some(answer) = response
        .and_then(|r| r.get("answer"))
        .and_then(|v| v.as_str())
    {
        return answer.to_string();
    }
    // Explicit match, not a `Some(_)` catch-all: `"confirmed"`/`"denied"` are the only two values
    // anything in this codebase ever writes (`router/hitl.rs::resolve`'s two-click confirm/cancel
    // flow, `repo::resolve_pending_auth_required_for_connector`'s bulk OAuth-reconnect path) — a
    // `Some(_)` default of "authorized" told the agent it was authorized for ANY unrecognized
    // future value, the wrong default direction for an authorization signal (found in review).
    // `None` (missing `auth_outcome` entirely) previously built an A2A request with an empty text
    // part instead of failing the resume; failing closed to "denied" here is safe either way — a
    // human never actually said "go ahead" in either case.
    match response
        .and_then(|r| r.get("auth_outcome"))
        .and_then(|v| v.as_str())
    {
        Some(AUTH_OUTCOME_CONFIRMED) => AUTH_REPLY_AUTHORIZED.to_string(),
        Some(AUTH_OUTCOME_DENIED) => AUTH_OUTCOME_DENIED.to_string(),
        Some(other) => {
            tracing::warn!(auth_outcome = %other, "answer_text: unrecognized auth_outcome value, failing closed to denied");
            AUTH_OUTCOME_DENIED.to_string()
        }
        None => {
            tracing::warn!(
                "answer_text: auth_required row has no auth_outcome, failing closed to denied"
            );
            AUTH_OUTCOME_DENIED.to_string()
        }
    }
}

/// What the agent's reply to one resume POST amounted to.
enum ResumeAttempt {
    /// The agent replied and the reply was classified.
    Reply(ResumeReply),
    /// The agent said the paused task does not exist (see `lost_task`).
    TaskNotFound,
    /// The request never reached the agent.
    SendFailed(String),
    /// The agent answered with a non-success HTTP status that says nothing about the task.
    HttpFailure(reqwest::StatusCode),
    /// The request went out and was answered, but the body could not be read or parsed; carries
    /// why, for `resume_last_error`.
    Unclassified(String),
}

/// How one delivery ended, for the per-agent request metrics: only a classified reply whose task
/// did not fail is a success.
fn resume_attempt_outcome(attempt: &ResumeAttempt) -> RequestOutcome {
    let ResumeAttempt::Reply((disposition, _, _)) = attempt else {
        return RequestOutcome::Error;
    };
    RequestOutcome::from_success(*disposition != StreamDisposition::Failed)
}

/// Disposition, the raw payload that produced it, and the reply text, as the two body consumers
/// below return them.
type ResumeReply = (StreamDisposition, Option<String>, Option<String>);

/// Sends the resume once and classifies the answer.
///
/// An HTTP 404 is a lost task only when its body is the JSON-RPC `TaskNotFoundError`: a proxy or an
/// ingress answers 404 too, and that is an ordinary retryable failure.
async fn post_resume(
    build_req: &impl Fn(&nasiko_types::a2a::JsonRpcRequest) -> reqwest::RequestBuilder,
    req_body: &nasiko_types::a2a::JsonRpcRequest,
    task_id: &str,
    context_id: &str,
    answer: &str,
    continuation: &ContinuationGuard,
    recovery: &mut CutReplyRecovery,
) -> ResumeAttempt {
    let response = match build_req(req_body).send().await {
        Ok(response) => response,
        Err(e) => return ResumeAttempt::SendFailed(e.to_string()),
    };
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return match response.text().await {
            Ok(body) if is_task_not_found(&body) => ResumeAttempt::TaskNotFound,
            _ => ResumeAttempt::HttpFailure(status),
        };
    }
    if !status.is_success() {
        return ResumeAttempt::HttpFailure(status);
    }

    let is_sse = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/event-stream"));
    let reply = if is_sse {
        consume_sse_to_terminal(response, task_id, context_id, continuation, recovery).await
    } else {
        consume_json_to_terminal(
            response,
            context_id,
            task_id,
            answer,
            build_req,
            continuation,
        )
        .await
    };
    match reply {
        Err(reason) => ResumeAttempt::Unclassified(reason),
        Ok((_, Some(data), _)) if is_task_not_found(&data) => ResumeAttempt::TaskNotFound,
        Ok(reply) => ResumeAttempt::Reply(reply),
    }
}

/// Reads the agent's streaming reply to its first terminal or paused event — no client to relay
/// to, so unlike `agent_stream()` this only classifies, it doesn't yield SSE frames. Returns the
/// disposition, the raw `data:` payload of the event that produced it (used to extract a failure
/// message or build a follow-up pause's `question`), and the reply text accumulated across
/// *every* event seen, not just the terminal one — confirmed live that a real agent's answer
/// commonly arrives as `artifactUpdate` chunks classified `Continue`, with the terminal
/// `TASK_STATE_COMPLETED` event itself carrying no text at all; capturing only the terminal
/// event's own data would silently lose the reply for exactly that (common) case. Reuses
/// `agent_proxy.rs`'s own accumulation logic (`artifact_chunk_text`/`task_reply_text`/
/// `message_parts_text`) rather than re-deriving it. `Err` only on a transport error mid-stream;
/// a stream that closes with no explicit terminal event is treated as `Completed`, mirroring
/// `agent_stream`'s own "stream closed" == done assumption for well-behaved agents. Like
/// `agent_stream`, a durable agent's reply that ends mid-task is first recovered
/// ([`CutReplyRecovery`]); one that cannot be ends `Failed` with why it was cut.
async fn consume_sse_to_terminal(
    response: reqwest::Response,
    task_id: &str,
    context_id: &str,
    continuation: &ContinuationGuard,
    recovery: &mut CutReplyRecovery,
) -> Result<ResumeReply, String> {
    // Swappable: after a recovery it replays the settled task instead of the dead stream.
    let mut byte_stream: std::pin::Pin<
        Box<dyn futures::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send>,
    > = Box::pin(response.bytes_stream());
    let mut bytes_read = 0usize;
    let mut buffer = String::new();
    let mut last_data: Option<String> = None;
    let mut artifact_text = String::new();
    let mut terminal_text: Option<String> = None;
    // The task's last state, so a reply that ends while it is still open can be recovered.
    let mut last_task: Option<crate::agents::open_tasks::Observed> = None;
    // Why the stream was cut, once a recovery started: the resume's outcome if it settles on
    // nothing usable.
    let mut cut_reason: Option<String> = None;

    loop {
        let chunk = match byte_stream.next().await {
            Some(Ok(chunk)) => chunk,
            ended => {
                let cut = ended.and_then(Result::err);
                // A durable agent keeps its task across a pod restart, so the resume is finished
                // from the agent's `GetTask` (see `durable_recovery`). The resume's flow is still
                // `running` here, which is what lets the restarted agent's model calls through.
                if let Some(open_task_id) = recovery.begin(cut.as_ref(), last_task.as_ref()).await {
                    cut_reason = Some(cut.as_ref().map_or_else(
                        || CLEAN_CLOSE_REASON.to_string(),
                        |e| {
                            stream_cut_reason(
                                e,
                                AGENT_RESUME_REQUEST_TIMEOUT_SECS as u64,
                                recovery.budget_spent(),
                            )
                        },
                    ));
                    let notice =
                        a2a::agent_message(context_id, task_id, a2a::text_part(RECOVERY_NOTICE));
                    continuation.push(a2a::to_sse_data(&a2a::status_event(
                        a2a::working_with_message(task_id, context_id, notice),
                    )));
                    if let Some(frames) = recovery.settled_frames(&open_task_id).await {
                        buffer.clear();
                        byte_stream = Box::pin(futures::stream::iter(frames.into_iter().map(Ok)));
                        continue;
                    }
                }
                if let Some(reason) = cut_reason {
                    // A recovery that failed or settled on no usable state: the resume did not
                    // finish, so it ends with why the reply was cut, as a live turn would.
                    continuation.push(a2a::to_sse_data(&a2a::status_event(a2a::failed(
                        task_id, context_id, &reason,
                    ))));
                    return Ok((StreamDisposition::Failed, None, None));
                }
                if let Some(e) = cut {
                    return Err(format!("agent stream broke after {bytes_read} bytes: {e}"));
                }
                break;
            }
        };
        bytes_read += chunk.len();
        buffer.push_str(&String::from_utf8_lossy(&chunk));

        while let Some(line_end) = buffer.find('\n') {
            let line = buffer[..line_end].trim_end_matches('\r').to_string();
            buffer = buffer[line_end + 1..].to_string();

            // `strip_prefix("data:")`, not `"data: "` — the space is spec-optional (a
            // spec-legal `data:{...}` frame with no space was silently skipped here, so a pause
            // riding one was never detected), same lenient match `agent_proxy.rs`'s own SSE tap
            // already uses.
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() {
                continue;
            }
            last_data = Some(data.to_string());
            // Not relayed: see `consume_json_to_terminal`'s note on the "task not found" reply.
            if is_task_not_found(data) {
                return Ok((StreamDisposition::Failed, last_data, None));
            }
            // The real agent event, verbatim — normalized to the exact same wire shape a live
            // turn's own `agent_stream()` already emits, so a reconnecting client's existing SSE
            // parser needs no reconnect-specific branch.
            continuation.push(normalize_agent_event(data, task_id, context_id));

            if let Ok(event) = serde_json::from_str::<serde_json::Value>(data) {
                if let Some(observed) = crate::agents::open_tasks::observe(&event) {
                    last_task = Some(observed);
                }
                let result = event.get("result").unwrap_or(&event);
                if let Some(text) = crate::agent_proxy::artifact_chunk_text(result) {
                    artifact_text.push_str(&text);
                } else if let Some(text) = crate::agent_proxy::task_reply_text(result)
                    .or_else(|| crate::agent_proxy::message_parts_text(result))
                {
                    terminal_text = Some(text);
                }
            }

            let disposition = nasiko_types::a2a::classify_stream_disposition(data);
            if disposition != StreamDisposition::Continue {
                let reply_text = if !artifact_text.is_empty() {
                    Some(artifact_text)
                } else {
                    terminal_text
                };
                return Ok((disposition, last_data, reply_text));
            }
        }
    }

    let reply_text = if !artifact_text.is_empty() {
        Some(artifact_text)
    } else {
        terminal_text
    };
    Ok((StreamDisposition::Completed, last_data, reply_text))
}

/// Non-streaming (`message/send`-style) reply path. On a JSON-RPC `error`, retries once with
/// plain `message/send` (via `build_send_request_for_task`) — mirrors `a2a_dispatch.rs`'s own
/// dispatch-time fallback, which this originally lacked. Still `error` after the retry (or the
/// retry itself fails to send/parse) is treated as a failed delivery outcome, same as before.
async fn consume_json_to_terminal(
    response: reqwest::Response,
    context_id: &str,
    task_id: &str,
    answer: &str,
    build_req: impl Fn(&nasiko_types::a2a::JsonRpcRequest) -> reqwest::RequestBuilder,
    continuation: &ContinuationGuard,
) -> Result<ResumeReply, String> {
    let mut body: serde_json::Value = response
        .json()
        .await
        .map_err(|e| format!("agent reply was not valid JSON: {e}"))?;

    // Checked on the FIRST reply, before the `message/send` retry below: that retry is a different
    // request and may fail differently, which would mask the agent's "task not found". Not pushed
    // to the continuation buffer either: the dispatcher may re-send, and a client replaying the
    // buffer must not see an error frame for an answer that is then delivered after all.
    if body.get("error").is_some() && !is_task_not_found(&body.to_string()) {
        let retry_body =
            nasiko_types::a2a::build_send_request_for_task(answer, context_id, task_id);
        if let Ok(retry_response) = build_req(&retry_body).send().await
            && let Ok(retry_json) = retry_response.json::<serde_json::Value>().await
        {
            body = retry_json;
        }
    }

    let data = body.to_string();
    if is_task_not_found(&data) {
        return Ok((StreamDisposition::Failed, Some(data), None));
    }
    // Single reply, not a chunked stream — one push covers the whole non-streaming path, same
    // normalization as the streaming path above so a reconnect sees a consistent shape either way.
    continuation.push(normalize_agent_event(&data, task_id, context_id));
    if body.get("error").is_some() {
        return Ok((StreamDisposition::Failed, Some(data), None));
    }

    let disposition = match nasiko_types::a2a::classify_stream_disposition(&data) {
        StreamDisposition::Continue => StreamDisposition::Completed,
        other => other,
    };
    // Non-streaming replies are self-contained (no chunked artifactUpdate to accumulate across),
    // so `extract_text` on the whole body — same helper `agent_stream()`'s own non-streaming
    // branch uses — is enough here, unlike the streaming path above.
    let reply_text = nasiko_types::a2a::extract_text(body.get("result").unwrap_or(&body));
    Ok((disposition, Some(data), reply_text))
}

/// Flip the `flow_steps` row this pause interrupted out of `awaiting_human` to `status` once the
/// pause is over. `resumed` when the answer reached the agent, not `completed`/`failed`: no
/// `ToolResult` ever arrives for a paused step, so either would misreport the original call's own
/// outcome. `failed` when the agent no longer held the task and the answer reached nothing. Only
/// `orchestrator_stream` writes `awaiting_human` steps, hence the origin guard.
///
/// Keyed through `flows.session_id`, not this resume's `flow_ctx`: the paused step belongs to the
/// turn that paused, and `deliver()` opens a fresh root flow, so the two ids never match.
/// Owner-scoped by the session id itself: only flows the server filed under this chat session match.
async fn close_resumed_flow_step(
    state: &AppState,
    row: &HitlRequest,
    agent_name: &str,
    status: &str,
) {
    if row.origin != HitlOrigin::Orchestrator {
        return;
    }
    let Some(chat_session_id) = row.chat_session_id.as_deref() else {
        return;
    };
    // `flow_steps.agent_name` holds the display-folded form, never the raw registry name here.
    let display_name = nasiko_react_agent::A2aTool::agent_display_name(agent_name);
    // Narrowed to the single most recently paused row, matching `orchestrator_stream`'s own
    // `AwaitingHuman` close-out (`a2a_dispatch.rs`'s `ORDER BY step_order DESC LIMIT 1` subquery)
    // — `step_order` alone can't serve here since it only orders steps *within* one flow_id, and
    // this session's `flows` can span several. `created_at DESC` is the
    // equivalent global ordering across flow_ids. Without this limit, an orchestrator session
    // that delegates twice to the same sub-agent with both calls paused had answering the first
    // one flip *both* `awaiting_human` rows to `resumed`, falsely reporting a still-paused step
    // as resumed in the flow timeline (found in review).
    if let Err(e) = sqlx::query(
        "UPDATE flow_steps SET status = $3
          WHERE id = (
              SELECT id FROM flow_steps
               WHERE status = 'awaiting_human' AND agent_name = $2
                 AND flow_id IN (SELECT flow_id FROM flows WHERE session_id = $1)
               ORDER BY created_at DESC
               LIMIT 1
          )",
    )
    .bind(chat_session_id)
    .bind(&display_name)
    .bind(status)
    .execute(&state.db)
    .await
    {
        // Not swallowed: a row left `awaiting_human` stays stuck forever.
        tracing::warn!(
            id = %row.id, %chat_session_id, error = %e,
            "hitl resume: failed to close the paused flow_steps row"
        );
    }
}

/// Minimal observable trail for the resumed call — required by the plan's own Governing
/// Principle (§1: a `hitl_requests` row is "associated with, never a replacement for" the owning
/// subsystem's own durable state; for direct chat that's `flows`. The agent's
/// actual reply text is a separate concern, handled by `persist_resume_reply` below —
/// deliberately not folded in here, since this function runs for every disposition and that one
/// only makes sense for a real terminal reply. Still not duplicated here: OTel span content
/// capture, token-usage summarization — presentation/telemetry polish, not correctness.
///
/// Closes out `deliver()`'s own `flows` row (`flow_ctx.flow_id`, opened right before this resume's
/// agent call) with the precise disposition-derived terminal status — it does not insert a second
/// row.
async fn record_resume_trail(
    state: &AppState,
    disposition: StreamDisposition,
    flow_ctx: &FlowContext,
) {
    let status = match disposition {
        StreamDisposition::Completed | StreamDisposition::Continue => "completed",
        StreamDisposition::Failed => "failed",
        StreamDisposition::Paused => "paused",
    };
    if let Err(e) = sqlx::query(
        r#"UPDATE flows SET status = $2,
           duration_ms = EXTRACT(EPOCH FROM (now() - created_at))::bigint * 1000,
           completed_at = CASE WHEN $2 IN ('completed', 'failed') THEN now() ELSE completed_at END
           WHERE flow_id = $1"#,
    )
    .bind(&flow_ctx.flow_id)
    .bind(status)
    .execute(&state.db)
    .await
    {
        // Not just cosmetic: a failure here leaves this flow's `status = 'running'`, which is
        // exactly what keeps the resumed agent's traceparent authorized to call `/api/mcp`
        // (`ResumeFlowCloser`'s own doc comment) — `_flow_closer`'s `Drop` fallback will still
        // close it, but only once `deliver()` returns, so it's worth knowing this path failed.
        tracing::warn!(error = %e, flow_id = %flow_ctx.flow_id, "record_resume_trail: failed to close the resume flow");
    }
}

/// After an orchestrator-origin pause resumes successfully (not another pause), the sub-agent's
/// reply is not the final answer — unlike direct_chat/agent_proxy, it needs to go back through the
/// ReAct loop for the orchestrating LLM to reason over. Triggers a brand-new orchestrator turn on
/// the same chat session, seeded with a continuation message describing what the sub-agent said.
///
/// Must actively drain the resulting stream to a terminal event itself: `orchestrator_stream`'s
/// response body is an `async_stream::stream!` generator, and none of its side effects (persisting
/// the reply, closing out flow_steps, handling a chained pause) happen unless something polls it —
/// the same reason a disconnected browser client would otherwise silently lose them. There is no
/// live client for this call, so this function is that consumer; the bytes themselves go nowhere.
async fn trigger_new_orchestrator_turn(
    state: &AppState,
    row: &HitlRequest,
    agent_name: &str,
    reply_text: Option<String>,
    replay: &ContinuationGuard,
) {
    let Some(chat_session_id) = row.chat_session_id.clone() else {
        // Guaranteed by construction (`NewHitlRequest::orchestrator` always sets it) —
        // defensive, not a real path.
        tracing::error!(id = %row.id, "hitl dispatcher: orchestrator row missing chat_session_id");
        return;
    };

    // Framed as an already-done status report, not a fresh ask — and deliberately sent with NO
    // prior history glued in front of it (contrast every other `orchestrator_stream` caller, which
    // does via `SessionHistory::with_current_query`): reframing this text alone wasn't enough,
    // because gluing the full transcript back in put the original, still-verbatim "please do X"
    // request right back in front of the orchestrating LLM, which then re-read it as outstanding
    // and re-invoked the same tool — pausing for approval again, forever
    // (docs/HITL_ORCHESTRATOR_BRANCH_STATUS.md:225-233, :288-293). This continuation message is
    // self-contained (it names the agent and repeats what it did), so the orchestrating LLM needs
    // nothing else to relay it — and history is not lost, only skipped for *this* synthesis call:
    // it's still persisted as `raw_text` below, so the next real user turn sees it normally.
    let continuation = match reply_text.filter(|t| !t.is_empty()) {
        Some(text) => format!(
            "The {agent_name} agent already completed the previously requested action and replied: {text}\n\nRelay this result to the user. The action has already been performed — do not call the same tool or repeat the action again."
        ),
        // auth_required has no free-text reply — same "intent, not success" framing `answer_text`
        // above already uses for the agent-facing side of this same resume.
        None => format!(
            "The {agent_name} agent has already completed the previously requested step. Tell the user it's done — do not repeat the action."
        ),
    };

    // The orchestrator's own system prompt (`react_loop.rs`) reads every turn as "analyze the
    // user's request, determine which agent can help" — reasonable for a real user message, but
    // `continuation` above is not one: it's a delegated agent's own reply to a call the
    // orchestrator already made, being fed back in because a paused sub-agent call has no way to
    // resume the ORIGINAL in-progress ReAct turn's own tool-call state (§Step 7's known
    // limitation — ContextManager/SessionHistory only carry flat user/assistant text, not an
    // interrupted tool-call transcript). Read as a plain "user" turn, the model has no signal
    // that it's the OUTCOME of an action it already took rather than a new one to take — and
    // confirmed live, it can and does call the same agent again for the same completed action
    // (e.g. "created the issue" read as "please create the issue"). This instruction is reasoning
    // input only, not shown to the human: `raw_text` below (what actually gets persisted to
    // `chat_messages`) stays the plain `continuation` text, unchanged.
    let reasoning_query = format!(
        "{continuation}\n\n\
         (System note: this is the result of an action you already delegated, not a new request \
         from the user. If it fully answers the original request, respond to the user with the \
         result now as plain text — do not call {agent_name}, or any other agent, again for the \
         same action.)"
    );

    let history = nasiko_orchestrator::SessionHistory::fetch(&chat_session_id, &state.db, 20).await;
    let query = history.with_current_query(&reasoning_query);
    let new_task_id = Uuid::new_v4().to_string();

    // Never assume the original turn's privilege level — apply the resumed user's real, current
    // grants rather than risk over-broad or under-broad agent visibility on a stale assumption.
    // `owner_user_id` is a NOT NULL FK with ON DELETE CASCADE (0007_hitl.sql), so this row can only
    // exist while its owner still does; a lookup failure is defensive, not a real path, and falls
    // back to the safe (non-superuser) default rather than aborting the resume over it.
    let is_superuser: bool = sqlx::query_scalar("SELECT is_superuser FROM users WHERE id = $1")
        .bind(row.owner_user_id)
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or(false);

    let result = orchestrator_stream(
        state,
        OrchestratorTurn {
            query: &query,
            // Still the one-text form. Its prompt tells the model not to call any agent, so the
            // previous question has nothing to be re-asked of (NAS-1855 is about the user path).
            prior_turns: Vec::new(),
            request: &query,
            raw_text: &continuation,
            task_id: &new_task_id,
            context_id: &chat_session_id,
            user_id: row.owner_user_id,
            is_superuser,
            client_owns_transcript: false,
            // A resume reads history through the fixed-window path, which selects nothing — so it
            // is not a request that ran selection and must not count as one.
            context_report: None,
            // Not `"user"`: `continuation` is written by the platform, not typed by the human.
            // As a user-role row it drew a bubble in the transcript quoting the sub-agent back
            // at them ("The archive agent replied: …"). It still belongs in the session's own
            // history — a re-paused turn leaves no assistant reply behind — so it is persisted
            // under a role the transcript does not render.
            transcript_role: crate::router::a2a_dispatch::INTERNAL_TRANSCRIPT_ROLE,
            file_parts: Vec::new(),
            attached_files: Vec::new(),
            // `reasoning_query` above explicitly instructs the model NOT to call any
            // agent again, because the call this turn reports on already succeeded in
            // an earlier turn. A policy that demands an agent call per turn would see
            // a turn with no call and replace the agent's own result with a refusal —
            // breaking every HITL resume — so it is told what kind of turn this is.
            kind: crate::orchestrator_policy::TurnKind::Continuation,
        },
    )
    .await;

    match result {
        Ok(response) => {
            // `orchestrator_stream`'s response body is the exact same SSE-framed byte stream a
            // live browser connection would read (§4/A of the reconnect investigation) — capture
            // each real `data:` payload into the continuation buffer instead of discarding it, so
            // a reconnected `POST /api/orchestrator/a2a` sees the actual re-entered ReAct turn,
            // not a synthesized summary of it. Already in the correct wire shape (this IS the
            // live-turn generator), so no `normalize_agent_event` pass is needed here.
            let mut body = response.into_body().into_data_stream();
            let mut buffer = String::new();
            while let Some(chunk) = body.next().await {
                let Ok(chunk) = chunk else { continue };
                buffer.push_str(&String::from_utf8_lossy(&chunk));
                while let Some(line_end) = buffer.find('\n') {
                    let line = buffer[..line_end].trim_end_matches('\r').to_string();
                    buffer = buffer[line_end + 1..].to_string();
                    // See the other call site's comment: the space in `"data:"` is optional.
                    if let Some(data) = line.strip_prefix("data:") {
                        let data = data.trim();
                        if !data.is_empty() {
                            replay.push(data.to_string());
                        }
                    }
                }
            }
        }
        Err(e) => {
            // The resume itself already succeeded and was marked `resume_status = completed`
            // above — this failure only means the follow-up turn didn't run. Not retried: the
            // same at-least-once, not-exactly-once gap already accepted for the two-phase resume
            // more generally, not a new one introduced here.
            tracing::error!(
                id = %row.id, error = ?e,
                "hitl dispatcher: failed to trigger the resumed orchestrator turn"
            );
        }
    }
}

/// Persists the agent's final reply after a successful (non-`Paused`) resume into
/// `chat_messages`, so any caller — not just a future UI — can read what the agent actually
/// said, not just that delivery succeeded (`resume_status: completed` only ever meant "a valid
/// terminal response was received," never "here's what it was").
///
/// Keys on `row.chat_session_id` when the row has one, not `context_id`: `context_id` is the
/// agent's own private A2A context, which on the web-chat path (`agent_proxy.rs`'s
/// `ensure_chat_session`) is a *different* id from the `chat_sessions.session_id` the UI actually
/// reads `/api/chat/sessions/{id}/messages` against. Keying on `context_id` unconditionally wrote
/// the reply into a session the caller never opened — silence in the UI the human was actually
/// watching, and a phantom "New chat" row accumulating unseen replies instead. Falls back to
/// `context_id` only when `chat_session_id` is absent (rows from an origin that never threaded
/// one through), matching this function's own pre-existing behavior for that case.
///
/// `agent_stream()`'s direct-chat branch never creates a `chat_sessions` row itself — only
/// `orchestrator_stream()`'s `ensure_orchestrator_chat_session` does, and only for the
/// routing-engine path. A session row for a direct-chat conversation exists today only if the
/// caller (e.g. the web UI, via its own `/api/chat/sessions/{id}/messages` call) separately made
/// one. Every request this dispatcher handles is a resume of an *existing* pause, so no such row
/// may exist at all — a bare `INSERT INTO chat_messages` would fail outright on the FK
/// (`chat_messages.session_id REFERENCES chat_sessions(session_id)`). The idempotent upsert below
/// mirrors `ensure_orchestrator_chat_session`'s exact pattern (`a2a_dispatch.rs`) and is safe
/// whether or not a session row already exists.
async fn persist_resume_reply(
    state: &AppState,
    row: &HitlRequest,
    context_id: &str,
    reply_text: Option<String>,
) {
    let Some(text) = reply_text.filter(|t| !t.is_empty()) else {
        return;
    };
    let session_id = row.chat_session_id.as_deref().unwrap_or(context_id);

    if let Err(e) = sqlx::query(
        "INSERT INTO chat_sessions (session_id, user_id, agent_id, agent_url, title, session_type) \
         VALUES ($1, $2, $3, '/api/orchestrator/a2a', 'New chat', 'orchestrator') \
         ON CONFLICT (session_id) DO NOTHING",
    )
    .bind(session_id)
    .bind(row.owner_user_id)
    .bind(row.agent_id)
    .execute(&state.db)
    .await
    {
        tracing::warn!(
            error = %e, id = %row.id, %session_id,
            "persist_resume_reply: failed to ensure chat_sessions row — the reply insert below \
             will fail its FK if this session row doesn't already exist"
        );
    }

    // The agent's actual reply text — not just optional bookkeeping. A failure here silently
    // loses the one thing this function exists to persist, with nothing else to fall back on.
    if let Err(e) = sqlx::query(
        "INSERT INTO chat_messages (session_id, role, content) VALUES ($1, 'assistant', $2)",
    )
    .bind(session_id)
    .bind(&text)
    .execute(&state.db)
    .await
    {
        tracing::error!(
            error = %e, id = %row.id, %session_id,
            "persist_resume_reply: failed to persist the agent's reply — it is now lost"
        );
    }
}

#[cfg(test)]
mod answer_text_tests {
    use super::*;
    use nasiko_hitl::{HitlKind, HitlOrigin, HitlStatus, ResumeStatus};

    fn row_with_response(human_response: Option<serde_json::Value>) -> HitlRequest {
        let now = chrono::Utc::now();
        HitlRequest {
            id: Uuid::new_v4(),
            kind: HitlKind::InputRequired,
            origin: HitlOrigin::DirectChat,
            status: HitlStatus::Resolved,
            resume_status: ResumeStatus::NotStarted,
            agent_id: Uuid::new_v4(),
            owner_user_id: Uuid::new_v4(),
            resolved_by: None,
            task_id: Some("task-1".into()),
            context_id: Some("ctx-1".into()),
            chat_session_id: None,
            maf_execution_id: None,
            maf_step_index: None,
            connector_id: None,
            tool_name: None,
            arguments_hash: None,
            consumed_at: None,
            question: serde_json::Value::Null,
            human_response,
            resume_state: serde_json::Value::Null,
            resume_claimed_at: None,
            resume_dispatch_attempts: 0,
            resume_last_error: None,
            created_at: now,
            updated_at: now,
            expires_at: None,
            resolved_at: None,
        }
    }

    #[test]
    fn plain_string_answer_is_unchanged() {
        let row = row_with_response(Some(serde_json::json!({ "answer": "production" })));
        assert_eq!(answer_text(&row), "production");
    }

    #[test]
    fn single_select_predefined_answer_is_the_label_verbatim() {
        let row = row_with_response(Some(serde_json::json!({ "answer": "Summary" })));
        assert_eq!(answer_text(&row), "Summary");
    }

    #[test]
    fn single_select_custom_answer_is_the_raw_text_verbatim() {
        let row = row_with_response(Some(
            serde_json::json!({ "answer": "Give me a concise executive summary" }),
        ));
        assert_eq!(answer_text(&row), "Give me a concise executive summary");
    }

    #[test]
    fn multi_select_answers_join_by_newline_not_comma() {
        // The whole point of not comma-joining: a label containing a comma must round-trip
        // unambiguously.
        let row = row_with_response(Some(serde_json::json!({
            "answer": ["Introduction, architecture and design", "Security, privacy and compliance"]
        })));
        assert_eq!(
            answer_text(&row),
            "Introduction, architecture and design\nSecurity, privacy and compliance"
        );
    }

    #[test]
    fn multi_select_with_custom_answer_appends_it_as_a_trailing_line() {
        let row = row_with_response(Some(serde_json::json!({
            "answer": ["Introduction", "Security"],
            "custom_answer": "Also include deployment risks",
        })));
        assert_eq!(
            answer_text(&row),
            "Introduction\nSecurity\nAlso include deployment risks"
        );
    }

    #[test]
    fn multi_select_with_only_custom_answer_is_a_single_line() {
        let row = row_with_response(Some(serde_json::json!({
            "answer": [],
            "custom_answer": "Only discuss security implications",
        })));
        assert_eq!(answer_text(&row), "Only discuss security implications");
    }

    #[test]
    fn auth_outcome_confirmed_is_unchanged() {
        let row = row_with_response(Some(serde_json::json!({ "auth_outcome": "confirmed" })));
        assert_eq!(answer_text(&row), "authorized");
    }

    #[test]
    fn auth_outcome_denied_is_unchanged() {
        let row = row_with_response(Some(serde_json::json!({ "auth_outcome": "denied" })));
        assert_eq!(answer_text(&row), "denied");
    }

    #[test]
    fn unrecognized_auth_outcome_fails_closed_to_denied() {
        let row = row_with_response(Some(serde_json::json!({ "auth_outcome": "expired" })));
        assert_eq!(answer_text(&row), "denied");
    }

    #[test]
    fn missing_auth_outcome_fails_closed_to_denied() {
        let row = row_with_response(Some(serde_json::json!({})));
        assert_eq!(answer_text(&row), "denied");
    }

    // Previously asserted the empty string here — that was the bug: a missing `human_response`
    // used to build an A2A request with an empty text part rather than failing closed.
    // `answer_text` can't tell "an `input_required` row with no answer yet" apart from "an
    // `auth_required` row with no recognized `auth_outcome`" once `human_response` itself is
    // `None`, so it fails closed to "denied" for both rather than sending nothing.
    #[test]
    fn no_human_response_fails_closed_to_denied() {
        let row = row_with_response(None);
        assert_eq!(answer_text(&row), "denied");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_reply_whose_task_did_not_fail_counts_as_a_successful_delivery() {
        let reply = |d| ResumeAttempt::Reply((d, None, None));
        assert_eq!(
            resume_attempt_outcome(&reply(StreamDisposition::Completed)),
            RequestOutcome::Ok
        );
        assert_eq!(
            resume_attempt_outcome(&reply(StreamDisposition::Paused)),
            RequestOutcome::Ok
        );
        assert_eq!(
            resume_attempt_outcome(&reply(StreamDisposition::Failed)),
            RequestOutcome::Error
        );
        for failed in [
            ResumeAttempt::TaskNotFound,
            ResumeAttempt::SendFailed("refused".into()),
            ResumeAttempt::HttpFailure(reqwest::StatusCode::BAD_GATEWAY),
            ResumeAttempt::Unclassified("stream broke".into()),
        ] {
            assert_eq!(resume_attempt_outcome(&failed), RequestOutcome::Error);
        }
    }
}
