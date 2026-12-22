//! The model and effort a chat's owner picks: `GET`/`PUT /api/chat/sessions/{id}/model`,
//! `GET /api/chat/model-options` and the same pick on `POST /api/chat/sessions`.
//!
//! What may be picked is the key-grant seam's answer (`KeyGrants::choices_for`), so each test
//! installs a host that answers one fixed `GrantChoices`.
//!
//! Requires infra (Postgres :5432, Redis, S3):
//!   cargo test -p nasiko-server --test chat_model_pick -- --test-threads=1

mod common;

use std::sync::Arc;

use async_trait::async_trait;
use common::TestServer;
use nasiko_llm_router::error::GatewayError;
use nasiko_llm_router::grants::{
    GrantAnswer, GrantChoices, GrantOutlook, GrantRequest, GrantSummary, KeyFailure, KeyGrantRef,
    KeyGrants,
};
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

// ─── The fake host ───────────────────────────────────────────────────────────

/// Answers every `choices_for` with the same `GrantChoices` and grants nothing else.
struct FixedChoices(GrantChoices);

#[async_trait]
impl KeyGrants for FixedChoices {
    async fn grant_for(&self, _: &GrantRequest<'_>) -> Result<GrantAnswer, GatewayError> {
        Ok(GrantAnswer::NotGranted)
    }

    async fn outlook_for(
        &self,
        _: Uuid,
        _: Uuid,
        _: Option<&str>,
    ) -> Result<GrantOutlook, GatewayError> {
        Ok(GrantOutlook::NotGranted)
    }

    async fn choices_for(&self, _: Option<Uuid>, _: Uuid) -> Result<GrantChoices, GatewayError> {
        Ok(self.0.clone())
    }

    async fn key_failed(&self, _: KeyGrantRef, _: KeyFailure) {}
}

fn summary(model: &str) -> GrantSummary {
    GrantSummary {
        provider: "anthropic".into(),
        model: model.into(),
    }
}

fn open_to_a_and_b() -> GrantChoices {
    GrantChoices::Open {
        models: vec![summary("model-a"), summary("model-b")],
        default: summary("model-a"),
    }
}

async fn start_with(choices: GrantChoices) -> TestServer {
    TestServer::start_with_key_grants(Arc::new(FixedChoices(choices))).await
}

// ─── Seeding and calls ───────────────────────────────────────────────────────

async fn seed_user(server: &TestServer) -> Uuid {
    let unique = Uuid::new_v4().simple().to_string();
    sqlx::query_scalar("INSERT INTO users (username, email) VALUES ($1, $2) RETURNING id")
        .bind(format!("cmp-{unique}"))
        .bind(format!("cmp-{unique}@test.local"))
        .fetch_one(&server.db)
        .await
        .expect("seed user")
}

async fn seed_agent(server: &TestServer, owner: Uuid) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, image, status) \
         VALUES ($1, $2, 'nasiko/echo:1.0.0', 'running') RETURNING id",
    )
    .bind(format!("cmp-agent-{}", Uuid::new_v4().simple()))
    .bind(owner)
    .fetch_one(&server.db)
    .await
    .expect("seed agent")
}

/// `owner`'s own harness agent for `harness_id` (`codex`, `claude-code`, `opencode`).
async fn seed_harness_agent(server: &TestServer, owner: Uuid, harness_id: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, status, workload_kind, harness_id) \
         VALUES ($1, $2, 'running', 'harness', $3) RETURNING id",
    )
    .bind(format!("cmp-harness-{}", Uuid::new_v4().simple()))
    .bind(owner)
    .bind(harness_id)
    .fetch_one(&server.db)
    .await
    .expect("seed harness agent")
}

/// A direct chat of `user` with `agent`.
async fn seed_chat(server: &TestServer, user: Uuid, agent: Uuid) -> String {
    let session_id = format!("cmp-{}", Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO chat_sessions (session_id, user_id, agent_id, agent_url, title, session_type) \
         VALUES ($1, $2, $3, $4, 'pick', 'direct_chat')",
    )
    .bind(&session_id)
    .bind(user)
    .bind(agent)
    .bind(format!("/api/agents/{agent}"))
    .execute(&server.db)
    .await
    .expect("seed chat");
    session_id
}

