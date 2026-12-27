//! When a background phase is over: every known subagent idle, and the root session idle. Every
//! harness's own way of saying its root is idle is here, and only here.
//!
//! - **Claude Code** runs a cycle of its own on the root when a background subagent ends: a model
//!   call with no prompt, its text and calls as the root's updates, closed by a `usage_update`
//!   whose `_meta["_claude/origin"].kind` is `task-notification` (a prompted turn's is `human`),
//!   then a `session_info_update`. The root is idle once a cycle that opened after the last
//!   subagent went idle has closed (`claude-code/subagents/background.json`,
//!   `background_cancel.json`): a cycle that opened earlier reports an earlier subagent, and the
//!   last one's is still to come.
//! - **Codex** starts no cycle of its own; it reports the root's thread as
//!   `session_info_update._meta.codex.threadStatus.type`, `active` or `idle`
//!   (`codex/subagents/spawn_agent.json`). Its root is idle when the prompt is answered, and
//!   busy from an `active` until the next `idle`.
//! - **Any harness**: the root is busy while one of its tool calls is open (reported, not yet
//!   completed or failed) or it waits for a person's answer; silence then is a slow tool or a
//!   person thinking, not an end. Otherwise the root is idle once it has sent nothing for its
//!   rule's quiet window since the last subagent went idle: [`ROOT_QUIET`] for a harness with no
//!   word for it, and the far longer [`CYCLE_SAFETY_NET`] for Claude Code, whose word is awaited
//!   and only a cycle it never starts or never closes falls back to silence.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use agent_client_protocol::v1::schema::{SessionUpdate, ToolCallStatus};
use chrono::{DateTime, Utc};
use tokio::time::Instant;

use crate::coding::proxy::CodingAgentKind;
use crate::coding::reply::is_work;

/// How long the root of a harness with no word for its idleness may stay silent, once every
/// subagent is idle, before it counts as idle too.
pub(crate) const ROOT_QUIET: Duration = Duration::from_secs(15);

/// How long Claude Code's root may stay silent, once every subagent is idle, before the cycle it
/// was expected to run (or never closed) is given up on. A cycle is a model call and the tools it
/// runs, which can go quiet for minutes; its own end marker is what ends the phase.
pub(crate) const CYCLE_SAFETY_NET: Duration = Duration::from_secs(5 * 60);

/// The `_claude/origin` kind of the usage report that closes a Claude Code cycle of its own.
const CLAUDE_CYCLE_ORIGIN: &str = "task-notification";

/// How a harness says its root session is idle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RootRule {
    /// Claude Code: a cycle of its own closes with a `task-notification` usage report.
    CycleMarker,
    /// Codex: the root thread's status.
    ThreadStatus,
    /// No word for it: silence alone.
    QuietOnly,
}

impl RootRule {
    /// The rule of the harness `harness_id` (a `harness_catalog` id).
    pub(crate) fn for_harness(harness_id: &str) -> Self {
        match CodingAgentKind::from_harness_id(harness_id) {
            Ok(CodingAgentKind::ClaudeCode) => Self::CycleMarker,
            Ok(CodingAgentKind::Codex) => Self::ThreadStatus,
            Ok(CodingAgentKind::OpenCode | CodingAgentKind::Nasiko) | Err(_) => Self::QuietOnly,
        }
    }

    /// What a root `update` says of the root's own work, by this rule.
    pub(crate) fn read(self, update: &SessionUpdate) -> RootNews {
        match (self, update) {
            (Self::CycleMarker, SessionUpdate::UsageUpdate(usage)) => {
                match meta_text(usage.meta.as_ref(), &["_claude/origin", "kind"]) {
                    Some(kind) if kind == CLAUDE_CYCLE_ORIGIN => {
                        RootNews::CycleClosed(kind.to_owned())
                    }
                    _ => RootNews::Other,
                }
            }
            (Self::ThreadStatus, SessionUpdate::SessionInfoUpdate(info)) => {
                match meta_text(info.meta.as_ref(), &["codex", "threadStatus", "type"]) {
                    Some("idle") => RootNews::Idle,
                    Some(_) => RootNews::Busy,
                    None => RootNews::Other,
                }
            }
            _ => RootNews::Other,
        }
    }
}

