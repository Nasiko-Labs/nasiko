//! A direct-chat pause answered by typing (bug 7). An agent that pauses `input-required` gets a
//! pending `direct_chat` row and a `paused` flow. The person can answer by clicking the card
//! (`POST /api/hitl/{id}/resolve`) or by typing the answer as an ordinary next message on the same
//! context. Typing used to leave the row `pending` and its flow `paused` forever, so
//! `GET /api/hitl/pending` kept returning a stale card. The typed message is itself the delivery:
//! it closes the row (resolved, resume skipped) and its flow, and the agent receives it once,
//! unchanged, with no resume on top.
//!
//! `just infra` then `cargo test -p nasiko-server --test hitl_typed_answer -- --test-threads=1`

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{Router, extract::State, routing::post};
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

const QUESTION: &str = "Which source should I use? 1, 2 or 3";
const DONE_REPLY: &str = "Using source 1.";
/// A typed answer the stub agent refuses with a 503, as an agent that is down or restarting would.
const REFUSED_ANSWER: &str = "refuse this one";
/// How long the resume dispatcher is given to (wrongly) deliver a closed row a second time.
const DISPATCHER_GRACE: Duration = Duration::from_secs(3);

fn auth(rb: reqwest::RequestBuilder, user_id: Uuid) -> reqwest::RequestBuilder {
    let user_id_str = user_id.to_string();
    common::as_member(rb, &user_id_str, &format!("user_{}", &user_id_str[..8]))
}

async fn seed_user(server: &common::TestServer, user_id: Uuid) {
    sqlx::query(
        "INSERT INTO users (id, username, email) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
    )
    .bind(user_id)
    .bind(format!("user_{}", &user_id.to_string()[..8]))
    .bind(format!("user_{}@test.example", &user_id.to_string()[..8]))
    .execute(&server.db)
    .await
    .expect("seed_user");
}

/// Every message text the stub agent received, in order.
type Received = Arc<Mutex<Vec<String>>>;

/// Pauses on its first call, completes every call after it.
async fn stub_agent(
    State(received): State<Received>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let req: Value = serde_json::from_slice(&body).unwrap_or_default();
    let message = &req["params"]["message"];
    let task_id = message["taskId"]
        .as_str()
        .unwrap_or("stub-task")
        .to_string();
    let context_id = message["contextId"]
        .as_str()
        .unwrap_or("stub-ctx")
        .to_string();
    let text = message["parts"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let refuse = text.ends_with(REFUSED_ANSWER);
    let first = {
        let mut seen = received.lock().unwrap();
        seen.push(text);
        seen.len() == 1
    };
    if refuse {
        return axum::response::Response::builder()
            .status(503)
            .body(axum::body::Body::from("agent unavailable"))
            .unwrap();
    }
    let event = if first {
        nasiko_types::a2a::status_event(nasiko_types::a2a::input_required(
            &task_id,
            &context_id,
            QUESTION,
        ))
    } else {
        let mut done = nasiko_types::a2a::completed(&task_id, &context_id);
        done.status.message = Some(nasiko_types::a2a::agent_message(
            &context_id,
            &task_id,
            nasiko_types::a2a::text_part(DONE_REPLY),
        ));
        nasiko_types::a2a::status_event(done)
    };
    let event = serde_json::to_value(event).unwrap();
    axum::response::Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(axum::body::Body::from(format!("data: {event}\n\n")))
        .unwrap()
}

async fn start_stub_agent() -> (String, Received) {
    let received: Received = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/", post(stub_agent))
        .with_state(received.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), received)
}

struct Fixture {
    server: common::TestServer,
    user_id: Uuid,
    agent_id: Uuid,
    session_id: String,
    received: Received,
}

async fn fixture() -> Fixture {
    let server = common::TestServer::start().await;
    let user_id = Uuid::new_v4();
    seed_user(&server, user_id).await;
    let (url, received) = start_stub_agent().await;
    let agent_id: Uuid = sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, url, status) VALUES ($1, $2, $3, 'running') RETURNING id",
    )
    .bind(format!("typed-answer-agent-{}", Uuid::new_v4()))
    .bind(user_id)
    .bind(url)
    .fetch_one(&server.db)
    .await
    .expect("seed agent");
    Fixture {
        server,
        user_id,
        agent_id,
        session_id: format!("ses_{}", Uuid::new_v4().simple()),
        received,
    }
}

