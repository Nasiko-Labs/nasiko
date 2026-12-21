mod common;

use std::sync::{Arc, Mutex};

use axum::{
    Router,
    extract::Request,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use serial_test::serial;
use sqlx::PgPool;
use uuid::Uuid;

struct FakeModel {
    requests: Arc<Mutex<Vec<Value>>>,
}

impl FakeModel {
    async fn start() -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let app = Router::new().fallback(move |req: Request| {
            let seen = seen.clone();
            async move {
                let bytes = axum::body::to_bytes(req.into_body(), usize::MAX)
                    .await
                    .unwrap_or_default();
                let body: Value = serde_json::from_slice(&bytes).unwrap_or_default();
                let stream = body["stream"] == json!(true);
                let first = {
                    let mut seen = seen.lock().unwrap();
                    seen.push(body);
                    seen.len() == 1
                };
                model_reply(first, stream)
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        unsafe {
            std::env::set_var("OPENAI_BASE_URL", &url);
            std::env::set_var("OPENAI_API_KEY", "test-key-for-router-flow");
        }
        Self { requests }
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for FakeModel {
    fn drop(&mut self) {
        unsafe {
            std::env::remove_var("OPENAI_BASE_URL");
            std::env::remove_var("OPENAI_API_KEY");
        }
    }
}

fn model_reply(first: bool, stream: bool) -> Response {
    let finish = if first { "tool_calls" } else { "stop" };
    let message = if first {
        json!({"role": "assistant", "tool_calls": [{
            "index": 0,
            "id": "call-1",
            "type": "function",
            "function": {
                "name": "cp_search_tools",
                "arguments": json!({ "query": "agents" }).to_string()
            }
        }]})
    } else {
        json!({"role": "assistant", "content": "All done."})
    };
    if stream {
        let chunk = json!({"id": "cmpl-1", "model": "test", "choices": [{
            "index": 0, "delta": message, "finish_reason": finish
        }]});
        return format!("data: {chunk}\n\ndata: [DONE]\n\n").into_response();
    }
    axum::Json(json!({
        "id": "cmpl-1", "object": "chat.completion", "created": 0, "model": "test",
        "choices": [{"index": 0, "finish_reason": finish, "message": message}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    }))
    .into_response()
}

async fn assert_answered_with_its_own_tools(model: &FakeModel, resp: reqwest::Response) {
    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    assert!(
        text.contains("All done."),
        "the orchestrator answered: {text}"
    );
    let requests = model.requests();
    assert!(
        requests.len() >= 2,
        "the model was asked again after the tool ran"
    );
    let mut offered: Vec<&str> = requests[0]["tools"]
        .as_array()
        .expect("tools offered to the model")
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    offered.sort_unstable();
    assert_eq!(offered, ["cp_call_tool", "cp_search_tools"]);
    assert!(
        requests[1].to_string().contains("input_schema"),
        "the search result reached the model: {}",
        requests[1]
    );
}

// ─── helpers ────────────────────────────────────────────────────────────────

const SUPERUSER_ID: &str = "35601cc7-d0c4-4db8-9ec6-f5b305494c56";

fn as_superuser(rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    common::as_superuser(rb, SUPERUSER_ID, "admin")
}

/// Build a JSON-RPC `message/stream` body with no metadata — no agent_id means
/// the request goes through the routing engine.
fn stream_body(text: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "message/stream",
        "id": Uuid::new_v4().to_string(),
        "params": {
            "message": {
                "messageId": Uuid::new_v4().to_string(),
                "role": "ROLE_USER",
                "parts": [{ "text": text }]
            }
        }
    })
}

/// Build a JSON-RPC body targeting a specific agent_id (direct or orchestrator path).
fn stream_body_for_agent(text: &str, agent_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "message/stream",
        "id": Uuid::new_v4().to_string(),
        "params": {
            "message": {
                "messageId": Uuid::new_v4().to_string(),
                "role": "ROLE_USER",
                "parts": [{ "text": text }]
            },
            "metadata": { "agent_id": agent_id }
        }
    })
}

// ─── tests ──────────────────────────────────────────────────────────────────

#[tokio::test]
#[serial]
async fn with_no_agents_the_orchestrator_answers_with_its_own_tools() {
    let server = common::TestServer::start().await;
    insert_test_user(&server.db).await;
    let model = FakeModel::start().await;

    let resp = as_superuser(
        server
            .client
            .post(server.url("/api/orchestrator/a2a"))
            .json(&stream_body("hello, which agent can help me?")),
    )
    .send()
    .await
    .unwrap();

    assert_answered_with_its_own_tools(&model, resp).await;
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn naming_the_orchestrator_with_no_agents_still_answers_with_its_own_tools() {
    let server = common::TestServer::start().await;
    insert_test_user(&server.db).await;
    let model = FakeModel::start().await;

    let resp = as_superuser(
        server
            .client
            .post(server.url("/api/orchestrator/a2a"))
            .json(&stream_body_for_agent("hello", "orchestrator")),
    )
    .send()
    .await
    .unwrap();

    assert_answered_with_its_own_tools(&model, resp).await;
    server.cleanup().await;
}

/// Explicit `agent_id` pointing to a non-existent agent returns 404.
#[tokio::test]
#[serial]
async fn test_explicit_agent_not_found_returns_404() {
    let server = common::TestServer::start().await;
    insert_test_user(&server.db).await;

    let resp = as_superuser(
        server
            .client
            .post(server.url("/api/orchestrator/a2a"))
            .json(&stream_body_for_agent("hello", "agent-that-does-not-exist")),
    )
    .send()
    .await
    .unwrap();

    assert_eq!(resp.status(), 404);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], -32604);

    server.cleanup().await;
}

/// Missing `params` in JSON-RPC body → 400 InvalidRequest.
#[tokio::test]
#[serial]
async fn test_a2a_missing_params_returns_400() {
    let server = common::TestServer::start().await;
    insert_test_user(&server.db).await;

    let resp = as_superuser(
        server
            .client
            .post(server.url("/api/orchestrator/a2a"))
            .json(&json!({ "jsonrpc": "2.0", "method": "message/stream", "id": "1" })),
    )
    .send()
    .await
    .unwrap();

    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], -32602);

    server.cleanup().await;
}

