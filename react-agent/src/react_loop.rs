use std::collections::HashMap;
use std::sync::Arc;

use nasiko_types::agent_clock::AgentClock;

use crate::completion::{CompletionEvent, UsageModel, failure_text};
use futures::StreamExt;
use rig::completion::message::ToolCall;
use rig::completion::{AssistantContent, CompletionModel as _, Message, ToolDefinition};
use rig::tool::{ToolDyn, ToolError, ToolSet, ToolSetError};
use tokio::sync::mpsc;

use crate::a2a::{A2aClient, PauseInfo};
use crate::context::{ContextConfig, ContextManager};
use crate::error::OrchestratorError;
use crate::events::{OrchestratorEvent, PolicyRejectionKind};
use crate::guard::CallGuard;
use crate::policy::DelegationPolicy;
use crate::recovery::CutReplyRecoverer;
use crate::registry::{AgentInfo, AgentRegistry, RegistrySource};
use crate::tool::with_call_target;
use crate::tool::{A2aTool, A2aToolError};
use nasiko_types::agent_call::AgentCallHandle;
use tracing::Instrument as _;

/// The outcome of one `toolset.call()`, with a real pause recovered from `rig`'s type-erased
/// `Result<String, ToolSetError>` instead of being indistinguishable from an ordinary failure.
/// Pure — no side effects, no channel sends — so every `toolset.call()` site (`Orchestrator::run()`
/// and both of `run_stream_inner()`'s) can classify identically by calling the same function,
/// rather than each independently deciding what counts as a pause.
///
/// Deliberately not `Success(String)`/`Failure(String)` variants carrying the `Ok`/`Err` payload:
/// every call site already has its own existing, unchanged handling for the non-pause case
/// (`match result { Ok(..) => .., Err(..) => .. }`, untouched by this classification) — a
/// `NotAwaitingHuman` outcome that duplicated that payload would just be dead weight nothing
/// reads, which is exactly what the compiler's `dead_code` lint caught on the first version of
/// this enum.
enum ToolOutcome {
    AwaitingHuman {
        agent: String,
        agent_id: String,
        pause: PauseInfo,
    },
    NotAwaitingHuman,
}

/// Recovers `A2aToolError::AwaitingHuman` through `rig-core`'s type erasure: `ToolSetError`
/// wraps `ToolError::ToolCallError(Box<dyn std::error::Error + Send + Sync>)`, built by `rig`'s
/// own blanket `ToolDyn` impl from the tool's real `A2aToolError`. `downcast_ref` recovers the
/// concrete type from that box — proven against the actual pinned `rig-core` dependency in
/// `tool.rs`'s `awaiting_human_survives_rig_toolset_erasure` test, not assumed here.
fn classify_tool_result(result: &Result<String, ToolSetError>) -> ToolOutcome {
    if let Err(ToolSetError::ToolCallError(ToolError::ToolCallError(boxed))) = result
        && let Some(A2aToolError::AwaitingHuman {
            agent,
            agent_id,
            pause,
        }) = boxed.downcast_ref::<A2aToolError>()
    {
        return ToolOutcome::AwaitingHuman {
            agent: agent.clone(),
            agent_id: agent_id.clone(),
            pause: pause.clone(),
        };
    }
    ToolOutcome::NotAwaitingHuman
}

/// End one agent call's in-flight handle (see `CallGuard::before_call`) once `toolset.call()`
/// has returned. A pause is the agent answering with a question, so only an ordinary error
/// counts as a failed call. The handle is dropped here, which is what ends the call's span.
/// Returns the agents the guard admitted, so the caller can balance them with `after_call`.
fn finish_agent_call(call: GuardedCall, result: &Result<String, ToolSetError>) -> Vec<String> {
    let paused = matches!(
        classify_tool_result(result),
        ToolOutcome::AwaitingHuman { .. }
    );
    let failed_workflow = result
        .as_ref()
        .is_ok_and(|out| call.primary.is_none() && workflow_failed(DYNAMIC_WORKFLOW_TOOL, out));
    for mut handle in call.handles {
        handle.set_succeeded((result.is_ok() && !failed_workflow) || paused);
    }
    call.agents
}

/// The built-in fan-out tool (`nasiko_orchestrator::maf::delegate::TOOL_NAME`). It runs agent
/// calls, so it goes through the same policy, flow-guard and retry gates as `call_agent_*`.
const DYNAMIC_WORKFLOW_TOOL: &str = "run_dynamic_workflow";

