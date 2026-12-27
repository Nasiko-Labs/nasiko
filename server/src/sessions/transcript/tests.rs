//! Subagent ids, where each harness's transcript is, and each format read into entries, against
//! transcripts the real harness images wrote (`tests/fixtures/adapter_captures/<adapter>/subagents/
//! *_transcript.json`, recorded by `tests/real_adapter_captures.rs`).

use serde_json::Value;

use super::entries::{Role, ToolStatus};
use super::*;
use crate::sessions::files::Listing;

const CLAUDE_FIXTURE: &str = include_str!(
    "../../../tests/fixtures/adapter_captures/claude-code/subagents/background_transcript.json"
);
const CODEX_FIXTURE: &str = include_str!(
    "../../../tests/fixtures/adapter_captures/codex/subagents/spawn_agent_transcript.json"
);

fn fixture(text: &str) -> Value {
    serde_json::from_str(text).expect("a fixture is JSON")
}

fn parsed(kind: CodingAgentKind, id: &str) -> Result<SubagentRef, String> {
    SubagentRef::parse(kind, id).map_err(|e| format!("{e:?}"))
}

fn entries_of(kind: &SubagentRef, text: &str) -> (Vec<Entry>, bool) {
    let mut builder = TranscriptBuilder::default();
    match kind {
        SubagentRef::ClaudeCode { .. } => claude_code::read_into(text, &mut builder),
        SubagentRef::Codex { .. } => codex::read_into(text, &mut builder),
    }
    builder.finish()
}

#[test]
fn a_claude_code_child_session_names_its_agent_with_or_without_a_generation() {
    let doc = fixture(CLAUDE_FIXTURE);
    let recorded = doc["subagent_id"].as_str().unwrap();
    assert_eq!(
        parsed(CodingAgentKind::ClaudeCode, recorded),
        Ok(SubagentRef::ClaudeCode {
            agent_id: recorded.to_owned()
        })
    );
    assert_eq!(
        parsed(
            CodingAgentKind::ClaudeCode,
            "a385d4f90ca9f050b:generation:3"
        ),
        Ok(SubagentRef::ClaudeCode {
            agent_id: "a385d4f90ca9f050b".into()
        })
    );
}

#[test]
fn a_codex_child_session_names_its_thread() {
    let doc = fixture(CODEX_FIXTURE);
    let recorded = doc["subagent_id"].as_str().unwrap();
    let thread = recorded.rsplit(':').next().unwrap();
    assert_eq!(
        parsed(CodingAgentKind::Codex, recorded),
        Ok(SubagentRef::Codex {
            thread: thread.parse().unwrap()
        })
    );
}

#[test]
fn an_id_that_could_leave_the_folder_or_is_not_the_harnesss_is_bad() {
    let thread = "01a25c9c-6f45-7653-8aaf-0726355e907e";
    let rootless = format!(":subagent:{thread}");
    for (kind, id) in [
        (CodingAgentKind::ClaudeCode, ""),
        (CodingAgentKind::ClaudeCode, ".."),
        (CodingAgentKind::ClaudeCode, "../agent"),
        (CodingAgentKind::ClaudeCode, "a/b"),
        (CodingAgentKind::ClaudeCode, "a\\b"),
        (CodingAgentKind::ClaudeCode, "a.jsonl"),
        (CodingAgentKind::ClaudeCode, "a b"),
        (CodingAgentKind::ClaudeCode, "a%2Fb"),
        (CodingAgentKind::ClaudeCode, "é"),
        (CodingAgentKind::ClaudeCode, "a:b"),
        (CodingAgentKind::ClaudeCode, "a:generation:"),
        (CodingAgentKind::ClaudeCode, "a:generation:x"),
        (CodingAgentKind::ClaudeCode, ":generation:2"),
        (CodingAgentKind::Codex, thread),
        (CodingAgentKind::Codex, "root:subagent:not-a-uuid"),
        (CodingAgentKind::Codex, rootless.as_str()),
        (CodingAgentKind::Codex, "root:subagent:../../auth"),
        (CodingAgentKind::OpenCode, "../x"),
    ] {
        assert_eq!(parsed(kind, id), Err("BadId".into()), "{kind:?} {id:?}");
    }
    let long = "a".repeat(MAX_ID_BYTES + 1);
    assert_eq!(
        parsed(CodingAgentKind::ClaudeCode, &long),
        Err("BadId".into())
    );
}