/// Text parts join to an empty string → 400 (handler: `if text.is_empty()`).
#[tokio::test]
#[serial]
async fn test_a2a_empty_text_returns_400() {
    let server = common::TestServer::start().await;
    insert_test_user(&server.db).await;

    let resp = as_superuser(
        server
            .client
            .post(server.url("/api/orchestrator/a2a"))
            .json(&stream_body("")),
    )
    .send()
    .await
    .unwrap();

    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], -32602);

    server.cleanup().await;
}

/// `GET /api/orchestrator/stats` with no log rows returns `{"data":[],"total":0}`.
#[tokio::test]
#[serial]
async fn test_router_stats_empty_returns_valid_json() {
    let server = common::TestServer::start().await;
    insert_test_user(&server.db).await;

    let resp = as_superuser(server.client.get(server.url("/api/orchestrator/stats")))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["data"], json!([]));
    assert_eq!(body["total"], 0);

    server.cleanup().await;
}

/// Routing stats count every user's chats, so a member is refused.
#[tokio::test]
#[serial]
async fn test_router_stats_refuses_a_member() {
    let server = common::TestServer::start().await;
    let member = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO users (id, username, email, is_superuser)
         VALUES ($1, 'stats-member', 'stats-member@orchestrator-test.com', false)",
    )
    .bind(member)
    .execute(&server.db)
    .await
    .expect("insert member");

    let resp = common::as_member(
        server.client.get(server.url("/api/orchestrator/stats")),
        &member.to_string(),
        "stats-member",
    )
    .send()
    .await
    .unwrap();

    assert_eq!(resp.status(), 403);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["code"], "forbidden", "the error envelope: {body}");

    server.cleanup().await;
}

/// An admin who is not a superuser sees every user's FinOps usage, so they read
/// routing stats too.
#[tokio::test]
#[serial]
async fn test_router_stats_admits_an_admin() {
    let server = common::TestServer::start().await;
    let admin = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO users (id, username, email, is_superuser, role)
         VALUES ($1, 'stats-admin', 'stats-admin@orchestrator-test.com', false, 'admin')",
    )
    .bind(admin)
    .execute(&server.db)
    .await
    .expect("insert admin");

    let resp = common::as_member(
        server.client.get(server.url("/api/orchestrator/stats")),
        &admin.to_string(),
        "stats-admin",
    )
    .send()
    .await
    .unwrap();

    assert_eq!(resp.status(), 200);

    server.cleanup().await;
}

/// Upload endpoint with no `query` field returns 400.
#[tokio::test]
#[serial]
async fn test_upload_no_query_field_returns_400() {
    let server = common::TestServer::start().await;
    insert_test_user(&server.db).await;

    let form = reqwest::multipart::Form::new().text("other_field", "some value");

    let resp = as_superuser(
        server
            .client
            .post(server.url("/api/orchestrator/a2a/upload"))
            .multipart(form),
    )
    .send()
    .await
    .unwrap();

    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], -32602);

    server.cleanup().await;
}

