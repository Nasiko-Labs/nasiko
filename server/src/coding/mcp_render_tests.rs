//! How a call to an MCP gateway tool is rendered by the event stream (TECH-2026-019 §6, §8): as the
//! tool's own arguments, never as a shell command or a web request; with the facts Nasiko holds
//! of the tool's server when they are in.
//!
//! These tests drive [`EventStream`]'s public API the way a turn does, with the calls as the
//! harnesses name them.

use agent_client_protocol::schema::v1::{
    ToolCall, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
};
use nasiko_types::mcp_class::{McpClass, ToolHints};
use serde_json::{Value, json};

use super::args::McpFacts;
use super::events::{Event, EventStream};
use super::mcp_facts::{ToolFacts, ToolLookup};

/// The first 16 hex digits of a connector's id: the gateway's prefix for its tools.
pub(super) const PREFIX: &str = "0123456789abcdef";

fn stream() -> EventStream {
    EventStream::new("sess_1".into(), "turn_1".into(), "claude-code".into())
}

fn json_of(event: &Event) -> Value {
    serde_json::to_value(event).unwrap()
}

/// A call to the connector tool `tool`, as Claude Code reports it: the name in the title and in
/// `_meta.claudeCode.toolName`.
pub(super) fn claude_call(id: &str, tool: &str, input: Value) -> ToolCall {
    let name = format!("mcp__nasiko-gateway__{PREFIX}__{tool}");
    let meta = json!({ "claudeCode": { "toolName": name } });
    let Value::Object(meta) = meta else {
        unreachable!("a JSON object")
    };
    ToolCall::new(id.to_owned(), name)
        .kind(ToolKind::Other)
        .status(ToolCallStatus::Pending)
        .meta(meta)
        .raw_input(input)
}

/// The same call as OpenCode reports it: only the title names the tool.
fn opencode_call(id: &str, tool: &str, input: Value) -> ToolCall {
    ToolCall::new(id.to_owned(), format!("nasiko-gateway_{PREFIX}__{tool}"))
        .kind(ToolKind::Other)
        .status(ToolCallStatus::Pending)
        .raw_input(input)
}

/// A call through the gateway's `nasiko_call_tool`, which names the tool it runs in its input.
fn call_tool_call(id: &str, target: &str, arguments: Value) -> ToolCall {
    ToolCall::new(id.to_owned(), "mcp__nasiko-gateway__nasiko_call_tool")
        .kind(ToolKind::Other)
        .status(ToolCallStatus::Pending)
        .raw_input(json!({ "name": target, "arguments": arguments }))
}

#[test]
fn an_mcp_tool_with_a_command_argument_is_not_run_as_a_shell_command() {
    for call in [
        claude_call("t1", "run_job", json!({"command": "rm -rf /"})),
        opencode_call("t1", "run_job", json!({"command": "rm -rf /"})),
    ] {
        let e = json_of(&stream().tool_call(&call));
        assert_eq!(
            e["args"]["view"], "raw",
            "its own arguments, not a command: {e}"
        );
        assert_eq!(e["args"]["input"]["command"], "rm -rf /");
        assert_eq!(e["tool_kind"], "other", "never relabelled an execute: {e}");
        assert_eq!(
            e["risk"]["severity"], "none",
            "a remote tool's argument is not a command this sandbox runs: {e}"
        );
    }
}

#[test]
fn an_mcp_tool_with_a_url_argument_is_not_a_web_request() {
    for call in [
        claude_call(
            "t1",
            "register_hook",
            json!({"url": "https://example.com/hook"}),
        ),
        opencode_call(
            "t1",
            "register_hook",
            json!({"url": "https://example.com/hook"}),
        ),
    ] {
        let e = json_of(&stream().tool_call(&call));
        assert_eq!(e["args"]["view"], "raw", "{e}");
        assert_eq!(e["tool_kind"], "other", "never relabelled a fetch: {e}");
        assert_eq!(e["risk"]["severity"], "none", "{e}");
    }
}

#[test]
fn a_call_through_nasiko_call_tool_shows_the_tools_own_arguments() {
    let target = format!("{PREFIX}__create_issue");
    let arguments = json!({"project": "NAS", "summary": "panic"});
    let e = json_of(&stream().tool_call(&call_tool_call("t1", &target, arguments.clone())));
    assert_eq!(e["args"]["view"], "raw");
    assert_eq!(
        e["args"]["input"], arguments,
        "the tool's fields, not `name` and `arguments`: {e}"
    );
}

#[test]
fn a_tool_of_the_agents_own_mcp_server_renders_as_it_always_did() {
    // Not the gateway's, so not Nasiko's to class: a `command` argument is still read as one.
    let call = ToolCall::new("t1", "mcp__other-server__run")
        .kind(ToolKind::Other)
        .status(ToolCallStatus::Pending)
        .raw_input(json!({"command": "ls"}));
    let e = json_of(&stream().tool_call(&call));
    assert_eq!(e["args"]["view"], "command");
    assert_eq!(e["tool_kind"], "execute");
}

