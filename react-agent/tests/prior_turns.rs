//! The chat's earlier turns reach the orchestrator's model as their own messages, ahead of the
//! current request, on every model call of the loop (NAS-1855).
use nasiko_react_agent::{
    A2aClient, AgentInfo, DelegationPolicy, Orchestrator, OrchestratorConfig, OrchestratorEvent,
    PriorTurn, RegistrySource,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Debug)]
struct Buffered;
impl DelegationPolicy for Buffered {
    fn buffer_every_turn(&self) -> bool {
        true
    }
}

fn prior() -> Vec<PriorTurn> {
    vec![
        PriorTurn::User("What's the weather in Paris?".into()),
        PriorTurn::Assistant("Sunny, 20°C.".into()),
    ]
}

fn orchestrator(llm: &str, agent: &str, policy: Option<Arc<dyn DelegationPolicy>>) -> Orchestrator {
    Orchestrator::new(
        OrchestratorConfig {
            api_key: Some("test-only".into()),
            base_url: Some(llm.into()),
            model: "model-test".into(),
            policy,
            ..Default::default()
        },
        RegistrySource::Static(vec![AgentInfo {
            id: "agent".into(),
            name: "helper".into(),
            description: "test".into(),
            endpoint: agent.into(),
            auth_header: None,
            skills: vec![],
        }]),
    )
    .with_a2a_client(A2aClient::new())
    .with_prior_turns(prior())
}

/// Every request body a mock has received, in order.
type Seen = Arc<Mutex<Vec<Value>>>;

/// Each request body the mock received, answered in turn from `replies`.
fn recording(replies: Vec<String>) -> (Seen, impl Fn(&mockito::Request) -> Vec<u8>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    let reply = move |request: &mockito::Request| {
        let body: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
        let mut seen = record.lock().unwrap();
        seen.push(body);
        replies[(seen.len() - 1).min(replies.len() - 1)]
            .clone()
            .into_bytes()
    };
    (seen, reply)
}

/// `(role, text)` for each message after the system prompt.
fn conversation(body: &Value) -> Vec<(String, String)> {
    let messages = body["messages"].as_array().expect("a chat request");
    assert_eq!(messages[0]["role"], "system", "{body}");
    messages[1..]
        .iter()
        .map(|m| {
            let text = match &m["content"] {
                Value::String(s) => s.clone(),
                Value::Array(parts) => parts
                    .iter()
                    .filter_map(|p| p["text"].as_str())
                    .collect::<Vec<_>>()
                    .join(""),
                other => panic!("unexpected content {other}"),
            };
            (m["role"].as_str().unwrap().to_string(), text)
        })
        .collect()
}

fn assert_prior_then_current(body: &Value) -> String {
    let conversation = conversation(body);
    assert_eq!(conversation.len(), 3, "{conversation:?}");
    assert_eq!(
        conversation[..2],
        [
            ("user".into(), "What's the weather in Paris?".into()),
            ("assistant".into(), "Sunny, 20°C.".into()),
        ]
    );
    let (role, current) = conversation[2].clone();
    assert_eq!(role, "user");
    assert!(!current.contains("Paris"), "{current}");
    current
}

fn answer() -> String {
    json!({"id":"c","model":"model-test","choices":[{"index":0,"message":{"role":"assistant","content":"Cloudy."}}]}).to_string()
}

#[tokio::test]
async fn a_streamed_and_a_buffered_turn_send_the_prior_turns_as_their_own_messages() {
    for streaming in [true, false] {
        let mut llm = mockito::Server::new_async().await;
        let reply = if streaming {
            format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({"id":"c","model":"model-test","choices":[{"index":0,"delta":{"content":"Cloudy."},"finish_reason":"stop"}]})
            )
        } else {
            answer()
        };
        let (seen, respond) = recording(vec![reply]);
        let mock = llm
            .mock("POST", "/chat/completions")
            .with_header(
                "content-type",
                if streaming {
                    "text/event-stream"
                } else {
                    "application/json"
                },
            )
            .with_body_from_request(respond)
            .expect(1)
            .create_async()
            .await;

        let policy = (!streaming).then(|| Arc::new(Buffered) as Arc<dyn DelegationPolicy>);
        let mut orchestrator = orchestrator(&llm.url(), "http://unused.invalid", policy);
        orchestrator.init().await.unwrap();
        let mut events = orchestrator.run_stream("And in Berlin?", vec![]);
        let mut done = false;
        while let Some(event) = events.recv().await {
            match event {
                OrchestratorEvent::Done { .. } => done = true,
                OrchestratorEvent::Error { message } => panic!("{message}"),
                _ => {}
            }
        }
        assert!(done, "streaming={streaming}");
        mock.assert_async().await;

        let seen = seen.lock().unwrap();
        let current = assert_prior_then_current(&seen[0]);
        assert!(current.starts_with("And in Berlin?"), "{current}");
    }
}