/// What one root update says of the root's own work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RootNews {
    /// A cycle of the agent's own closed; carries what started it (its origin kind).
    CycleClosed(String),
    /// The harness says the root is working.
    Busy,
    /// The harness says the root is idle.
    Idle,
    /// Nothing about the root's work.
    Other,
}

/// The string at `path` in a `_meta` object.
fn meta_text<'a>(
    meta: Option<&'a serde_json::Map<String, serde_json::Value>>,
    path: &[&str],
) -> Option<&'a str> {
    let (first, rest) = path.split_first()?;
    let mut value = meta?.get(*first)?;
    for key in rest {
        value = value.get(*key)?;
    }
    value.as_str()
}

/// A session's own tool calls reported and not yet completed or failed, kept from its updates,
/// with what each was called and when it was first reported.
#[derive(Debug, Clone, Default)]
pub(crate) struct OpenCalls(HashMap<String, OpenCall>);

/// One open call as it was reported.
#[derive(Debug, Clone)]
pub(crate) struct OpenCall {
    /// Its title (a Codex command's is the command), once one was said.
    pub title: Option<String>,
    /// When it was first reported open.
    pub started_at: DateTime<Utc>,
}

impl OpenCalls {
    /// The calls `ids`, open, known by nothing else.
    pub(crate) fn of(ids: impl IntoIterator<Item = String>) -> Self {
        let now = Utc::now();
        let open = OpenCall {
            title: None,
            started_at: now,
        };
        Self(ids.into_iter().map(|id| (id, open.clone())).collect())
    }

    /// Keep them current from `update`.
    pub(crate) fn track(&mut self, update: &SessionUpdate) {
        let (id, status, title) = match update {
            SessionUpdate::ToolCall(call) => (
                &call.tool_call_id.0,
                Some(call.status),
                Some(call.title.as_str()),
            ),
            SessionUpdate::ToolCallUpdate(change) => (
                &change.tool_call_id.0,
                change.fields.status,
                change.fields.title.as_deref(),
            ),
            _ => return,
        };
        match status {
            Some(ToolCallStatus::Completed | ToolCallStatus::Failed) => {
                self.0.remove(id.as_ref());
            }
            Some(_) => {
                let open = self.0.entry(id.to_string()).or_insert_with(|| OpenCall {
                    title: None,
                    started_at: Utc::now(),
                });
                if let Some(title) = title.filter(|title| !title.trim().is_empty()) {
                    open.title = Some(title.to_owned());
                }
            }
            None => {}
        }
    }

    /// Whether none is open.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The ids of those open.
    pub(crate) fn ids(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    /// Those open, by id.
    pub(crate) fn calls(&self) -> impl Iterator<Item = (&str, &OpenCall)> {
        self.0.iter().map(|(id, open)| (id.as_str(), open))
    }
}

/// What a background phase knows of whether its root is idle, kept from the root's updates, the
/// moments its subagents stop or start working, and whether the root waits for a person.
#[derive(Debug)]
pub(crate) struct RootWatch {
    rule: RootRule,
    /// What the harness last said of the root: `Some(true)` idle, `Some(false)` busy. The prompt's
    /// answer is the root's last word when the phase begins.
    says_idle: Option<bool>,
    /// Counts what the watch is told, so it can say what came before what.
    seq: u64,
    /// When the root's open cycle opened (Claude Code), by `seq`.
    cycle_opened: Option<u64>,
    /// Whether a cycle that opened after the subagents last went idle has closed (Claude Code).
    cycle_closed: bool,
    /// The root's tool calls reported and not yet completed or failed.
    open_calls: OpenCalls,
    /// Whether the root waits for a person's answer.
    asking: bool,
    last_root_frame: Instant,
    /// Since when, and since what, no subagent has been at work; `None` while one is.
    subagents_idle_since: Option<(Instant, u64)>,
}

impl RootWatch {
    /// The watch of a phase that begins `now`, its subagents at work.
    pub(crate) fn new(rule: RootRule, now: Instant) -> Self {
        Self {
            rule,
            says_idle: (rule == RootRule::ThreadStatus).then_some(true),
            seq: 0,
            cycle_opened: None,
            cycle_closed: false,
            open_calls: OpenCalls::default(),
            asking: false,
            last_root_frame: now,
            subagents_idle_since: None,
        }
    }

