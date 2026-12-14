//! Subagents an earlier turn launched that may still be at work when a later turn's connection
//! takes the session over (a background phase that ended at a cap, or gave the session up).
//!
//! They belong to the reply that launched them, not to the turn that finds them:
//! - the new connection adopts them before anything reads it, so their traffic is not dropped,
//!   and the new turn's subagent directory names them on their permission requests;
//! - their news updates that reply's `coding_agent.subagents` (never the new reply's), and only
//!   for the subagents it last recorded at work: a `session/load` restates every subagent of the
//!   session's history, which is no news, and a restated state equal to the stored one changes
//!   nothing, so the reply is written only when something did change;
//! - they count as work for the new turn: a turn whose prompt is answered while one of them is
//!   still at work goes on in a background phase, which also carries their questions and
//!   terminals, as any working subagent's. One that reports nothing counts until it is idle or a
//!   cap ends the phase.
//!
//! Their background tasks (`coding_agent.tasks`, `coding::tasks`) are carried the same way: a
//! reply that last recorded one running is carried, the task's news goes to that reply, and it
//! counts as work.
//!
//! A subagent lives in the harness process it was started in: a launching reply records that
//! process (`coding_agent.process`, `sessions::process`), and its subagents are carried only to a
//! connection that reaches that same process. Those recorded at work under any other (the sandbox
//! was suspended, restarted or recreated, the harness restarted) are gone with it, and are written
//! ended ([`write_lost`]: idle, stop reason `lost`), so they never wait for news that cannot come.

use std::collections::{HashMap, HashSet};

use agent_client_protocol::v1::schema::SessionUpdate;
use nasiko_acp_client::SessionId;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::snapshot::{Work, rewrite_subagents};
use crate::coding::lifecycle::TurnLease;
use crate::coding::subagents::{
    KnownSubagent, MAX_KEPT_TOOL_CALLS, SubagentRecorder, TurnSubagents,
};
use crate::coding::tasks::{self, KeptTask, TaskLog, read_stored};
use crate::coding::turn::subagents_metadata;
use crate::sessions::process::HarnessProcess;
use nasiko_acp_client::AsyncTaskUpdate;

/// How many of a session's launching replies a new connection looks back over.
const LOOK_BACK: i64 = 20;

/// What a stored subagent learns from its news: these fields, when the news says them.
const NEWS_FIELDS: [&str; 7] = [
    "title",
    "role",
    "model",
    "state",
    "stop_reason",
    "prompt",
    "report",
];

/// What a lost subagent's stop reason says: its harness process is gone.
pub(crate) const LOST: &str = "lost";

/// The subagents of a session's launching replies that may still be at work, and their news.
pub(crate) struct CarriedSubagents {
    /// The harness process they run in.
    process: HarnessProcess,
    replies: Vec<CarriedReply>,
    /// Folds their news as a turn folds its own. Seeded with what each reply stored of each of its
    /// subagents, so the news is told from what was already known.
    news: SubagentRecorder,
    /// Their background tasks, seeded with what each reply stored of them.
    tasks: TaskLog,
}

/// One launching reply, as last written.
struct CarriedReply {
    message_id: Uuid,
    task_id: Option<String>,
    /// Its `coding_agent.subagents`.
    stored: Vec<Value>,
    /// Its `coding_agent.tasks`.
    stored_tasks: Vec<Value>,
}

/// A launching reply's row: its id, the phase it launched, its subagents and its tasks as stored.
type LaunchRow = (
    Uuid,
    Option<String>,
    Option<sqlx::types::Json<Vec<Value>>>,
    Option<sqlx::types::Json<Vec<Value>>>,
);

