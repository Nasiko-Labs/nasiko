//! Integration tests for session modes over HTTP: `GET /api/sessions/{id}/modes`,
//! `PUT /api/sessions/{id}/mode`, an agent's `max_session_mode` cap (`PUT /api/agents/{id}`), the
//! constraint on `chat_sessions.desired_mode`, and the harness catalog's seeded `mode_map`.
//!
//! Requires infra (Postgres :5432, Redis, S3); skips when Postgres is unreachable:
//!   cargo test -p nasiko-server --test session_modes_api -- --test-threads=1

mod common;

use chrono::{DateTime, Utc};
use nasiko_server::coding::modes::mapping::ModeMap;
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

async fn init_admin(server: &common::TestServer) -> String {
    let body: Value = server
        .client
        .post(server.url("/api/auth/initialize-admin"))
        .json(&json!({"username": "admin", "email": "admin@test.local"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    body["user_id"].as_str().unwrap().to_owned()
}

async fn create_member(server: &common::TestServer, admin_id: &str) -> String {
    let body: Value = common::as_superuser(
        server.client.post(server.url("/api/users")),
        admin_id,
        "admin",
    )
    .json(&json!({"username": "bob", "email": "bob@test.local"}))
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    body["id"].as_str().unwrap().to_owned()
}

/// A started server that can run sessions (they need `AGENT_JWT_SECRET`), with an admin.
async fn server_with_admin() -> (common::TestServer, String) {
    let server =
        common::TestServer::start_with(|c| c.agent_jwt_secret = "session-modes-secret".into())
            .await;
    let admin = init_admin(&server).await;
    (server, admin)
}

async fn create_session(server: &common::TestServer, admin: &str, harness: &str) -> String {
    let resp = common::as_superuser(
        server.client.post(server.url("/api/sessions")),
        admin,
        "admin",
    )
    .json(&json!({ "harness": harness }))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 201);
    let body: Value = resp.json().await.unwrap();
    body["data"]["session_id"].as_str().unwrap().to_owned()
}

async fn get_modes(server: &common::TestServer, admin: &str, sid: &str) -> Value {
    let resp = common::as_superuser(
        server
            .client
            .get(server.url(&format!("/api/sessions/{sid}/modes"))),
        admin,
        "admin",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    resp.json::<Value>().await.unwrap()["data"].clone()
}

async fn put_mode(
    server: &common::TestServer,
    admin: &str,
    sid: &str,
    mode: &str,
) -> reqwest::Response {
    common::as_superuser(
        server
            .client
            .put(server.url(&format!("/api/sessions/{sid}/mode"))),
        admin,
        "admin",
    )
    .json(&json!({ "mode": mode }))
    .send()
    .await
    .unwrap()
}

/// The admin's own harness agent for `harness`, the agent the admin's sessions of it belong to;
/// created as opening their first session of it would.
async fn harness_agent_id(server: &common::TestServer, harness: &str) -> Uuid {
    let admin: Uuid = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
        .fetch_one(&server.db)
        .await
        .unwrap();
    let harness = nasiko_server::sessions::HarnessCatalog::new(server.db.clone())
        .get(harness)
        .await
        .unwrap()
        .expect("the catalog lists the harness");
    nasiko_server::sessions::own_agent::ensure(
        &server.db,
        admin,
        &harness,
        &server.state.config.harness_image_prefix,
    )
    .await
    .unwrap()
}

async fn set_cap(server: &common::TestServer, admin: &str, harness: &str, cap: impl Into<Value>) {
    let cap: Value = cap.into();
    let agent = harness_agent_id(server, harness).await;
    let resp = common::as_superuser(
        server
            .client
            .put(server.url(&format!("/api/agents/{agent}"))),
        admin,
        "admin",
    )
    .json(&json!({ "max_session_mode": cap }))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
}

fn mode_names(canonical: &Value) -> Vec<String> {
    canonical
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["mode"].as_str().unwrap().to_owned())
        .collect()
}

fn enabled(canonical: &Value) -> Vec<bool> {
    canonical
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["enabled"].as_bool().unwrap())
        .collect()
}

async fn code_of(resp: reqwest::Response) -> String {
    resp.json::<Value>().await.unwrap()["code"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
#[serial]
async fn a_session_that_never_picked_runs_in_ask_and_auto_is_off_for_picks() {
    let (server, admin) = server_with_admin().await;
    let sid = create_session(&server, &admin, "claude-code").await;

    let modes = get_modes(&server, &admin, &sid).await;
    assert!(modes["desired"].is_null());
    assert!(
        modes.get("managed").is_none(),
        "every session is held to a mode"
    );
    assert_eq!(modes["effective"], "ask", "no pick: ask");
    assert_eq!(
        modes["ceiling"], "auto_edit",
        "auto is off until an administrator allows it"
    );
    assert_eq!(
        mode_names(&modes["canonical"]),
        ["plan", "ask", "auto_edit", "auto"]
    );
    assert_eq!(enabled(&modes["canonical"]), [true, true, true, false]);
    assert_eq!(
        modes["agent_modes"],
        json!([]),
        "nothing advertised before a turn"
    );
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn picking_a_mode_applies_at_the_next_turn_and_leaves_the_lease_alone() {
    let (server, admin) = server_with_admin().await;
    let sid = create_session(&server, &admin, "opencode").await;
    // Opening the session starts its sandbox under the lease; let it finish first.
    after_the_start(&server, &sid).await;
    let lease = |server: &common::TestServer, sid: String| {
        let db = server.db.clone();
        async move {
            sqlx::query_as::<_, (Option<String>, i64, Option<DateTime<Utc>>, String)>(
                "SELECT turn_owner, turn_fence, lease_expires_at, runtime_state \
                 FROM chat_sessions WHERE session_id = $1",
            )
            .bind(sid)
            .fetch_one(&db)
            .await
            .unwrap()
        }
    };
    let before = lease(&server, sid.clone()).await;

    let resp = put_mode(&server, &admin, &sid, "ask").await;
    assert_eq!(resp.status(), 200);
    let data = resp.json::<Value>().await.unwrap()["data"].clone();
    assert_eq!(data["desired"], "ask");
    assert_eq!(data["effective"], "ask");
    assert_eq!(data["applies"], "next_turn");

    // A running turn's heartbeat is fenced on these columns: picking a mode must not move them.
    assert_eq!(lease(&server, sid.clone()).await, before);

    let modes = get_modes(&server, &admin, &sid).await;
    assert_eq!(modes["desired"], "ask");
    assert_eq!(modes["effective"], "ask");

    let session: Value = common::as_superuser(
        server
            .client
            .get(server.url(&format!("/api/sessions/{sid}"))),
        &admin,
        "admin",
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(session["data"]["desired_mode"], "ask");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_name_that_is_no_mode_is_a_400_with_a_stable_code() {
    let (server, admin) = server_with_admin().await;
    let sid = create_session(&server, &admin, "claude-code").await;

    let resp = put_mode(&server, &admin, &sid, "turbo").await;
    assert_eq!(resp.status(), 400);
    assert_eq!(code_of(resp).await, "unknown_mode");
    let modes = get_modes(&server, &admin, &sid).await;
    assert!(modes["desired"].is_null(), "a refused pick stores nothing");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_mode_above_the_agents_cap_is_refused_and_shown_as_disabled() {
    let (server, admin) = server_with_admin().await;
    set_cap(&server, &admin, "claude-code", "ask").await;
    let sid = create_session(&server, &admin, "claude-code").await;

    let refused = put_mode(&server, &admin, &sid, "auto_edit").await;
    assert_eq!(refused.status(), 403);
    assert_eq!(code_of(refused).await, "mode_above_ceiling");
    assert_eq!(put_mode(&server, &admin, &sid, "ask").await.status(), 200);

    let modes = get_modes(&server, &admin, &sid).await;
    assert_eq!(modes["ceiling"], "ask");
    assert_eq!(enabled(&modes["canonical"]), [true, true, false, false]);
    assert_eq!(modes["canonical"][3]["reason"], "above_ceiling");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_cap_below_the_default_holds_a_session_that_never_picked() {
    let (server, admin) = server_with_admin().await;
    set_cap(&server, &admin, "claude-code", "plan").await;
    let sid = create_session(&server, &admin, "claude-code").await;

    let modes = get_modes(&server, &admin, &sid).await;
    assert!(modes["desired"].is_null());
    assert_eq!(modes["effective"], "plan");
    server.cleanup().await;
}

/// An administrator allowing `auto` lets a user pick it; a session that picked nothing still runs
/// below it.
#[tokio::test]
#[serial]
async fn allowing_auto_does_not_put_a_session_that_never_picked_into_it() {
    let (server, admin) = server_with_admin().await;
    set_cap(&server, &admin, "claude-code", "auto").await;
    let sid = create_session(&server, &admin, "claude-code").await;

    let modes = get_modes(&server, &admin, &sid).await;
    assert_eq!(modes["ceiling"], "auto");
    assert_eq!(modes["effective"], "ask");
    assert_eq!(put_mode(&server, &admin, &sid, "auto").await.status(), 200);
    assert_eq!(get_modes(&server, &admin, &sid).await["effective"], "auto");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn the_cap_is_validated_and_a_member_may_not_set_it() {
    let (server, admin) = server_with_admin().await;
    let bob = create_member(&server, &admin).await;
    let agent = harness_agent_id(&server, "opencode").await;
    let url = server.url(&format!("/api/agents/{agent}"));

    let invalid = common::as_superuser(server.client.put(&url), &admin, "admin")
        .json(&json!({ "max_session_mode": "turbo" }))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 400);
    assert_eq!(code_of(invalid).await, "unknown_mode");

    let member = common::as_member(server.client.put(&url), &bob, "bob")
        .json(&json!({ "max_session_mode": "plan" }))
        .send()
        .await
        .unwrap();
    assert_eq!(member.status(), 403);

    set_cap(&server, &admin, "opencode", "auto_edit").await;
    let detail: Value = common::as_superuser(server.client.get(&url), &admin, "admin")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["data"]["max_session_mode"], "auto_edit");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn someone_elses_session_is_a_404_for_both_routes() {
    let (server, admin) = server_with_admin().await;
    let bob = create_member(&server, &admin).await;
    let sid = create_session(&server, &admin, "claude-code").await;

    let read = common::as_member(
        server
            .client
            .get(server.url(&format!("/api/sessions/{sid}/modes"))),
        &bob,
        "bob",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(read.status(), 404);
    assert_eq!(code_of(read).await, "session_not_found");

    let write = common::as_member(
        server
            .client
            .put(server.url(&format!("/api/sessions/{sid}/mode"))),
        &bob,
        "bob",
    )
    .json(&json!({ "mode": "plan" }))
    .send()
    .await
    .unwrap();
    assert_eq!(write.status(), 404);
    let own = get_modes(&server, &admin, &sid).await;
    assert!(
        own["desired"].is_null(),
        "the owner's session was not touched"
    );
    server.cleanup().await;
}

/// What a turn would have stored: the modes Claude Code's adapter advertises.
async fn advertise(server: &common::TestServer, sid: &str, modes: Value) {
    sqlx::query("UPDATE chat_sessions SET available_modes = $2 WHERE session_id = $1")
        .bind(sid)
        .bind(modes)
        .execute(&server.db)
        .await
        .unwrap();
}

#[tokio::test]
#[serial]
async fn an_agents_own_mode_can_be_picked_once_advertised_and_counts_as_what_it_maps_to() {
    let (server, admin) = server_with_admin().await;
    let sid = create_session(&server, &admin, "claude-code").await;
    advertise(
        &server,
        &sid,
        json!([
            { "id": "default", "name": "Default", "description": null },
            { "id": "plan", "name": "Plan", "description": null },
            { "id": "bypassPermissions", "name": "Bypass", "description": null }
        ]),
    )
    .await;

    let modes = get_modes(&server, &admin, &sid).await;
    let by_id = |id: &str| {
        modes["agent_modes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(by_id("plan")["counts_as"], "plan");
    assert_eq!(by_id("bypassPermissions")["counts_as"], "auto");
    assert_eq!(by_id("plan")["selectable"], true);

    let picked = put_mode(&server, &admin, &sid, "agent:plan").await;
    assert_eq!(picked.status(), 200);
    assert_eq!(
        picked.json::<Value>().await.unwrap()["data"]["effective"],
        "plan"
    );

    let unknown = put_mode(&server, &admin, &sid, "agent:nope").await;
    assert_eq!(unknown.status(), 400);
    assert_eq!(code_of(unknown).await, "unknown_agent_mode");

    // `default` stands for both ask and auto_edit; the gate holds it to the stricter.
    let shared = put_mode(&server, &admin, &sid, "agent:default").await;
    assert_eq!(shared.status(), 200);
    assert_eq!(
        shared.json::<Value>().await.unwrap()["data"]["effective"],
        "ask"
    );
    server.cleanup().await;
}

/// Turn HITL on for the admin's own harness agent, as its owner would.
async fn set_hitl(server: &common::TestServer, harness: &str, on: bool) {
    let agent = harness_agent_id(server, harness).await;
    sqlx::query("UPDATE agents SET hitl_enabled = $2 WHERE id = $1")
        .bind(agent)
        .bind(on)
        .execute(&server.db)
        .await
        .unwrap();
}

#[tokio::test]
#[serial]
async fn auto_is_off_by_default_on_an_agent_that_asks_a_person() {
    let (server, admin) = server_with_admin().await;
    set_hitl(&server, "claude-code", true).await;
    let sid = create_session(&server, &admin, "claude-code").await;

    let modes = get_modes(&server, &admin, &sid).await;
    assert_eq!(modes["ceiling"], "ask", "no cap: what HITL already allows");
    assert_eq!(enabled(&modes["canonical"]), [true, true, false, false]);
    for looser in ["auto_edit", "auto"] {
        let refused = put_mode(&server, &admin, &sid, looser).await;
        assert_eq!(refused.status(), 403, "{looser}");
        assert_eq!(code_of(refused).await, "mode_above_ceiling");
    }
    assert!(get_modes(&server, &admin, &sid).await["desired"].is_null());

    // An administrator can still allow it, and clearing the cap restores the default.
    set_cap(&server, &admin, "claude-code", "auto").await;
    assert_eq!(put_mode(&server, &admin, &sid, "auto").await.status(), 200);
    assert_eq!(get_modes(&server, &admin, &sid).await["effective"], "auto");
    set_cap(&server, &admin, "claude-code", Value::Null).await;
    let held = get_modes(&server, &admin, &sid).await;
    assert_eq!(held["ceiling"], "ask");
    assert_eq!(
        held["effective"], "ask",
        "a stored auto is held to the default"
    );
    server.cleanup().await;
}

/// The cap binds the agent's owner: a member who owns the agent cannot set it; a workspace admin can.
#[tokio::test]
#[serial]
async fn a_workspace_admin_sets_the_cap_on_their_own_agent_and_a_member_owner_cannot() {
    let (server, admin) = server_with_admin().await;
    let bob = create_member(&server, &admin).await;
    let bob_id: Uuid = bob.parse().unwrap();
    let harness = nasiko_server::sessions::HarnessCatalog::new(server.db.clone())
        .get("opencode")
        .await
        .unwrap()
        .expect("the catalog lists opencode");
    let agent = nasiko_server::sessions::own_agent::ensure(
        &server.db,
        bob_id,
        &harness,
        &server.state.config.harness_image_prefix,
    )
    .await
    .unwrap();
    let url = server.url(&format!("/api/agents/{agent}"));
    let put_cap = || {
        common::as_member(server.client.put(&url), &bob, "bob")
            .json(&json!({ "max_session_mode": "auto" }))
            .send()
    };

    assert_eq!(put_cap().await.unwrap().status(), 403, "a member owner");

    sqlx::query("UPDATE users SET role = 'admin' WHERE id = $1")
        .bind(bob_id)
        .execute(&server.db)
        .await
        .unwrap();
    assert_eq!(put_cap().await.unwrap().status(), 200, "a workspace admin");
    let stored: Option<String> =
        sqlx::query_scalar("SELECT max_session_mode FROM agents WHERE id = $1")
            .bind(agent)
            .fetch_one(&server.db)
            .await
            .unwrap();
    assert_eq!(stored.as_deref(), Some("auto"));
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_superuser_can_clear_a_cap_and_a_member_cannot() {
    let (server, admin) = server_with_admin().await;
    let bob = create_member(&server, &admin).await;
    let agent = harness_agent_id(&server, "opencode").await;
    let url = server.url(&format!("/api/agents/{agent}"));
    let stored = |server: &common::TestServer| {
        let db = server.db.clone();
        async move {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT max_session_mode FROM agents WHERE id = $1",
            )
            .bind(agent)
            .fetch_one(&db)
            .await
            .unwrap()
        }
    };
    set_cap(&server, &admin, "opencode", "plan").await;
    assert_eq!(stored(&server).await.as_deref(), Some("plan"));

    let member = common::as_member(server.client.put(&url), &bob, "bob")
        .json(&json!({ "max_session_mode": null }))
        .send()
        .await
        .unwrap();
    assert_eq!(member.status(), 403);
    assert_eq!(stored(&server).await.as_deref(), Some("plan"));

    // An update that does not name the cap leaves it alone.
    let other = common::as_superuser(server.client.put(&url), &admin, "admin")
        .json(&json!({ "description": "changed" }))
        .send()
        .await
        .unwrap();
    assert_eq!(other.status(), 200);
    assert_eq!(stored(&server).await.as_deref(), Some("plan"));

    set_cap(&server, &admin, "opencode", Value::Null).await;
    assert_eq!(stored(&server).await, None);
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn an_agent_mode_cannot_be_picked_before_the_agent_has_advertised_any() {
    let (server, admin) = server_with_admin().await;
    let sid = create_session(&server, &admin, "claude-code").await;

    for pick in ["agent:plan", "agent:acceptEdtis"] {
        let resp = put_mode(&server, &admin, &sid, pick).await;
        assert_eq!(resp.status(), 409, "{pick}");
        assert_eq!(code_of(resp).await, "agent_modes_unknown");
    }
    assert!(
        get_modes(&server, &admin, &sid).await["desired"].is_null(),
        "an unchecked id is never stored"
    );
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn an_agent_mode_above_the_cap_cannot_be_picked() {
    let (server, admin) = server_with_admin().await;
    set_cap(&server, &admin, "claude-code", "ask").await;
    let sid = create_session(&server, &admin, "claude-code").await;
    advertise(
        &server,
        &sid,
        json!([{ "id": "bypassPermissions", "name": "Bypass", "description": null }]),
    )
    .await;

    let resp = put_mode(&server, &admin, &sid, "agent:bypassPermissions").await;
    assert_eq!(resp.status(), 403);
    assert_eq!(code_of(resp).await, "mode_above_ceiling");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn codex_modes_are_listed_but_cannot_be_picked() {
    let (server, admin) = server_with_admin().await;
    let sid = create_session(&server, &admin, "codex").await;
    advertise(
        &server,
        &sid,
        json!([
            { "id": "read-only", "name": "Read Only", "description": null },
            { "id": "full-access", "name": "Full Access", "description": null }
        ]),
    )
    .await;

    let modes = get_modes(&server, &admin, &sid).await;
    let listed = modes["agent_modes"].as_array().unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|m| m["selectable"] == false));
    assert!(
        listed
            .iter()
            .all(|m| m["reason"] == "agent_mode_not_selectable")
    );

    let resp = put_mode(&server, &admin, &sid, "agent:read-only").await;
    assert_eq!(resp.status(), 400);
    assert_eq!(code_of(resp).await, "agent_mode_not_selectable");
    // The four Nasiko modes work on Codex: the gate and the posture implement them.
    assert_eq!(put_mode(&server, &admin, &sid, "plan").await.status(), 200);
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn the_database_refuses_a_stored_mode_that_is_not_a_mode() {
    let (server, admin) = server_with_admin().await;
    let sid = create_session(&server, &admin, "claude-code").await;
    let set = |value: &'static str| {
        let db = server.db.clone();
        let sid = sid.clone();
        async move {
            sqlx::query("UPDATE chat_sessions SET desired_mode = $2 WHERE session_id = $1")
                .bind(sid)
                .bind(value)
                .execute(&db)
                .await
        }
    };
    assert!(set("turbo").await.is_err());
    assert!(set("agent:").await.is_err());
    assert!(set("plan").await.is_ok());
    assert!(set("agent:acceptEdits").await.is_ok());
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn the_seeded_mode_maps_parse_and_say_what_each_harness_can_do() {
    let (server, _admin) = server_with_admin().await;
    let rows: Vec<(String, Value)> =
        sqlx::query_as("SELECT id, mode_map FROM harness_catalog ORDER BY id")
            .fetch_all(&server.db)
            .await
            .unwrap();
    let map_of = |id: &str| {
        let (_, json) = rows.iter().find(|(row_id, _)| row_id == id).unwrap();
        ModeMap::from_json(json).unwrap_or_else(|e| panic!("{id}: {e}"))
    };

    // Claude Code and OpenCode map every Nasiko mode to a real agent mode: they can always be
    // put back, so their own modes may be picked.
    assert!(map_of("claude-code").resets_natively());
    assert!(map_of("opencode").resets_natively());
    // Codex's presets would loosen its ask posture, so it maps to none and lists only.
    assert!(!map_of("codex").resets_natively());
    assert!(
        !map_of("codex").is_empty(),
        "explicit nulls, not an unmapped agent"
    );

    assert_eq!(
        map_of("claude-code").canonical_for_native("bypassPermissions"),
        nasiko_types::session_mode::SessionMode::Auto
    );
    server.cleanup().await;
}

/// Open an opencode session as the admin with `body` merged into the request.
async fn open_with(server: &common::TestServer, admin: &str, body: Value) -> reqwest::Response {
    let mut request = json!({ "harness": "opencode" });
    request
        .as_object_mut()
        .unwrap()
        .extend(body.as_object().unwrap().clone());
    common::as_superuser(
        server.client.post(server.url("/api/sessions")),
        admin,
        "admin",
    )
    .json(&request)
    .send()
    .await
    .unwrap()
}

/// The session's `(desired_mode, ask_posture)` once the start of its sandbox has let go of it.
async fn after_the_start(server: &common::TestServer, sid: &str) -> (Option<String>, bool) {
    for _ in 0..100 {
        let (owner, desired, posture): (Option<String>, Option<String>, bool) = sqlx::query_as(
            "SELECT turn_owner, desired_mode, ask_posture FROM chat_sessions WHERE session_id = $1",
        )
        .bind(sid)
        .fetch_one(&server.db)
        .await
        .unwrap();
        if owner.is_none() {
            return (desired, posture);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the start never let go of the session");
}

/// A session opened in a mode is in it from the outset: the sandbox the open starts is set up for
/// it (the agent forced to ask), so its first message does not make the sandbox again.
#[tokio::test]
#[serial]
async fn a_session_opened_in_a_mode_starts_its_sandbox_set_up_for_it() {
    let (server, admin) = server_with_admin().await;
    let resp = open_with(&server, &admin, json!({ "mode": "plan" })).await;
    assert_eq!(resp.status(), 201);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["data"]["desired_mode"], "plan");
    let sid = body["data"]["session_id"].as_str().unwrap().to_owned();

    assert_eq!(
        after_the_start(&server, &sid).await,
        (Some("plan".to_owned()), true),
        "the started sandbox carries the ask posture"
    );
    let modes = get_modes(&server, &admin, &sid).await;
    assert_eq!(modes["effective"], "plan");

    // Opened without a mode, a session runs in ask, so its sandbox is
    // set up with the agent forced to ask too.
    let plain = create_session(&server, &admin, "opencode").await;
    assert_eq!(after_the_start(&server, &plain).await, (None, true));
    server.cleanup().await;
}

/// A mode the session could not be picked into refuses the open, and no session is created.
#[tokio::test]
#[serial]
async fn opening_a_session_in_a_mode_it_cannot_have_creates_nothing() {
    let (server, admin) = server_with_admin().await;
    set_cap(&server, &admin, "opencode", "ask").await;
    for (mode, status, code) in [
        ("turbo", 400, "unknown_mode"),
        ("auto", 403, "mode_above_ceiling"),
        ("agent:plan", 409, "agent_modes_unknown"),
    ] {
        let resp = open_with(&server, &admin, json!({ "mode": mode })).await;
        assert_eq!(resp.status(), status, "{mode}");
        assert_eq!(code_of(resp).await, code, "{mode}");
    }
    let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM chat_sessions")
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(sessions, 0);
    server.cleanup().await;
}

/// A user's first open of a harness is judged against the harness agent it would create (no cap,
/// approvals off), and a refused mode creates neither that agent nor a session.
#[tokio::test]
#[serial]
async fn a_refused_mode_on_a_first_open_creates_no_harness_agent() {
    let (server, admin) = server_with_admin().await;
    for (mode, status, code) in [
        ("turbo", 400, "unknown_mode"),
        ("auto", 403, "mode_above_ceiling"),
        ("agent:plan", 409, "agent_modes_unknown"),
    ] {
        let resp = open_with(&server, &admin, json!({ "mode": mode })).await;
        assert_eq!(resp.status(), status, "{mode}");
        assert_eq!(code_of(resp).await, code, "{mode}");
    }
    let count = |sql: &'static str| {
        let db = server.db.clone();
        async move {
            sqlx::query_scalar::<_, i64>(sql)
                .fetch_one(&db)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        count("SELECT count(*) FROM agents WHERE workload_kind = 'harness'").await,
        0
    );
    assert_eq!(count("SELECT count(*) FROM chat_sessions").await, 0);

    // The default ceiling lets `auto_edit` in on a first open.
    let resp = open_with(&server, &admin, json!({ "mode": "auto_edit" })).await;
    assert_eq!(resp.status(), 201);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["data"]["desired_mode"], "auto_edit");
    server.cleanup().await;
}

/// A user's own harness agent never asks a person by default, and the user controls that flag, so
/// it cannot be what keeps `auto` off: with no cap `auto` cannot be picked, on any agent, until a
/// superuser allows it.
#[tokio::test]
#[serial]
async fn auto_is_off_by_default_until_a_superuser_allows_it() {
    let (server, admin) = server_with_admin().await;
    let sid = create_session(&server, &admin, "claude-code").await;
    let refused = put_mode(&server, &admin, &sid, "auto").await;
    assert_eq!(refused.status(), 403);
    assert_eq!(code_of(refused).await, "mode_above_ceiling");
    assert_eq!(
        put_mode(&server, &admin, &sid, "auto_edit").await.status(),
        200
    );

    set_cap(&server, &admin, "claude-code", "auto").await;
    assert_eq!(put_mode(&server, &admin, &sid, "auto").await.status(), 200);
    assert_eq!(get_modes(&server, &admin, &sid).await["effective"], "auto");
    server.cleanup().await;
}