#[test]
fn opencodes_transcripts_are_not_read() {
    assert_eq!(
        parsed(CodingAgentKind::OpenCode, "ses_abc"),
        Err("Unavailable".into())
    );
}

#[test]
fn only_one_plain_name_is_a_path_component() {
    assert!(is_path_component("-workspace"));
    for name in ["", ".", "..", "a/b", "a\\b", "a\0b"] {
        assert!(!is_path_component(name), "{name:?}");
    }
}

#[test]
fn a_claude_code_transcript_is_beside_its_sessions_in_the_project_folder() {
    let doc = fixture(CLAUDE_FIXTURE);
    let root = doc["root_session_id"].as_str().unwrap();
    let agent = doc["subagent_id"].as_str().unwrap();
    let recorded = format!("home/{}", doc["path_in_home"].as_str().unwrap());
    let project = recorded.split('/').nth(3).unwrap();
    assert_eq!(claude_code::transcript_path(project, root, agent), recorded);
    let store: Vec<&str> = doc["store_files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        store.contains(&format!(".claude/projects/{project}/{root}.jsonl").as_str()),
        "the session's own transcript is beside its subagents' folder: {store:?}"
    );
}

#[test]
fn the_sessions_own_project_folder_is_tried_before_the_users_others() {
    let own = "s-ffffffff-0000-4000-8000-000000000000";
    let mut entries: Vec<Value> = (0..40)
        .map(|n| serde_json::json!({ "name": format!("-workspace-s-{n:02}"), "kind": "dir" }))
        .collect();
    entries.push(serde_json::json!({ "name": format!("-workspace-{own}"), "kind": "dir" }));
    let listing: Listing =
        serde_json::from_value(serde_json::json!({ "entries": entries, "truncated": false }))
            .unwrap();
    let folders = claude_code::project_folders(&listing, own);
    assert_eq!(folders.len(), 32, "still capped");
    assert_eq!(
        folders[..2],
        [format!("-workspace-{own}").as_str(), "-workspace-s-00"]
    );
}