/// Upload endpoint with an empty `query` field returns 400.
#[tokio::test]
#[serial]
async fn test_upload_empty_query_returns_400() {
    let server = common::TestServer::start().await;
    insert_test_user(&server.db).await;

    let form = reqwest::multipart::Form::new().text("query", "");

    let resp = as_superuser(
        server
            .client
            .post(server.url("/api/orchestrator/a2a/upload"))
            .multipart(form),
    )
    .send()
    .await
    .unwrap();

    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], -32602);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn an_upload_with_no_agents_is_answered_with_the_orchestrators_own_tools() {
    let server = common::TestServer::start().await;
    insert_test_user(&server.db).await;
    let model = FakeModel::start().await;

    let form = reqwest::multipart::Form::new().text("query", "summarize this document");

    let resp = as_superuser(
        server
            .client
            .post(server.url("/api/orchestrator/a2a/upload"))
            .multipart(form),
    )
    .send()
    .await
    .unwrap();

    assert_answered_with_its_own_tools(&model, resp).await;
    server.cleanup().await;
}

// ─── DB helper tests ─────────────────────────────────────────────────────────

/// Insert a test user matching SUPERUSER_ID so FK constraints are satisfied.
async fn insert_test_user(db: &PgPool) {
    sqlx::query(
        "INSERT INTO users (id, username, email, is_superuser)
         VALUES ($1, 'testadmin', 'testadmin@orchestrator-test.com', true)
         ON CONFLICT DO NOTHING",
    )
    .bind(Uuid::parse_str(SUPERUSER_ID).unwrap())
    .execute(db)
    .await
    .expect("insert test user");
}

/// Insert a running agent owned by SUPERUSER_ID.
/// `url` is set to a non-existent host so the routing engine selects it but
/// the actual HTTP call fails predictably (500 Internal, not 503 NoAgents).
async fn insert_running_agent(db: &PgPool, name: &str) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO agents (name, description, status, owner_id, url, skills, tags)
         VALUES ($1, 'Test agent for orchestrator integration', 'running', $2,
                 'http://orchestrator-test-nonexistent.local:8080', '[]'::jsonb, '{}')
         RETURNING id",
    )
    .bind(name)
    .bind(Uuid::parse_str(SUPERUSER_ID).unwrap())
    .fetch_one(db)
    .await
    .expect("insert running agent")
}

/// Insert a running agent with `is_internal = true` — must never be a routing candidate.
async fn insert_internal_agent(db: &PgPool, name: &str) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO agents (name, description, status, owner_id, url, skills, is_internal)
         VALUES ($1, 'Internal test agent', 'running', $2,
                 'http://orchestrator-test-nonexistent.local:8080', '[]'::jsonb, true)
         RETURNING id",
    )
    .bind(name)
    .bind(Uuid::parse_str(SUPERUSER_ID).unwrap())
    .fetch_one(db)
    .await
    .expect("insert internal agent")
}

#[tokio::test]
#[serial]
async fn test_routing_excludes_internal_tagged_agent() {
    let server = common::TestServer::start().await;
    insert_test_user(&server.db).await;
    insert_internal_agent(&server.db, "internal-only-agent").await;
    let model = FakeModel::start().await;

    let resp = as_superuser(
        server
            .client
            .post(server.url("/api/orchestrator/a2a"))
            .json(&stream_body("what can you help me with?")),
    )
    .send()
    .await
    .unwrap();

    assert_answered_with_its_own_tools(&model, resp).await;
    server.cleanup().await;
}

/// With one normal agent AND one `is_internal` agent, routing must select
/// the normal one — proving the exclusion doesn't disturb ordinary candidates.
#[tokio::test]
#[serial]
async fn test_routing_selects_normal_agent_alongside_an_internal_one() {
    let server = common::TestServer::start().await;
    insert_test_user(&server.db).await;
    insert_running_agent(&server.db, "normal-alongside-internal").await;
    insert_internal_agent(&server.db, "internal-alongside-normal").await;

    let resp = as_superuser(
        server
            .client
            .post(server.url("/api/orchestrator/a2a"))
            .json(&stream_body("what can you help me with?")),
    )
    .send()
    .await
    .unwrap();

    assert_ne!(
        resp.status(),
        503,
        "the normal agent must still be selected even with an internal one also present"
    );

    server.cleanup().await;
}