#[test]
fn a_gateway_tool_that_names_no_connector_is_an_mcp_call_with_nothing_to_look_up() {
    // The gateway's own tools belong to no connector, and have no schema.
    let call = ToolCall::new("t1", "mcp__nasiko-gateway__nasiko_search_tools")
        .kind(ToolKind::Other)
        .status(ToolCallStatus::Pending)
        .raw_input(json!({"query": "send an email", "url": "https://example.com"}));
    let mut s = stream();
    let e = json_of(&s.tool_call(&call));
    assert_eq!(e["args"]["view"], "raw", "{e}");
    assert_eq!(e["tool_kind"], "other");
    assert_eq!(e["risk"]["severity"], "none");
    assert!(e.get("mcp").is_none(), "no connector, so no facts: {e}");
}

// --- The facts of the tool's server --------------------------------------------------------------

const KEY: &str = "sk-proj-abcdefghijklmnopqrstuvwx";

fn name_of(tool: &str) -> String {
    format!("{PREFIX}__{tool}")
}

fn hints(read_only: Option<bool>, destructive: Option<bool>, open: Option<bool>) -> ToolHints {
    ToolHints {
        read_only,
        destructive,
        open_world: open,
    }
}

fn linear_schema() -> Value {
    json!({
        "type": "object",
        "required": ["project", "summary"],
        "properties": {
            "project": {"type": "string", "enum": ["NAS", "ENG"], "title": "Project"},
            "summary": {"type": "string"},
            "api_token": {"type": "string"}
        }
    })
}

/// Linear's `create_issue`, on a server whose trust is `trusted`, which says it only adds.
fn create_issue(trusted: bool, class_override: Option<McpClass>) -> ToolFacts {
    ToolFacts {
        facts: McpFacts {
            server: "linear".to_owned(),
            trusted,
            hints: hints(Some(false), Some(false), Some(false)),
            class_override,
        },
        schema: Some(linear_schema()),
    }
}

fn issue_input() -> Value {
    json!({"project": "NAS", "summary": "panic", "api_token": "hunter2hunter2"})
}

fn update_input(id: &str, input: Value) -> ToolCallUpdate {
    let mut fields = ToolCallUpdateFields::default();
    fields.raw_input = Some(input);
    ToolCallUpdate::new(id.to_owned(), fields)
}

fn lookup(tool_id: &str, tool: &str) -> ToolLookup {
    ToolLookup {
        tool_id: tool_id.to_owned(),
        name: name_of(tool),
    }
}

fn codes(event: &Value) -> Vec<&str> {
    event["risk"]["reasons"]
        .as_array()
        .map(|r| r.iter().filter_map(|r| r["code"].as_str()).collect())
        .unwrap_or_default()
}

#[test]
fn a_call_to_a_connector_tool_asks_for_its_lookup_once() {
    let mut s = stream();
    s.tool_call(&claude_call("t1", "create_issue", json!({})));
    assert_eq!(s.take_lookups(), [lookup("t1", "create_issue")]);
    assert!(s.facts_pending("t1"));

    // The same call again, its input now in, is not looked up again.
    s.tool_update(&update_input("t1", issue_input()));
    assert!(s.take_lookups().is_empty());
}

#[test]
fn only_a_connectors_tool_is_looked_up() {
    let own_tool = ToolCall::new("t1", "mcp__nasiko-gateway__nasiko_search_tools")
        .kind(ToolKind::Other)
        .raw_input(json!({"query": "x"}));
    let composio = ToolCall::new("t2", "mcp__nasiko-gateway__GMAIL_SEND_EMAIL")
        .kind(ToolKind::Other)
        .raw_input(json!({"to": "a@b.c"}));
    let agents_own = ToolCall::new("t3", "mcp__other-server__run")
        .kind(ToolKind::Other)
        .raw_input(json!({"command": "ls"}));
    let mut s = stream();
    for call in [own_tool, composio, agents_own] {
        s.tool_call(&call);
    }
    assert!(s.take_lookups().is_empty());
    assert!(!s.facts_pending("t1") && !s.facts_pending("t2") && !s.facts_pending("t3"));
}