impl CarriedSubagents {
    /// The subagents the session's launching replies (newest first) last recorded at work in the
    /// harness process `process`; `None` when none did.
    pub(crate) async fn load(
        db: &PgPool,
        session_id: &str,
        process: &HarnessProcess,
    ) -> sqlx::Result<Option<Self>> {
        let rows: Vec<LaunchRow> = sqlx::query_as(&format!(
            "SELECT m.id, m.metadata #>> '{{coding_agent,background_task_id}}', \
                    m.metadata #> '{{coding_agent,subagents}}', m.metadata #> '{{coding_agent,tasks}}' \
             FROM chat_messages m \
             WHERE m.session_id = $1 AND m.role = 'assistant' \
               AND m.metadata #> '{{coding_agent,background_task_id}}' IS NOT NULL \
               AND m.metadata #> '{{coding_agent,process}}' = $3 \
               AND {AT_WORK} \
             ORDER BY m.timestamp DESC LIMIT $2"
        ))
        .bind(session_id)
        .bind(LOOK_BACK)
        .bind(sqlx::types::Json(process))
        .fetch_all(db)
        .await?;
        let replies = rows
            .into_iter()
            .map(|(message_id, task_id, subagents, tasks)| CarriedReply {
                message_id,
                task_id,
                stored: subagents.map(|kept| kept.0).unwrap_or_default(),
                stored_tasks: tasks.map(|kept| kept.0).unwrap_or_default(),
            })
            .collect();
        Ok(Self::of(process.clone(), replies))
    }

    /// The carried subagents of one launching reply that stored `subagents`, as a test builds
    /// them; `None` when none is at work.
    #[cfg(test)]
    pub(crate) fn of_stored(subagents: Vec<Value>) -> Option<Self> {
        let process = HarnessProcess {
            boot_id: "test-boot".into(),
            child_generation: 1,
        };
        Self::of(
            process,
            vec![CarriedReply {
                message_id: Uuid::nil(),
                task_id: Some("bg-earlier".into()),
                stored: subagents,
                stored_tasks: Vec::new(),
            }],
        )
    }

    /// The carried subagents of `replies`, newest first, in `process`; `None` when none is at work.
    fn of(process: HarnessProcess, replies: Vec<CarriedReply>) -> Option<Self> {
        let mut news = SubagentRecorder::new(TurnSubagents::default());
        for subagent in replies.iter().flat_map(|reply| &reply.stored) {
            if let Some(known) = stored_announcement(subagent) {
                news.observe(None, &known);
            }
        }
        let stored_tasks: Vec<Value> = replies
            .iter()
            .flat_map(|reply| reply.stored_tasks.iter().cloned())
            .collect();
        let carried = Self {
            process,
            tasks: TaskLog::seeded(read_stored(&stored_tasks)),
            replies,
            news,
        };
        // A paused task is no work, but it is alive: its news still goes to its reply.
        let works = !carried.may_still_run().is_empty() || carried.tasks.any_alive();
        works.then_some(carried)
    }

    /// The harness process they run in.
    pub(crate) fn process(&self) -> &HarnessProcess {
        &self.process
    }

    /// These without the subagents of the reply `message_id` (a phase taken up again keeps its own
    /// launching reply itself, `recovery`); `None` when no other reply has one at work.
    pub(crate) fn excluding(self, message_id: Uuid) -> Option<Self> {
        let replies = self
            .replies
            .into_iter()
            .filter(|reply| reply.message_id != message_id)
            .collect();
        Self::of(self.process, replies)
    }

    /// The ones the replies last recorded at work, which a new connection adopts.
    pub(crate) fn may_still_run(&self) -> Vec<SessionId> {
        let mut ids: Vec<String> = self.stored_at_work().into_iter().collect();
        ids.sort();
        ids.into_iter().map(SessionId::new).collect()
    }

    /// Name them in a turn's subagent directory, which names a subagent on its requests.
    pub(crate) fn introduce(&self, directory: &TurnSubagents) {
        for subagent in self.replies.iter().flat_map(|reply| &reply.stored) {
            if let Some(SessionUpdate::SubagentUpdate(known)) = stored_announcement(subagent) {
                directory.learn(&known);
            }
        }
    }

    /// The background phase the newest of them belongs to: what the agent does on its own while
    /// they work is tagged with it.
    pub(crate) fn task_id(&self) -> Option<String> {
        self.replies.first().and_then(|reply| reply.task_id.clone())
    }