/// With 1 running agent the routing engine selects it (Stage 1 skips Ollama —
/// count=1 < shortlist_threshold=15). The agent URL is unreachable so the call
/// fails with 500 Internal (not 503 NoAgentsAvailable), proving routing ran.
#[tokio::test]
#[serial]
async fn test_routing_single_agent() {
    let server = common::TestServer::start().await;
    insert_test_user(&server.db).await;
    insert_running_agent(&server.db, "single-test-agent").await;

    let resp = as_superuser(
        server
            .client
            .post(server.url("/api/orchestrator/a2a"))
            .json(&stream_body("what can you help me with?")),
    )
    .send()
    .await
    .unwrap();

    // 500 means the engine selected an agent and tried to reach it — not 503
    assert_ne!(
        resp.status(),
        503,
        "expected routing to select the agent, not NoAgentsAvailable"
    );

    server.cleanup().await;
}

/// With 5 running agents (< shortlist_threshold=15) Stage 1 returns all without
/// calling Ollama. Stage 3 falls back to candidates[0] (no LLM key in tests).
/// Routing produces a selection and the handler tries the agent → 500.
#[tokio::test]
#[serial]
async fn test_routing_lte_15_agents() {
    let server = common::TestServer::start().await;
    insert_test_user(&server.db).await;
    for i in 0..5 {
        insert_running_agent(&server.db, &format!("catalog-agent-{i}")).await;
    }

    let resp = as_superuser(
        server
            .client
            .post(server.url("/api/orchestrator/a2a"))
            .json(&stream_body("help me write code")),
    )
    .send()
    .await
    .unwrap();

    assert_ne!(
        resp.status(),
        503,
        "expected an agent to be selected from the catalog"
    );

    server.cleanup().await;
}

/// With 16+ agents the engine attempts Ollama embeddings for Stage 1.
/// Ollama is not running in CI, so VectorStore falls back to disabled mode
/// (returns all agents). Stage 3 picks the first. Verifies the Ollama-disabled
/// path does not cause NoAgentsAvailable.
#[tokio::test]
#[serial]
async fn test_routing_ollama_disabled_gt_threshold() {
    let server = common::TestServer::start().await;
    insert_test_user(&server.db).await;
    for i in 0..16 {
        insert_running_agent(&server.db, &format!("ollama-test-agent-{i}")).await;
    }

    let resp = as_superuser(
        server
            .client
            .post(server.url("/api/orchestrator/a2a"))
            .json(&stream_body("summarize some document")),
    )
    .send()
    .await
    .unwrap();

    // VectorStore disabled → all 16 pass Stage 1 → agent selected → 500 (unreachable)
    assert_ne!(
        resp.status(),
        503,
        "Ollama fallback should not block routing"
    );

    server.cleanup().await;
}

/// Requires Ollama with nomic-embed-text and a real LLM. Skipped in CI.
#[tokio::test]
#[serial]
#[ignore = "requires Ollama and OpenAI-compatible LLM"]
async fn test_routing_gt_15_agents_with_embeddings() {
    let server = common::TestServer::start().await;
    insert_test_user(&server.db).await;
    for i in 0..20 {
        insert_running_agent(&server.db, &format!("embed-agent-{i}")).await;
    }

    let resp = as_superuser(
        server
            .client
            .post(server.url("/api/orchestrator/a2a"))
            .json(&stream_body("write a python script")),
    )
    .send()
    .await
    .unwrap();

    assert_ne!(resp.status(), 503);
    server.cleanup().await;
}

/// Requires an OpenAI-compatible LLM to exercise Stage 3 selection. Skipped in CI.
#[tokio::test]
#[serial]
#[ignore = "requires OpenAI-compatible LLM"]
async fn test_routing_fallback_to_first_candidate() {
    let server = common::TestServer::start().await;
    insert_test_user(&server.db).await;
    insert_running_agent(&server.db, "fallback-agent").await;

    let _ = as_superuser(
        server
            .client
            .post(server.url("/api/orchestrator/a2a"))
            .json(&stream_body("any question")),
    )
    .send()
    .await
    .unwrap();

    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM router_request_log WHERE fallback_used = false")
            .fetch_one(&server.db)
            .await
            .unwrap();
    assert!(
        count > 0,
        "expect at least one non-fallback selection when LLM is available"
    );

    server.cleanup().await;
}