/// Agent names of a `run_dynamic_workflow` call's tasks (`{"tasks": [...]}` or a bare array).
fn workflow_task_agents(args: &serde_json::Value) -> Vec<String> {
    args.get("tasks")
        .unwrap_or(args)
        .as_array()
        .map(|tasks| {
            tasks
                .iter()
                .filter_map(|t| t.get("agent").and_then(|a| a.as_str()))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// `run_dynamic_workflow` reports its failures as `Ok` text (so the planner can read them);
/// these prefixes mark such a result as a failed call.
fn workflow_failed(tool_name: &str, output: &str) -> bool {
    tool_name == DYNAMIC_WORKFLOW_TOOL
        && [
            "run_dynamic_workflow failed",
            "run_dynamic_workflow rejected",
            "invalid run_dynamic_workflow args",
        ]
        .iter()
        .any(|p| output.starts_with(p))
}

/// Does this tool make agent calls (and so face policy, flow budget and retry limits)?
fn is_delegating_tool(name: &str) -> bool {
    is_agent_tool(name) || name == DYNAMIC_WORKFLOW_TOOL
}

/// The flow-guard admission of one tool call: one handle per admitted agent call.
#[derive(Default)]
struct GuardedCall {
    handles: Vec<Box<dyn AgentCallHandle>>,
    agents: Vec<String>,
    /// Index of the handle that routes the call (`call_agent_*` only); a workflow's
    /// per-task handles only count budget.
    primary: Option<usize>,
}

impl GuardedCall {
    fn primary(&self) -> Option<&dyn AgentCallHandle> {
        self.primary
            .and_then(|i| self.handles.get(i))
            .map(|h| h.as_ref())
    }
}

/// Admits one tool call against the flow guard: the agent of a `call_agent_*` call, every task
/// of a `run_dynamic_workflow` call (N tasks = N toward fan-out), nothing for other local tools.
/// On a rejection, the calls already admitted are released again.
async fn acquire_guard(
    guard: Option<&dyn CallGuard>,
    tc: &ToolCall,
    agent_display: &str,
) -> Result<GuardedCall, String> {
    let name = tc.function.name.as_str();
    let mut call = GuardedCall::default();
    let Some(g) = guard else {
        return Ok(call);
    };
    let targets = if is_agent_tool(name) {
        call.primary = Some(0);
        vec![agent_display.to_string()]
    } else if name == DYNAMIC_WORKFLOW_TOOL {
        workflow_task_agents(&tc.function.arguments)
    } else {
        Vec::new()
    };
    for agent in targets {
        match g.before_call(&agent).await {
            Ok(handle) => {
                call.handles.push(handle);
                call.agents.push(agent);
            }
            Err(reason) => {
                release_guard(Some(g), &call.agents, 0).await;
                return Err(reason);
            }
        }
    }
    Ok(call)
}

/// Balances `acquire_guard`'s `before_call`s, splitting the completion's tokens across them.
async fn release_guard(guard: Option<&dyn CallGuard>, agents: &[String], tokens: u64) {
    let Some(g) = guard else {
        return;
    };
    let each = tokens / agents.len().max(1) as u64;
    for agent in agents {
        g.after_call(agent, each).await;
    }
}

/// What the policy + call-guard gate decided for one tool call.
enum CallAdmission {
    /// Already reported on `tx` and pushed onto `results_for_context`; skip the call.
    Blocked,
    /// Cleared every gate. Carries the guard's in-flight handles (none without a guard),
    /// held across the call and passed to `finish_agent_call` once it returns.
    Admitted(GuardedCall),
}

/// Attribute one completion's total token cost evenly across the tool calls
/// it produced — the API gives one usage figure per completion, not per tool
/// call, so this is the best available granularity for `CallGuard::after_call`.
/// `None` (no usage reported) or zero tool calls both yield 0.
fn tokens_per_tool_call(completion_tokens: Option<u64>, num_tool_calls: usize) -> u64 {
    completion_tokens
        .map(|t| t / num_tool_calls.max(1) as u64)
        .unwrap_or(0)
}

/// Does the operator's policy refuse this call? `Some(reason)` if so.
///
/// The decision only — no reporting — because the two loops report it in
/// different shapes (`run_stream_inner` sends an event, `run` records a trace)
/// and only the *decision* has to stay identical between them.
fn policy_refusal(config: &OrchestratorConfig, tc: &ToolCall) -> Option<String> {
    // Only A2A agent tools carry the `confidence` argument the policy scores;
    // local extra tools (control-plane `cp_*`, `run_dynamic_workflow`) are not
    // delegation decisions and must not be rejected for lacking it.
    if !is_delegating_tool(&tc.function.name) {
        return None;
    }
    config
        .policy
        .as_ref()
        .and_then(|p| p.check_tool_call(&tc.function.arguments).err())
}

/// Is this an A2A agent tool (`call_agent_*`) rather than a local extra tool?
fn is_agent_tool(name: &str) -> bool {
    name.starts_with("call_agent_")
}

#[cfg(test)]
mod agent_tool_gate_tests {
    use super::is_agent_tool;

    #[test]
    fn cp_call_tool_shows_the_inner_tool_name() {
        let args = serde_json::json!({"name": "cp_deploy_agent", "arguments": {}});
        assert_eq!(
            super::call_display_name("cp_call_tool", &args),
            "cp_deploy_agent"
        );
        let none = serde_json::json!({});
        assert_eq!(
            super::call_display_name("cp_call_tool", &none),
            "cp_call_tool"
        );
        assert_eq!(super::call_display_name("call_agent_paper", &none), "paper");
    }

    #[test]
    fn display_name_folds_agents_but_keeps_tool_names() {
        assert_eq!(
            super::display_name("call_agent_meeting_notes"),
            "meeting-notes"
        );
        assert_eq!(
            super::display_name("run_dynamic_workflow"),
            "run_dynamic_workflow"
        );
        assert_eq!(super::display_name("cp_deploy_agent"), "cp_deploy_agent");
    }

    #[test]
    fn only_call_agent_tools_are_gated() {
        assert!(is_agent_tool("call_agent_weave"));
        assert!(!is_agent_tool("cp_deploy_agent"));
        assert!(!is_agent_tool("run_dynamic_workflow"));
        assert!(!is_agent_tool("read_file"));
    }
}

/// The `execute_tool` span for one executed tool (OTel GenAI semconv). The collector turns these
/// spans into `tool_calls` rows, so worker-local tools (`bash`, `edit`, ...) become visible.
fn tool_span(name: &str, call_id: &str, args_len: usize) -> tracing::Span {
    tracing::info_span!(
        "execute_tool",
        otel.name = %format!("execute_tool {name}"),
        gen_ai.operation.name = "execute_tool",
        gen_ai.tool.name = %name,
        tool.name = %name,
        gen_ai.tool.call.id = %call_id,
        gen_ai.tool.call.arguments.size = args_len as u64,
        gen_ai.tool.call.result.size = tracing::field::Empty,
        error.type = tracing::field::Empty,
    )
}

/// Runs one tool call inside its `execute_tool` span, marking `error.type` on failure.
async fn traced_tool_call<T, E, F>(
    name: &str,
    call_id: &str,
    args_len: usize,
    fut: F,
) -> Result<T, E>
where
    T: AsRef<str>,
    F: std::future::Future<Output = Result<T, E>>,
{
    let span = tool_span(name, call_id, args_len);
    let result = fut.instrument(span.clone()).await;
    match &result {
        Ok(out) => {
            span.record("gen_ai.tool.call.result.size", out.as_ref().len() as u64);
        }
        Err(_) => {
            span.record("error.type", "tool_error");
        }
    }
    result
}

/// What the model is told when a call is blocked, in the tool-result context.
///
/// One wording for both loops. They had drifted — one said `Blocked:` and the
/// other `BLOCKED: … Do NOT retry`, so the same policy taught the model two
/// different lessons depending on which entry point ran it.
fn blocked_note(tool_name: &str, reason: &str) -> String {
    format!(
        "[{tool_name}] BLOCKED: {reason}. Do NOT retry this agent with different \
         arguments unless you have a concrete reason to."
    )
}

/// What the model is told when the operator's policy refuses a call. The policy may supply its
/// own guidance for the refusal (see [`DelegationPolicy::refusal_guidance`]); without any, the
/// default no-retry wording applies.
fn policy_blocked_note(
    config: &OrchestratorConfig,
    tool_name: &str,
    reason: &str,
    prior_refusals: usize,
) -> String {
    config
        .policy
        .as_ref()
        .and_then(|p| p.refusal_guidance(prior_refusals))
        .map(|guidance| format!("[{tool_name}] BLOCKED: {reason}. {guidance}"))
        .unwrap_or_else(|| blocked_note(tool_name, reason))
}

/// Counts a policy refusal against the agent's attempts in this request, and returns how many it
/// had already used. A refused call spends no agent call, but each retry is another paid
/// completion, so refusals share the failure limit below.
fn record_refusal(failures: &mut HashMap<String, usize>, tool_name: &str) -> usize {
    let attempts = failures.entry(tool_name.to_string()).or_default();
    let prior = *attempts;
    *attempts += 1;
    prior
}

/// How often one agent may fail or be refused in a single request before the loop stops
/// calling it. Left alone, the model re-calls a failing agent until it runs out
/// of turns, and every retry is another paid completion.
const MAX_AGENT_FAILURES: usize = 2;

/// Counts a failed call toward the retry limit. Only agent calls count: a local tool
/// (`write_file`, `bash`, ...) failing on bad arguments is a fixable model error, and
/// blocking it strands the run (e.g. no way left to create files or run tests).
fn record_failure(failures: &mut HashMap<String, usize>, tool_name: &str) {
    if is_delegating_tool(tool_name) {
        *failures.entry(tool_name.to_string()).or_default() += 1;
    }
}

/// Whether `tool_name` has failed often enough in this request to stop calling it.
fn gave_up_on(failures: &HashMap<String, usize>, tool_name: &str) -> bool {
    failures
        .get(tool_name)
        .is_some_and(|n| *n >= MAX_AGENT_FAILURES)
}

fn retry_limit_reason() -> String {
    format!(
        "it already failed {MAX_AGENT_FAILURES} times in this request; answer without it and say it failed"
    )
}

/// The retry limit for one tool call, in `call_is_blocked`'s reporting style.
/// Checked first: a call the loop has given up on spends nothing, flow budget
/// included.
/// Event/UI name for a tool call: `call_agent_x_y` → `x-y` (agent display form); any other
/// tool (`cp_*`, `run_dynamic_workflow`) keeps its exact name so servers can match on it.
/// Event/UI name for one call: like [`display_name`], but the `cp_call_tool` meta tool shows the
/// tool it runs (`arguments.name`, e.g. `cp_deploy_agent`) so rows name the real action.
pub(crate) fn call_display_name(name: &str, args: &serde_json::Value) -> String {
    if name == "cp_call_tool"
        && let Some(inner) = args
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
    {
        return inner.to_string();
    }
    display_name(name)
}

pub(crate) fn display_name(name: &str) -> String {
    match name.strip_prefix("call_agent_") {
        Some(agent) => agent.replace('_', "-"),
        None => name.to_string(),
    }
}

async fn retry_limit_reached(
    tc: &ToolCall,
    agent_display: &str,
    failures: &HashMap<String, usize>,
    tx: &mpsc::Sender<OrchestratorEvent>,
    turn_idx: usize,
    results_for_context: &mut Vec<String>,
) -> bool {
    let name = &tc.function.name;
    if !gave_up_on(failures, name) {
        return false;
    }
    let reason = retry_limit_reason();
    let _ = tx
        .send(OrchestratorEvent::PolicyRejected {
            agent: agent_display.to_string(),
            reason: reason.clone(),
            turn: turn_idx + 1,
            kind: PolicyRejectionKind::RetryLimit,
        })
        .await;
    results_for_context.push(blocked_note(name, &reason));
    true
}

/// The policy + call-guard gate for one tool call, in `run_stream_inner`'s
/// event-channel reporting style (`OrchestratorEvent::PolicyRejected` plus a
/// message telling the model not to retry). Both of its branches call this —
/// they differ in how a turn gets here, not in what a rejection looks like once
/// it has, and this used to be a byte-for-byte copy in each, with no structural
/// signal that a change to one needed the other.
///
/// `CallAdmission::Blocked` means the call was blocked (already reported on `tx`
/// and already pushed onto `results_for_context`), so the caller should
/// `continue` its loop rather than call the tool.
#[allow(clippy::too_many_arguments)]
async fn admit_call(
    tc: &ToolCall,
    agent_display: &str,
    config: &OrchestratorConfig,
    guard: Option<&dyn CallGuard>,
    tx: &mpsc::Sender<OrchestratorEvent>,
    turn_idx: usize,
    failures: &mut HashMap<String, usize>,
    results_for_context: &mut Vec<String>,
) -> CallAdmission {
    let name = &tc.function.name;

    // Operator policy first, before the flow guard: a call the policy rejects
    // should never consume fan-out or depth budget, and `before_call`
    // increments both.
    if let Some(reason) = policy_refusal(config, tc) {
        let _ = tx
            .send(OrchestratorEvent::PolicyRejected {
                agent: agent_display.to_string(),
                reason: reason.clone(),
                turn: turn_idx + 1,
                kind: PolicyRejectionKind::Delegation,
            })
            .await;
        let prior = record_refusal(failures, name);
        results_for_context.push(policy_blocked_note(config, name, &reason, prior));
        return CallAdmission::Blocked;
    }

    // Local tools are not agent calls: they must not use fan-out/depth budget.
    match acquire_guard(guard, tc, agent_display).await {
        Ok(call) => CallAdmission::Admitted(call),
        Err(reason) => {
            let _ = tx
                .send(OrchestratorEvent::PolicyRejected {
                    agent: agent_display.to_string(),
                    reason: reason.clone(),
                    turn: turn_idx + 1,
                    kind: PolicyRejectionKind::FlowGuard,
                })
                .await;
            results_for_context.push(blocked_note(name, &reason));
            CallAdmission::Blocked
        }
    }
}

/// The orchestrator's system prompt. One builder for both loops — `run()` and
/// `run_stream_inner()` previously carried byte-identical copies of this text,
/// so a change to the policy had to be made twice to take effect.
///
/// The roster/protocol/rules block is the stable prefix and the two
/// caller-supplied sections come last, so OpenAI's prefix-based prompt caching
/// hits across turns even when those sections change. `{custom}` (e.g. the L1A
/// supplemental context built in `oss/server/src/router/a2a_dispatch.rs`) is a
/// query-ranked top-k slice, so it varies turn to turn; it used to sit at the
/// very top, where any variation invalidated the whole cached prompt.
///
/// `{policy_footer}` is placed after `{custom}` even though it is the more
/// stable of the two, because it is the one section whose purpose depends on
/// being read last: a rule about HOW to answer was reliably ignored when it sat
/// earlier (see `DelegationPolicy::preamble_footer`). The cost is that the
/// org-rules block — at most fifty short lines — falls outside the cached
/// prefix, while the far larger stable block ahead of it still caches. Ordering
/// them the other way would re-bury the rules behind a `{custom}` that grows
/// with the size of the fleet.
fn build_preamble(
    config: &OrchestratorConfig,
    agents: &[AgentInfo],
    has_other_tools: bool,
) -> String {
    let agent_list: String = agents
        .iter()
        .map(|a| {
            let skills = a
                .skills
                .iter()
                .map(|s| {
                    // The skill's own documented inputs. Without them the model invents wording
                    // for a skill that may only answer to an exact phrase — and the agent then
                    // answers a question the user never asked.
                    let examples = if s.examples.is_empty() {
                        String::new()
                    } else {
                        format!(
                            "\n      send exactly: {}",
                            s.examples
                                .iter()
                                .map(|e| format!("\"{e}\""))
                                .collect::<Vec<_>>()
                                .join(" | ")
                        )
                    };
                    format!("    - {}: {}{}", s.name, s.description, examples)
                })
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "  • {} (tool: `{}`)\n    {}\n{}",
                a.name,
                A2aTool::tool_name(&a.name),
                a.description,
                skills
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");

    let agent_list = if agents.is_empty() && has_other_tools {
        "  (none) Answer the user yourself, using your other tools where they help.".to_string()
    } else {
        agent_list
    };

    // Each section carries its OWN separator rather than taking one from the
    // template, so an absent section leaves nothing behind — not even the blank
    // line a `{placeholder}` wrapped in newlines would. With no policy and no
    // caller preamble the prompt below carries no trace that either seam exists,
    // which `no_policy_leaves_the_preamble_untouched` pins against the exact
    // joins rather than against trimmed text. (It no longer matches the prompt
    // from before the seam byte for byte — `{custom}` has since moved from the
    // top to the tail for prompt-cache stability, see this function's docs.)
    // `custom` carries its own separator for the same reason the policy sections
    // below do: an absent section must leave nothing behind, not even the blank
    // line a `{placeholder}` wrapped in newlines would.
    let custom = match config.preamble.as_deref() {
        Some(text) if !text.trim().is_empty() => format!("\n\n{text}"),
        _ => String::new(),
    };

    let no_agent_fits = if has_other_tools {
        "use your other tools; only when none of them fits either, tell the user directly"
    } else {
        "tell the user directly"
    };

    let current_time = config
        .clock
        .note()
        .map(|note| format!("\n\n{note}"))
        .unwrap_or_default();

    let policy = config.policy.as_ref();
    let delegation_policy = match policy.map(|p| p.preamble_policy()) {
        Some(text) if !text.trim().is_empty() => format!("{text}\n\n"),
        _ => String::new(),
    };
    let policy_footer = match policy.map(|p| p.preamble_footer()) {
        Some(text) if !text.trim().is_empty() => format!("\n\n{text}"),
        _ => String::new(),
    };

    format!(
        r#"You are a ReAct orchestrator. Fulfill user requests by reasoning and delegating to specialized agents.

## Available Agents

{agent_list}

{delegation_policy}## Protocol

1. Analyze the user's request. Determine which agent(s) can help.
2. Call the appropriate agent tool with a clear, specific message.
3. If the task requires multiple agents, call them sequentially — use earlier results to inform later calls.
4. Once you have enough information, respond with a complete answer as plain text (no tool call).
5. If an agent fails, reason about alternatives or inform the user.

## Rules

- Only relay facts from agent responses. Never fabricate.
- Prefer the most specific agent for each sub-task.
- Pass the user's own wording through when the request is itself the thing to relay — an exact
  phrase, a quoted string, a command, an identifier, a fixed test input. Paraphrasing it loses
  information the agent matches on, and the agent then answers a question the user never asked.
- If no agent fits, {no_agent_fits}.
- When calling an agent tool, call it directly — do not first restate its message as your own chat reply. If that agent pauses to ask the user something, your own words would otherwise repeat the same question twice.{custom}{current_time}{policy_footer}"#
    )
}

/// The last gate before a final answer reaches the user: the configured policy,
/// if any, gets to replace it.
///
/// Returns the text to actually send, so callers cannot forget to use the
/// result. With no policy the model's own answer is what ships, which is the
/// open-source behaviour.
fn finalize_answer(
    text: &str,
    config: &OrchestratorConfig,
    agents: &[AgentInfo],
    delegated: bool,
    turn_idx: usize,
) -> String {
    match &config.policy {
        Some(policy) => policy.review_final_answer(text, agents, delegated, turn_idx),
        None => text.to_string(),
    }
}

/// Whose key pays for the orchestrator's own model calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApiKeySource {
    /// The user's own key, saved with an OpenAI config in LLM router.
    Saved,
    /// The server's `OPENAI_API_KEY`.
    #[default]
    Server,
}

/// Splits native history into the request's prompt (last message) and prior chat history.
/// A non-empty `reminder` (the policy's per-turn restatement) becomes the prompt itself, after
/// the whole history, so it is the last text the model reads without growing the history.
fn native_request_messages(history: &[Message], reminder: &str) -> (Message, Vec<Message>) {
    let reminder = reminder.trim();
    if !reminder.is_empty() {
        return (Message::user(reminder), history.to_vec());
    }
    let (last, prior) = history
        .split_last()
        .expect("native history starts with the user query");
    (last.clone(), prior.to_vec())
}

/// One tool turn as native messages: the assistant's text + tool calls, then one user
/// message carrying each call's result under its call id.
fn native_turn_messages(text: &str, tool_calls: &[ToolCall], results: &[String]) -> Vec<Message> {
    use rig::OneOrMany;
    use rig::completion::message::{Text, ToolResult, ToolResultContent, UserContent};
    let mut assistant: Vec<AssistantContent> = Vec::new();
    if !text.trim().is_empty() {
        assistant.push(AssistantContent::Text(Text {
            text: text.to_string(),
        }));
    }
    assistant.extend(tool_calls.iter().cloned().map(AssistantContent::ToolCall));
    let user: Vec<UserContent> = tool_calls
        .iter()
        .zip(results)
        .map(|(tc, r)| {
            UserContent::ToolResult(ToolResult {
                id: tc.id.clone(),
                content: OneOrMany::one(ToolResultContent::Text(Text { text: r.clone() })),
            })
        })
        .collect();
    let mut out = Vec::new();
    if let Ok(content) = OneOrMany::many(assistant) {
        out.push(Message::Assistant { content });
    }
    if let Ok(content) = OneOrMany::many(user) {
        out.push(Message::User { content });
    }
    out
}

/// Configuration for the orchestrator.
#[derive(Debug, Clone)]
pub struct OrchestratorConfig {
    pub max_turns: usize,
    pub model: String,
    pub preamble: Option<String>,
    pub context: ContextConfig,
    pub temperature: Option<f64>,
    /// OpenAI-compatible base URL. If None, uses OPENAI_BASE_URL env var.
    pub base_url: Option<String>,
    /// The user's saved OpenAI key. If None, the router's platform provider is used.
    pub api_key: Option<String>,
    /// Whose key `api_key` is, which decides what a refused key tells the user to do.
    pub api_key_source: ApiKeySource,
    /// Operator policy governing what this orchestration is allowed to do —
    /// see [`DelegationPolicy`]. `None` imposes nothing, which is what an
    /// unconfigured deployment runs with.
    ///
    /// Separate from `preamble` on purpose: `preamble` is the caller's own
    /// framing of what this orchestrator is for, while a policy is operator
    /// rules that outlive any one caller.
    pub policy: Option<Arc<dyn DelegationPolicy>>,
    /// Text sent with every agent call this orchestration makes, as its own
    /// message part after the model's own message. `None` sends the model's
    /// own wording unchanged.
    ///
    /// Distinct from `preamble`, which reaches only this orchestrator's own
    /// system prompt: a minted sub-leg is a fresh conversation with a different
    /// model that never sees the preamble, so content that has to hold for the
    /// *agents* has to travel on the wire to each of them. The loop carries it
    /// as a resolved string rather than a callback because it is by definition
    /// the same for every leg — resolving it once per turn is what keeps a
    /// fan-out from paying for it N times.
    pub outbound_prefix: Option<String>,
    pub attachment_note: Option<String>,
    /// Whether each agent call carries the current date and time as its own part, after
    /// `outbound_prefix` (`nasiko_types::agent_clock`). Off by default: the server switches it on.
    pub clock: AgentClock,
    /// Tell the model to try its other tools before saying no agent fits. Off by default; the
    /// server turns it on only when an edition installs extra control-plane tools.
    pub try_other_tools: bool,
    /// Extra HTTP headers on every model call (e.g. `traceparent`, which the LLM router
    /// requires on agent calls).
    pub llm_headers: Vec<(String, String)>,
    /// The `custom_providers` row backing a non-built-in `DEFAULT_PROVIDER` (e.g.
    /// `aws-bedrock`), resolved by the caller from the DB. `None` for built-ins.
    pub custom_provider: Option<nasiko_llm_router::resolver::CustomProvider>,
    /// Send the run as a growing list of native messages (assistant tool calls, then
    /// tool results by call id) instead of re-packing a sliding window into one user
    /// message each turn. Each request then extends the previous one byte for byte,
    /// so the provider prompt cache reads prior turns instead of re-writing them.
    /// Streaming loop only. Off by default.
    pub native_history: bool,
    /// Recovers an agent's streamed reply cut off mid-task (its pod died) by asking the agent
    /// for the task, and hands the settled task to the loop as the call's result. `None` reports
    /// the cut as a failed call, as an unconfigured deployment always has.
    pub cut_reply_recoverer: Option<Arc<dyn CutReplyRecoverer>>,
}

impl Default for OrchestratorConfig {
    fn default() -> Self {
        Self {
            max_turns: 15,
            model: "gpt-5.5".to_string(),
            preamble: None,
            context: ContextConfig::default(),
            temperature: Some(0.2),
            base_url: None,
            api_key: None,
            api_key_source: ApiKeySource::Server,
            policy: None,
            outbound_prefix: None,
            attachment_note: None,
            clock: AgentClock::OFF,
            try_other_tools: false,
            llm_headers: Vec::new(),
            custom_provider: None,
            native_history: false,
            cut_reply_recoverer: None,
        }
    }
}

/// One message from the chat's earlier turns.
///
/// The orchestrator sends each as its own chat message, ahead of the current request, so the
/// model can tell what was already asked and answered from what it is being asked now. Folding
/// the history into the request as `user:`/`assistant:` lines made many models act on the first
/// `user:` line: a follow-up turn's first agent call carried the previous, already answered
/// question (NAS-1855).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PriorTurn {
    User(String),
    Assistant(String),
}

impl PriorTurn {
    fn is_user(&self) -> bool {
        matches!(self, PriorTurn::User(_))
    }

    fn text(&self) -> &str {
        match self {
            PriorTurn::User(text) | PriorTurn::Assistant(text) => text,
        }
    }
}

/// Stands in for messages ahead of the first one kept, when the history starts on a reply.
const EARLIER_MESSAGES_PLACEHOLDER: &str = "(Earlier messages in this chat are not shown.)";
/// Stands in for a reply the history doesn't hold: it failed, was refused, or was left out.
///
/// It keeps the unanswered message in the history, so "try again" still has something to refer
/// to, and asks the model to leave it alone otherwise. Without that second sentence, some models
/// (`gpt-4.1-mini` in 16 of 20 replays) run the unanswered request again on the next turn, even
/// when the user has moved on: NAS-1855's re-run in another form. Dropping the message instead
/// lost "try again" in every replay, on every model tried.
const NO_REPLY_PLACEHOLDER: &str = "(No reply to this message is in the chat history. Don't act on it unless the user asks again.)";
/// Stands in between two replies, such as a HITL resume's continuation and the reply after it.
const BETWEEN_REPLIES_PLACEHOLDER: &str = "(continued)";

/// The history as the model gets it: blank messages left out, then a placeholder wherever a
/// message is missing, so it starts on a user message, alternates, and ends on an assistant
/// message.
///
/// Some providers (Bedrock's Converse API) refuse two messages with the same role in a row, or a
/// conversation that starts on an assistant message. A chat's stored history can do both: a failed
/// or refused reply is left out, a HITL resume stores a continuation and then a reply, and a
/// windowed or budgeted history can start or stop anywhere. The history is followed by the
/// current request, a user message, so it must also end on an assistant message. Neighbouring
/// messages are never joined, and a trailing question is never joined to the current request: an
/// old question sharing a message with the new one is NAS-1855 again.
fn alternating(turns: Vec<PriorTurn>) -> Vec<PriorTurn> {
    let mut out: Vec<PriorTurn> = Vec::with_capacity(turns.len());
    for turn in turns.into_iter().filter(|t| !t.text().trim().is_empty()) {
        match out.last() {
            None if !turn.is_user() => {
                out.push(PriorTurn::User(EARLIER_MESSAGES_PLACEHOLDER.into()));
            }
            Some(last) if last.is_user() && turn.is_user() => {
                out.push(PriorTurn::Assistant(NO_REPLY_PLACEHOLDER.into()));
            }
            Some(last) if !last.is_user() && !turn.is_user() => {
                out.push(PriorTurn::User(BETWEEN_REPLIES_PLACEHOLDER.into()));
            }
            _ => {}
        }
        out.push(turn);
    }
    if out.last().is_some_and(PriorTurn::is_user) {
        out.push(PriorTurn::Assistant(NO_REPLY_PLACEHOLDER.into()));
    }
    out
}

fn prior_messages(turns: &[PriorTurn]) -> Vec<Message> {
    turns
        .iter()
        .map(|turn| match turn {
            PriorTurn::User(text) => Message::user(text),
            PriorTurn::Assistant(text) => Message::assistant(text),
        })
        .collect()
}

/// The earlier turns' length in characters, assistant turns included. When the history was folded
/// into the request, the undelegated output cap and the input-token estimate counted it through
/// the request's length; now each adds it explicitly, so neither shrinks on a follow-up turn.
fn prior_chars(turns: &[PriorTurn]) -> usize {
    turns.iter().map(|turn| turn.text().chars().count()).sum()
}

/// Trace of a single ReAct turn for observability.
#[derive(Debug, Clone)]
pub struct TurnTrace {
    pub turn: usize,
    pub tool_calls: Vec<ToolCallTrace>,
    pub text_response: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ToolCallTrace {
    pub tool_name: String,
    pub arguments: serde_json::Value,
    pub result: Result<String, String>,
}

/// Result returned from a completed orchestration.
#[derive(Debug, Clone)]
pub struct OrchestrationResult {
    pub response: String,
    pub turns: Vec<TurnTrace>,
    pub context_compacted: bool,
}

/// Adapter letting a shared `Arc<dyn ToolDyn>` be registered in a fresh rig `ToolSet` each run
/// (rig's `ToolSet` takes owned `impl ToolDyn`, and `Arc<dyn ToolDyn>` isn't one).
struct SharedTool(Arc<dyn ToolDyn>);

impl ToolDyn for SharedTool {
    fn name(&self) -> String {
        self.0.name()
    }

    fn definition(
        &self,
        prompt: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolDefinition> + Send + Sync + '_>>
    {
        self.0.definition(prompt)
    }

    fn call(
        &self,
        args: String,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<String, ToolError>> + Send + Sync + '_>,
    > {
        self.0.call(args)
    }
}

/// A run needs at least one tool: an A2A agent or a caller-registered extra tool.
fn ensure_tools_available(agent_count: usize, extra_count: usize) -> Result<(), OrchestratorError> {
    if agent_count == 0 && extra_count == 0 {
        Err(OrchestratorError::NoAgents)
    } else {
        Ok(())
    }
}

/// Registers caller-supplied local tools after the agent tools, appending their definitions.
async fn add_extra_tools(
    mut builder: rig::tool::ToolSetBuilder,
    defs: &mut Vec<ToolDefinition>,
    extra: &[Arc<dyn ToolDyn>],
) -> rig::tool::ToolSetBuilder {
    for tool in extra {
        defs.push(tool.definition(String::new()).await);
        builder = builder.static_tool(SharedTool(tool.clone()));
    }
    builder
}

/// The ReAct orchestrator. Holds the registry, context, and LLM config.
pub struct Orchestrator {
    extra_tools: Vec<Arc<dyn ToolDyn>>,
    config: OrchestratorConfig,
    registry: AgentRegistry,
    a2a_client: Arc<A2aClient>,
    context: ContextManager,
    guard: Option<Arc<dyn CallGuard>>,
    model: Result<UsageModel, String>,
    /// Sent ahead of the request on every model call this orchestration makes. See [`PriorTurn`].
    prior_turns: Vec<PriorTurn>,
}

impl Orchestrator {
    pub fn new(config: OrchestratorConfig, registry_source: RegistrySource) -> Self {
        let a2a_client = Arc::new(A2aClient::new());
        let registry = AgentRegistry::new(registry_source);
        let context = ContextManager::new(config.context.clone());
        let model = UsageModel::from_config(&config);
        Self {
            model,
            config,
            registry,
            a2a_client,
            context,
            guard: None,
            prior_turns: Vec::new(),
            extra_tools: Vec::new(),
        }
    }

    /// The chat's earlier turns, oldest first. The query passed to `run`/`run_stream` is then
    /// only the current request.
    ///
    /// They may come in any order of roles: they are made to alternate here (see `alternating`),
    /// and that is what every model call sends and what the output cap and the input estimate
    /// count.
    pub fn with_prior_turns(mut self, turns: Vec<PriorTurn>) -> Self {
        self.prior_turns = alternating(turns);
        self
    }

    /// Register local built-in tools (file read/write, ...) offered to the model alongside the
    /// A2A agent tools in both `run` and `run_stream`. With extra tools present, an empty agent
    /// registry is no longer an error.
    pub fn with_extra_tools(mut self, tools: Vec<Arc<dyn ToolDyn>>) -> Self {
        self.extra_tools.extend(tools);
        self
    }

    /// This turn's IP-3 measurement (tool-result bytes in and out), shared with the clone
    /// `run_stream` hands to its spawned task — so a streaming turn's compression is visible here
    /// even though nothing else about that turn's context is. Take it before the run, read it
    /// after.
    pub fn compression_tally(&self) -> crate::context::CompressionTally {
        self.context.compression_tally()
    }

    pub fn with_a2a_client(mut self, client: A2aClient) -> Self {
        self.a2a_client = Arc::new(client);
        self
    }

    pub fn with_guard(mut self, guard: Arc<dyn CallGuard>) -> Self {
        self.guard = Some(guard);
        self
    }

    /// Discover agents from the registry. Call before `run()`.
    pub async fn init(&self) -> Result<Vec<AgentInfo>, OrchestratorError> {
        let agents = self
            .registry
            .discover()
            .await
            .map_err(|e| OrchestratorError::Registry(e.to_string()))?;

        tracing::info!(count = agents.len(), "agents discovered");
        for a in &agents {
            tracing::debug!(name = %a.name, endpoint = %a.endpoint, "registered agent");
        }
        Ok(agents)
    }

    /// Run the ReAct loop for a user query.
    pub async fn run(
        &mut self,
        user_query: &str,
    ) -> Result<OrchestrationResult, OrchestratorError> {
        self.context.push_user(user_query);

        if self.context.needs_compaction() {
            self.context.compact_simple();
            tracing::info!(
                tokens = self.context.estimated_tokens(),
                "context compacted"
            );
        }

        let agents = self.registry.agents().await;
        ensure_tools_available(agents.len(), self.extra_tools.len())?;

        let model = self.build_model()?;
        let (toolset, tool_defs) = self.build_tools(&agents).await;
        let preamble = build_preamble(
            &self.config,
            &agents,
            self.config.try_other_tools && !self.extra_tools.is_empty(),
        );
        let prior = prior_messages(&self.prior_turns);
        let prior_chars = prior_chars(&self.prior_turns);

        let mut turns = Vec::new();
        let mut context_compacted = false;
        let mut delegated = false;
        let mut failures: HashMap<String, usize> = HashMap::new();

        // Preamble is STABLE across turns — provider can cache this prefix.
        // All dynamic context goes into user messages instead.
        for turn_idx in 0..self.config.max_turns {
            if let Some(g) = &self.guard
                && let Err(reason) = g.before_completion().await
            {
                return Err(OrchestratorError::Refused(reason));
            }
            let window = self.context.window();

            // Build the user prompt with context embedded (changes each turn)
            let user_prompt = if turn_idx == 0 && window.summary.is_none() {
                user_query.to_string()
            } else {
                let ctx = window.format_for_prompt();
                format!(
                    "{ctx}\n\nCurrent request: {user_query}\n\n\
                     Based on the above context and tool results, continue. \
                     If you have enough information, respond with your final answer (no tool call)."
                )
            };

            let mut req = model
                .completion_request(Message::user(&user_prompt))
                .messages(prior.clone())
                .preamble(preamble.clone())
                .tools(tool_defs.clone());

            // Nothing the policy will accept from an undelegated turn is long,
            // and anything long is about to be discarded — so stop paying to
            // generate it. Sized against the query and the earlier turns, because
            // this is also the turn that relays them into a tool call.
            if !delegated
                && let Some(cap) = self.config.policy.as_ref().and_then(|p| {
                    p.undelegated_max_tokens(user_query.chars().count() + prior_chars)
                })
            {
                req = req.max_tokens(cap);
            }

            if let Some(temp) = self.config.temperature {
                req = req.temperature(temp);
            }

            let response = req
                .send()
                .await
                .map_err(|e| OrchestratorError::Completion(failure_text(&e)))?;

            // This completion's total token cost, attributed evenly across
            // however many tool calls it produced (best available granularity
            // — the API gives one usage figure per completion, not per tool
            // call). Without this, `after_call` always received a literal 0
            // and `FlowGuard::record_tokens`/`TokenBudgetExhausted` could
            // never fire.
            let completion_tokens = response.raw_response.usage.as_ref().map(|u| u.total_tokens);

            // Partition the response into text and tool calls
            let mut text_parts = Vec::new();
            let mut tool_calls = Vec::new();

            for content in response.choice.iter() {
                match content {
                    AssistantContent::Text(t) => text_parts.push(t.text.clone()),
                    AssistantContent::ToolCall(tc) => tool_calls.push(tc.clone()),
                }
            }

            // If there are tool calls, execute them all
            if !tool_calls.is_empty() {
                let tokens_per_call = tokens_per_tool_call(completion_tokens, tool_calls.len());
                let mut trace = TurnTrace {
                    turn: turn_idx + 1,
                    tool_calls: Vec::new(),
                    text_response: if text_parts.is_empty() {
                        None
                    } else {
                        Some(text_parts.join("\n"))
                    },
                };

                let mut results_for_context = Vec::new();

                for tc in &tool_calls {
                    let name = &tc.function.name;
                    let args_str = tc.function.arguments.to_string();

                    let agent_display = call_display_name(name, &tc.function.arguments);

                    if gave_up_on(&failures, name) {
                        let reason = retry_limit_reason();
                        trace.tool_calls.push(ToolCallTrace {
                            tool_name: name.clone(),
                            arguments: tc.function.arguments.clone(),
                            result: Err(reason.clone()),
                        });
                        results_for_context.push(blocked_note(name, &reason));
                        continue;
                    }

                    // Operator policy first — see the streaming path's own note.
                    // Shares `policy_refusal`/`blocked_note` with that path, so
                    // the two entry points cannot reach different verdicts or
                    // teach the model different lessons about the same block.
                    if let Some(reason) = policy_refusal(&self.config, tc) {
                        tracing::warn!(tool = %name, %reason, "delegation policy blocked");
                        trace.tool_calls.push(ToolCallTrace {
                            tool_name: name.clone(),
                            arguments: tc.function.arguments.clone(),
                            result: Err(reason.clone()),
                        });
                        let prior = record_refusal(&mut failures, name);
                        results_for_context.push(policy_blocked_note(
                            &self.config,
                            name,
                            &reason,
                            prior,
                        ));
                        continue;
                    }

                    // Enforce call guard
                    let call_handle =
                        match acquire_guard(self.guard.as_deref(), tc, &agent_display).await {
                            Ok(call) => call,
                            Err(reason) => {
                                tracing::warn!(tool = %name, %reason, "call guard blocked");
                                trace.tool_calls.push(ToolCallTrace {
                                    tool_name: name.clone(),
                                    arguments: tc.function.arguments.clone(),
                                    result: Err(format!("blocked: {}", reason)),
                                });
                                results_for_context.push(format!("[{}] Blocked: {}", name, reason));
                                continue;
                            }
                        };

                    tracing::info!(turn = turn_idx + 1, tool = %name, "executing tool");

                    let target = call_handle.primary().and_then(|h| h.target());
                    let result = traced_tool_call(
                        name,
                        &tc.id,
                        args_str.len(),
                        with_call_target(target, toolset.call(name, args_str)),
                    )
                    .await;
                    let guarded_agents = finish_agent_call(call_handle, &result);

                    // A pause is not a tool outcome to trace or reason over — stop the whole run
                    // immediately, before it's recorded as just another failed/successful call.
                    if let ToolOutcome::AwaitingHuman {
                        agent,
                        agent_id,
                        pause,
                    } = classify_tool_result(&result)
                    {
                        if let Some(g) = self.guard.as_deref() {
                            release_guard(Some(g), &guarded_agents, tokens_per_call).await;
                        }
                        // Preserve any earlier calls in this same batch that already completed
                        // before this one paused — without this, they're silently discarded here,
                        // since the push_tool_result call below (which normally records the whole
                        // batch) is never reached once we return. `results_for_context.len()` is
                        // exactly the count of `tool_calls` processed so far: every earlier
                        // iteration either pushed a result/error/block entry or hit this same
                        // pause check itself, so the slice lines up with what's actually recorded.
                        if !results_for_context.is_empty() {
                            let completed_names = tool_calls[..results_for_context.len()]
                                .iter()
                                .map(|tc| tc.function.name.as_str())
                                .collect::<Vec<_>>();
                            self.context.push_tool_result(
                                &completed_names,
                                &results_for_context.join("\n\n"),
                            );
                        }
                        return Err(OrchestratorError::AwaitingHuman {
                            agent,
                            agent_id,
                            pause: Box::new(pause),
                        });
                    }

                    let call_trace = ToolCallTrace {
                        tool_name: name.clone(),
                        arguments: tc.function.arguments.clone(),
                        result: result
                            .as_ref()
                            .map(|s| s.clone())
                            .map_err(|e| e.to_string()),
                    };
                    trace.tool_calls.push(call_trace);

                    match result {
                        Ok(output) => {
                            if let Some(g) = self.guard.as_deref() {
                                release_guard(Some(g), &guarded_agents, tokens_per_call).await;
                            }
                            results_for_context.push(format!("[{}] Result: {}", name, output));
                            delegated = true;
                            if workflow_failed(name, &output) {
                                record_failure(&mut failures, name);
                            }
                        }
                        Err(e) => {
                            // Balance the before_call() depth increment even on
                            // failure — otherwise a failed tool call permanently
                            // leaks flow-depth and later legitimate calls in the
                            // same flow get falsely rejected with MaxDepthExceeded.
                            if let Some(g) = self.guard.as_deref() {
                                release_guard(Some(g), &guarded_agents, tokens_per_call).await;
                            }
                            tracing::warn!(tool = %name, error = %e, "tool failed");
                            record_failure(&mut failures, name);
                            results_for_context.push(format!("[{}] Error: {}", name, e));
                        }
                    }
                }

                // Push combined tool results as a single observation
                let combined = results_for_context.join("\n\n");
                self.context.push_tool_result(
                    &tool_calls
                        .iter()
                        .map(|tc| tc.function.name.as_str())
                        .collect::<Vec<_>>(),
                    &combined,
                );

                turns.push(trace);
            } else {
                // No tool calls — this is the final text response
                let final_text = finalize_answer(
                    &text_parts.join("\n"),
                    &self.config,
                    &agents,
                    delegated,
                    turn_idx,
                );
                self.context.push_assistant(&final_text);

                turns.push(TurnTrace {
                    turn: turn_idx + 1,
                    tool_calls: Vec::new(),
                    text_response: Some(final_text.clone()),
                });

                return Ok(OrchestrationResult {
                    response: final_text,
                    turns,
                    context_compacted,
                });
            }

            // Mid-loop compaction check
            if self.context.needs_compaction() {
                self.context.compact_simple();
                context_compacted = true;
                tracing::info!(
                    tokens = self.context.estimated_tokens(),
                    "mid-loop compaction"
                );
            }
        }

        Err(OrchestratorError::MaxTurnsExceeded(self.config.max_turns))
    }

    /// Run the ReAct loop, streaming events to the caller via a channel.
    /// Returns a receiver; the orchestration runs in the background.
    /// `file_parts` are pre-serialized A2A Part JSON values from the user's
    /// upload — forwarded to whichever agent the orchestrator selects.
    ///
    /// The in-memory context this streams against is write-only from the caller's perspective:
    /// `context` below is a clone handed to the spawned task, and every `push_tool_result`/
    /// `push_assistant` inside `run_stream_inner` mutates that clone, which is simply dropped when
    /// the task ends — `self.context` on this `Orchestrator` is never updated by a streaming turn,
    /// including the record that a sub-agent paused awaiting a human (found in review). This is
    /// currently safe only because the one caller that resumes after a streaming pause
    /// (`trigger_new_orchestrator_turn`, `oss/server/src/hitl/mod.rs`) rebuilds its own context
    /// from `SessionHistory::fetch` rather than trusting this `Orchestrator`'s in-memory state — do
    /// not add a caller that relies on `self.context` reflecting a prior `run_stream` call's
    /// effects without first making this shared (e.g. `Arc<Mutex<ContextManager>>`) rather than
    /// cloned.
    pub fn run_stream(
        &mut self,
        user_query: &str,
        file_parts: Vec<nasiko_types::a2a::Part>,
    ) -> mpsc::Receiver<OrchestratorEvent> {
        self.run_stream_abortable(user_query, file_parts).0
    }

    /// Like [`Self::run_stream`], plus the background task's handle: `abort()` drops the loop
    /// future at its next await (in-flight LLM and tool calls stop), and awaiting it waits for that.
    pub fn run_stream_abortable(
        &mut self,
        user_query: &str,
        file_parts: Vec<nasiko_types::a2a::Part>,
    ) -> (
        mpsc::Receiver<OrchestratorEvent>,
        tokio::task::JoinHandle<()>,
    ) {
        let (tx, rx) = mpsc::channel(64);
        let query = query_with_attachment_note(user_query, &file_parts);

        // Pre-serialize file parts to JSON once; the A2aTool will include them
        // in every agent call's message.parts alongside the text part.
        let file_parts_json: Vec<serde_json::Value> = file_parts
            .iter()
            .filter_map(|p| serde_json::to_value(p).ok())
            .collect();

        // Clone what we need for the spawned task
        let config = self.config.clone();
        let registry = self.registry.clone();
        let agents_ctx = AgentCallContext {
            a2a_client: self.a2a_client.clone(),
            model: self.model.clone(),
        };
        let mut context = self.context.clone();
        let guard = self.guard.clone();
        let prior = prior_messages(&self.prior_turns);
        let prior_chars = prior_chars(&self.prior_turns);
        let extra_tools = self.extra_tools.clone();

        use tracing::Instrument;
        let handle = tokio::spawn(
            async move {
                let _ = run_stream_inner(
                    &config,
                    &registry,
                    &agents_ctx,
                    &mut context,
                    &prior,
                    prior_chars,
                    &query,
                    &tx,
                    guard.as_deref(),
                    &file_parts_json,
                    &extra_tools,
                )
                .await;
            }
            .in_current_span(),
        );

        (rx, handle)
    }

    /// Reset the context for a new conversation.
    pub fn reset_context(&mut self) {
        self.context = ContextManager::new(self.config.context.clone());
        self.prior_turns.clear();
    }

    fn build_model(&self) -> Result<UsageModel, OrchestratorError> {
        self.model.clone().map_err(OrchestratorError::LlmConfig)
    }

    async fn build_tools(&self, agents: &[AgentInfo]) -> (ToolSet, Vec<ToolDefinition>) {
        let mut builder = ToolSet::builder();
        let mut defs = Vec::new();

        for agent in agents {
            let tool = A2aTool::new(agent.clone(), self.a2a_client.clone())
                .with_policy(self.config.policy.clone())
                .with_outbound_prefix(self.config.outbound_prefix.clone())
                .with_clock(self.config.clock)
                .with_attachment_note(self.config.attachment_note.clone())
                .with_cut_reply_recoverer(self.config.cut_reply_recoverer.clone());
            defs.push(ToolDyn::definition(&tool, String::new()).await);
            builder = builder.static_tool(tool);
        }
        builder = add_extra_tools(builder, &mut defs, &self.extra_tools).await;

        (builder.build(), defs)
    }
}

/// What's needed to actually reach an agent — the shared HTTP client. (Agents
/// carry their own MCP gateway credential; no per-call user token exists.)
struct AgentCallContext {
    a2a_client: Arc<A2aClient>,
    model: Result<UsageModel, String>,
}

/// Inner streaming implementation. Sends events to the channel as orchestration progresses.
#[allow(clippy::too_many_arguments)]
async fn run_stream_inner(
    config: &OrchestratorConfig,
    registry: &AgentRegistry,
    agents_ctx: &AgentCallContext,
    context: &mut ContextManager,
    prior: &[Message],
    prior_chars: usize,
    user_query: &str,
    tx: &mpsc::Sender<OrchestratorEvent>,
    guard: Option<&dyn CallGuard>,
    file_parts: &[serde_json::Value],
    extra_tools: &[Arc<dyn ToolDyn>],
) -> Result<(), OrchestratorError> {
    context.push_user(user_query);

    if context.needs_compaction() {
        context.compact_simple();
    }

    let agents = registry.agents().await;
    if let Err(e) = ensure_tools_available(agents.len(), extra_tools.len()) {
        let _ = tx
            .send(OrchestratorEvent::Error {
                message: "no agents available".into(),
            })
            .await;
        return Err(e);
    }

    let model = match agents_ctx.model.clone() {
        Ok(model) => model,
        Err(message) => {
            let _ = tx
                .send(OrchestratorEvent::Error {
                    message: message.clone(),
                })
                .await;
            return Err(OrchestratorError::LlmConfig(message));
        }
    };

    // Build tools from agents. This is the streaming loop, so each agent call
    // relays the sub-agent's live progress into the event stream.
    let mut builder = ToolSet::builder();
    let mut tool_defs = Vec::new();
    for agent in &agents {
        // Streaming loop: each agent call relays live progress into the stream.
        let tool = A2aTool::new(agent.clone(), agents_ctx.a2a_client.clone())
            .with_progress(tx.clone())
            .with_file_parts(file_parts.to_vec())
            .with_policy(config.policy.clone())
            .with_outbound_prefix(config.outbound_prefix.clone())
            .with_clock(config.clock)
            .with_attachment_note(config.attachment_note.clone())
            .with_cut_reply_recoverer(config.cut_reply_recoverer.clone());
        tool_defs.push(ToolDyn::definition(&tool, String::new()).await);
        builder = builder.static_tool(tool);
    }
    builder = add_extra_tools(builder, &mut tool_defs, extra_tools).await;
    let toolset = builder.build();

    let preamble = build_preamble(
        config,
        &agents,
        config.try_other_tools && !extra_tools.is_empty(),
    );

    let mut context_compacted = false;
    // Set once any agent call in this run returns successfully. Handed to the
    // policy's final-answer review below, which may treat an answer produced
    // without a single successful call differently — see [`DelegationPolicy`].
    let mut delegated = false;
    let mut failures: HashMap<String, usize> = HashMap::new();
    // `native_history`: the whole run as native messages, append-only. It starts with the chat's
    // earlier turns, so they sit ahead of the current request as they do without it.
    let mut history: Vec<Message> = prior
        .iter()
        .cloned()
        .chain(std::iter::once(Message::user(user_query)))
        .collect();

    for turn_idx in 0..config.max_turns {
        if let Some(g) = guard
            && let Err(reason) = g.before_completion().await
        {
            let _ = tx
                .send(OrchestratorEvent::Error {
                    message: reason.clone(),
                })
                .await;
            return Err(OrchestratorError::Refused(reason));
        }
        let window = context.window();

        // Restated per turn, not only in the system prompt: the turn that writes
        // the answer is the one that has to obey a rule about HOW to answer, and
        // this is the last text the model reads. Empty when no policy is
        // configured, or when the policy has nothing to restate, so an
        // unconfigured deployment's prompt is byte-identical to before.
        let policy_reminder = config
            .policy
            .as_ref()
            .and_then(|p| p.turn_reminder())
            .unwrap_or("");

        let user_prompt = if turn_idx == 0 && window.summary.is_none() {
            // Turn 0 gets the reminder too. It used to be the bare query, on the
            // assumption that turn 0 only ever plans a tool call and the answer
            // comes later — but a turn that answers immediately lands here, and
            // that is exactly what the HITL resume does (its own prompt tells it
            // not to call anyone again). Observed live: a resumed email turn
            // answered without naming the agent, with a "cite the agent" rule
            // configured, because this branch never mentioned the rules.
            format!("{user_query}{policy_reminder}")
        } else {
            let ctx = window.format_for_prompt();
            format!(
                "{ctx}\n\nCurrent request: {user_query}\n\n\
                 Based on the above context and tool results, continue. \
                 If you have enough information, respond with your final answer (no tool call).\
                 {policy_reminder}"
            )
        };

        // Keep turn 0 responsive unless policy can replace its final answer.
        // Later turns remain buffered so final-answer review precedes delivery.
        // Both paths capture provider usage; neither reissues a completed call.
        let use_non_streaming = turn_idx > 0
            || config
                .policy
                .as_ref()
                .is_some_and(|p| p.buffer_every_turn());

        if use_non_streaming {
            let mut req = (if config.native_history {
                let (prompt, prior) = native_request_messages(&history, policy_reminder);
                model.completion_request(prompt).messages(prior)
            } else {
                model
                    .completion_request(Message::user(&user_prompt))
                    .messages(prior.to_vec())
            })
            .preamble(preamble.clone())
            .tools(tool_defs.clone());

            // Nothing the policy will accept from an undelegated turn is long,
            // and anything long is about to be discarded — so stop paying to
            // generate it. Sized against the query and the earlier turns, because
            // this is also the turn that relays them into a tool call.
            if !delegated
                && let Some(cap) = config.policy.as_ref().and_then(|p| {
                    p.undelegated_max_tokens(user_query.chars().count() + prior_chars)
                })
            {
                req = req.max_tokens(cap);
            }

            if let Some(temp) = config.temperature {
                req = req.temperature(temp);
            }

            let call_identity = model.call_identity(false);
            let response = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx
                        .send(OrchestratorEvent::Error {
                            message: failure_text(&e),
                        })
                        .await;
                    return Err(OrchestratorError::Completion(failure_text(&e)));
                }
            };

            let completion_tokens = response
                .raw_response
                .usage
                .as_ref()
                .map(|usage| usage.total_tokens);
            if let Some(usage) = response.raw_response.usage {
                let _ = tx.send(OrchestratorEvent::Usage { usage }).await;
            }

            if completion_tokens.is_none() {
                let output_chars = response
                    .choice
                    .iter()
                    .map(|content| match content {
                        AssistantContent::Text(text) => text.text.len(),
                        AssistantContent::ToolCall(tool) => {
                            tool.function.arguments.to_string().len()
                        }
                    })
                    .sum();
                let usage = call_identity.estimated(
                    estimate_tokens_from_chars(preamble.len() + prior_chars + user_prompt.len()),
                    estimate_tokens_from_chars(output_chars),
                );
                let _ = tx.send(OrchestratorEvent::Usage { usage }).await;
            }

            // Partition the response
            let mut text_parts = Vec::new();
            let mut tool_calls = Vec::new();

            for content in response.choice.iter() {
                match content {
                    AssistantContent::Text(t) => text_parts.push(t.text.clone()),
                    AssistantContent::ToolCall(tc) => tool_calls.push(tc.clone()),
                }
            }

            if !tool_calls.is_empty() {
                if !text_parts.is_empty() {
                    let _ = tx
                        .send(OrchestratorEvent::Thinking {
                            content: text_parts.join(""),
                        })
                        .await;
                }

                // This completion's total token cost, attributed evenly across
                // however many tool calls it produced — see `run`'s identical
                // comment for why `after_call` previously always got a literal 0.
                let tokens_per_call = tokens_per_tool_call(completion_tokens, tool_calls.len());

                let mut results_for_context = Vec::new();

                for tc in &tool_calls {
                    let name = &tc.function.name;
                    let args_str = tc.function.arguments.to_string();

                    let msg = tc
                        .function
                        .arguments
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();

                    let agent_display = call_display_name(name, &tc.function.arguments);

                    if retry_limit_reached(
                        tc,
                        &agent_display,
                        &failures,
                        tx,
                        turn_idx,
                        &mut results_for_context,
                    )
                    .await
                    {
                        continue;
                    }

                    let call_handle = match admit_call(
                        tc,
                        &agent_display,
                        config,
                        guard,
                        tx,
                        turn_idx,
                        &mut failures,
                        &mut results_for_context,
                    )
                    .await
                    {
                        CallAdmission::Blocked => continue,
                        CallAdmission::Admitted(handle) => handle,
                    };

                    let policy_score = config
                        .policy
                        .as_ref()
                        .and_then(|p| p.call_score(&tc.function.arguments));
                    tracing::info!(
                        target: "nasiko::orchestrator",
                        agent = %agent_display,
                        policy_score = ?policy_score,
                        turn = turn_idx + 1,
                        "delegating to agent: the call cleared every configured gate"
                    );
                    let _ = tx
                        .send(OrchestratorEvent::ToolCall {
                            agent: agent_display.clone(),
                            message: msg,
                            turn: turn_idx + 1,
                            policy_score,
                        })
                        .await;

                    let started = std::time::Instant::now();
                    let target = call_handle.primary().and_then(|h| h.target());
                    let result = traced_tool_call(
                        name,
                        &tc.id,
                        args_str.len(),
                        with_call_target(target, toolset.call(name, args_str)),
                    )
                    .await;
                    let duration_ms = started.elapsed().as_millis() as u64;
                    let guarded_agents = finish_agent_call(call_handle, &result);

                    // A pause is not a tool outcome to relay as ToolResult or reason over — stop
                    // this run immediately, before the LLM ever sees it as a completed call.
                    //
                    // Do NOT also send OrchestratorEvent::AwaitingHuman here: this A2aTool was
                    // built `.with_progress(tx.clone())` (same `tx` this function itself uses),
                    // so `call_streaming`'s own forwarder task already relayed the identical
                    // event on this same channel, live, before `toolset.call()` even returned —
                    // sending it again here would deliver it twice to a2a_dispatch.rs.
                    if let ToolOutcome::AwaitingHuman { .. } = classify_tool_result(&result) {
                        if let Some(g) = guard {
                            release_guard(Some(g), &guarded_agents, tokens_per_call).await;
                        }
                        // Preserve any earlier calls in this same batch that already completed
                        // before this one paused — without this, they're silently discarded here,
                        // since the push_tool_result call below (which normally records the whole
                        // batch) is never reached once we return. `results_for_context.len()` is
                        // exactly the count of `tool_calls` processed so far: every earlier
                        // iteration either pushed a result/error/block entry or hit this same
                        // pause check itself, so the slice lines up with what's actually recorded.
                        if !results_for_context.is_empty() {
                            let completed_names = tool_calls[..results_for_context.len()]
                                .iter()
                                .map(|tc| tc.function.name.as_str())
                                .collect::<Vec<_>>();
                            context.push_tool_result(
                                &completed_names,
                                &results_for_context.join("\n\n"),
                            );
                        }
                        return Ok(());
                    }

                    match &result {
                        Ok(output) => {
                            if let Some(g) = guard {
                                release_guard(Some(g), &guarded_agents, tokens_per_call).await;
                            }
                            let _ = tx
                                .send(OrchestratorEvent::ToolResult {
                                    agent: agent_display,
                                    result: output.clone(),
                                    success: true,
                                    turn: turn_idx + 1,
                                    duration_ms,
                                })
                                .await;
                            results_for_context.push(format!("[{}] Result: {}", name, output));
                            delegated = true;
                            if workflow_failed(name, output) {
                                record_failure(&mut failures, name);
                            }
                        }
                        Err(e) => {
                            // Balance the before_call() depth increment even on
                            // failure — otherwise a failed tool call permanently
                            // leaks flow-depth and later legitimate calls in the
                            // same flow get falsely rejected with MaxDepthExceeded.
                            if let Some(g) = guard {
                                release_guard(Some(g), &guarded_agents, tokens_per_call).await;
                            }
                            let err_str = e.to_string();
                            record_failure(&mut failures, name);
                            let _ = tx
                                .send(OrchestratorEvent::ToolResult {
                                    agent: agent_display,
                                    result: err_str.clone(),
                                    success: false,
                                    turn: turn_idx + 1,
                                    duration_ms,
                                })
                                .await;
                            results_for_context.push(format!("[{}] Error: {}", name, err_str));
                        }
                    }
                }

                let combined = results_for_context.join("\n\n");
                if config.native_history {
                    history.extend(native_turn_messages(
                        &text_parts.join(""),
                        &tool_calls,
                        &results_for_context
                            .iter()
                            .zip(&tool_calls)
                            .map(|(r, tc)| {
                                context.compress_tool_result(&[tc.function.name.as_str()], r)
                            })
                            .collect::<Vec<_>>(),
                    ));
                }
                context.push_tool_result(
                    &tool_calls
                        .iter()
                        .map(|tc| tc.function.name.as_str())
                        .collect::<Vec<_>>(),
                    &combined,
                );
            } else {
                // Final answer from non-streaming — emit as Content chunks
                let final_text =
                    finalize_answer(&text_parts.join("\n"), config, &agents, delegated, turn_idx);
                for chunk in final_text.chars().collect::<Vec<_>>().chunks(200) {
                    let s: String = chunk.iter().collect();
                    let _ = tx.send(OrchestratorEvent::Content { content: s }).await;
                }
                context.push_assistant(&final_text);

                let _ = tx
                    .send(OrchestratorEvent::Done {
                        turns: turn_idx + 1,
                        context_compacted,
                    })
                    .await;

                return Ok(());
            }
        } else {
            // Streaming path (turn 0 or when we want real-time output)
            let mut req = (if config.native_history {
                let (prompt, prior) = native_request_messages(&history, policy_reminder);
                model.completion_request(prompt).messages(prior)
            } else {
                model
                    .completion_request(Message::user(&user_prompt))
                    .messages(prior.to_vec())
            })
            .preamble(preamble.clone())
            .tools(tool_defs.clone());

            // Nothing the policy will accept from an undelegated turn is long,
            // and anything long is about to be discarded — so stop paying to
            // generate it. Sized against the query and the earlier turns, because
            // this is also the turn that relays them into a tool call.
            if !delegated
                && let Some(cap) = config.policy.as_ref().and_then(|p| {
                    p.undelegated_max_tokens(user_query.chars().count() + prior_chars)
                })
            {
                req = req.max_tokens(cap);
            }

            if let Some(temp) = config.temperature {
                req = req.temperature(temp);
            }

            let call_identity = model.call_identity(true);
            let mut stream = match model.stream_request(req.build()).await {
                Ok(s) => s,
                Err(e) => {
                    let _ = tx
                        .send(OrchestratorEvent::Error {
                            message: failure_text(&e),
                        })
                        .await;
                    return Err(OrchestratorError::Completion(failure_text(&e)));
                }
            };

            let mut text_parts = Vec::new();
            let mut tool_calls = Vec::new();

            let mut completion_tokens = None;
            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(CompletionEvent::Usage(usage)) => {
                        completion_tokens = Some(usage.total_tokens);
                        let _ = tx.send(OrchestratorEvent::Usage { usage }).await;
                    }
                    Ok(CompletionEvent::Text(text)) => {
                        text_parts.push(text.clone());
                        let _ = tx.send(OrchestratorEvent::Content { content: text }).await;
                    }
                    Ok(CompletionEvent::Tool(tool)) => tool_calls.push(tool),
                    Err(e) => {
                        let _ = tx
                            .send(OrchestratorEvent::Error {
                                message: failure_text(&e),
                            })
                            .await;
                        return Err(OrchestratorError::Completion(failure_text(&e)));
                    }
                }
            }

            // Missing provider usage is not evidence of zero usage or cache misses.
            if completion_tokens.is_none() {
                let output_chars: usize = text_parts.iter().map(|t| t.len()).sum::<usize>()
                    + tool_calls
                        .iter()
                        .map(|tc| tc.function.arguments.to_string().len())
                        .sum::<usize>();
                let input_chars = preamble.len() + prior_chars + user_prompt.len();
                let _ = tx
                    .send(OrchestratorEvent::Usage {
                        usage: call_identity.estimated(
                            estimate_tokens_from_chars(input_chars),
                            estimate_tokens_from_chars(output_chars),
                        ),
                    })
                    .await;
            }

            if !tool_calls.is_empty() {
                // Note: unlike the non-streaming branch below, no `Thinking`
                // event is sent here — any pre-tool-call text was already
                // delivered live via `Content` as it streamed above, so
                // re-sending it as `Thinking` would just print it twice.

                let tokens_per_call = tokens_per_tool_call(completion_tokens, tool_calls.len());
                let mut results_for_context = Vec::new();

                for tc in &tool_calls {
                    let name = &tc.function.name;
                    let args_str = tc.function.arguments.to_string();

                    let msg = tc
                        .function
                        .arguments
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();

                    let agent_display = call_display_name(name, &tc.function.arguments);

                    if retry_limit_reached(
                        tc,
                        &agent_display,
                        &failures,
                        tx,
                        turn_idx,
                        &mut results_for_context,
                    )
                    .await
                    {
                        continue;
                    }
                    let call_handle = match admit_call(
                        tc,
                        &agent_display,
                        config,
                        guard,
                        tx,
                        turn_idx,
                        &mut failures,
                        &mut results_for_context,
                    )
                    .await
                    {
                        CallAdmission::Blocked => continue,
                        CallAdmission::Admitted(handle) => handle,
                    };

                    let policy_score = config
                        .policy
                        .as_ref()
                        .and_then(|p| p.call_score(&tc.function.arguments));
                    tracing::info!(
                        target: "nasiko::orchestrator",
                        agent = %agent_display,
                        policy_score = ?policy_score,
                        turn = turn_idx + 1,
                        "delegating to agent: the call cleared every configured gate"
                    );
                    let _ = tx
                        .send(OrchestratorEvent::ToolCall {
                            agent: agent_display.clone(),
                            message: msg,
                            turn: turn_idx + 1,
                            policy_score,
                        })
                        .await;

                    let started = std::time::Instant::now();
                    let target = call_handle.primary().and_then(|h| h.target());
                    let result = traced_tool_call(
                        name,
                        &tc.id,
                        args_str.len(),
                        with_call_target(target, toolset.call(name, args_str)),
                    )
                    .await;
                    let duration_ms = started.elapsed().as_millis() as u64;
                    let guarded_agents = finish_agent_call(call_handle, &result);

                    // A pause is not a tool outcome to relay as ToolResult or reason over — stop
                    // this run immediately, before the LLM ever sees it as a completed call.
                    //
                    // Do NOT also send OrchestratorEvent::AwaitingHuman here: this A2aTool was
                    // built `.with_progress(tx.clone())` (same `tx` this function itself uses),
                    // so `call_streaming`'s own forwarder task already relayed the identical
                    // event on this same channel, live, before `toolset.call()` even returned —
                    // sending it again here would deliver it twice to a2a_dispatch.rs.
                    if let ToolOutcome::AwaitingHuman { .. } = classify_tool_result(&result) {
                        if let Some(g) = guard {
                            release_guard(Some(g), &guarded_agents, tokens_per_call).await;
                        }
                        // Preserve any earlier calls in this same batch that already completed
                        // before this one paused — without this, they're silently discarded here,
                        // since the push_tool_result call below (which normally records the whole
                        // batch) is never reached once we return. `results_for_context.len()` is
                        // exactly the count of `tool_calls` processed so far: every earlier
                        // iteration either pushed a result/error/block entry or hit this same
                        // pause check itself, so the slice lines up with what's actually recorded.
                        if !results_for_context.is_empty() {
                            let completed_names = tool_calls[..results_for_context.len()]
                                .iter()
                                .map(|tc| tc.function.name.as_str())
                                .collect::<Vec<_>>();
                            context.push_tool_result(
                                &completed_names,
                                &results_for_context.join("\n\n"),
                            );
                        }
                        return Ok(());
                    }

                    match &result {
                        Ok(output) => {
                            if let Some(g) = guard {
                                release_guard(Some(g), &guarded_agents, tokens_per_call).await;
                            }
                            let _ = tx
                                .send(OrchestratorEvent::ToolResult {
                                    agent: agent_display,
                                    result: output.clone(),
                                    success: true,
                                    turn: turn_idx + 1,
                                    duration_ms,
                                })
                                .await;
                            results_for_context.push(format!("[{}] Result: {}", name, output));
                            delegated = true;
                            if workflow_failed(name, output) {
                                record_failure(&mut failures, name);
                            }
                        }
                        Err(e) => {
                            // Balance the before_call() depth increment even on
                            // failure — otherwise a failed tool call permanently
                            // leaks flow-depth and later legitimate calls in the
                            // same flow get falsely rejected with MaxDepthExceeded.
                            if let Some(g) = guard {
                                release_guard(Some(g), &guarded_agents, tokens_per_call).await;
                            }
                            let err_str = e.to_string();
                            record_failure(&mut failures, name);
                            let _ = tx
                                .send(OrchestratorEvent::ToolResult {
                                    agent: agent_display,
                                    result: err_str.clone(),
                                    success: false,
                                    turn: turn_idx + 1,
                                    duration_ms,
                                })
                                .await;
                            results_for_context.push(format!("[{}] Error: {}", name, err_str));
                        }
                    }
                }

                let combined = results_for_context.join("\n\n");
                if config.native_history {
                    history.extend(native_turn_messages(
                        &text_parts.join(""),
                        &tool_calls,
                        &results_for_context
                            .iter()
                            .zip(&tool_calls)
                            .map(|(r, tc)| {
                                context.compress_tool_result(&[tc.function.name.as_str()], r)
                            })
                            .collect::<Vec<_>>(),
                    ));
                }
                context.push_tool_result(
                    &tool_calls
                        .iter()
                        .map(|tc| tc.function.name.as_str())
                        .collect::<Vec<_>>(),
                    &combined,
                );
            } else {
                // Final answer — already streamed token-by-token via Content events.
                //
                // No policy review here, and none is possible: the text has
                // already reached the client chunk-by-chunk and cannot be
                // recalled. A policy whose `review_final_answer` can change an
                // answer must therefore return `true` from `buffer_every_turn`,
                // which forces `use_non_streaming` above and makes this branch
                // unreachable under it.
                //
                // Note the condition is "can change an answer", not "enforces
                // something": a policy that rewrites only some turns still has
                // to buffer all of them, because this branch cannot ask. That
                // distinction is not academic — the enterprise policy returned
                // `require_delegation` here, so the HITL resume streamed turn 0
                // and silently skipped its own final-answer review.
                let final_text = text_parts.join("");
                context.push_assistant(&final_text);

                let _ = tx
                    .send(OrchestratorEvent::Done {
                        turns: turn_idx + 1,
                        context_compacted,
                    })
                    .await;

                return Ok(());
            }
        } // end streaming else branch

        if context.needs_compaction() {
            context.compact_simple();
            context_compacted = true;
        }
    }

    let _ = tx
        .send(OrchestratorEvent::Error {
            message: format!("max turns ({}) exceeded", config.max_turns),
        })
        .await;
    Err(OrchestratorError::MaxTurnsExceeded(config.max_turns))
}

/// Rough chars→tokens estimate (~4 chars/token for English-ish text) for
/// streamed turns where the provider reports no usage. Never returns 0 for
/// non-empty text so estimated usage is distinguishable from "no data".
fn estimate_tokens_from_chars(chars: usize) -> u64 {
    (chars as u64).div_ceil(4)
}

/// The query an upload turn reasons over: the user's words plus one line naming the attached
/// files. The model never sees the file parts themselves (they ride along on every agent call), so
/// without the note it asks the user for a file it already has (Q2-2). Lives only in this turn's
/// in-memory context; stored chat history keeps the user's words as sent.
fn query_with_attachment_note(user_query: &str, file_parts: &[nasiko_types::a2a::Part]) -> String {
    if file_parts.is_empty() {
        return user_query.to_string();
    }
    let names: Vec<&str> = file_parts
        .iter()
        .map(|part| part.filename.as_deref().unwrap_or("unnamed"))
        .collect();
    format!(
        "{user_query}\n\n[Attached files ({}): {}. They are passed automatically to any agent you call.]",
        file_parts.len(),
        names.join(", ")
    )
}

#[cfg(test)]
mod attachment_note_tests {
    use super::query_with_attachment_note;
    use nasiko_types::a2a::file_part;

    #[test]
    fn a_turn_without_files_keeps_the_query_unchanged() {
        assert_eq!(
            query_with_attachment_note("summarise it", &[]),
            "summarise it"
        );
    }

    #[test]
    fn a_turn_with_files_names_each_one() {
        let parts = [
            file_part(b"a".to_vec(), Some("report.pdf".into()), None),
            file_part(b"b".to_vec(), None, None),
        ];
        let query = query_with_attachment_note("summarise it", &parts);
        assert!(query.starts_with("summarise it\n\n"));
        assert!(query.contains("Attached files (2): report.pdf, unnamed."));
        assert!(query.contains("passed automatically to any agent you call"));
    }
}

#[cfg(test)]
mod tokens_per_tool_call_tests {
    use super::tokens_per_tool_call;

    #[test]
    fn splits_total_evenly_across_tool_calls() {
        assert_eq!(tokens_per_tool_call(Some(300), 3), 100);
    }

    #[test]
    fn no_usage_reported_yields_zero() {
        assert_eq!(tokens_per_tool_call(None, 3), 0);
    }

    #[test]
    fn zero_tool_calls_does_not_divide_by_zero() {
        assert_eq!(tokens_per_tool_call(Some(300), 0), 300);
    }

    #[test]
    fn single_tool_call_gets_the_full_amount() {
        assert_eq!(tokens_per_tool_call(Some(150), 1), 150);
    }
}

#[cfg(test)]
mod spend_tests {
    use super::awaiting_human_tests::{mock_tool_call_completion, test_agent};
    use super::*;
    use crate::a2a::A2aClient;
    use crate::registry::RegistrySource;

    /// Refuses every model call, as an exhausted budget does; agent calls pass.
    struct RefuseCompletions;

    impl CallGuard for RefuseCompletions {
        fn before_call(&self, _target_agent: &str) -> crate::guard::BeforeCallFuture<'_> {
            Box::pin(async {
                Ok(Box::new(nasiko_types::agent_call::UnmeteredCall) as Box<dyn AgentCallHandle>)
            })
        }

        fn after_call(
            &self,
            _target_agent: &str,
            _tokens_used: u64,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async {})
        }

        fn before_completion(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>>
        {
            Box::pin(async { Err("budget used up".to_string()) })
        }
    }

    async fn orchestrator(llm: &str, agent: &str, max_turns: usize) -> Orchestrator {
        let config = OrchestratorConfig {
            base_url: Some(llm.to_string()),
            api_key: Some("test-key".into()),
            max_turns,
            ..Default::default()
        };
        let o = Orchestrator::new(config, RegistrySource::Static(vec![test_agent(agent)]))
            .with_a2a_client(A2aClient::new());
        o.init()
            .await
            .expect("a static registry always initialises");
        o
    }

    #[tokio::test]
    async fn a_refused_model_call_is_never_made() {
        let mut llm = mockito::Server::new_async().await;
        let llm_mock = llm
            .mock("POST", "/chat/completions")
            .expect(0)
            .create_async()
            .await;
        let agent = mockito::Server::new_async().await;

        let result = orchestrator(&llm.url(), &agent.url(), 4)
            .await
            .with_guard(Arc::new(RefuseCompletions))
            .run("please help")
            .await;

        llm_mock.assert_async().await;
        assert!(
            matches!(&result, Err(OrchestratorError::Refused(r)) if r == "budget used up"),
            "{result:?}"
        );
    }

    /// Refuses every call, and invites one re-assessment on the first refusal.
    #[derive(Debug)]
    struct RefusesEverything;

    impl DelegationPolicy for RefusesEverything {
        fn check_tool_call(&self, _arguments: &serde_json::Value) -> Result<(), String> {
            Err("confidence 70% is below the 80% required".to_string())
        }
        fn refusal_guidance(&self, prior_refusals: usize) -> Option<String> {
            (prior_refusals == 0).then(|| "Call it once more if it fits.".to_string())
        }
    }

    /// The model keeps asking for an agent the bar refuses. It is told, once, that it may
    /// re-assess; then not to retry; and the third ask is cut off by the retry limit. The agent
    /// is never called.
    #[tokio::test]
    async fn a_refused_agent_gets_one_reassessment_then_is_closed() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let guided = Arc::new(AtomicBool::new(false));
        let told_not_to_retry = Arc::new(AtomicBool::new(false));
        let cut_off = Arc::new(AtomicBool::new(false));
        let seen = (guided.clone(), told_not_to_retry.clone(), cut_off.clone());

        let mut llm = mockito::Server::new_async().await;
        llm.mock("POST", "/chat/completions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(mock_tool_call_completion())
            .match_request(move |request| {
                let body = request.utf8_lossy_body().unwrap_or_default();
                if body.contains("Call it once more if it fits.") {
                    seen.0.store(true, Ordering::SeqCst);
                }
                if body.contains("Do NOT retry this agent") {
                    seen.1.store(true, Ordering::SeqCst);
                }
                if body.contains("already failed 2 times") {
                    seen.2.store(true, Ordering::SeqCst);
                }
                true
            })
            .expect(5)
            .create_async()
            .await;
        let mut agent = mockito::Server::new_async().await;
        let agent_mock = agent
            .mock("POST", "/")
            .with_status(200)
            .expect(0)
            .create_async()
            .await;

        let config = OrchestratorConfig {
            base_url: Some(llm.url()),
            api_key: Some("test-key".into()),
            max_turns: 5,
            policy: Some(Arc::new(RefusesEverything)),
            ..Default::default()
        };
        let mut o = Orchestrator::new(
            config,
            RegistrySource::Static(vec![test_agent(&agent.url())]),
        )
        .with_a2a_client(A2aClient::new());
        o.init()
            .await
            .expect("a static registry always initialises");
        let result = o.run("please help").await;

        agent_mock.assert_async().await;
        assert!(
            matches!(result, Err(OrchestratorError::MaxTurnsExceeded(5))),
            "{result:?}"
        );
        assert!(
            guided.load(Ordering::SeqCst),
            "first refusal should invite a re-assessment"
        );
        assert!(
            told_not_to_retry.load(Ordering::SeqCst),
            "second refusal should say not to retry"
        );
        assert!(
            cut_off.load(Ordering::SeqCst),
            "third ask should hit the retry limit"
        );
    }

    #[tokio::test]
    async fn a_failing_agent_is_called_at_most_twice() {
        let mut llm = mockito::Server::new_async().await;
        // The model asks for the agent on every turn, as it did live.
        llm.mock("POST", "/chat/completions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(mock_tool_call_completion())
            .expect(4)
            .create_async()
            .await;
        let mut agent = mockito::Server::new_async().await;
        let agent_mock = agent
            .mock("POST", "/")
            .with_status(200)
            .with_body(
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "1",
                    "error": {"code": -32000, "message": "upstream refused the model call"}
                })
                .to_string(),
            )
            .expect(MAX_AGENT_FAILURES)
            .create_async()
            .await;

        let result = orchestrator(&llm.url(), &agent.url(), 4)
            .await
            .run("please help")
            .await;

        agent_mock.assert_async().await;
        assert!(
            matches!(result, Err(OrchestratorError::MaxTurnsExceeded(4))),
            "{result:?}"
        );
    }
}