    /// Whether `update`, from `transcript` (`None`: the root), is their news: an update of one of
    /// them or of a subagent one of them announced, or the root's announcement of one of them.
    pub(crate) fn is_news(&self, transcript: Option<&str>, update: &SessionUpdate) -> bool {
        match (transcript, update) {
            (Some(session), _) => self.news.knows(session),
            (None, SessionUpdate::SubagentUpdate(announced)) => {
                self.news.knows(&announced.session_id.0)
            }
            (None, _) => false,
        }
    }

    /// Fold their news. Whether anything a reply keeps of them changed.
    pub(crate) fn observe(&mut self, transcript: Option<&str>, update: &SessionUpdate) -> bool {
        self.news.observe(transcript, update)
    }

    /// Whether a background task `update` is news of one of their tasks.
    pub(crate) fn is_task_news(&self, update: &AsyncTaskUpdate) -> bool {
        let (AsyncTaskUpdate::Spawned { id, .. } | AsyncTaskUpdate::State { id, .. }) = update;
        self.tasks.knows(id)
    }

    /// Fold news of one of their tasks. Whether what a reply keeps of it changed.
    pub(crate) fn observe_task(&mut self, update: &AsyncTaskUpdate) -> bool {
        self.tasks
            .observe(None, update, chrono::Utc::now())
            .is_some()
    }

    /// When `update` ends a call one of their tasks stands for (`coding::tasks::of_open_call`: a
    /// task alive, of the call's id and started by it), that task's end, folded.
    pub(crate) fn call_ended(&mut self, update: &SessionUpdate) -> Option<AsyncTaskUpdate> {
        let SessionUpdate::ToolCallUpdate(change) = update else {
            return None;
        };
        let id = change.tool_call_id.0.as_ref();
        let stands_for_one = self
            .tasks
            .get(id)
            .is_some_and(|task| task.is_alive() && task.tool_call_id.as_deref() == Some(id));
        if !stands_for_one {
            return None;
        }
        let ended = tasks::call_end(change)?;
        self.observe_task(&ended);
        Some(ended)
    }

    /// Whether one of their tasks still runs.
    pub(crate) fn tasks_running(&self) -> bool {
        self.tasks.any_running()
    }

    /// Their tasks as a later stream is told of them.
    pub(crate) fn known_tasks(&self) -> Vec<KeptTask> {
        self.tasks.kept()
    }

    /// Their tasks still alive, the only ones whose news can still come: what a new turn's stream
    /// starts knowing, leaving it room for its own.
    pub(crate) fn alive_tasks(&self) -> Vec<KeptTask> {
        self.tasks
            .kept()
            .into_iter()
            .filter(KeptTask::is_alive)
            .collect()
    }

    /// Those still at work.
    pub(crate) fn at_work(&self) -> HashSet<String> {
        self.news.at_work()
    }

    /// Whether one of them waits on a person.
    pub(crate) fn any_asking(&self) -> bool {
        self.news.any_asking()
    }

    /// Each of them as a later stream is told of it: as its reply keeps it, with the news heard
    /// since.
    pub(crate) fn known(&self) -> Vec<KnownSubagent> {
        let news = self.news.known();
        self.replies
            .iter()
            .flat_map(|reply| &reply.stored)
            .filter_map(KnownSubagent::from_kept)
            .map(|kept| match news.iter().find(|fresh| fresh.id == kept.id) {
                Some(fresh) => with_news(kept, fresh),
                None => kept,
            })
            .collect()
    }