    /// A root update arrived `now`: what it says of the root's work.
    pub(crate) fn root(&mut self, update: &SessionUpdate, now: Instant) -> RootNews {
        self.seq += 1;
        self.last_root_frame = now;
        self.open_calls.track(update);
        if is_work(update) && self.cycle_opened.is_none() {
            self.cycle_opened = Some(self.seq);
        }
        let news = self.rule.read(update);
        match &news {
            RootNews::CycleClosed(_) => self.cycle_ended(),
            RootNews::Busy => self.says_idle = Some(false),
            RootNews::Idle => self.says_idle = Some(true),
            RootNews::Other => {}
        }
        news
    }

    /// The root's tool calls its turn left open: the root is busy until each is completed or failed.
    pub(crate) fn adopt_open_calls(&mut self, open: OpenCalls) {
        self.open_calls = open;
    }

    /// Stop waiting for the root calls `ids`: the phase no longer follows them.
    pub(crate) fn forget_calls(&mut self, ids: &HashSet<String>) {
        self.open_calls.0.retain(|id, _| !ids.contains(id));
    }

    /// Whether any subagent (or background task, which counts as one here) is at work, as of `now`.
    pub(crate) fn note_subagents(&mut self, at_work: bool, now: Instant) {
        self.seq += 1;
        match (at_work, self.subagents_idle_since) {
            (true, _) => self.subagents_idle_since = None,
            (false, None) => {
                self.subagents_idle_since = Some((now, self.seq));
                self.cycle_closed = false;
            }
            (false, Some(_)) => {}
        }
    }

    /// Whether the root waits for a person's answer now.
    pub(crate) fn note_root_asking(&mut self, asking: bool) {
        self.asking = asking;
    }

    /// Whether the phase is over `now`: no subagent at work and the root idle.
    pub(crate) fn finished(&self, now: Instant) -> bool {
        let Some((idle_since, _)) = self.subagents_idle_since else {
            return false;
        };
        if self.root_busy() {
            return false;
        }
        match self.says_idle {
            Some(true) => true,
            Some(false) => false,
            None => self.cycle_closed || now >= self.quiet_from(idle_since) + self.quiet(),
        }
    }

    /// When the root's silence will make it idle, while that is what the phase waits for; the
    /// phase looks again then.
    pub(crate) fn quiet_deadline(&self) -> Option<Instant> {
        let (idle_since, _) = self.subagents_idle_since?;
        let waits_for_silence = self.says_idle.is_none() && !self.cycle_closed;
        (waits_for_silence && !self.root_busy()).then(|| self.quiet_from(idle_since) + self.quiet())
    }

    /// Whether the root is in the middle of work of its own `now`: a tool call of its open, a
    /// person asked, its harness saying it is busy, a cycle it opened and has not closed (Claude
    /// Code), or, under a harness with no word for it, a frame within its quiet window. A phase
    /// asked to give the session up lets that finish first, so none of it lands in the next turn.
    pub(crate) fn root_at_work(&self, now: Instant) -> bool {
        if self.root_busy() {
            return true;
        }
        match self.rule {
            RootRule::CycleMarker => self.cycle_opened.is_some(),
            RootRule::ThreadStatus => false,
            RootRule::QuietOnly => now < self.last_root_frame + ROOT_QUIET,
        }
    }

    /// Whether the root is at work whatever its harness last said: a tool call of its open, or a
    /// person asked.
    fn root_busy(&self) -> bool {
        self.asking || !self.open_calls.0.is_empty() || self.says_idle == Some(false)
    }

    /// A cycle closed: it ends the phase only if it opened after the subagents last went idle,
    /// since only then can it be the one their end started.
    fn cycle_ended(&mut self) {
        let opened = self.cycle_opened.take().unwrap_or(self.seq);
        self.cycle_closed = self
            .subagents_idle_since
            .is_some_and(|(_, idle_at)| opened > idle_at);
    }