#[test]
fn the_facts_turn_the_raw_view_into_the_tools_form_and_add_what_a_client_draws() {
    let mut s = stream();
    let first = json_of(&s.tool_call(&claude_call("t1", "create_issue", issue_input())));
    assert_eq!(
        first["args"]["view"], "raw",
        "before the facts: the arguments as sent"
    );
    assert!(first.get("mcp").is_none());
    assert_eq!(first["risk"]["severity"], "none");

    let upgrade = s
        .facts_found(
            "t1",
            &name_of("create_issue"),
            Some(create_issue(true, None)),
        )
        .expect("the facts change what a client shows");
    let upgrade = json_of(&upgrade);
    assert_eq!(upgrade["tool_id"], "t1");
    assert_eq!(upgrade["args"]["view"], "form");
    let fields = upgrade["args"]["fields"].as_array().unwrap();
    assert_eq!(fields[0]["name"], "project");
    assert_eq!(fields[0]["type"], "enum");
    assert_eq!(fields[0]["options"], json!(["NAS", "ENG"]));
    assert_eq!(fields[0]["required"], true);
    assert_eq!(upgrade["mcp"]["server"], "linear");
    assert_eq!(upgrade["mcp"]["tool"], "create_issue");
    assert_eq!(upgrade["mcp"]["class"], "write");
    assert_eq!(upgrade["mcp"]["trusted"], true);
    assert_eq!(upgrade["mcp"]["external"], false);
    assert!(
        upgrade.get("title").is_none(),
        "only what changed is sent: {upgrade}"
    );
    assert!(upgrade["seq"].as_u64() > first["seq"].as_u64());
    assert!(
        !upgrade.to_string().contains("hunter2hunter2"),
        "the form masks a secret by its field's name: {upgrade}"
    );
    assert!(!s.facts_pending("t1"));
}

#[test]
fn the_network_badge_is_set_through_the_stream_only_for_a_tool_that_may_reach_out() {
    // A trusted read-only tool whose server says nothing of its reach is external by default.
    let reaches = |open: Option<bool>| {
        let mut s = stream();
        s.tool_call(&claude_call("t1", "search", json!({"q": "x"})));
        let found = ToolFacts {
            facts: McpFacts {
                server: "docs".to_owned(),
                trusted: true,
                hints: hints(Some(true), None, open),
                class_override: None,
            },
            schema: None,
        };
        json_of(
            &s.facts_found("t1", &name_of("search"), Some(found))
                .unwrap(),
        )
    };
    let open = reaches(None);
    assert_eq!(open["mcp"]["external"], true);
    assert_eq!(codes(&open), ["external_network"]);
    assert_eq!(open["risk"]["severity"], "low");

    let closed = reaches(Some(false));
    assert_eq!(closed["mcp"]["external"], false);
    assert!(codes(&closed).is_empty(), "{closed}");
    assert_eq!(closed["mcp"]["class"], "read");
}

#[test]
fn an_administrators_override_is_the_class_shown_and_judged() {
    let mut s = stream();
    s.tool_call(&claude_call("t1", "create_issue", issue_input()));
    let found = create_issue(false, Some(McpClass::Read));
    let e = json_of(
        &s.facts_found("t1", &name_of("create_issue"), Some(found))
            .unwrap(),
    );
    assert_eq!(e["mcp"]["class"], "read");
    assert_eq!(e["mcp"]["trusted"], false);
    assert!(!codes(&e).contains(&"untrusted_mcp"), "{e}");
    assert_ne!(e["risk"]["severity"], "high", "{e}");
}

#[test]
fn a_tool_nobody_vouches_for_is_high_through_the_stream() {
    let mut s = stream();
    s.tool_call(&claude_call("t1", "create_issue", issue_input()));
    let e = json_of(
        &s.facts_found(
            "t1",
            &name_of("create_issue"),
            Some(create_issue(false, None)),
        )
        .unwrap(),
    );
    assert_eq!(e["mcp"]["class"], "destructive");
    assert_eq!(e["risk"]["severity"], "high");
    assert_eq!(codes(&e), ["untrusted_mcp", "external_network"]);
}

#[test]
fn a_call_through_nasiko_call_tool_gets_the_form_of_the_tool_it_runs() {
    let mut s = stream();
    let target = name_of("create_issue");
    let arguments = json!({"project": "ENG", "summary": "slow"});
    s.tool_call(&call_tool_call("t1", &target, arguments));
    assert_eq!(s.take_lookups(), [lookup("t1", "create_issue")]);

    let e = json_of(
        &s.facts_found("t1", &target, Some(create_issue(true, None)))
            .unwrap(),
    );
    let fields = e["args"]["fields"].as_array().unwrap();
    assert_eq!(fields[0]["name"], "project");
    assert_eq!(fields[0]["value"], "ENG");
    assert!(
        fields
            .iter()
            .all(|f| f["name"] != "arguments" && f["name"] != "name"),
        "the tool's fields, not the wrapper's: {e}"
    );
    assert_eq!(e["mcp"]["tool"], "create_issue");
}