    /// Rewrite each reply whose subagents their news changed, on behalf of the turn or background
    /// phase holding `lease`. Best effort: a failed write is logged, and the next one tries again.
    pub(crate) async fn write(&mut self, db: &PgPool, lease: &TurnLease) {
        let news = subagents_metadata(self.news.snapshot(&HashMap::new()));
        let news = news.as_array().map(Vec::as_slice).unwrap_or_default();
        let tasks = self.tasks.kept();
        for reply in &mut self.replies {
            let subagents = merge_news(&reply.stored, news);
            let task_news = merge_task_news(&reply.stored_tasks, &tasks);
            if subagents.is_none() && task_news.is_none() {
                continue;
            }
            let merged = subagents.unwrap_or_else(|| reply.stored.clone());
            let merged_tasks = task_news.unwrap_or_else(|| reply.stored_tasks.clone());
            let work = Work {
                subagents: &Value::Array(merged.clone()),
                tasks: &Value::Array(merged_tasks.clone()),
            };
            match rewrite_subagents(db, lease, reply.message_id, work).await {
                Ok(()) => {
                    reply.stored = merged;
                    reply.stored_tasks = merged_tasks;
                }
                Err(e) => {
                    tracing::warn!(message_id = %reply.message_id, error = %e, "background: a carried subagent's news was not saved");
                }
            }
        }
    }

    /// The ids every reply last recorded at work.
    fn stored_at_work(&self) -> HashSet<String> {
        self.replies
            .iter()
            .flat_map(|reply| &reply.stored)
            .filter(|subagent| is_at_work(subagent))
            .filter_map(|subagent| subagent["id"].as_str().map(str::to_owned))
            .collect()
    }
}

/// `kept`, a subagent as its reply keeps it, with what `fresh` heard of it since: its state when
/// that changed, its title, role and model when said, and the calls it made. Never when it started:
/// what was heard begins when the news began.
fn with_news(mut kept: KnownSubagent, fresh: &KnownSubagent) -> KnownSubagent {
    if fresh.state != kept.state {
        kept.state.clone_from(&fresh.state);
        kept.stop_reason.clone_from(&fresh.stop_reason);
        kept.ended_at = fresh.ended_at;
    }
    for (field, said) in [
        (&mut kept.title, &fresh.title),
        (&mut kept.role, &fresh.role),
    ] {
        if said.is_some() {
            field.clone_from(said);
        }
    }
    if fresh.model.is_some() {
        kept.model.clone_from(&fresh.model);
    }
    let new_calls: Vec<String> = fresh
        .tool_ids
        .iter()
        .filter(|id| !kept.tool_ids.contains(id))
        .cloned()
        .collect();
    kept.tool_call_count += new_calls.len();
    kept.tool_ids.extend(new_calls);
    kept
}

/// The SQL test of a launching reply (`m`) that last recorded work: a subagent at work, or a
/// background task alive (`running`, or `paused`: no work, but its process is there, so it is
/// carried, holds off what would restart the harness, and is written lost with it).
pub(super) const AT_WORK: &str = "(jsonb_path_exists(m.metadata, \
    '$.coding_agent.subagents[*] ? (@.state == \"running\" || @.state == \"requires_action\")') \
    OR jsonb_path_exists(m.metadata, \
    '$.coding_agent.tasks[*] ? (@.state == \"running\" || @.state == \"paused\")'))";

/// A launching reply recorded at work: its id, the harness process it ran under, its subagents and
/// its tasks.
type AtWorkRow = (
    Uuid,
    Option<sqlx::types::Json<HarnessProcess>>,
    Option<sqlx::types::Json<Vec<Value>>>,
    Option<sqlx::types::Json<Vec<Value>>>,
);

