//! `PATCH /api/agents/llm-config`: one of the caller's configs for several agents, through the production
//! router. Every named agent changes or none does. An agent the caller owns gets the config attached; an
//! agent someone shared with them gets it as the caller's own choice (`agent_user_llm_configs`).
//!
//! Requires infra (Postgres, Redis, S3):
//!   cargo test -p nasiko-server --test agent_llm_config_batch -- --test-threads=1

mod common;

use reqwest::StatusCode;
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

/// `(user_id, agent_id, llm_config_id)`: one row of `agent_user_llm_configs`.
type Choice = (Uuid, Uuid, Uuid);

async fn seed_user(server: &common::TestServer, name: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO users (username, email) VALUES ($1, $2) RETURNING id")
        .bind(name)
        .bind(format!("{name}@llm-config-batch.local"))
        .fetch_one(&server.db)
        .await
        .unwrap()
}

/// An agent that already carries a model pin, so a test can see the batch clear it. A public one is
/// shared with everyone; a private one is its owner's alone.
async fn seed_agent(server: &common::TestServer, owner: Uuid, name: &str, is_public: bool) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, image, status, pinned_model, is_public) \
         VALUES ($1, $2, 'img:1', 'running', 'gpt-4o', $3) RETURNING id",
    )
    .bind(name)
    .bind(owner)
    .bind(is_public)
    .fetch_one(&server.db)
    .await
    .unwrap()
}

async fn seed_config(server: &common::TestServer, owner: Uuid, name: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO llm_configs (created_by, name, provider, model) \
         VALUES ($1, $2, 'openai', 'gpt-4o-mini') RETURNING id",
    )
    .bind(owner)
    .bind(name)
    .fetch_one(&server.db)
    .await
    .unwrap()
}

/// Each agent's `(llm_config_id, pinned_model)`, in the order asked.
async fn routing(
    server: &common::TestServer,
    agents: &[Uuid],
) -> Vec<(Option<Uuid>, Option<String>)> {
    let mut out = Vec::new();
    for agent in agents {
        out.push(
            sqlx::query_as("SELECT llm_config_id, pinned_model FROM agents WHERE id = $1")
                .bind(agent)
                .fetch_one(&server.db)
                .await
                .unwrap(),
        );
    }
    out
}

async fn choices(server: &common::TestServer) -> Vec<Choice> {
    sqlx::query_as(
        "SELECT user_id, agent_id, llm_config_id FROM agent_user_llm_configs ORDER BY user_id, agent_id",
    )
    .fetch_all(&server.db)
    .await
    .unwrap()
}

async fn patch(server: &common::TestServer, who: Uuid, body: Value) -> (StatusCode, String) {
    let url = server.url("/api/agents/llm-config");
    let response = common::as_member(server.client.patch(url), &who.to_string(), "u")
        .json(&body)
        .send()
        .await
        .unwrap();
    (response.status(), response.text().await.unwrap())
}

fn untouched() -> (Option<Uuid>, Option<String>) {
    (None, Some("gpt-4o".into()))
}

fn data(body: &str) -> Value {
    serde_json::from_str::<Value>(body).unwrap()["data"].clone()
}