    /// The root's silence counts from its last frame, never from before the subagents went idle:
    /// a root that was silent while they worked has not yet had its say about their end.
    fn quiet_from(&self, idle_since: Instant) -> Instant {
        self.last_root_frame.max(idle_since)
    }

    /// How long the root may stay silent under its rule.
    fn quiet(&self) -> Duration {
        match self.rule {
            RootRule::CycleMarker => CYCLE_SAFETY_NET,
            RootRule::ThreadStatus | RootRule::QuietOnly => ROOT_QUIET,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coding::subagents::{SubagentRecorder, TurnSubagents};
    use serde_json::Value;

    const CLAUDE_BACKGROUND: &str = include_str!(
        "../../../tests/fixtures/adapter_captures/claude-code/subagents/background.json"
    );
    const CLAUDE_BACKGROUND_CANCEL: &str = include_str!(
        "../../../tests/fixtures/adapter_captures/claude-code/subagents/background_cancel.json"
    );
    const CODEX_SPAWN_AGENT: &str =
        include_str!("../../../tests/fixtures/adapter_captures/codex/subagents/spawn_agent.json");

    /// One recorded frame after the prompt's answer: the session it came on (`None`: the root) and
    /// its update. Permission requests are left out: they are no update.
    fn after_the_answer(fixture: &str) -> Vec<(usize, Option<String>, SessionUpdate)> {
        let fixture: Value = serde_json::from_str(fixture).expect("the fixture is JSON");
        let root = fixture["root_session_id"].as_str().unwrap().to_owned();
        let frames = fixture["frames"].as_array().unwrap();
        let answered = frames
            .iter()
            .position(|f| f.get("turn_end").is_some())
            .expect("the prompt was answered");
        frames
            .iter()
            .enumerate()
            .skip(answered + 1)
            .filter_map(|(at, frame)| {
                let update = serde_json::from_value(frame.get("update")?.clone()).ok()?;
                let session = frame["session_id"].as_str()?;
                Some((at, (session != root).then(|| session.to_owned()), update))
            })
            .collect()
    }

    /// The recorded subagent state before the prompt's answer, folded as the turn folds it.
    fn turn_subagents(fixture: &str) -> SubagentRecorder {
        let parsed: Value = serde_json::from_str(fixture).unwrap();
        let root = parsed["root_session_id"].as_str().unwrap().to_owned();
        let mut recorder = SubagentRecorder::new(TurnSubagents::default());
        for frame in parsed["frames"].as_array().unwrap() {
            if frame.get("turn_end").is_some() {
                break;
            }
            let (Some(update), Some(session)) = (frame.get("update"), frame["session_id"].as_str())
            else {
                continue;
            };
            let update: SessionUpdate = serde_json::from_value(update.clone()).unwrap();
            let transcript = (session != root).then_some(session);
            recorder.observe(transcript, &update);
        }
        recorder
    }

    /// Replay what came after the answer, a second apart, and return the frame the phase ends on.
    fn ends_at(fixture: &str, rule: RootRule) -> Option<usize> {
        let mut subagents = turn_subagents(fixture);
        assert!(
            !subagents.at_work().is_empty(),
            "the prompt was answered with a subagent at work"
        );
        let start = Instant::now();
        let mut watch = RootWatch::new(rule, start);
        for (n, (at, transcript, update)) in after_the_answer(fixture).into_iter().enumerate() {
            let now = start + Duration::from_secs(n as u64 + 1);
            subagents.observe(transcript.as_deref(), &update);
            if transcript.is_none() {
                watch.root(&update, now);
            }
            watch.note_subagents(!subagents.at_work().is_empty(), now);
            if watch.finished(now) {
                return Some(at);
            }
        }
        None
    }

    #[test]
    fn a_claude_background_phase_ends_with_the_cycle_its_subagents_end_started() {
        // 23: the subagent goes idle; 24: Claude's own cycle; 25: its task-notification usage.
        assert_eq!(ends_at(CLAUDE_BACKGROUND, RootRule::CycleMarker), Some(25));
    }

    #[test]
    fn a_cancelled_claude_subagent_ends_the_phase_after_the_cycle_that_reports_it() {
        assert_eq!(
            ends_at(CLAUDE_BACKGROUND_CANCEL, RootRule::CycleMarker),
            Some(10)
        );
    }

    #[test]
    fn a_codex_phase_ends_when_its_children_are_idle_and_its_thread_said_idle() {
        // 24: the child goes idle; the root's thread said idle before the prompt was answered.
        assert_eq!(ends_at(CODEX_SPAWN_AGENT, RootRule::ThreadStatus), Some(24));
    }

    const CLAUDE_TASKS: &str = include_str!(
        "../../../tests/fixtures/adapter_captures/claude-code/async_tasks/background_shells.json"
    );
    const CODEX_TASKS: &str = include_str!(
        "../../../tests/fixtures/adapter_captures/codex/async_tasks/background_terminals.json"
    );

    /// What a recorded background-task run comes to, replayed as a turn and the phase after it read
    /// it: every update through the ACP client's reading of task updates, the stream's event builder
    /// and the phase's end rule (a running task counts as work at work).
    #[derive(Debug, Default)]
    struct TaskReplay {
        /// Each `task` event the stream sent: the task's id and state.
        events: Vec<(String, String)>,
        /// Whether a turn's own call was still open when the prompt was answered.
        open_at_answer: bool,
        /// Whether a task ran when the prompt was answered.
        running_at_answer: bool,
        /// The frames on which a cycle of the agent's own closed.
        cycles_closed: Vec<usize>,
        /// The frame the phase ends on.
        ends_at: Option<usize>,
    }

    fn replay_tasks(fixture: &str, rule: RootRule) -> TaskReplay {
        use crate::coding::events::{EventBody, EventStream};
        let parsed: Value = serde_json::from_str(fixture).unwrap();
        let root = parsed["root_session_id"].as_str().unwrap();
        let mut stream = EventStream::new("s".into(), "t".into(), "agent".into());
        let mut tasks = crate::coding::tasks::TaskLog::default();
        let mut open = OpenCalls::default();
        let mut watch: Option<RootWatch> = None;
        let mut replay = TaskReplay::default();
        let start = Instant::now();
        for (n, frame) in parsed["frames"].as_array().unwrap().iter().enumerate() {
            let now = start + Duration::from_secs(n as u64 + 1);
            if frame.get("turn_end").is_some() {
                replay.open_at_answer = !open.is_empty();
                replay.running_at_answer = tasks.any_running();
                let mut phase_watch = RootWatch::new(rule, now);
                phase_watch.adopt_open_calls(open.clone());
                watch = Some(phase_watch);
                continue;
            }
            let (Some(raw), Some(session)) = (frame.get("update"), frame["session_id"].as_str())
            else {
                continue;
            };
            let parent = (session != root).then_some(session);
            if let Some(task) = nasiko_acp_client::async_task_update(raw) {
                tasks.observe(parent, &task, chrono::Utc::now());
                if let Some(event) = stream.task(parent, &task)
                    && let EventBody::Task(kept) = event.body
                {
                    replay.events.push((kept.id, kept.state));
                }
            } else if !raw["sessionUpdate"]
                .as_str()
                .unwrap()
                .starts_with("async_task")
            {
                let update: SessionUpdate = serde_json::from_value(raw.clone()).unwrap();
                match watch.as_mut() {
                    None => open.track(&update),
                    Some(watch) if parent.is_none() => {
                        if matches!(watch.root(&update, now), RootNews::CycleClosed(_)) {
                            replay.cycles_closed.push(n);
                        }
                    }
                    Some(_) => {}
                }
            }
            if let Some(watch) = watch.as_mut() {
                watch.note_subagents(tasks.any_running(), now);
                if replay.ends_at.is_none() && watch.finished(now) {
                    replay.ends_at = Some(n);
                }
            }
        }
        replay
    }

    fn task_states(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(id, state)| ((*id).to_owned(), (*state).to_owned()))
            .collect()
    }

    #[test]
    fn claudes_background_shells_hold_the_phase_past_the_follow_up_their_end_starts() {
        let replay = replay_tasks(CLAUDE_TASKS, RootRule::CycleMarker);
        assert_eq!(
            replay.events,
            task_states(&[
                ("b0denx6a0", "running"),
                ("b8lxm9egi", "running"),
                ("b0denx6a0", "completed"),
                ("b8lxm9egi", "stopped"),
            ]),
            "each shell started and ended; the cycle's own task is no task"
        );
        assert!(replay.running_at_answer, "a phase follows the turn");
        assert!(!replay.open_at_answer);
        // 21: the cycle the build's end started closes, while the quiet shell still runs.
        assert_eq!(replay.cycles_closed, [21]);
        assert_eq!(
            replay.ends_at, None,
            "not while the quiet shell ran; after its stop, the notice Claude wrote opened a cycle \
             only its safety net closes"
        );
    }

    #[test]
    fn codexs_terminals_announced_after_the_answer_hold_the_phase_until_their_calls_end() {
        let replay = replay_tasks(CODEX_TASKS, RootRule::ThreadStatus);
        assert_eq!(
            replay.events,
            task_states(&[
                ("call_build", "running"),
                ("call_quiet", "running"),
                ("call_build", "completed"),
                ("call_quiet", "stopped"),
            ])
        );
        assert!(
            replay.open_at_answer && !replay.running_at_answer,
            "Codex names no task before its answer, only calls left open"
        );
        // 25: the quiet terminal's call ends, the last open one.
        assert_eq!(replay.ends_at, Some(25));
    }

    #[test]
    fn the_rules_are_chosen_by_harness() {
        assert_eq!(RootRule::for_harness("claude-code"), RootRule::CycleMarker);
        assert_eq!(RootRule::for_harness("codex"), RootRule::ThreadStatus);
        assert_eq!(RootRule::for_harness("opencode"), RootRule::QuietOnly);
        assert_eq!(RootRule::for_harness("unknown"), RootRule::QuietOnly);
    }

    #[test]
    fn only_a_task_notification_closes_a_claude_cycle() {
        let usage = |kind: &str| -> SessionUpdate {
            serde_json::from_value(serde_json::json!({
                "sessionUpdate": "usage_update", "used": 1, "size": 2,
                "_meta": { "_claude/origin": { "kind": kind } }
            }))
            .unwrap()
        };
        assert_eq!(
            RootRule::CycleMarker.read(&usage("task-notification")),
            RootNews::CycleClosed("task-notification".into())
        );
        assert_eq!(RootRule::CycleMarker.read(&usage("human")), RootNews::Other);
        assert_eq!(
            RootRule::ThreadStatus.read(&usage("task-notification")),
            RootNews::Other,
            "a rule reads its own harness's word only"
        );
    }

    #[test]
    fn a_claude_cycle_closed_while_a_subagent_still_works_does_not_end_the_phase() {
        let start = Instant::now();
        let mut watch = RootWatch::new(RootRule::CycleMarker, start);
        let marker: SessionUpdate = serde_json::from_value(serde_json::json!({
            "sessionUpdate": "usage_update", "used": 1, "size": 2,
            "_meta": { "_claude/origin": { "kind": "task-notification" } }
        }))
        .unwrap();
        watch.note_subagents(true, start);
        watch.root(&marker, start + Duration::from_secs(1));
        watch.note_subagents(false, start + Duration::from_secs(2));
        assert!(!watch.finished(start + Duration::from_secs(2)));
        watch.root(&marker, start + Duration::from_secs(3));
        assert!(watch.finished(start + Duration::from_secs(3)));
    }

    fn update(value: serde_json::Value) -> SessionUpdate {
        serde_json::from_value(value).expect("a valid session update")
    }

    fn marker() -> SessionUpdate {
        update(serde_json::json!({
            "sessionUpdate": "usage_update", "used": 1, "size": 2,
            "_meta": { "_claude/origin": { "kind": "task-notification" } }
        }))
    }

    fn text(said: &str) -> SessionUpdate {
        update(serde_json::json!({
            "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": said }
        }))
    }