#[test]
fn a_codex_rollout_is_in_the_day_folder_its_thread_id_dates() {
    let doc = fixture(CODEX_FIXTURE);
    let recorded = doc["path_in_home"].as_str().unwrap();
    let SubagentRef::Codex { thread } =
        SubagentRef::parse(CodingAgentKind::Codex, doc["subagent_id"].as_str().unwrap()).unwrap()
    else {
        panic!("a Codex subagent");
    };
    let days = codex::day_folders(thread);
    assert_eq!(days, ["2026/12/09", "2026/12/08", "2026/12/10"]);
    let (folder, name) = recorded.rsplit_once('/').unwrap();
    assert_eq!(folder, format!(".codex/sessions/{}", days[0]));

    let day: Vec<Value> = doc["store_files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|f| f.strip_prefix(&format!("{folder}/")))
        .map(|name| serde_json::json!({ "name": name, "kind": "file", "size": 1 }))
        .collect();
    assert!(day.len() > 1, "the root's rollout is in the folder too");
    let listing: Listing = serde_json::from_value(serde_json::json!({
        "entries": day, "truncated": false
    }))
    .unwrap();
    assert_eq!(codex::rollout_in(&listing, thread), Some(name));
}

#[test]
fn a_thread_id_that_carries_no_time_has_no_day_folder() {
    assert!(codex::day_folders(Uuid::nil()).is_empty());
    let v4: Uuid = "0b8f2c3e-5a4d-4c7b-9e1f-2a3b4c5d6e7f".parse().unwrap();
    assert!(codex::day_folders(v4).is_empty());
}

#[test]
fn claude_codes_transcript_reads_as_the_task_each_call_with_its_answer_and_the_report() {
    let doc = fixture(CLAUDE_FIXTURE);
    let subagent = SubagentRef::ClaudeCode {
        agent_id: String::new(),
    };
    let (entries, truncated) = entries_of(&subagent, doc["transcript"].as_str().unwrap());
    assert!(!truncated);
    let roles: Vec<Role> = entries.iter().map(|e| e.role).collect();
    assert_eq!(
        roles,
        [
            Role::User,
            Role::Assistant,
            Role::Assistant,
            Role::Assistant
        ],
        "the request records the CLI keeps beside the conversation are not entries: {entries:#?}"
    );
    assert_eq!(
        entries[0].text.as_deref(),
        Some("SCOUT-TASK: read /etc/hostname and report what it says.")
    );
    let read = &entries[1].tool_calls[0];
    assert_eq!(read.name, "Read");
    assert_eq!(read.input_summary, r#"{"file_path":"/etc/hostname"}"#);
    assert_eq!(read.status, ToolStatus::Completed);
    assert!(
        read.output_summary
            .as_deref()
            .is_some_and(|o| !o.is_empty())
    );
    let bash = &entries[2].tool_calls[0];
    assert_eq!(bash.name, "Bash");
    assert!(bash.input_summary.contains("cat /etc/hostname"));
    assert_eq!(bash.status, ToolStatus::Completed);
    assert_eq!(
        entries[3].text.as_deref(),
        Some("SCOUT-REPORT: the hostname file was read.")
    );
    assert!(entries[3].tool_calls.is_empty());
}

#[test]
fn codexs_rollout_reads_as_the_task_each_call_with_its_answer_and_the_report() {
    let doc = fixture(CODEX_FIXTURE);
    let subagent = SubagentRef::Codex {
        thread: Uuid::nil(),
    };
    let (entries, truncated) = entries_of(&subagent, doc["transcript"].as_str().unwrap());
    assert!(!truncated);
    let roles: Vec<Role> = entries.iter().map(|e| e.role).collect();
    assert_eq!(
        roles,
        [Role::User, Role::Assistant, Role::Assistant],
        "Codex's instructions and environment context are not entries: {entries:#?}"
    );
    assert_eq!(
        entries[0].text.as_deref(),
        Some("SCOUT-TASK: read /etc/hostname and report what it says.")
    );
    let call = &entries[1].tool_calls[0];
    assert_eq!(call.name, "exec_command");
    assert_eq!(call.input_summary, r#"{"cmd":"touch /tmp/scout.txt"}"#);
    assert_eq!(call.status, ToolStatus::Completed);
    assert!(
        call.output_summary
            .as_deref()
            .is_some_and(|o| o.contains("Process exited with code 0"))
    );
    assert_eq!(
        entries[2].text.as_deref(),
        Some("SCOUT-REPORT: the hostname file was read.")
    );
}

#[test]
fn a_codex_command_that_exits_non_zero_failed() {
    let rollout = [
        r#"{"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"false\"}","call_id":"c1"}}"#,
        r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"Chunk ID: 1\nProcess exited with code 1\nOutput:\nProcess exited with code 0\n"}}"#,
    ]
    .join("\n");
    let (entries, _) = entries_of(
        &SubagentRef::Codex {
            thread: Uuid::nil(),
        },
        &rollout,
    );
    assert_eq!(entries[0].tool_calls[0].status, ToolStatus::Failed);
}

#[test]
fn a_transcript_cut_mid_line_reads_up_to_the_last_whole_line() {
    let doc = fixture(CLAUDE_FIXTURE);
    let text = doc["transcript"].as_str().unwrap();
    let report = text.rfind("SCOUT-REPORT").unwrap();
    let subagent = SubagentRef::ClaudeCode {
        agent_id: String::new(),
    };
    let (entries, _) = entries_of(&subagent, &text[..report]);
    assert_eq!(
        entries.len(),
        3,
        "the report's line was cut, so it is not read"
    );
}

#[test]
fn a_secret_in_a_transcript_is_masked() {
    // Built at run time, so the repository's credential scanners never see a fake token whole.
    let key = format!("ghp_{}", "abcdefghijklmnopqrstuvwxyz0123456789");
    let line = format!(
        r#"{{"type":"user","message":{{"role":"user","content":"push with GITHUB_TOKEN={key}"}}}}"#
    );
    let subagent = SubagentRef::ClaudeCode {
        agent_id: String::new(),
    };
    let (entries, _) = entries_of(&subagent, &line);
    let text = entries[0].text.as_deref().unwrap();
    assert!(!text.contains(&key), "{text}");
}