/// The step after an agent call restates the request under `Current request:`. That text is now
/// the current request alone, so the step no longer carries the earlier question either.
#[tokio::test]
async fn the_step_after_an_agent_call_sends_them_too() {
    let mut llm = mockito::Server::new_async().await;
    let tool_call = json!({
        "id": "c", "model": "model-test",
        "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
            "role": "assistant",
            "tool_calls": [{"id": "call_1", "type": "function", "function": {
                "name": "call_agent_helper",
                "arguments": "{\"message\":\"What's the weather in Berlin?\"}"
            }}]
        }}]
    })
    .to_string();
    let (seen, respond) = recording(vec![tool_call, answer()]);
    let llm_mock = llm
        .mock("POST", "/chat/completions")
        .with_header("content-type", "application/json")
        .with_body_from_request(respond)
        .expect(2)
        .create_async()
        .await;

    let mut agent = mockito::Server::new_async().await;
    let agent_mock = agent
        .mock("POST", "/")
        .with_body(
            json!({"jsonrpc": "2.0", "id": "1",
                "result": {"kind": "message", "parts": [{"kind": "text", "text": "Cloudy."}]}})
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    let mut orchestrator = orchestrator(&llm.url(), &agent.url(), None);
    orchestrator.init().await.unwrap();
    let result = orchestrator.run("And in Berlin?").await.unwrap();
    assert_eq!(result.response, "Cloudy.");
    llm_mock.assert_async().await;
    agent_mock.assert_async().await;

    let seen = seen.lock().unwrap();
    assert_eq!(assert_prior_then_current(&seen[0]), "And in Berlin?");
    let step = assert_prior_then_current(&seen[1]);
    assert!(step.contains("Current request: And in Berlin?"), "{step}");
}

/// Caps an undelegated turn at exactly the length it is given, so the request shows what the loop
/// passed in.
#[derive(Debug)]
struct Capped {
    buffer: bool,
}
impl DelegationPolicy for Capped {
    fn buffer_every_turn(&self) -> bool {
        self.buffer
    }
    fn undelegated_max_tokens(&self, user_query_chars: usize) -> Option<u64> {
        Some(user_query_chars as u64)
    }
}

const PRIOR_CHARS: usize = 28 + 12; // "What's the weather in Paris?" + "Sunny, 20°C."

fn streamed_answer() -> String {
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"id":"c","model":"model-test","choices":[{"index":0,"delta":{"content":"Cloudy."},"finish_reason":"stop"}]})
    )
}

/// Runs one turn of "And in Berlin?" against a mock that reports no usage, and returns the request
/// body it sent and the usage the loop reported.
async fn one_turn(
    mode: &str,
    policy: Option<Arc<dyn DelegationPolicy>>,
    history: Vec<PriorTurn>,
) -> (Value, Vec<nasiko_react_agent::CallUsage>) {
    let mut llm = mockito::Server::new_async().await;
    let streaming = mode == "streamed";
    let (seen, respond) = recording(vec![if streaming {
        streamed_answer()
    } else {
        answer()
    }]);
    let mock = llm
        .mock("POST", "/chat/completions")
        .with_header(
            "content-type",
            if streaming {
                "text/event-stream"
            } else {
                "application/json"
            },
        )
        .with_body_from_request(respond)
        .expect(1)
        .create_async()
        .await;

    let mut orchestrator =
        orchestrator(&llm.url(), "http://unused.invalid", policy).with_prior_turns(history);
    orchestrator.init().await.unwrap();
    let mut usages = Vec::new();
    if mode == "run" {
        orchestrator.run("And in Berlin?").await.unwrap();
    } else {
        let mut events = orchestrator.run_stream("And in Berlin?", vec![]);
        while let Some(event) = events.recv().await {
            match event {
                OrchestratorEvent::Usage { usage } => usages.push(usage),
                OrchestratorEvent::Error { message } => panic!("{message}"),
                _ => {}
            }
        }
    }
    mock.assert_async().await;
    let body = seen.lock().unwrap()[0].clone();
    (body, usages)
}