/// Requires LLM + populated session history. Skipped in CI.
#[tokio::test]
#[serial]
#[ignore = "requires OpenAI-compatible LLM and populated session history"]
async fn test_routing_with_history() {
    let server = common::TestServer::start().await;
    insert_test_user(&server.db).await;
    insert_running_agent(&server.db, "history-agent").await;

    let session_id = Uuid::new_v4().to_string();
    let body = json!({
        "jsonrpc": "2.0",
        "method": "message/stream",
        "id": Uuid::new_v4().to_string(),
        "params": {
            "message": {
                "messageId": Uuid::new_v4().to_string(),
                "role": "ROLE_USER",
                "parts": [{ "text": "follow-up question" }]
            },
            "metadata": { "session_id": session_id }
        }
    });

    let resp = as_superuser(
        server
            .client
            .post(server.url("/api/orchestrator/a2a"))
            .json(&body),
    )
    .send()
    .await
    .unwrap();

    assert_ne!(resp.status(), 503);
    server.cleanup().await;
}

/// Upload path: multipart with query + file, 1 running agent.
/// Verifies the upload handler flows through the routing engine.
/// Returns 500 (agent unreachable) not 503 (no agents).
#[tokio::test]
#[serial]
async fn test_routing_with_file_upload() {
    let server = common::TestServer::start().await;
    insert_test_user(&server.db).await;
    insert_running_agent(&server.db, "upload-test-agent").await;

    let form = reqwest::multipart::Form::new()
        .text("query", "summarize this file")
        .part(
            "document",
            reqwest::multipart::Part::bytes(b"hello world".as_ref())
                .file_name("test.txt")
                .mime_str("text/plain")
                .unwrap(),
        );

    let resp = as_superuser(
        server
            .client
            .post(server.url("/api/orchestrator/a2a/upload"))
            .multipart(form),
    )
    .send()
    .await
    .unwrap();

    // 500 = routing selected the agent, not 503 = no agents
    assert_ne!(resp.status(), 503, "upload routing should select the agent");

    server.cleanup().await;
}

// ─── direct-agent authorization (A2A name-target ACL bypass regression) ─────

const NON_OWNER_ID: &str = "9a3d9f0c-9e0a-4b1a-8f0b-4d6c1a2b3c4d";

/// Insert a second, non-owner, non-superuser user so a member token can be
/// signed for them.
async fn insert_non_owner_user(db: &PgPool) {
    sqlx::query(
        "INSERT INTO users (id, username, email, is_superuser)
         VALUES ($1, 'nonowner', 'nonowner@orchestrator-test.com', false)
         ON CONFLICT DO NOTHING",
    )
    .bind(Uuid::parse_str(NON_OWNER_ID).unwrap())
    .execute(db)
    .await
    .expect("insert non-owner test user");
}

/// A non-owner, non-grantee, non-superuser caller must be denied access to a
/// private agent — whether addressed by UUID or by name. Previously the
/// authorization check only ran when the target parsed as a UUID; a
/// name-addressed request (the common case from the UI/CLI) skipped it
/// entirely and reached the agent.
#[tokio::test]
#[serial]
async fn test_direct_agent_by_name_denies_non_owner() {
    let server = common::TestServer::start().await;
    insert_test_user(&server.db).await;
    insert_non_owner_user(&server.db).await;
    let agent_id = insert_running_agent(&server.db, "acl-bypass-test-agent").await;

    // By name — this is the path that previously bypassed the check entirely.
    // Denied access is reported as the SAME AgentNotFound response as "no such
    // agent" (404, not 403) — a distinct Forbidden response would let a caller
    // enumerate which agent names exist by observing 403 vs 404.
    let resp_by_name = common::as_member(
        server
            .client
            .post(server.url("/api/orchestrator/a2a"))
            .json(&stream_body_for_agent("hello", "acl-bypass-test-agent")),
        NON_OWNER_ID,
        "nonowner",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        resp_by_name.status(),
        404,
        "name-addressed request to a private agent must be denied for a non-owner"
    );
    let body: Value = resp_by_name.json().await.unwrap();
    assert_eq!(body["error"]["code"], -32604);

    // By UUID — this path was already correctly denied; keep it covered so a
    // future refactor can't regress it while "fixing" the name path.
    let resp_by_uuid = common::as_member(
        server
            .client
            .post(server.url("/api/orchestrator/a2a"))
            .json(&stream_body_for_agent("hello", &agent_id.to_string())),
        NON_OWNER_ID,
        "nonowner",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        resp_by_uuid.status(),
        404,
        "UUID-addressed request to a private agent must be denied for a non-owner"
    );

    server.cleanup().await;
}