fn token(user: Uuid, superuser: bool) -> String {
    common::sign_token(&user.to_string(), "cmp-user", superuser, "member")
}

async fn get(server: &TestServer, user: Uuid, path: &str) -> reqwest::Response {
    server
        .client
        .get(server.url(path))
        .bearer_auth(token(user, false))
        .send()
        .await
        .expect("get")
}

async fn put_pick(server: &TestServer, bearer: &str, sid: &str, body: Value) -> reqwest::Response {
    server
        .client
        .put(server.url(&format!("/api/chat/sessions/{sid}/model")))
        .bearer_auth(bearer)
        .json(&body)
        .send()
        .await
        .expect("put")
}

async fn read_pick(server: &TestServer, user: Uuid, sid: &str) -> Value {
    let res = get(server, user, &format!("/api/chat/sessions/{sid}/model")).await;
    assert_eq!(res.status(), 200);
    res.json::<Value>().await.unwrap()["data"].clone()
}

async fn create_chat(server: &TestServer, user: Uuid, body: Value) -> reqwest::Response {
    server
        .client
        .post(server.url("/api/chat/sessions"))
        .bearer_auth(token(user, false))
        .json(&body)
        .send()
        .await
        .expect("create chat")
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[tokio::test]
#[serial]
async fn the_owner_reads_and_sets_the_pick() {
    let server = start_with(open_to_a_and_b()).await;
    let user = seed_user(&server).await;
    let agent = seed_agent(&server, user).await;
    let sid = seed_chat(&server, user, agent).await;

    let before = read_pick(&server, user, &sid).await;
    assert_eq!(before["decided_by"], "you");
    assert_eq!(before["default"]["model"], "model-a");
    assert_eq!(before["efforts"], json!([]));
    assert_eq!(
        before["pick"],
        json!({"model": null, "effort": null, "model_available": true})
    );

    let res = put_pick(
        &server,
        &token(user, false),
        &sid,
        json!({"model": "model-b"}),
    )
    .await;
    assert_eq!(res.status(), 200);
    let put = res.json::<Value>().await.unwrap();
    assert_eq!(put["data"]["pick"]["model"], "model-b");

    let after = read_pick(&server, user, &sid).await;
    assert_eq!(after["pick"]["model"], "model-b");
    assert_eq!(after["decided_by"], "you");
    assert_eq!(after["models"].as_array().unwrap().len(), 2);

    // A field left out is left alone, and `null` clears only its own.
    let res = put_pick(
        &server,
        &token(user, false),
        &sid,
        json!({"effort": "high"}),
    )
    .await;
    assert_eq!(res.status(), 200);
    let kept = read_pick(&server, user, &sid).await;
    assert_eq!(kept["pick"]["model"], "model-b");
    assert_eq!(kept["pick"]["effort"], "high");

    let res = put_pick(&server, &token(user, false), &sid, json!({"model": null})).await;
    assert_eq!(res.status(), 200);
    let cleared = read_pick(&server, user, &sid).await;
    assert_eq!(cleared["pick"]["model"], Value::Null);
    assert_eq!(cleared["pick"]["effort"], "high");

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_model_outside_the_list_is_refused() {
    let server = start_with(open_to_a_and_b()).await;
    let user = seed_user(&server).await;
    let agent = seed_agent(&server, user).await;
    let sid = seed_chat(&server, user, agent).await;

    let res = put_pick(
        &server,
        &token(user, false),
        &sid,
        json!({"model": "model-c"}),
    )
    .await;
    assert_eq!(res.status(), 409);
    assert_eq!(
        res.json::<Value>().await.unwrap()["code"],
        "model_not_allowed"
    );
    assert_eq!(
        read_pick(&server, user, &sid).await["pick"]["model"],
        Value::Null
    );

    // A new chat is held to the same list, and nothing is created when it refuses.
    let res = create_chat(
        &server,
        user,
        json!({"agent_id": agent.to_string(), "session_id": "cmp-refused", "model": "model-c"}),
    )
    .await;
    assert_eq!(res.status(), 409);
    assert_eq!(
        res.json::<Value>().await.unwrap()["code"],
        "model_not_allowed"
    );
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM chat_sessions WHERE session_id = 'cmp-refused'")
            .fetch_one(&server.db)
            .await
            .unwrap();
    assert_eq!(rows, 0);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn an_agent_that_decides_refuses_a_model_pick() {
    let server = start_with(GrantChoices::AgentDecides {
        model: summary("agent-model"),
    })
    .await;
    let user = seed_user(&server).await;
    let agent = seed_agent(&server, user).await;
    let sid = seed_chat(&server, user, agent).await;

    let res = put_pick(
        &server,
        &token(user, false),
        &sid,
        json!({"model": "agent-model"}),
    )
    .await;
    assert_eq!(res.status(), 409);
    assert_eq!(
        res.json::<Value>().await.unwrap()["code"],
        "model_decided_elsewhere"
    );

    let res = put_pick(
        &server,
        &token(user, false),
        &sid,
        json!({"effort": "high"}),
    )
    .await;
    assert_eq!(res.status(), 200);

    let view = read_pick(&server, user, &sid).await;
    assert_eq!(view["decided_by"], "agent");
    assert_eq!(view["models"], json!([]));
    assert_eq!(view["default"]["model"], "agent-model");
    assert_eq!(view["pick"]["effort"], "high");

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn someone_elses_chat_is_not_found() {
    let server = start_with(open_to_a_and_b()).await;
    let owner = seed_user(&server).await;
    let other = seed_user(&server).await;
    let admin = seed_user(&server).await;
    let agent = seed_agent(&server, owner).await;
    let sid = seed_chat(&server, owner, agent).await;
    let path = format!("/api/chat/sessions/{sid}/model");

    for (who, superuser) in [(other, false), (admin, true)] {
        let res = server
            .client
            .get(server.url(&path))
            .bearer_auth(token(who, superuser))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 404, "GET, superuser={superuser}");

        let res = put_pick(
            &server,
            &token(who, superuser),
            &sid,
            json!({"model": "model-b"}),
        )
        .await;
        assert_eq!(res.status(), 404, "PUT, superuser={superuser}");
    }
    assert_eq!(
        read_pick(&server, owner, &sid).await["pick"]["model"],
        Value::Null,
        "a refused PUT stores nothing"
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn no_grants_means_nothing_to_pick() {
    // The default host grants nothing.
    let server = TestServer::start().await;
    let user = seed_user(&server).await;
    let agent = seed_agent(&server, user).await;
    let sid = seed_chat(&server, user, agent).await;

    let view = read_pick(&server, user, &sid).await;
    assert_eq!(view["decided_by"], "none");
    assert_eq!(view["models"], json!([]));
    assert_eq!(view["default"], Value::Null);

    let res = put_pick(
        &server,
        &token(user, false),
        &sid,
        json!({"model": "model-a"}),
    )
    .await;
    assert_eq!(res.status(), 409);
    assert_eq!(
        res.json::<Value>().await.unwrap()["code"],
        "model_decided_elsewhere"
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_new_chat_can_start_with_a_pick() {
    let server = start_with(open_to_a_and_b()).await;
    let user = seed_user(&server).await;
    let agent = seed_agent(&server, user).await;

    // Before the chat exists, the options are the same view with an empty pick.
    let res = get(
        &server,
        user,
        &format!("/api/chat/model-options?agent_id={agent}"),
    )
    .await;
    assert_eq!(res.status(), 200);
    let options = res.json::<Value>().await.unwrap()["data"].clone();
    assert_eq!(options["decided_by"], "you");
    assert_eq!(
        options["pick"],
        json!({"model": null, "effort": null, "model_available": true})
    );

    let res = create_chat(
        &server,
        user,
        json!({"agent_id": agent.to_string(), "model": "model-b", "effort": "low"}),
    )
    .await;
    assert_eq!(res.status(), 201, "{:?}", res.text().await);
    let created = res.json::<Value>().await.unwrap();
    let sid = created["data"]["session_id"].as_str().unwrap();

    let (model, effort): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT desired_model, desired_effort FROM chat_sessions WHERE session_id = $1",
    )
    .bind(sid)
    .fetch_one(&server.db)
    .await
    .unwrap();
    assert_eq!(model.as_deref(), Some("model-b"));
    assert_eq!(effort.as_deref(), Some("low"));
    assert_eq!(
        read_pick(&server, user, sid).await["pick"]["model"],
        "model-b"
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn an_effort_outside_the_three_is_refused() {
    let server = start_with(open_to_a_and_b()).await;
    let user = seed_user(&server).await;
    let agent = seed_agent(&server, user).await;
    let sid = seed_chat(&server, user, agent).await;

    let res = put_pick(
        &server,
        &token(user, false),
        &sid,
        json!({"effort": "extreme"}),
    )
    .await;
    assert_eq!(res.status(), 400);
    assert_eq!(res.json::<Value>().await.unwrap()["code"], "invalid_effort");

    let res = create_chat(
        &server,
        user,
        json!({"agent_id": agent.to_string(), "effort": "extreme"}),
    )
    .await;
    assert_eq!(res.status(), 400);
    assert_eq!(res.json::<Value>().await.unwrap()["code"], "invalid_effort");

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_coding_chat_offers_efforts_and_only_its_dialects_models() {
    let openai = GrantSummary {
        provider: "openai".into(),
        model: "gpt-x".into(),
    };
    let server = start_with(GrantChoices::Open {
        models: vec![summary("model-a"), openai],
        default: summary("model-a"),
    })
    .await;
    let user = seed_user(&server).await;
    let models_of = |view: &Value| -> Vec<String> {
        view["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["model"].as_str().unwrap().to_owned())
            .collect()
    };

    // Codex speaks the OpenAI dialect: its chat offers the OpenAI model and the efforts.
    let codex = seed_harness_agent(&server, user, "codex").await;
    let sid = seed_chat(&server, user, codex).await;
    let view = read_pick(&server, user, &sid).await;
    assert_eq!(models_of(&view), ["gpt-x"]);
    assert_eq!(view["efforts"], json!(["low", "medium", "high"]));

    // A model of the other dialect is not one it may pick.
    let res = put_pick(
        &server,
        &token(user, false),
        &sid,
        json!({"model": "model-a"}),
    )
    .await;
    assert_eq!(res.status(), 409);
    let res = put_pick(
        &server,
        &token(user, false),
        &sid,
        json!({"model": "gpt-x"}),
    )
    .await;
    assert_eq!(res.status(), 200);

    // Claude Code speaks the Anthropic one.
    let claude = seed_harness_agent(&server, user, "claude-code").await;
    let view = read_pick(&server, user, &seed_chat(&server, user, claude).await).await;
    assert_eq!(models_of(&view), ["model-a"]);
    assert_eq!(view["efforts"], json!(["low", "medium", "high"]));

    // OpenCode speaks the OpenAI dialect too but has no effort setting; a framework agent is no
    // harness, so nothing is filtered and no effort is offered.
    let opencode = seed_harness_agent(&server, user, "opencode").await;
    let view = read_pick(&server, user, &seed_chat(&server, user, opencode).await).await;
    assert_eq!(models_of(&view), ["gpt-x"]);
    assert_eq!(view["efforts"], json!([]));

    let plain = seed_agent(&server, user).await;
    let view = read_pick(&server, user, &seed_chat(&server, user, plain).await).await;
    assert_eq!(models_of(&view), ["model-a", "gpt-x"]);
    assert_eq!(view["efforts"], json!([]));

    server.cleanup().await;
}