    #[test]
    fn a_cycle_that_opened_before_the_last_subagent_ended_does_not_end_the_phase() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let mut watch = RootWatch::new(RootRule::CycleMarker, start);
        // Two subagents work; the first ends and Claude starts the cycle that reports it.
        watch.note_subagents(true, at(1));
        watch.root(&text("FOLLOWUP: the first has reported."), at(2));
        // The second ends while that cycle still runs.
        watch.note_subagents(false, at(3));
        watch.root(&marker(), at(4));
        assert!(
            !watch.finished(at(4)),
            "that cycle reported the first subagent"
        );
        // The second subagent's own cycle.
        watch.root(&text("FOLLOWUP: the second has reported."), at(30));
        watch.root(&marker(), at(31));
        assert!(watch.finished(at(31)));
    }

    #[test]
    fn a_root_tool_call_still_open_is_no_silence() {
        let start = Instant::now();
        let mut watch = RootWatch::new(RootRule::QuietOnly, start);
        watch.note_subagents(false, start);
        watch.root(
            &update(serde_json::json!({
                "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "cargo test",
                "kind": "execute", "status": "in_progress"
            })),
            start,
        );
        let long_after = start + ROOT_QUIET * 20;
        assert!(!watch.finished(long_after), "a slow tool, not an end");
        assert_eq!(watch.quiet_deadline(), None);
        watch.root(
            &update(serde_json::json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed"
            })),
            long_after,
        );
        assert!(watch.finished(long_after + ROOT_QUIET));
    }

    #[test]
    fn a_root_waiting_for_a_persons_answer_is_no_silence() {
        let start = Instant::now();
        let mut watch = RootWatch::new(RootRule::QuietOnly, start);
        watch.note_subagents(false, start);
        watch.note_root_asking(true);
        assert!(!watch.finished(start + ROOT_QUIET * 20));
        watch.note_root_asking(false);
        assert!(watch.finished(start + ROOT_QUIET * 20));
    }

    #[test]
    fn claudes_root_falls_back_to_silence_only_after_its_long_safety_net() {
        let start = Instant::now();
        let mut watch = RootWatch::new(RootRule::CycleMarker, start);
        watch.note_subagents(true, start);
        watch.note_subagents(false, start);
        // Its cycle opened and went quiet: a slow model, not an end.
        watch.root(&text("Looking at what the scout found"), start);
        assert!(!watch.finished(start + ROOT_QUIET * 2));
        assert_eq!(watch.quiet_deadline(), Some(start + CYCLE_SAFETY_NET));
        assert!(watch.finished(start + CYCLE_SAFETY_NET));
    }

    #[test]
    fn a_silent_root_is_idle_after_the_quiet_window_counted_from_the_subagents_end() {
        let start = Instant::now();
        let mut watch = RootWatch::new(RootRule::QuietOnly, start);
        watch.note_subagents(true, start);
        // The subagent works for an hour while the root says nothing.
        let ended = start + Duration::from_secs(3600);
        watch.note_subagents(false, ended);
        assert!(!watch.finished(ended), "the root gets its say");
        assert_eq!(watch.quiet_deadline(), Some(ended + ROOT_QUIET));
        assert!(!watch.finished(ended + ROOT_QUIET - Duration::from_millis(1)));
        assert!(watch.finished(ended + ROOT_QUIET));
    }

    #[test]
    fn a_codex_root_that_says_it_works_is_never_idle_by_silence() {
        let start = Instant::now();
        let mut watch = RootWatch::new(RootRule::ThreadStatus, start);
        let status = |kind: &str| -> SessionUpdate {
            serde_json::from_value(serde_json::json!({
                "sessionUpdate": "session_info_update",
                "_meta": { "codex": { "threadStatus": { "type": kind } } }
            }))
            .unwrap()
        };
        assert_eq!(watch.root(&status("active"), start), RootNews::Busy);
        watch.note_subagents(false, start);
        assert!(!watch.finished(start + Duration::from_secs(3600)));
        assert_eq!(watch.quiet_deadline(), None);
        assert_eq!(
            watch.root(&status("idle"), start + Duration::from_secs(3601)),
            RootNews::Idle
        );
        assert!(watch.finished(start + Duration::from_secs(3601)));
    }
}
