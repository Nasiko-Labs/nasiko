//! End-to-end: mock OpenAI-compatible LLM, real tools, ACP (duplex) and A2A (axum router).

use std::time::Duration;

use mockito::{Matcher, Server, ServerGuard};
use nasiko_harness::config::HarnessConfig;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

async fn mock_llm() -> ServerGuard {
    let mut s = Server::new_async().await;
    let args = serde_json::json!({"path":"hello.txt","content":"hi there\n"}).to_string();
    let chunk1 = serde_json::json!({"id":"c1","object":"chat.completion.chunk","created":0,"model":"m",
        "choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function",
        "function":{"name":"write_file","arguments":args}}]},"finish_reason":null}]});
    let chunk2 = serde_json::json!({"id":"c1","object":"chat.completion.chunk","created":0,"model":"m",
        "choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]});
    let sse = format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n");
    let fin = serde_json::json!({"id":"c2","object":"chat.completion","created":0,"model":"m",
        "choices":[{"index":0,"message":{"role":"assistant","content":"Wrote hello.txt"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}});
    // First streamed call returns the tool call; later calls (streamed or not) return final text.
    s.mock("POST", Matcher::Regex("chat/completions".into()))
        .match_body(Matcher::PartialJson(serde_json::json!({"stream":true})))
        .with_header("content-type", "text/event-stream")
        .with_body(sse)
        .expect_at_most(1)
        .create_async()
        .await;
    let fin_chunk = serde_json::json!({"id":"c2","object":"chat.completion.chunk","created":0,"model":"m",
        "choices":[{"index":0,"delta":{"role":"assistant","content":"Wrote hello.txt"},"finish_reason":"stop"}]});
    s.mock("POST", Matcher::Regex("chat/completions".into()))
        .match_body(Matcher::PartialJson(serde_json::json!({"stream":true})))
        .with_header("content-type", "text/event-stream")
        .with_body(format!("data: {fin_chunk}\n\ndata: [DONE]\n\n"))
        .create_async()
        .await;
    s.mock("POST", Matcher::Regex("chat/completions".into()))
        .with_header("content-type", "application/json")
        .with_body(fin.to_string())
        .create_async()
        .await;
    s
}

fn cfg(url: &str) -> HarnessConfig {
    HarnessConfig {
        model: "m".into(),
        base_url: Some(format!("{url}/v1")),
        api_key: Some("test-key".into()),
        workspace: None,
        read_only: false,
        agents: vec![],
        max_turns: 5,
    }
}

#[tokio::test]
async fn acp_prompt_writes_file() {
    let llm = mock_llm().await;
    let dir = tempfile::tempdir().unwrap();
    let (mut peer_w, sdk_r) = tokio::io::duplex(1 << 16);
    let (sdk_w, peer_r) = tokio::io::duplex(1 << 16);
    let transport = agent_client_protocol::ByteStreams::new(sdk_w.compat_write(), sdk_r.compat());
    let c = cfg(&llm.url());
    tokio::spawn(async move { nasiko_harness::acp::serve(c, transport).await });
    let mut lines = BufReader::new(peer_r).lines();

    let send = |v: serde_json::Value| format!("{v}\n");
    peer_w.write_all(send(serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}})).as_bytes()).await.unwrap();
    let r: serde_json::Value =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(r["id"], 1, "{r}");
    peer_w.write_all(send(serde_json::json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":[]}})).as_bytes()).await.unwrap();
    let r: serde_json::Value =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    let sid = r["result"]["sessionId"].as_str().expect("sid").to_string();
    peer_w.write_all(send(serde_json::json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"write hello.txt"}]}})).as_bytes()).await.unwrap();

    let mut updates = Vec::new();
    let stop = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let v: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            if v["id"] == 3 {
                return v;
            }
            updates.push(
                v["params"]["update"]["sessionUpdate"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            );
        }
    })
    .await
    .expect("prompt timed out");
    assert_eq!(stop["result"]["stopReason"], "end_turn", "{stop}");
    assert!(updates.iter().any(|u| u == "tool_call"), "{updates:?}");
    assert!(
        updates.iter().any(|u| u == "tool_call_update"),
        "{updates:?}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("hello.txt")).unwrap(),
        "hi there\n"
    );
}

#[tokio::test]
async fn a2a_send_message_writes_file() {
    use tower::ServiceExt;
    let llm = mock_llm().await;
    let dir = tempfile::tempdir().unwrap();
    let app = nasiko_harness::a2a::router(nasiko_harness::a2a::AppState {
        cfg: cfg(&llm.url()),
        root: dir.path().to_path_buf(),
        name: "h".into(),
        url: "http://x/".into(),
    });
    let body = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"SendMessage","params":{"message":{
        "messageId":"m1","role":"ROLE_USER","parts":[{"text":"write hello.txt"}]}}});
    let req = axum::http::Request::post("/")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let resp = tokio::time::timeout(Duration::from_secs(30), app.oneshot(req))
        .await
        .unwrap()
        .unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let s = v.to_string();
    assert!(v["result"]["task"].is_object(), "{s}");
    assert!(s.contains("Wrote hello.txt"), "{s}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("hello.txt")).unwrap(),
        "hi there\n"
    );
}

#[tokio::test]
async fn a2a_stream_ends_terminal_and_task_is_gettable() {
    use tower::ServiceExt;
    let llm = mock_llm().await;
    let dir = tempfile::tempdir().unwrap();
    let app = nasiko_harness::a2a::router(nasiko_harness::a2a::AppState {
        cfg: cfg(&llm.url()),
        root: dir.path().to_path_buf(),
        name: "h".into(),
        url: "http://x/".into(),
    });
    let post = |b: serde_json::Value| {
        axum::http::Request::post("/")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(b.to_string()))
            .unwrap()
    };
    let body = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"SendStreamingMessage","params":{"message":{
        "messageId":"m1","role":"ROLE_USER","contextId":"ctx1","parts":[{"text":"write hello.txt"}]}}});
    let resp = tokio::time::timeout(Duration::from_secs(30), app.clone().oneshot(post(body)))
        .await
        .unwrap()
        .unwrap();
    let bytes = tokio::time::timeout(
        Duration::from_secs(30),
        axum::body::to_bytes(resp.into_body(), 1 << 22),
    )
    .await
    .unwrap()
    .unwrap();
    let frames: Vec<serde_json::Value> = String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|d| serde_json::from_str(d.trim()).unwrap())
        .collect();
    assert!(frames.len() >= 2, "{frames:?}");
    let last = frames.last().unwrap().to_string();
    assert!(
        last.contains("COMPLETED") || last.contains("completed"),
        "{last}"
    );
    let tid = frames[0]["result"]["statusUpdate"]["taskId"]
        .as_str()
        .expect("task id")
        .to_string();

    let got = serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tasks/get","params":{"id":tid}});
    let resp = app.clone().oneshot(post(got)).await.unwrap();
    let v: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(v["result"]["task"].is_object(), "{v}");

    let cancel =
        serde_json::json!({"jsonrpc":"2.0","id":3,"method":"CancelTask","params":{"id":tid}});
    let resp = app.clone().oneshot(post(cancel)).await.unwrap();
    let v: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(v["error"]["code"], -32002, "{v}");

    let missing =
        serde_json::json!({"jsonrpc":"2.0","id":4,"method":"GetTask","params":{"id":"nope"}});
    let resp = app.oneshot(post(missing)).await.unwrap();
    let v: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(v["error"]["code"], -32001, "{v}");
}