impl Fixture {
    /// One direct-chat turn; returns the raw SSE body.
    async fn send(&self, text: &str) -> String {
        let body = json!({
            "jsonrpc": "2.0", "id": Uuid::new_v4().to_string(), "method": "message/stream",
            "params": {
                "message": {"messageId": Uuid::new_v4().to_string(), "contextId": self.session_id,
                            "role": "ROLE_USER", "parts": [{"text": text}]},
                "metadata": {"agent_id": self.agent_id.to_string(), "session_id": self.session_id},
            },
        });
        let res = auth(
            self.server
                .client
                .post(self.server.url("/api/orchestrator/a2a"))
                .json(&body),
            self.user_id,
        )
        .send()
        .await
        .unwrap();
        res.text().await.unwrap()
    }

    /// Sends the first turn, which the stub pauses, and returns the pause's row id.
    async fn pause(&self) -> Uuid {
        let raw = self.send("research briefs").await;
        hitl_id_in(&raw).expect("the first turn must pause with a hitl frame")
    }

    async fn row(&self, id: Uuid) -> (String, String, Option<Value>) {
        sqlx::query_as(
            "SELECT status, resume_status, human_response FROM hitl_requests WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&self.server.db)
        .await
        .unwrap()
    }

    async fn flow_status_of(&self, id: Uuid) -> String {
        sqlx::query_scalar(
            "SELECT f.status FROM flows f JOIN hitl_requests h
                 ON f.flow_id = h.resume_state->>'flow_id' WHERE h.id = $1",
        )
        .bind(id)
        .fetch_one(&self.server.db)
        .await
        .expect("the pause must record its flow")
    }

    async fn pending_ids(&self) -> Vec<String> {
        let res = auth(
            self.server.client.get(self.server.url("/api/hitl/pending")),
            self.user_id,
        )
        .send()
        .await
        .unwrap();
        assert_eq!(res.status(), 200);
        let body: Value = res.json().await.unwrap();
        body["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str().map(String::from))
            .collect()
    }

    /// A pending row seeded straight into the table, as another surface would have created it.
    async fn seed_pending(
        &self,
        origin: &str,
        kind: &str,
        context_id: &str,
        question: Value,
    ) -> Uuid {
        let (connector, tool) = if kind == "tool_approval" {
            (Some(Uuid::new_v4()), Some("github_create_issue"))
        } else {
            (None, None)
        };
        sqlx::query_scalar(
            "INSERT INTO hitl_requests
                (kind, origin, agent_id, owner_user_id, task_id, context_id, connector_id, tool_name, question)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             RETURNING id",
        )
        .bind(kind)
        .bind(origin)
        .bind(self.agent_id)
        .bind(self.user_id)
        .bind((origin != "mcp_tool").then(|| Uuid::new_v4().to_string()))
        .bind(context_id)
        .bind(connector)
        .bind(tool)
        .bind(question)
        .fetch_one(&self.server.db)
        .await
        .expect("seed pending row")
    }

    fn received(&self) -> Vec<String> {
        self.received.lock().unwrap().clone()
    }
}

fn hitl_id_in(raw: &str) -> Option<Uuid> {
    raw.lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .filter_map(|v| v.pointer("/statusUpdate/status/message/parts").cloned())
        .flat_map(|parts| parts.as_array().cloned().unwrap_or_default())
        .find_map(|p| {
            let d = p.get("data")?;
            (d.get("type")?.as_str()? == "hitl")
                .then(|| d.get("id")?.as_str()?.parse().ok())
                .flatten()
        })
}

#[tokio::test]
#[serial]
async fn a_typed_answer_closes_the_pause_and_its_flow() {
    let fx = fixture().await;
    let id = fx.pause().await;
    assert_eq!(fx.flow_status_of(id).await, "paused");
    assert!(fx.pending_ids().await.contains(&id.to_string()));

    let raw = fx.send("1").await;
    assert!(
        raw.contains(DONE_REPLY),
        "the typed turn reaches the agent: {raw}"
    );

    let (status, resume_status, human_response) = fx.row(id).await;
    assert_eq!(status, "resolved");
    assert_eq!(
        resume_status, "skipped",
        "the typed message was the delivery"
    );
    let human_response = human_response.expect("the typed text is recorded");
    assert_eq!(human_response["answer"], "1");
    assert_eq!(human_response["answered_in_chat"], true);
    assert_eq!(fx.flow_status_of(id).await, "completed");
    assert!(!fx.pending_ids().await.contains(&id.to_string()));

    fx.server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn the_agent_receives_the_typed_text_once_and_unchanged() {
    let fx = fixture().await;
    fx.pause().await;
    let typed = "  1 — the first source, please \n";

    fx.send(typed).await;
    tokio::time::sleep(DISPATCHER_GRACE).await;

    let received = fx.received();
    assert_eq!(
        received.len(),
        2,
        "no resume is delivered on top of the typed turn: {received:?}"
    );
    assert!(
        received[1].ends_with(typed),
        "the typed text reaches the agent as the user sent it: {:?}",
        received[1]
    );

    fx.server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn tool_approvals_and_their_mirrors_on_the_same_context_are_untouched() {
    let fx = fixture().await;
    let id = fx.pause().await;
    let mcp = fx
        .seed_pending(
            "mcp_tool",
            "tool_approval",
            &fx.session_id,
            json!({"message": "Approve?"}),
        )
        .await;
    let mirror = fx
        .seed_pending(
            "direct_chat",
            "input_required",
            &fx.session_id,
            json!({"message": "Approve?", "metadata": {"hitl_request_id": mcp.to_string()}}),
        )
        .await;

    fx.send("1").await;

    assert_eq!(fx.row(id).await.0, "resolved");
    for untouched in [mcp, mirror] {
        let (status, resume_status, human_response) = fx.row(untouched).await;
        assert_eq!(
            (status.as_str(), resume_status.as_str()),
            ("pending", "not_started")
        );
        assert!(human_response.is_none());
    }

    fx.server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_pause_on_another_context_is_untouched() {
    let fx = fixture().await;
    let other_context = format!("ses_{}", Uuid::new_v4().simple());
    let other = fx
        .seed_pending(
            "direct_chat",
            "input_required",
            &other_context,
            json!({"message": QUESTION}),
        )
        .await;

    let id = fx.pause().await;
    fx.send("1").await;

    assert_eq!(fx.row(id).await.0, "resolved");
    let (status, resume_status, _) = fx.row(other).await;
    assert_eq!(
        (status.as_str(), resume_status.as_str()),
        ("pending", "not_started")
    );
    assert!(fx.pending_ids().await.contains(&other.to_string()));

    fx.server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_button_answer_still_resumes_the_agent() {
    let fx = fixture().await;
    let id = fx.pause().await;

    let res = auth(
        fx.server
            .client
            .post(fx.server.url(&format!("/api/hitl/{id}/resolve")))
            .json(&json!({"answer": "2"})),
        fx.user_id,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 200);

    let delivered = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if fx.row(id).await.1 == "completed" {
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await;
    assert!(
        delivered.is_ok(),
        "the dispatcher resumes a button answer as before"
    );
    let received = fx.received();
    assert_eq!(received.len(), 2);
    assert_eq!(received[1], "2");
    assert_eq!(fx.row(id).await.2.unwrap()["answer"], "2");

    fx.server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_typed_answer_the_agent_refuses_leaves_the_question_open() {
    let fx = fixture().await;
    let id = fx.pause().await;

    fx.send(REFUSED_ANSWER).await;

    assert_eq!(
        fx.received().len(),
        2,
        "the typed answer did reach the agent"
    );
    let (status, resume_status, human_response) = fx.row(id).await;
    assert_eq!(
        (status.as_str(), resume_status.as_str()),
        ("pending", "not_started")
    );
    assert!(human_response.is_none());
    assert_eq!(fx.flow_status_of(id).await, "paused");
    assert!(fx.pending_ids().await.contains(&id.to_string()));

    fx.server.cleanup().await;
}
