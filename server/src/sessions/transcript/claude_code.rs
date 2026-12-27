//! Claude Code's subagent transcripts.
//!
//! The CLI keeps a subagent's whole conversation beside its session's own transcript:
//! `~/.claude/projects/<cwd slug>/<session>/subagents/agent-<agent id>.jsonl` (and an
//! `agent-<agent id>.meta.json` naming the call that launched it). The adapter
//! (`@agentclientprotocol/claude-agent-acp` 0.115.1, `dist/subagent-history.js`) reads the same
//! folder, and names the child ACP session after the agent id (`native-subagents.js`,
//! `nextChildSessionId`): the id itself, or `<agent id>:generation:<n>` for a later run of the same
//! agent, which goes on in the same file. `<session>` is the turn's own ACP session id, which is the
//! CLI's session id. `<cwd slug>` is the session's working directory as the CLI encodes it; it
//! differs by provider, so every project folder is tried rather than the encoding copied. Where a
//! user's sessions share a home there is one per session, so the session's own goes first
//! ([`project_folders`]).
//!
//! Each line is one record. The conversation is the `user` and `assistant` records: a user record
//! holds the subagent's task (or a later message to it) or the answers to its tool calls
//! (`tool_result` blocks); an assistant record holds one content block of a model response (text,
//! a `tool_use`, thinking), every block of one response carrying the same `requestRef`. The other
//! records (`attachment`, `api-request*`, ...) are the CLI's bookkeeping and are skipped, as are
//! the context it injects (`isMeta`).

use serde_json::Value;

use super::entries::{CallAnswered, CallMade, TranscriptBuilder, blocks_text};
use super::{TranscriptError, is_path_component, open_file};
use crate::sessions::files::{BrowseError, Listing, ShimFiles};

/// Where the CLI keeps its sessions' transcripts, as the shim names them (`home` is the harness's `HOME`).
const PROJECTS: &str = "home/.claude/projects";
/// Most project folders tried for one transcript.
const MAX_PROJECT_DIRS: usize = 32;
/// What a resumed run of an agent adds to its child session's id.
const GENERATION: &str = ":generation:";

/// The agent id a Claude Code child session id names: the id, less a later run's generation.
/// `None` for anything else.
pub(super) fn agent_id(subagent_id: &str) -> Option<&str> {
    let agent = match subagent_id.split_once(GENERATION) {
        Some((agent, generation))
            if !generation.is_empty() && generation.bytes().all(|b| b.is_ascii_digit()) =>
        {
            agent
        }
        Some(_) => return None,
        None => subagent_id,
    };
    (!agent.is_empty() && !agent.contains(':')).then_some(agent)
}

/// The transcript of agent `agent_id` of session `root`, if the CLI kept one in the project
/// folder `project`.
pub(super) fn transcript_path(project: &str, root: &str, agent_id: &str) -> String {
    format!("{PROJECTS}/{project}/{root}/subagents/agent-{agent_id}.jsonl")
}

/// The project folders to look in, at most [`MAX_PROJECT_DIRS`]: first those named after
/// `own_folder`, the session's folder where several share a sandbox, which the CLI's slug keeps.
pub(super) fn project_folders<'a>(projects: &'a Listing, own_folder: &str) -> Vec<&'a str> {
    let (own, others): (Vec<&str>, Vec<&str>) = projects
        .entries
        .iter()
        .filter(|entry| entry.kind == "dir" && is_path_component(&entry.name))
        .map(|entry| entry.name.as_str())
        .partition(|name| name.contains(own_folder));
    own.into_iter()
        .chain(others)
        .take(MAX_PROJECT_DIRS)
        .collect()
}

/// The transcript of agent `agent_id` of session `root`, opened: the first of the
/// [`project_folders`] that has it.
pub(super) async fn open(
    shim: &ShimFiles,
    own_folder: &str,
    root: &str,
    agent_id: &str,
) -> Result<reqwest::Response, TranscriptError> {
    let projects = match shim.list(PROJECTS).await {
        Ok(listing) => listing,
        Err(BrowseError::NotFound | BrowseError::NotADirectory | BrowseError::BadPath) => {
            return Err(TranscriptError::NotFound);
        }
        Err(e) => return Err(TranscriptError::Sandbox(e)),
    };
    for folder in project_folders(&projects, own_folder) {
        let path = transcript_path(folder, root, agent_id);
        if let Some(file) = open_file(shim, &path).await? {
            return Ok(file);
        }
    }
    Err(TranscriptError::NotFound)
}

/// Read the records of a transcript into `out`, in order, until its budget is spent.
pub(super) fn read_into(text: &str, out: &mut TranscriptBuilder) {
    for line in text.lines() {
        if out.is_full() {
            return;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if record["isMeta"] == true {
            continue;
        }
        match record["type"].as_str() {
            Some("user") => user_record(&record["message"]["content"], out),
            Some("assistant") => assistant_record(&record, out),
            _ => {}
        }
    }
}

/// A message to the subagent, or the answers to its calls.
fn user_record(content: &Value, out: &mut TranscriptBuilder) {
    let blocks = match content {
        Value::String(text) => return say(text, out),
        Value::Array(blocks) => blocks,
        _ => return,
    };
    let mut said = Vec::new();
    for block in blocks {
        match block["type"].as_str() {
            Some("tool_result") => {
                if let Some(id) = block["tool_use_id"].as_str() {
                    out.tool_answer(CallAnswered {
                        id,
                        output: blocks_text(&block["content"]),
                        failed: block["is_error"] == true,
                    });
                }
            }
            Some("text") => said.extend(block["text"].as_str()),
            Some("image") => said.push("[image]"),
            _ => {}
        }
    }
    say(&said.join("\n\n"), out);
}

fn say(text: &str, out: &mut TranscriptBuilder) {
    if !text.trim().is_empty() {
        out.user_text(text);
    }
}

/// One content block (or several) of a model response.
fn assistant_record(record: &Value, out: &mut TranscriptBuilder) {
    let message = &record["message"];
    let key = response_key(record);
    for block in message["content"].as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("text") => {
                let text = block["text"].as_str().unwrap_or_default();
                if !text.trim().is_empty() {
                    out.assistant_text(key, text);
                }
            }
            Some("tool_use") => {
                let (Some(id), Some(name)) = (block["id"].as_str(), block["name"].as_str()) else {
                    continue;
                };
                out.tool_call(
                    key,
                    CallMade {
                        id,
                        name,
                        input: block["input"].clone(),
                    },
                );
            }
            _ => {}
        }
    }
}

/// What the records of one model response share: the request that produced it, else the
/// message's id, else the record's own.
fn response_key(record: &Value) -> &str {
    [
        &record["requestRef"],
        &record["message"]["id"],
        &record["uuid"],
    ]
    .into_iter()
    .find_map(Value::as_str)
    .unwrap_or_default()
}