/// The undelegated cap is sized against the earlier turns as well as the current request, since
/// that turn may relay either into an agent call ("translate your answer above").
#[tokio::test]
async fn the_undelegated_cap_counts_the_prior_turns() {
    for mode in ["streamed", "buffered", "run"] {
        let policy = Arc::new(Capped {
            buffer: mode != "streamed",
        }) as Arc<dyn DelegationPolicy>;
        let (body, _) = one_turn(mode, Some(policy), prior()).await;
        let cap = body
            .get("max_completion_tokens")
            .or_else(|| body.get("max_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or_else(|| panic!("{mode}: no cap in {body}"));
        assert_eq!(
            cap as usize,
            "And in Berlin?".chars().count() + PRIOR_CHARS,
            "{mode}"
        );
    }
}

/// With no usage from the provider, the input estimate includes the earlier turns.
#[tokio::test]
async fn the_estimated_input_counts_the_prior_turns() {
    for mode in ["streamed", "buffered"] {
        let policy = (mode == "buffered").then(|| Arc::new(Buffered) as Arc<dyn DelegationPolicy>);
        let (_, with) = one_turn(mode, policy.clone(), prior()).await;
        let (_, without) = one_turn(mode, policy, vec![]).await;
        assert_eq!((with.len(), without.len()), (1, 1), "{mode}");
        assert!(with[0].estimated && without[0].estimated, "{mode}");
        assert_eq!(
            with[0].input_tokens - without[0].input_tokens,
            (PRIOR_CHARS / 4) as u64,
            "{mode}"
        );
    }
}

/// A stored history whose roles don't alternate: a HITL continuation first, a question whose reply
/// was left out, and a last question whose reply failed (NAS-1855 review, finding 1).
fn ragged() -> Vec<PriorTurn> {
    vec![
        PriorTurn::Assistant("The archive agent replied: done".into()),
        PriorTurn::User("What's the weather in Paris?".into()),
        PriorTurn::User("And in Rome?".into()),
        PriorTurn::Assistant("Sunny in both.".into()),
        PriorTurn::User("And in Oslo?".into()),
    ]
}

/// The history `ragged()` should be sent as, with a placeholder wherever a message is missing.
/// The placeholder texts are the loop's own; these are what the replays tested.
fn ragged_sent() -> Vec<(String, String)> {
    let no_reply = "(No reply to this message is in the chat history. Don't act on it unless the user asks again.)";
    [
        ("user", "(Earlier messages in this chat are not shown.)"),
        ("assistant", "The archive agent replied: done"),
        ("user", "What's the weather in Paris?"),
        ("assistant", no_reply),
        ("user", "And in Rome?"),
        ("assistant", "Sunny in both."),
        ("user", "And in Oslo?"),
        ("assistant", no_reply),
    ]
    .into_iter()
    .map(|(role, text)| (role.to_string(), text.to_string()))
    .collect()
}

/// Checks the request is `ragged_sent()` followed by the current request alone. Returns the
/// history's length in characters.
fn assert_alternating_history(body: &Value) -> usize {
    let conversation = conversation(body);
    let (history, current) = conversation.split_at(conversation.len() - 1);
    assert_eq!(history, ragged_sent(), "{conversation:?}");
    assert_eq!(current[0].0, "user");
    assert!(current[0].1.contains("And in Berlin?"), "{current:?}");
    assert!(!current[0].1.contains("Oslo"), "{current:?}");
    history.iter().map(|(_, text)| text.chars().count()).sum()
}

/// Every path sends a history that alternates, and the output cap counts what was sent.
#[tokio::test]
async fn a_history_that_does_not_alternate_is_sent_alternating() {
    for mode in ["streamed", "buffered", "run"] {
        let policy = Arc::new(Capped {
            buffer: mode != "streamed",
        }) as Arc<dyn DelegationPolicy>;
        let (body, _) = one_turn(mode, Some(policy), ragged()).await;
        let history_chars = assert_alternating_history(&body);
        let cap = body
            .get("max_completion_tokens")
            .or_else(|| body.get("max_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or_else(|| panic!("{mode}: no cap in {body}"));
        assert_eq!(
            cap as usize,
            "And in Berlin?".chars().count() + history_chars,
            "{mode}"
        );
    }
}

#[tokio::test]
async fn the_step_after_an_agent_call_sends_it_alternating_too() {
    let mut llm = mockito::Server::new_async().await;
    let tool_call = json!({
        "id": "c", "model": "model-test",
        "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
            "role": "assistant",
            "tool_calls": [{"id": "call_1", "type": "function", "function": {
                "name": "call_agent_helper",
                "arguments": "{\"message\":\"What's the weather in Berlin?\"}"
            }}]
        }}]
    })
    .to_string();
    let (seen, respond) = recording(vec![tool_call, answer()]);
    let llm_mock = llm
        .mock("POST", "/chat/completions")
        .with_header("content-type", "application/json")
        .with_body_from_request(respond)
        .expect(2)
        .create_async()
        .await;
    let mut agent = mockito::Server::new_async().await;
    let agent_mock = agent
        .mock("POST", "/")
        .with_body(
            json!({"jsonrpc": "2.0", "id": "1",
                "result": {"kind": "message", "parts": [{"kind": "text", "text": "Cloudy."}]}})
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    let mut orchestrator = orchestrator(&llm.url(), &agent.url(), None).with_prior_turns(ragged());
    orchestrator.init().await.unwrap();
    orchestrator.run("And in Berlin?").await.unwrap();
    llm_mock.assert_async().await;
    agent_mock.assert_async().await;

    let seen = seen.lock().unwrap();
    assert_alternating_history(&seen[0]);
    assert_alternating_history(&seen[1]);
}

/// `(role, text)` for the first `n` messages after the system prompt, which may be followed by
/// tool calls and results.
fn leading(body: &Value, n: usize) -> Vec<(String, String)> {
    let messages = body["messages"].as_array().expect("a chat request");
    assert_eq!(messages[0]["role"], "system", "{body}");
    let mut only = body.clone();
    only["messages"] = Value::Array(messages[..=n].to_vec());
    conversation(&only)
}

/// With `native_history` (what the server runs), the earlier turns start the native history: the
/// first call and the step after an agent call both send them, alternating, ahead of the request.
#[tokio::test]
async fn native_history_starts_with_the_prior_turns() {
    let mut llm = mockito::Server::new_async().await;
    let tool_call = json!({
        "id": "c", "model": "model-test",
        "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
            "role": "assistant",
            "tool_calls": [{"id": "call_1", "type": "function", "function": {
                "name": "call_agent_helper",
                "arguments": "{\"message\":\"What's the weather in Berlin?\"}"
            }}]
        }}]
    })
    .to_string();
    let (seen, respond) = recording(vec![tool_call, answer()]);
    let llm_mock = llm
        .mock("POST", "/chat/completions")
        .with_header("content-type", "application/json")
        .with_body_from_request(respond)
        .expect(2)
        .create_async()
        .await;
    let mut agent = mockito::Server::new_async().await;
    let agent_mock = agent
        .mock("POST", "/")
        .with_body(
            json!({"jsonrpc": "2.0", "id": "1",
                "result": {"kind": "message", "parts": [{"kind": "text", "text": "Cloudy."}]}})
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    let mut orchestrator = Orchestrator::new(
        OrchestratorConfig {
            api_key: Some("test-only".into()),
            base_url: Some(llm.url()),
            model: "model-test".into(),
            policy: Some(Arc::new(Buffered)),
            native_history: true,
            ..Default::default()
        },
        RegistrySource::Static(vec![AgentInfo {
            id: "agent".into(),
            name: "helper".into(),
            description: "test".into(),
            endpoint: agent.url(),
            auth_header: None,
            skills: vec![],
        }]),
    )
    .with_a2a_client(A2aClient::new())
    .with_prior_turns(ragged());
    orchestrator.init().await.unwrap();
    let mut events = orchestrator.run_stream("And in Berlin?", vec![]);
    while let Some(event) = events.recv().await {
        if let OrchestratorEvent::Error { message } = event {
            panic!("{message}");
        }
    }
    llm_mock.assert_async().await;
    agent_mock.assert_async().await;

    let mut expected = ragged_sent();
    expected.push(("user".into(), "And in Berlin?".into()));
    let seen = seen.lock().unwrap();
    assert_eq!(conversation(&seen[0]), expected);
    assert_eq!(leading(&seen[1], expected.len()), expected);
    let step = seen[1]["messages"].as_array().unwrap();
    assert_eq!(step.len(), 1 + expected.len() + 2, "{:?}", seen[1]);
    assert_eq!(step[expected.len() + 1]["role"], "assistant");
    assert_eq!(step[expected.len() + 2]["role"], "tool");
}