#[cfg(test)]
mod awaiting_human_tests {
    use super::*;
    use crate::a2a::A2aClient;
    use crate::registry::{AgentInfo, RegistrySource};
    use crate::tool::A2aToolError;

    fn input_required_response_body() -> String {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": "1",
            "result": {"task": {
                "id": "task-321",
                "contextId": "ctx-654",
                "status": {
                    "state": "TASK_STATE_INPUT_REQUIRED",
                    "message": {"parts": [{"text": "Which repository?"}]}
                }
            }}
        })
        .to_string()
    }

    /// Pure classification, exercised twice with identical input — the property that makes the
    /// "both loops call the same function" claim actually checkable rather than asserted by
    /// inspection: if this function's output ever depended on anything but its argument, the two
    /// calls below could disagree.
    #[test]
    fn classify_tool_result_is_deterministic_and_recovers_awaiting_human_through_rig_erasure() {
        // Built the same way `ToolSet::call()` really builds it (see
        // tool::tests::awaiting_human_survives_rig_toolset_erasure for the full round trip
        // through a real ToolSet; this test targets classify_tool_result directly).
        let inner: Box<dyn std::error::Error + Send + Sync> =
            Box::new(A2aToolError::AwaitingHuman {
                agent: "test-agent".into(),
                agent_id: "agent-under-test".into(),
                pause: PauseInfo {
                    kind: nasiko_types::a2a::AwaitingHumanKind::InputRequired,
                    message: "Which repository?".into(),
                    task_id: "task-321".into(),
                    context_id: "ctx-654".into(),
                    metadata: serde_json::Value::Null,
                },
            });
        let result: Result<String, ToolSetError> =
            Err(ToolSetError::ToolCallError(ToolError::ToolCallError(inner)));

        for _ in 0..2 {
            match classify_tool_result(&result) {
                ToolOutcome::AwaitingHuman {
                    agent, agent_id, ..
                } => {
                    assert_eq!(agent, "test-agent");
                    assert_eq!(agent_id, "agent-under-test");
                }
                ToolOutcome::NotAwaitingHuman => panic!("expected AwaitingHuman"),
            }
        }
    }

    #[test]
    fn classify_tool_result_leaves_ordinary_outcomes_alone() {
        assert!(matches!(
            classify_tool_result(&Ok("fine".to_string())),
            ToolOutcome::NotAwaitingHuman
        ));
        assert!(matches!(
            classify_tool_result(&Err(ToolSetError::ToolNotFoundError("x".into()))),
            ToolOutcome::NotAwaitingHuman
        ));
    }

    /// Records the result a call guard's handle is told, and whether it was dropped.
    struct RecordingHandle(std::sync::Arc<std::sync::Mutex<(Option<bool>, bool)>>);

    impl AgentCallHandle for RecordingHandle {
        fn set_succeeded(&mut self, succeeded: bool) {
            self.0.lock().unwrap().0 = Some(succeeded);
        }
    }

    impl Drop for RecordingHandle {
        fn drop(&mut self) {
            self.0.lock().unwrap().1 = true;
        }
    }

    fn finished_with(result: Result<String, ToolSetError>) -> (Option<bool>, bool) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new((None, false)));
        finish_agent_call(
            GuardedCall {
                handles: vec![Box::new(RecordingHandle(seen.clone()))],
                agents: vec!["a".into()],
                primary: Some(0),
            },
            &result,
        );
        *seen.lock().unwrap()
    }

    /// A pause is the agent answering with a question, so it is a successful call; only an
    /// ordinary error fails it. Either way the handle is dropped, which ends the in-flight span.
    #[test]
    fn finishing_a_call_reports_its_result_and_releases_the_handle() {
        assert_eq!(finished_with(Ok("fine".into())), (Some(true), true));
        assert_eq!(
            finished_with(Err(ToolSetError::ToolNotFoundError("x".into()))),
            (Some(false), true)
        );
        let pause: Box<dyn std::error::Error + Send + Sync> =
            Box::new(A2aToolError::AwaitingHuman {
                agent: "test-agent".into(),
                agent_id: "agent-under-test".into(),
                pause: PauseInfo {
                    kind: nasiko_types::a2a::AwaitingHumanKind::InputRequired,
                    message: "Which repository?".into(),
                    task_id: "task-321".into(),
                    context_id: "ctx-654".into(),
                    metadata: serde_json::Value::Null,
                },
            });
        assert_eq!(
            finished_with(Err(ToolSetError::ToolCallError(ToolError::ToolCallError(
                pause
            )))),
            (Some(true), true)
        );
    }

    pub(super) fn test_agent(endpoint: &str) -> AgentInfo {
        AgentInfo {
            id: "agent-under-test".into(),
            name: "test-agent".into(),
            description: "for tests".into(),
            endpoint: endpoint.into(),
            skills: vec![],
            auth_header: None,
        }
    }

    pub(super) fn mock_tool_call_completion() -> String {
        serde_json::json!({
            "id": "chatcmpl-test",
            "object": "chat.completion",
            "created": 1,
            "model": "gpt-4o-mini",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "call_agent_test_agent",
                            "arguments": "{\"message\":\"hi\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        })
        .to_string()
    }

    /// The real, end-to-end proof this whole step exists for: a full `Orchestrator::run()`
    /// against a mocked LLM (one tool-call completion) and a mocked sub-agent (pauses) —
    /// verifies the loop stops after exactly one LLM call, never asks the LLM what to do next
    /// with the pause, and returns the pause faithfully.
    #[tokio::test]
    async fn run_stops_after_one_llm_call_when_the_tool_call_pauses() {
        let mut llm_server = mockito::Server::new_async().await;
        let llm_mock = llm_server
            .mock("POST", "/chat/completions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(mock_tool_call_completion())
            .expect(1)
            .create_async()
            .await;

        let mut agent_server = mockito::Server::new_async().await;
        let agent_mock = agent_server
            .mock("POST", "/")
            .with_status(200)
            .with_body(input_required_response_body())
            .expect(1)
            .create_async()
            .await;

        let config = OrchestratorConfig {
            base_url: Some(llm_server.url()),
            api_key: Some("test-key".into()),
            ..Default::default()
        };
        let mut orchestrator = Orchestrator::new(
            config,
            RegistrySource::Static(vec![test_agent(&agent_server.url())]),
        )
        .with_a2a_client(A2aClient::new());
        // AgentRegistry::agents() only reads its cache — init() is what populates it, even for a
        // Static source. Every real caller (e.g. a2a_dispatch.rs) calls this before run()/
        // run_stream(); omitting it here isn't "a smaller test," it's testing a call sequence
        // that doesn't happen in production and getting Err(NoAgents) for the wrong reason.
        orchestrator
            .init()
            .await
            .expect("registry init must succeed for a Static source");

        let result = orchestrator.run("please help").await;

        llm_mock.assert_async().await;
        agent_mock.assert_async().await;
        match result {
            Err(OrchestratorError::AwaitingHuman {
                agent,
                agent_id,
                pause,
            }) => {
                assert_eq!(agent, "test-agent");
                assert_eq!(agent_id, "agent-under-test");
                assert_eq!(pause.message, "Which repository?");
            }
            other => panic!("expected Err(AwaitingHuman), got {other:?}"),
        }
    }

    /// The stable roster/protocol/rules block must stay the prefix and `{custom}` (e.g. L1A
    /// supplemental context, which can be query-variable for large domains) must come last, so
    /// OpenAI's prefix-based prompt caching hits on the stable part across turns even when
    /// `{custom}` itself changes. See `build_preamble`'s doc comment.
    #[test]
    fn build_preamble_places_custom_content_after_the_stable_roster_and_rules() {
        let config = OrchestratorConfig {
            preamble: Some("## Known facts about specific agents\n\ntest-agent:\n- a fact".into()),
            ..Default::default()
        };
        let agents = vec![test_agent("http://unused")];

        // The free function, not a method: `run()` and `run_stream_inner()` used to carry
        // byte-identical copies of this prompt, and this is the single builder both now call.
        let preamble = build_preamble(&config, &agents, false);

        let agents_pos = preamble
            .find("## Available Agents")
            .expect("roster header present");
        let rules_pos = preamble.find("## Rules").expect("rules header present");
        let custom_pos = preamble
            .find("Known facts about specific agents")
            .expect("custom preamble content present");

        assert!(
            agents_pos < rules_pos,
            "roster must precede rules in the stable prefix"
        );
        assert!(
            rules_pos < custom_pos,
            "custom content must come after the stable roster/protocol/rules block"
        );
    }
}

#[cfg(test)]
mod policy_seam_tests {
    use super::*;
    use crate::policy::ToolSchemaExtra;

    /// Records which hooks the loop actually reaches, and answers every one of
    /// them with something recognisable. Asserting on the *effects* here is what
    /// makes this a test of the seam rather than of a policy: the behaviour it
    /// checks belongs to whatever implementation is plugged in, but the wiring
    /// belongs to this crate, and a hook that quietly stops being called is
    /// invisible any other way.
    #[derive(Debug)]
    struct StubPolicy;

    impl DelegationPolicy for StubPolicy {
        fn preamble_policy(&self) -> String {
            "## Stub Policy".to_string()
        }
        fn preamble_footer(&self) -> String {
            "## Stub Footer".to_string()
        }
        fn turn_reminder(&self) -> Option<&str> {
            Some("\n\n(stub reminder)")
        }
        fn tool_schema_extra(&self) -> Option<ToolSchemaExtra> {
            None
        }
        fn check_tool_call(&self, arguments: &serde_json::Value) -> Result<(), String> {
            match arguments.get("ok") {
                Some(serde_json::Value::Bool(true)) => Ok(()),
                _ => Err("stub rejected this call".to_string()),
            }
        }
        fn call_score(&self, _arguments: &serde_json::Value) -> Option<f64> {
            Some(42.0)
        }
        fn review_final_answer(
            &self,
            _text: &str,
            _agents: &[AgentInfo],
            _delegated: bool,
            _turn_idx: usize,
        ) -> String {
            "stub replaced the answer".to_string()
        }
        fn undelegated_max_tokens(&self, user_query_chars: usize) -> Option<u64> {
            Some(123 + user_query_chars as u64)
        }
        fn buffer_every_turn(&self) -> bool {
            true
        }
        fn is_refusal(&self, text: &str) -> bool {
            text == "stub replaced the answer"
        }
    }

    /// A policy that guides only the first refusal, like a confidence bar does.
    #[derive(Debug)]
    struct GuidingPolicy;

    impl DelegationPolicy for GuidingPolicy {
        fn refusal_guidance(&self, prior_refusals: usize) -> Option<String> {
            (prior_refusals == 0).then(|| "Call it once more if it fits.".to_string())
        }
    }

    fn with_guiding_policy() -> OrchestratorConfig {
        OrchestratorConfig {
            policy: Some(Arc::new(GuidingPolicy)),
            ..Default::default()
        }
    }

    fn with_policy() -> OrchestratorConfig {
        OrchestratorConfig {
            policy: Some(Arc::new(StubPolicy)),
            ..Default::default()
        }
    }

    /// The open-source default: no policy, and the prompt carries no trace of
    /// one. This is the guarantee that makes the seam free to exist here — an
    /// unconfigured deployment is byte-identical to one built before it.
    #[test]
    fn no_policy_leaves_the_preamble_untouched() {
        let preamble = build_preamble(&OrchestratorConfig::default(), &[], false);

        // Byte-exact, NOT trimmed. An earlier version of this test trimmed, and
        // so could not see that the two empty placeholders were each leaving a
        // stray blank line behind — "the same apart from whitespace" is not the
        // same prompt. Both joins are pinned literally: an empty roster renders
        // as `Agents\n\n` + `` + `\n\n` + `Protocol`, exactly as it did before
        // this seam existed, and the built-in rules are the last thing in the
        // string with nothing after them.
        assert!(
            preamble.contains("## Available Agents\n\n\n\n## Protocol"),
            "an absent policy section must leave nothing behind, not a blank line:\n{preamble:?}"
        );
        assert!(
            preamble.ends_with("your own words would otherwise repeat the same question twice."),
            "an absent footer must leave nothing behind, not a trailing blank line:\n{preamble:?}"
        );
    }

    /// Both variable sections render after the stable block, and the footer is
    /// last of all.
    ///
    /// The order between them is a real trade-off, resolved here rather than
    /// left to whoever edits the format string next. `{custom}` is the more
    /// variable of the two, so prompt-cache reasoning alone would put the
    /// footer first — but the footer is the operator's org rules, whose whole
    /// value depends on being the last thing the model reads, and `{custom}`
    /// grows with the size of the fleet. Putting the rules first would re-bury
    /// them behind it, which is the failure they were moved to the footer to
    /// escape in the first place.
    #[test]
    fn the_footer_stays_last_even_behind_caller_supplied_context() {
        let config = OrchestratorConfig {
            preamble: Some("## Known facts about specific agents".into()),
            policy: Some(Arc::new(StubPolicy)),
            ..Default::default()
        };
        let preamble = build_preamble(&config, &[], false);

        let rules_at = preamble.find("## Rules").expect("built-in rules");
        let custom_at = preamble
            .find("## Known facts about specific agents")
            .expect("caller preamble");
        let footer_at = preamble.find("## Stub Footer").expect("policy footer");

        assert!(
            rules_at < custom_at,
            "caller context belongs after the stable block:\n{preamble}"
        );
        assert!(
            custom_at < footer_at,
            "the operator's footer must outrank caller context for last place:\n{preamble}"
        );
        assert!(
            preamble.ends_with("## Stub Footer"),
            "nothing may render after the footer:\n{preamble:?}"
        );
    }

    #[test]
    fn with_other_tools_the_model_tries_them_before_saying_nothing_fits() {
        let without = build_preamble(&OrchestratorConfig::default(), &[], false);
        assert!(without.contains("\n- If no agent fits, tell the user directly.\n"));
        let with = build_preamble(&OrchestratorConfig::default(), &[], true);
        assert!(
            !with.contains("- If no agent fits, tell the user directly."),
            "{with}"
        );
        assert!(
            with.contains("\n- If no agent fits, use your other tools; only when none of them fits either, tell the user directly.\n"),
            "{with}"
        );
    }

    #[test]
    fn the_current_time_follows_caller_context_and_precedes_the_footer() {
        let config = OrchestratorConfig {
            preamble: Some("## Known facts about specific agents".into()),
            policy: Some(Arc::new(StubPolicy)),
            clock: AgentClock::ON,
            ..Default::default()
        };
        let preamble = build_preamble(&config, &[], false);

        let custom_at = preamble
            .find("## Known facts about specific agents")
            .expect("caller preamble");
        let time_at = preamble
            .find(nasiko_types::agent_clock::NOTE_LEAD)
            .expect("the orchestrator is told the current time");
        let footer_at = preamble.find("## Stub Footer").expect("policy footer");
        assert!(custom_at < time_at, "{preamble}");
        assert!(time_at < footer_at, "{preamble}");
        assert!(preamble.ends_with("## Stub Footer"), "{preamble:?}");
    }

    #[test]
    fn no_policy_returns_the_model_answer_verbatim() {
        let out = finalize_answer(
            "Paris is the capital of France.",
            &OrchestratorConfig::default(),
            &[],
            false,
            0,
        );
        assert_eq!(out, "Paris is the capital of France.");
    }

    /// Position is the whole reason these are two hooks rather than one: the
    /// policy section explains the roster it follows, while the footer has to be
    /// the last thing the model reads to survive at all.
    #[test]
    fn a_policy_lands_in_both_prompt_positions_in_order() {
        let preamble = build_preamble(&with_policy(), &[], false);

        let policy_at = preamble.find("## Stub Policy").expect("policy section");
        let protocol_at = preamble.find("## Protocol").expect("protocol section");
        let footer_at = preamble.find("## Stub Footer").expect("footer section");

        assert!(policy_at < protocol_at, "policy precedes the protocol");
        assert!(footer_at > protocol_at, "the footer trails every built-in");
        assert!(preamble.trim_end().ends_with("## Stub Footer"));
    }

    #[test]
    fn a_policy_gets_the_last_word_on_the_final_answer() {
        let out = finalize_answer(
            "Paris is the capital of France.",
            &with_policy(),
            &[],
            false,
            0,
        );
        assert_eq!(out, "stub replaced the answer");
    }

    #[test]
    fn local_tool_failures_never_hit_the_retry_limit() {
        let mut failures = HashMap::new();
        for _ in 0..5 {
            record_failure(&mut failures, "write_file");
            record_failure(&mut failures, "call_agent_x");
        }
        assert!(!gave_up_on(&failures, "write_file"));
        assert!(gave_up_on(&failures, "call_agent_x"));
    }

    #[test]
    fn a_policys_guidance_replaces_the_no_retry_note_on_the_first_refusal() {
        let note = policy_blocked_note(&with_guiding_policy(), "call_agent_x", "too low", 0);
        assert_eq!(
            note,
            "[call_agent_x] BLOCKED: too low. Call it once more if it fits."
        );
        assert!(!note.contains("Do NOT retry"));
    }

    #[test]
    fn later_refusals_and_policies_without_guidance_keep_the_no_retry_note() {
        for note in [
            policy_blocked_note(&with_guiding_policy(), "call_agent_x", "too low", 1),
            policy_blocked_note(&with_policy(), "call_agent_x", "too low", 0),
            policy_blocked_note(&OrchestratorConfig::default(), "call_agent_x", "too low", 0),
        ] {
            assert_eq!(note, blocked_note("call_agent_x", "too low"));
        }
    }

    /// One re-assessment, then the agent is closed to this request: refusals count toward the same
    /// limit as failures, so a model that keeps retrying is stopped rather than looping to the
    /// turn cap.
    #[test]
    fn two_refusals_close_the_agent_to_the_request() {
        let mut failures = HashMap::new();
        assert_eq!(record_refusal(&mut failures, "call_agent_x"), 0);
        assert!(!gave_up_on(&failures, "call_agent_x"));
        assert_eq!(record_refusal(&mut failures, "call_agent_x"), 1);
        assert!(gave_up_on(&failures, "call_agent_x"));
        assert!(!gave_up_on(&failures, "call_agent_y"));
    }

    /// The gate reads raw arguments, before deserialization, so a rejection is
    /// an explicit reason the model can act on rather than an opaque JSON error.
    #[test]
    fn the_gate_sees_raw_tool_arguments() {
        let policy = StubPolicy;
        assert!(
            policy
                .check_tool_call(&serde_json::json!({"ok": true}))
                .is_ok()
        );
        let err = policy
            .check_tool_call(&serde_json::json!({"message": "hi"}))
            .expect_err("the stub rejects anything without ok=true");
        assert_eq!(err, "stub rejected this call");
    }
}

#[cfg(test)]
mod alternating_tests {
    use super::*;

    fn u(text: &str) -> PriorTurn {
        PriorTurn::User(text.into())
    }
    fn a(text: &str) -> PriorTurn {
        PriorTurn::Assistant(text.into())
    }

    /// What every chat API accepts ahead of a user message: starts on a user message, alternates,
    /// ends on an assistant message.
    fn shaped(turns: &[PriorTurn]) -> Vec<PriorTurn> {
        let out = alternating(turns.to_vec());
        for (i, turn) in out.iter().enumerate() {
            assert_eq!(turn.is_user(), i % 2 == 0, "{out:?}");
        }
        assert!(out.len().is_multiple_of(2), "{out:?}");
        out
    }

    #[test]
    fn a_history_that_alternates_is_unchanged() {
        let history = [u("q1"), a("a1"), u("q2"), a("a2")];
        assert_eq!(shaped(&history), history);
    }

    #[test]
    fn an_empty_history_stays_empty() {
        assert_eq!(shaped(&[]), []);
    }

    /// A refused or failed reply is left out of the stored history.
    #[test]
    fn two_questions_in_a_row() {
        assert_eq!(
            shaped(&[u("q1"), u("q2"), a("a2")]),
            [u("q1"), a(NO_REPLY_PLACEHOLDER), u("q2"), a("a2")]
        );
    }

    /// A HITL resume stores its continuation, then the reply.
    #[test]
    fn two_replies_in_a_row() {
        assert_eq!(
            shaped(&[u("q1"), a("resumed"), a("a1")]),
            [
                u("q1"),
                a("resumed"),
                u(BETWEEN_REPLIES_PLACEHOLDER),
                a("a1")
            ]
        );
    }

    /// A last-k window or PACMS's budget can cut off the question, so the history starts on a reply.
    #[test]
    fn a_history_that_starts_on_a_reply() {
        assert_eq!(
            shaped(&[a("a0"), a("a0b"), u("q1"), a("a1")]),
            [
                u(EARLIER_MESSAGES_PLACEHOLDER),
                a("a0"),
                u(BETWEEN_REPLIES_PLACEHOLDER),
                a("a0b"),
                u("q1"),
                a("a1"),
            ]
        );
    }

    /// The last reply failed. The question it left is kept, as its own message, so "try again"
    /// can refer to it; it is never joined to the current request.
    #[test]
    fn a_history_that_ends_on_a_question() {
        assert_eq!(
            shaped(&[u("q1"), a("a1"), u("q2")]),
            [u("q1"), a("a1"), u("q2"), a(NO_REPLY_PLACEHOLDER)]
        );
        assert_eq!(
            shaped(&[u("q1"), u("q2")]),
            [
                u("q1"),
                a(NO_REPLY_PLACEHOLDER),
                u("q2"),
                a(NO_REPLY_PLACEHOLDER)
            ]
        );
    }

    #[test]
    fn blank_messages_are_left_out_before_the_roles_are_checked() {
        assert_eq!(
            shaped(&[u("q1"), a(" \n"), u("q2"), a("a2"), u("")]),
            [u("q1"), a(NO_REPLY_PLACEHOLDER), u("q2"), a("a2")]
        );
    }
}

#[cfg(test)]
mod extra_tools_tests {
    use super::*;

    struct EchoTool;

    impl ToolDyn for EchoTool {
        fn name(&self) -> String {
            "read_file".into()
        }

        fn definition(
            &self,
            _prompt: String,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolDefinition> + Send + Sync + '_>>
        {
            Box::pin(async {
                ToolDefinition {
                    name: "read_file".into(),
                    description: "read a local file".into(),
                    parameters: serde_json::json!({"type": "object"}),
                }
            })
        }

        fn call(
            &self,
            args: String,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<String, ToolError>> + Send + Sync + '_>,
        > {
            Box::pin(async move { Ok(args) })
        }
    }

    fn orchestrator(extra: Vec<Arc<dyn ToolDyn>>) -> Orchestrator {
        Orchestrator::new(
            OrchestratorConfig::default(),
            RegistrySource::Static(vec![]),
        )
        .with_extra_tools(extra)
    }

    #[test]
    fn ensure_tools_available_logic() {
        assert!(matches!(
            ensure_tools_available(0, 0),
            Err(OrchestratorError::NoAgents)
        ));
        assert!(ensure_tools_available(0, 1).is_ok());
        assert!(ensure_tools_available(2, 0).is_ok());
    }

    #[tokio::test]
    async fn extra_tools_appear_in_tool_defs_and_toolset() {
        let orch = orchestrator(vec![Arc::new(EchoTool)]);
        let (toolset, defs) = orch.build_tools(&[]).await;
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].name, "read_file");
        assert!(toolset.contains("read_file"));
        let out = toolset.call("read_file", "{\"p\":1}".into()).await.unwrap();
        assert_eq!(out, "{\"p\":1}");
    }

    #[tokio::test]
    async fn zero_agents_with_extra_tools_does_not_error_no_agents() {
        let mut orch = orchestrator(vec![Arc::new(EchoTool)]);
        orch.init().await.unwrap();
        let res = orch.run("hi").await;
        assert!(
            !matches!(res, Err(OrchestratorError::NoAgents)),
            "got {res:?}"
        );
    }

    #[tokio::test]
    async fn zero_agents_and_zero_extra_tools_still_errors() {
        let mut orch = orchestrator(vec![]);
        orch.init().await.unwrap();
        assert!(matches!(
            orch.run("hi").await,
            Err(OrchestratorError::NoAgents)
        ));
        let mut rx = orch.run_stream("hi", vec![]);
        assert!(matches!(
            rx.recv().await,
            Some(OrchestratorEvent::Error { .. })
        ));
    }
}

#[cfg(test)]
mod dynamic_workflow_gate_tests {
    use super::*;
    use std::sync::Mutex;

    struct NoopHandle;
    impl AgentCallHandle for NoopHandle {
        fn set_succeeded(&mut self, _: bool) {}
    }

    /// Admits up to `max` calls, recording each admitted and released agent.
    struct FanOut {
        max: usize,
        admitted: Mutex<Vec<String>>,
        released: Mutex<Vec<String>>,
    }

    impl CallGuard for FanOut {
        fn before_call(&self, target: &str) -> crate::guard::BeforeCallFuture<'_> {
            let mut a = self.admitted.lock().unwrap();
            let r: Result<Box<dyn AgentCallHandle>, String> = if a.len() >= self.max {
                Err("fan-out exceeded".into())
            } else {
                a.push(target.to_string());
                Ok(Box::new(NoopHandle))
            };
            Box::pin(async move { r })
        }
        fn after_call(
            &self,
            target: &str,
            _: u64,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            self.released.lock().unwrap().push(target.to_string());
            Box::pin(async {})
        }
    }

    fn fan_out(max: usize) -> FanOut {
        FanOut {
            max,
            admitted: Mutex::default(),
            released: Mutex::default(),
        }
    }

    fn workflow_call(n: usize) -> ToolCall {
        let tasks: Vec<_> = (0..n)
            .map(|i| serde_json::json!({"agent": format!("a{i}"), "task": "t"}))
            .collect();
        let mut tc: ToolCall = serde_json::from_value(serde_json::json!({
            "id": "c1",
            "function": {"name": DYNAMIC_WORKFLOW_TOOL, "arguments": {}}
        }))
        .unwrap();
        tc.function.arguments = serde_json::json!({ "tasks": tasks });
        tc
    }

    #[tokio::test]
    async fn each_workflow_task_counts_toward_fan_out() {
        let g = fan_out(3);
        let call = acquire_guard(Some(&g), &workflow_call(3), DYNAMIC_WORKFLOW_TOOL)
            .await
            .unwrap();
        assert_eq!(call.agents, vec!["a0", "a1", "a2"]);
        assert!(call.primary().is_none());

        let g = fan_out(2);
        assert!(
            acquire_guard(Some(&g), &workflow_call(3), DYNAMIC_WORKFLOW_TOOL)
                .await
                .is_err()
        );
        // The two admitted before the rejection are released again.
        assert_eq!(*g.released.lock().unwrap(), vec!["a0", "a1"]);
    }

    #[test]
    fn workflow_failures_count_toward_the_retry_limit() {
        assert!(is_delegating_tool(DYNAMIC_WORKFLOW_TOOL));
        assert!(workflow_failed(
            DYNAMIC_WORKFLOW_TOOL,
            "run_dynamic_workflow rejected: x"
        ));
        assert!(!workflow_failed(DYNAMIC_WORKFLOW_TOOL, "all good"));
        let mut failures = HashMap::new();
        record_failure(&mut failures, DYNAMIC_WORKFLOW_TOOL);
        record_failure(&mut failures, DYNAMIC_WORKFLOW_TOOL);
        assert!(gave_up_on(&failures, DYNAMIC_WORKFLOW_TOOL));
    }

    #[test]
    fn native_history_ends_with_the_policy_reminder() {
        let history = vec![Message::user("q")];
        let (prompt, prior) = native_request_messages(&history, "\n\nRULES: cite agents");
        assert_eq!(prompt, Message::user("RULES: cite agents"));
        assert_eq!(prior, history);
        let (prompt, prior) = native_request_messages(&history, "");
        assert_eq!(prompt, Message::user("q"));
        assert!(prior.is_empty());
    }
}
