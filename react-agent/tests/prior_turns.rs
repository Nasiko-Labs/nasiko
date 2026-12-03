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