/// The subagents the session's launching replies last recorded at work in another harness process
/// than `reached` (in any, when the connection names none) are gone with that process: write them
/// ended, idle with the stop reason [`LOST`], on behalf of the turn holding `lease`. Best effort:
/// what cannot be read or written is logged, and the next turn tries again.
pub(crate) async fn write_lost(db: &PgPool, lease: &TurnLease, reached: Option<&HarnessProcess>) {
    let session_id = &lease.session_id;
    let rows: sqlx::Result<Vec<AtWorkRow>> = sqlx::query_as(&format!(
        "SELECT m.id, m.metadata #> '{{coding_agent,process}}', \
                m.metadata #> '{{coding_agent,subagents}}', m.metadata #> '{{coding_agent,tasks}}' \
         FROM chat_messages m \
         WHERE m.session_id = $1 AND m.role = 'assistant' \
           AND m.metadata #> '{{coding_agent,background_task_id}}' IS NOT NULL AND {AT_WORK}"
    ))
    .bind(session_id)
    .fetch_all(db)
    .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(%session_id, error = %e, "background: could not read the subagents of a past harness process");
            return;
        }
    };
    let ended_at = chrono::Utc::now();
    for (message_id, process, subagents, tasks) in rows {
        if reached.is_some() && process.as_ref().map(|p| &p.0) == reached {
            continue;
        }
        let stored = subagents.map(|kept| kept.0).unwrap_or_default();
        let stored_tasks = tasks.map(|kept| kept.0).unwrap_or_default();
        let work = Work {
            subagents: &Value::Array(mark_lost(&stored, ended_at)),
            tasks: &Value::Array(tasks::mark_lost(&stored_tasks, ended_at)),
        };
        tracing::info!(%session_id, %message_id, "background: subagents of a harness process that is gone are written ended");
        if let Err(e) = rewrite_subagents(db, lease, message_id, work).await {
            tracing::warn!(%message_id, error = %e, "background: lost subagents were not written ended");
        }
    }
}

/// `stored` with every subagent recorded at work written ended at `at`: idle, stop reason [`LOST`].
pub(super) fn mark_lost(stored: &[Value], at: chrono::DateTime<chrono::Utc>) -> Vec<Value> {
    let mut marked = stored.to_vec();
    for subagent in marked.iter_mut().filter(|subagent| is_at_work(subagent)) {
        if let Some(fields) = subagent.as_object_mut() {
            fields.insert("state".to_owned(), "idle".into());
            fields.insert("stop_reason".to_owned(), LOST.into());
            fields.insert("ended_at".to_owned(), serde_json::json!(at));
        }
    }
    marked
}

/// Whether a stored subagent was last recorded at work.
pub(super) fn is_at_work(subagent: &Value) -> bool {
    matches!(
        subagent["state"].as_str(),
        Some("running" | "requires_action")
    )
}

/// The announcement that tells a recorder what a reply stored of `subagent`: its title, role and
/// state, so the same state restated later is no news.
fn stored_announcement(subagent: &Value) -> Option<SessionUpdate> {
    let id = subagent["id"].as_str()?;
    let mut announced = serde_json::json!({ "sessionUpdate": "subagent_update", "sessionId": id });
    for (field, wire) in [("title", "title"), ("role", "description")] {
        if let Some(text) = subagent[field].as_str() {
            announced[wire] = text.into();
        }
    }
    if let Some(state) = subagent["state"].as_str() {
        let mut work = serde_json::json!({ "state": state });
        if let Some(reason) = subagent["stop_reason"].as_str() {
            work["stopReason"] = reason.into();
        }
        announced["state"] = work;
    }
    serde_json::from_value(announced).ok()
}

/// `stored` tasks with what `news` says of each it last recorded running. `None` when that changes
/// nothing.
fn merge_task_news(stored: &[Value], news: &[KeptTask]) -> Option<Vec<Value>> {
    let mut merged = stored.to_vec();
    for kept in merged.iter_mut().filter(|kept| tasks::stored_alive(kept)) {
        if let Some(fresh) = news.iter().find(|fresh| kept["id"] == fresh.id.as_str()) {
            *kept = serde_json::json!(fresh);
        }
    }
    (merged != stored).then_some(merged)
}

/// `stored` with `news` folded into each subagent it last recorded at work: the fields the news
/// says, and the calls it has not kept yet (by id). `None` when that changes nothing.
fn merge_news(stored: &[Value], news: &[Value]) -> Option<Vec<Value>> {
    let mut merged = stored.to_vec();
    for kept in merged.iter_mut().filter(|kept| is_at_work(kept)) {
        if let Some(fresh) = news.iter().find(|fresh| fresh["id"] == kept["id"]) {
            merge_one(kept, fresh);
        }
    }
    (merged != stored).then_some(merged)
}