#[tokio::test]
#[serial]
async fn a_batch_attaches_one_config_to_every_agent_and_clears_their_pins() {
    let server = common::TestServer::start().await;
    let owner = seed_user(&server, "batch-owner").await;
    let agents = [
        seed_agent(&server, owner, "one", false).await,
        seed_agent(&server, owner, "two", false).await,
    ];
    let config = seed_config(&server, owner, "shared").await;

    // A repeated id is one agent.
    let (status, body) = patch(
        &server,
        owner,
        json!({ "agent_ids": [agents[0], agents[1], agents[0]], "llm_config_id": config }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let data = data(&body);
    assert_eq!(data["llm_config_id"], json!(config));
    assert_eq!(data["agent_ids"].as_array().unwrap().len(), 2);
    assert_eq!(data["shared_agent_ids"], json!([]));
    assert_eq!(
        routing(&server, &agents).await,
        vec![(Some(config), None); 2]
    );
    assert!(choices(&server).await.is_empty());

    // null detaches them all.
    let (status, body) = patch(
        &server,
        owner,
        json!({ "agent_ids": agents, "llm_config_id": null }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(routing(&server, &agents).await, vec![(None, None); 2]);
}

#[tokio::test]
#[serial]
async fn one_call_sets_the_callers_own_agents_and_their_choice_for_shared_ones() {
    let server = common::TestServer::start().await;
    let caller = seed_user(&server, "batch-caller").await;
    let other = seed_user(&server, "batch-other").await;
    let mine = seed_agent(&server, caller, "mine", false).await;
    let shared = [
        seed_agent(&server, other, "shared-one", true).await,
        seed_agent(&server, other, "shared-two", true).await,
    ];
    let config = seed_config(&server, caller, "mine").await;
    let earlier = seed_config(&server, caller, "earlier").await;
    // An earlier choice for one of them is replaced, not duplicated.
    sqlx::query(
        "INSERT INTO agent_user_llm_configs (user_id, agent_id, llm_config_id) VALUES ($1, $2, $3)",
    )
    .bind(caller)
    .bind(shared[0])
    .bind(earlier)
    .execute(&server.db)
    .await
    .unwrap();

    let (status, body) = patch(
        &server,
        caller,
        json!({ "agent_ids": [mine, shared[0], shared[1]], "llm_config_id": config }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let mut named: Vec<Uuid> =
        serde_json::from_value(data(&body)["shared_agent_ids"].clone()).unwrap();
    named.sort_unstable();
    let mut want = shared.to_vec();
    want.sort_unstable();
    assert_eq!(named, want);
    // The caller's agent carries the config; someone else's agent is not touched, only the caller's choice.
    assert_eq!(routing(&server, &[mine]).await, vec![(Some(config), None)]);
    assert_eq!(routing(&server, &shared).await, vec![untouched(); 2]);
    let mut chosen = choices(&server).await;
    chosen.sort_unstable();
    let mut expected: Vec<Choice> = shared.iter().map(|a| (caller, *a, config)).collect();
    expected.sort_unstable();
    assert_eq!(chosen, expected);

    // null clears both kinds, and succeeds again when nothing is set.
    for _ in 0..2 {
        let (status, body) = patch(
            &server,
            caller,
            json!({ "agent_ids": [mine, shared[0], shared[1]], "llm_config_id": null }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(routing(&server, &[mine]).await, vec![(None, None)]);
        assert!(choices(&server).await.is_empty());
    }
}

#[tokio::test]
#[serial]
async fn a_superusers_batch_on_another_owners_agent_is_their_own_choice_for_it() {
    let server = common::TestServer::start().await;
    let admin = seed_user(&server, "batch-admin").await;
    let other = seed_user(&server, "batch-other").await;
    // Private: a superuser may use any agent.
    let theirs = seed_agent(&server, other, "theirs", false).await;
    let config = seed_config(&server, admin, "admins").await;

    let url = server.url("/api/agents/llm-config");
    let response = common::as_superuser(server.client.patch(url), &admin.to_string(), "admin")
        .json(&json!({ "agent_ids": [theirs], "llm_config_id": config }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(routing(&server, &[theirs]).await, vec![untouched()]);
    assert_eq!(choices(&server).await, vec![(admin, theirs, config)]);
}

#[tokio::test]
#[serial]
async fn a_refused_batch_changes_no_agent() {
    let server = common::TestServer::start().await;
    let owner = seed_user(&server, "batch-owner").await;
    let other = seed_user(&server, "batch-other").await;
    let mine = seed_agent(&server, owner, "mine", false).await;
    let shared = seed_agent(&server, other, "shared", true).await;
    let private = seed_agent(&server, other, "private", false).await;
    let config = seed_config(&server, owner, "mine").await;
    let their_config = seed_config(&server, other, "theirs").await;
    let deleted_config = seed_config(&server, owner, "deleted").await;
    sqlx::query("UPDATE llm_configs SET deleted_at = now() WHERE id = $1")
        .bind(deleted_config)
        .execute(&server.db)
        .await
        .unwrap();
    let too_many: Vec<Uuid> = (0..201).map(|_| Uuid::new_v4()).collect();

    let refused = [
        // An agent of someone else's that is not shared: it reads as missing, and the two the caller
        // could change stay as they were.
        (
            json!({ "agent_ids": [mine, shared, private], "llm_config_id": config }),
            StatusCode::NOT_FOUND,
            "agent not found",
        ),
        // A config the caller did not create, for their own agent and for a shared one.
        (
            json!({ "agent_ids": [mine, shared], "llm_config_id": their_config }),
            StatusCode::BAD_REQUEST,
            "llm config not found",
        ),
        // A config the caller deleted.
        (
            json!({ "agent_ids": [mine, shared], "llm_config_id": deleted_config }),
            StatusCode::BAD_REQUEST,
            "llm config not found",
        ),
        // An agent that does not exist.
        (
            json!({ "agent_ids": [mine, Uuid::new_v4()], "llm_config_id": config }),
            StatusCode::NOT_FOUND,
            "agent not found",
        ),
        // An omitted config is not a clear.
        (
            json!({ "agent_ids": [mine] }),
            StatusCode::BAD_REQUEST,
            "llm_config_id is required: a config id, or null to clear",
        ),
        (
            json!({ "agent_ids": [], "llm_config_id": config }),
            StatusCode::BAD_REQUEST,
            "agent_ids must name 1 to 200 agents",
        ),
        (
            json!({ "agent_ids": too_many, "llm_config_id": config }),
            StatusCode::BAD_REQUEST,
            "agent_ids must name 1 to 200 agents",
        ),
    ];
    for (body, want, text) in refused {
        let (status, got) = patch(&server, owner, body.clone()).await;
        assert_eq!(status, want, "request: {body}, body: {got}");
        assert_eq!(got, text, "request: {body}");
    }
    assert_eq!(
        routing(&server, &[mine, shared, private]).await,
        vec![untouched(); 3]
    );
    assert!(choices(&server).await.is_empty());
}