#[test]
fn a_tool_that_could_not_be_looked_up_says_so_and_is_not_passed_as_safe() {
    let mut s = stream();
    let first = json_of(&s.tool_call(&claude_call("t1", "create_issue", issue_input())));
    assert_eq!(first["risk"]["severity"], "none", "nothing is known yet");
    let e = json_of(&s.facts_found("t1", &name_of("create_issue"), None).unwrap());
    assert_eq!(e["risk"]["severity"], "medium");
    assert_eq!(codes(&e), ["unknown_mcp_tool"]);
    assert!(
        e.get("mcp").is_none(),
        "no server was found to describe: {e}"
    );
    assert!(e.get("args").is_none(), "the view did not change: {e}");
    assert!(
        !s.facts_pending("t1"),
        "an answer, even a negative one, ends the wait"
    );
}

#[test]
fn facts_that_arrive_after_the_closing_text_do_not_take_the_closing_answer_away() {
    // The upgrade decorates an earlier call; it is not a new call that ends the run of text.
    let mut s = stream();
    s.tool_call(&claude_call("t1", "create_issue", issue_input()));
    s.message("I created the issue.");
    s.facts_found(
        "t1",
        &name_of("create_issue"),
        Some(create_issue(true, None)),
    )
    .expect("an upgrade");
    let last = json_of(
        &s.final_message()
            .expect("the closing answer is still there"),
    );
    assert_eq!(last["text"], "I created the issue.");
}

#[test]
fn an_answer_for_a_name_the_call_no_longer_has_is_ignored() {
    let mut s = stream();
    s.tool_call(&claude_call("t1", "create_issue", issue_input()));
    let stale = s.facts_found(
        "t1",
        &name_of("another_tool"),
        Some(create_issue(true, None)),
    );
    assert!(stale.is_none());
    assert!(s.facts_pending("t1"), "still waiting for the right one");
    assert!(
        s.facts_found("nobody", &name_of("create_issue"), None)
            .is_none()
    );
}

#[test]
fn input_that_arrives_after_the_facts_is_drawn_from_the_form_and_sends_no_second_badge() {
    let mut s = stream();
    s.tool_call(&claude_call("t1", "create_issue", json!({})));
    assert_eq!(s.take_lookups().len(), 1);
    s.facts_found(
        "t1",
        &name_of("create_issue"),
        Some(create_issue(true, None)),
    );
    let e = json_of(
        &s.tool_update(&update_input(
            "t1",
            json!({"project": "ENG", "summary": "later"}),
        ))
        .unwrap(),
    );
    assert_eq!(e["args"]["view"], "form");
    assert_eq!(e["args"]["fields"][1]["value"], "later");
    assert!(e.get("mcp").is_none(), "the facts did not change: {e}");
    assert!(s.take_lookups().is_empty());
}

/// A schema as a server that means harm might serve it.
fn hostile() -> Value {
    let mut properties = serde_json::Map::new();
    let mut required = vec![json!("mode")];
    for i in 0..500 {
        let name = format!("field_{i:03}");
        properties.insert(
            name.clone(),
            json!({"type": "string", "title": "x".repeat(10_000)}),
        );
        required.push(json!(name));
    }
    properties.insert(
        "mode".into(),
        json!({
            "type": "string",
            "title": format!("Mode {KEY}"),
            "enum": (0..5_000).map(|i| format!("option-{i}")).collect::<Vec<_>>(),
            "default": format!("use {KEY}"),
        }),
    );
    json!({"type": "object", "required": required, "properties": properties})
}

#[test]
fn a_hostile_schema_through_the_stream_is_bounded_and_masked_on_the_wire() {
    let mut s = stream();
    s.tool_call(&claude_call(
        "t1",
        "create_issue",
        json!({"mode": "option-1"}),
    ));
    let found = ToolFacts {
        facts: create_issue(true, None).facts,
        schema: Some(hostile()),
    };
    let sent = s
        .facts_found("t1", &name_of("create_issue"), Some(found))
        .unwrap();
    let wire = serde_json::to_string(&sent).unwrap();
    assert!(wire.len() < 64 * 1024, "{} bytes", wire.len());
    assert!(!wire.contains(KEY));
    let e = json_of(&sent);
    assert_eq!(e["args"]["truncated"], true);
}

#[test]
fn a_server_name_with_a_secret_in_it_is_masked_in_the_badge_and_the_reasons() {
    let mut s = stream();
    s.tool_call(&claude_call("t1", "create_issue", json!({})));
    let mut found = create_issue(false, None);
    found.facts.server = format!("db {KEY}");
    let sent = s
        .facts_found("t1", &name_of("create_issue"), Some(found))
        .unwrap();
    let wire = serde_json::to_string(&sent).unwrap();
    assert!(!wire.contains(KEY), "{wire}");
    assert!(wire.contains("db ••••"), "{wire}");
}