fn merge_one(kept: &mut Value, fresh: &Value) {
    let Some(fields) = kept.as_object_mut() else {
        return;
    };
    for name in NEWS_FIELDS {
        if let Some(value) = fresh.get(name).filter(|v| !v.is_null()) {
            fields.insert(name.to_owned(), value.clone());
        }
    }
    match fresh.get("ended_at") {
        Some(ended) => fields.insert("ended_at".to_owned(), ended.clone()),
        None => fields.remove("ended_at"),
    };
    let calls = fields
        .entry("tool_calls")
        .or_insert_with(|| Value::Array(Vec::new()));
    let Some(calls) = calls.as_array_mut() else {
        return;
    };
    let known: HashSet<String> = calls
        .iter()
        .filter_map(|call| call["id"].as_str().map(str::to_owned))
        .collect();
    let new: Vec<&Value> = fresh["tool_calls"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|call| call["id"].as_str().is_none_or(|id| !known.contains(id)))
        .collect();
    let room = MAX_KEPT_TOOL_CALLS.saturating_sub(calls.len());
    calls.extend(new.iter().take(room).map(|call| (*call).clone()));
    // `get`, not indexing: a stored reply is data, and indexing a map at a missing key panics.
    let kept_count = fields.get("tool_call_count").and_then(Value::as_u64);
    let count = kept_count.unwrap_or(0) + new.len() as u64;
    fields.insert("tool_call_count".to_owned(), count.into());
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_process() -> HarnessProcess {
        HarnessProcess {
            boot_id: "boot".into(),
            child_generation: 1,
        }
    }

    fn reply(subagents: Vec<Value>) -> CarriedReply {
        CarriedReply {
            message_id: Uuid::nil(),
            task_id: Some("bg-1".into()),
            stored: subagents,
            stored_tasks: Vec::new(),
        }
    }

    fn update(value: Value) -> SessionUpdate {
        serde_json::from_value(value).unwrap()
    }

    fn working(id: &str) -> Value {
        json!({
            "id": id, "parent_id": null, "title": "Scout", "role": "Explore",
            "state": "running", "started_at": "2026-12-09T20:37:00Z",
            "tool_call_count": 1, "tool_calls": [{ "id": "c0" }], "reply_offset": 4
        })
    }

    fn merged(carried: &CarriedSubagents) -> Option<Vec<Value>> {
        let news = subagents_metadata(carried.news.snapshot(&HashMap::new()));
        merge_news(
            &carried.replies[0].stored,
            news.as_array().map(Vec::as_slice).unwrap_or_default(),
        )
    }

    #[test]
    fn only_a_reply_with_a_subagent_at_work_carries_and_only_those_are_adopted() {
        assert!(
            CarriedSubagents::of(
                test_process(),
                vec![reply(vec![json!({ "id": "a", "state": "idle" })])]
            )
            .is_none()
        );
        let carried = CarriedSubagents::of(
            test_process(),
            vec![reply(vec![
                json!({ "id": "a", "state": "running" }),
                json!({ "id": "b", "state": "requires_action" }),
                json!({ "id": "c", "state": "idle" }),
                json!({ "id": "d" }),
            ])],
        )
        .expect("two are at work");
        let ids: Vec<String> = carried
            .may_still_run()
            .into_iter()
            .map(|id| id.0.to_string())
            .collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(
            carried.at_work(),
            HashSet::from(["a".to_owned(), "b".to_owned()]),
            "they count as work until they say otherwise"
        );
    }

    #[test]
    fn a_restated_state_leaves_the_stored_reply_untouched() {
        let mut carried = CarriedSubagents::of(
            test_process(),
            vec![reply(vec![
                working("a"),
                json!({ "id": "b", "title": "Done", "state": "idle", "stop_reason": "end_turn",
                    "ended_at": "2026-12-09T20:38:00Z" }),
            ])],
        )
        .unwrap();
        // What a `session/load` restates: each subagent's latest announcement.
        carried.observe(
            None,
            &update(json!({
                "sessionUpdate": "subagent_update", "sessionId": "a", "title": "Scout",
                "state": { "state": "running" }
            })),
        );
        carried.observe(
            None,
            &update(json!({
                "sessionUpdate": "subagent_update", "sessionId": "b",
                "state": { "state": "idle", "stopReason": "end_turn" }
            })),
        );
        assert_eq!(merged(&carried), None);
    }

    #[test]
    fn a_carried_subagents_news_updates_the_reply_that_launched_it() {
        let mut carried =
            CarriedSubagents::of(test_process(), vec![reply(vec![working("a")])]).unwrap();
        let child_call = |id: &str| {
            update(json!({
                "sessionUpdate": "tool_call", "toolCallId": id, "title": "Run ls", "kind": "execute"
            }))
        };
        assert!(carried.is_news(Some("a"), &child_call("c1")));
        carried.observe(Some("a"), &child_call("c0"));
        carried.observe(Some("a"), &child_call("c1"));
        carried.observe(
            None,
            &update(json!({
                "sessionUpdate": "session_message", "messageId": "m1",
                "senderSessionId": "a", "recipientSessionId": "root",
                "content": [{ "type": "text", "text": "done here" }]
            })),
        );
        let done = update(json!({
            "sessionUpdate": "subagent_update", "sessionId": "a",
            "state": { "state": "idle", "stopReason": "end_turn" }
        }));
        assert!(carried.is_news(None, &done));
        carried.observe(None, &done);
        assert!(carried.at_work().is_empty());
        let merged = merged(&carried).expect("its news changed it");
        let a = &merged[0];
        assert_eq!(a["title"], "Scout", "what the news did not say stays");
        assert_eq!(a["state"], "idle");
        assert_eq!(a["stop_reason"], "end_turn");
        assert!(a["ended_at"].is_string());
        assert_eq!(a["report"], "done here");
        let calls: Vec<&Value> = a["tool_calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| &c["id"])
            .collect();
        assert_eq!(
            calls,
            [&json!("c0"), &json!("c1")],
            "a call it kept is not kept twice"
        );
        assert_eq!(a["tool_call_count"], 2);
        assert_eq!(
            a["reply_offset"], 4,
            "its place in the launching reply stays"
        );
    }

    #[test]
    fn subagents_of_a_process_that_is_gone_are_written_ended_and_the_rest_left_alone() {
        let at = chrono::Utc::now();
        let marked = mark_lost(
            &[
                working("a"),
                json!({ "id": "b", "state": "idle", "stop_reason": "end_turn" }),
            ],
            at,
        );
        assert_eq!(marked[0]["state"], "idle");
        assert_eq!(marked[0]["stop_reason"], LOST);
        assert!(marked[0]["ended_at"].is_string());
        assert_eq!(marked[0]["title"], "Scout", "the rest of it stays");
        assert_eq!(
            marked[1]["stop_reason"], "end_turn",
            "an ended one is left alone"
        );
    }

    #[test]
    fn a_new_turn_is_told_only_of_the_carried_tasks_still_alive() {
        let task = |id: &str, state: &str| {
            json!({ "id": id, "kind": "shell", "name": id, "state": state,
                    "started_at": "2026-12-11T10:00:00Z" })
        };
        let mut carried_reply = reply(Vec::new());
        carried_reply.stored_tasks = vec![
            task("running", "running"),
            task("paused", "paused"),
            task("done", "completed"),
        ];
        let carried = CarriedSubagents::of(test_process(), vec![carried_reply]).unwrap();
        let alive: Vec<String> = carried.alive_tasks().into_iter().map(|t| t.id).collect();
        assert_eq!(alive, ["running", "paused"]);
    }

    #[test]
    fn the_root_saying_something_else_is_not_their_news() {
        let carried =
            CarriedSubagents::of(test_process(), vec![reply(vec![working("a")])]).unwrap();
        let chunk = update(json!({
            "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "hi" }
        }));
        assert!(!carried.is_news(None, &chunk));
        assert!(!carried.is_news(Some("stranger"), &chunk));
        let other = update(json!({ "sessionUpdate": "subagent_update", "sessionId": "new" }));
        assert!(
            !carried.is_news(None, &other),
            "a subagent of the new turn's own"
        );
    }
}
