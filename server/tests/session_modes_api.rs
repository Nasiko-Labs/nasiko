//! Integration tests for session modes over HTTP: `GET /api/sessions/{id}/modes`,
//! `PUT /api/sessions/{id}/mode`, an agent's `max_session_mode` cap (`PUT /api/agents/{id}`), the
//! constraint on `chat_sessions.desired_mode`, and each harness's own modes as `GET /api/harnesses`
//! lists them.
//!
//! Requires infra (Postgres :5432, Redis, S3); skips when Postgres is unreachable:
//!   cargo test -p nasiko-server --test session_modes_api -- --test-threads=1

mod common;

use chrono::{DateTime, Utc};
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

/// The ids of the harness modes a modes view (or a catalog entry) lists.
fn mode_ids(modes: &Value) -> Vec<String> {
    modes
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_owned())
        .collect()
}

/// Which of the listed harness modes can be picked.
fn selectable(modes: &Value) -> Vec<bool> {
    modes
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["selectable"].as_bool().unwrap())
        .collect()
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
async fn a_session_that_never_picked_runs_in_its_harness_default_and_every_mode_can_be_picked() {
    let (server, admin) = server_with_admin().await;
    let sid = create_session(&server, &admin, "claude-code").await;

    let modes = get_modes(&server, &admin, &sid).await;
    assert!(modes["desired"].is_null());
    assert!(
        modes.get("managed").is_none(),
        "every session is held to a mode"
    );
    assert_eq!(
        mode_ids(&modes["modes"]),
        ["plan", "default", "acceptEdits", "bypassPermissions"]
    );
    assert_eq!(selectable(&modes["modes"]), [true, true, true, true]);
    assert_eq!(modes["modes"][1]["name"], "Manual");
    assert_eq!(modes["modes"][1]["level"], "ask");
    assert_eq!(modes["modes"][1]["default"], true);
    assert!(modes["modes"][1]["reason"].is_null());
    assert_eq!(modes["current_mode_id"], "default", "no pick: Manual");
    assert_eq!(modes["effective"], "ask", "no pick: Manual, at ask");
    assert_eq!(
        modes["ceiling"], "auto",
        "with no cap, auto can be picked (DECISIONS #47)"
    );
    assert_eq!(
        mode_names(&modes["canonical"]),
        ["plan", "ask", "auto_edit", "auto"]
    );
    assert_eq!(enabled(&modes["canonical"]), [true, true, true, true]);
    assert_eq!(
        mode_ids(&modes["agent_modes"]),
        mode_ids(&modes["modes"]),
        "the older field lists the same modes"
    );
    server.cleanup().await;
}

/// OpenCode and Codex have no mode at ask: a session that never picked runs in their default, and a
/// level name with no mode behind it is refused.
#[tokio::test]
#[serial]
async fn each_harness_offers_its_own_modes_and_starts_in_its_default() {
    let (server, admin) = server_with_admin().await;
    for (harness, ids, default, level) in [
        (
            "opencode",
            ["plan", "auto-edit", "build"],
            "auto-edit",
            "auto_edit",
        ),
        (
            "codex",
            ["read-only", "workspace-write", "agent-full-access"],
            "workspace-write",
            "auto_edit",
        ),
    ] {
        let sid = create_session(&server, &admin, harness).await;
        let modes = get_modes(&server, &admin, &sid).await;
        assert_eq!(mode_ids(&modes["modes"]), ids, "{harness}");
        assert_eq!(modes["current_mode_id"], default, "{harness}");
        assert_eq!(modes["effective"], level, "{harness}");
        assert_eq!(modes["canonical"][1]["enabled"], false, "{harness}: ask");
        assert_eq!(
            modes["canonical"][1]["reason"], "mode_unsupported_harness",
            "{harness}"
        );
        let refused = put_mode(&server, &admin, &sid, "ask").await;
        assert_eq!(refused.status(), 400, "{harness}");
        assert_eq!(code_of(refused).await, "mode_unsupported_harness");
    }
    server.cleanup().await;
}

/// The catalog lists each harness's modes, with the level each counts as and its default.
#[tokio::test]
#[serial]
async fn the_harness_catalog_lists_each_harnesss_modes() {
    let (server, admin) = server_with_admin().await;
    let catalog: Value = common::as_superuser(
        server.client.get(server.url("/api/harnesses")),
        &admin,
        "admin",
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let harness = |id: &str| {
        catalog["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["id"] == id)
            .unwrap_or_else(|| panic!("{id} is listed"))
            .clone()
    };
    let codex = harness("codex");
    assert_eq!(
        codex["modes"][1],
        json!({
            "id": "workspace-write", "name": "Workspace access",
            "description": "Edit workspace files; ask before writing outside the workspace or \
                            accessing the network.",
            "level": "auto_edit", "default": true
        })
    );
    assert_eq!(
        mode_ids(&harness("claude-code")["modes"]),
        ["plan", "default", "acceptEdits", "bypassPermissions"]
    );
    assert_eq!(harness("opencode")["modes"][2]["level"], "auto");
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

    let resp = put_mode(&server, &admin, &sid, "plan").await;
    assert_eq!(resp.status(), 200);
    let data = resp.json::<Value>().await.unwrap()["data"].clone();
    assert_eq!(data["desired"], "plan");
    assert_eq!(data["mode_id"], "plan");
    assert_eq!(data["effective"], "plan");
    assert_eq!(data["applies"], "next_turn");

    // A running turn's heartbeat is fenced on these columns: picking a mode must not move them.
    assert_eq!(lease(&server, sid.clone()).await, before);

    let modes = get_modes(&server, &admin, &sid).await;
    assert_eq!(modes["desired"], "plan");
    assert_eq!(modes["effective"], "plan");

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
    assert_eq!(session["data"]["desired_mode"], "plan");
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
    assert_eq!(selectable(&modes["modes"]), [true, true, false, false]);
    assert_eq!(modes["modes"][3]["reason"], "above_ceiling");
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
    assert_eq!(modes["current_mode_id"], "plan");
    server.cleanup().await;
}

/// A harness whose default is above the cap runs in its loosest mode the cap allows: OpenCode has
/// nothing at ask, so an agent held to ask plans.
#[tokio::test]
#[serial]
async fn a_default_above_the_cap_runs_in_the_loosest_mode_the_cap_allows() {
    let (server, admin) = server_with_admin().await;
    set_cap(&server, &admin, "opencode", "ask").await;
    let sid = create_session(&server, &admin, "opencode").await;

    let modes = get_modes(&server, &admin, &sid).await;
    assert_eq!(modes["current_mode_id"], "plan");
    assert_eq!(modes["effective"], "plan");
    assert_eq!(selectable(&modes["modes"]), [true, false, false]);
    assert!(
        modes["warnings"][0]
            .as_str()
            .unwrap()
            .contains("at most ask"),
        "{modes}"
    );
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

#[tokio::test]
#[serial]
async fn a_harness_mode_can_be_picked_by_id_before_any_turn_and_counts_as_its_level() {
    let (server, admin) = server_with_admin().await;
    let sid = create_session(&server, &admin, "claude-code").await;

    let by_id = |modes: &Value, id: &str| {
        modes["agent_modes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .unwrap()
            .clone()
    };
    let modes = get_modes(&server, &admin, &sid).await;
    assert_eq!(by_id(&modes, "plan")["counts_as"], "plan");
    assert_eq!(by_id(&modes, "bypassPermissions")["counts_as"], "auto");

    let picked = put_mode(&server, &admin, &sid, "agent:acceptEdits").await;
    assert_eq!(picked.status(), 200);
    let data = picked.json::<Value>().await.unwrap()["data"].clone();
    assert_eq!(data["desired"], "agent:acceptEdits");
    assert_eq!(data["mode_id"], "acceptEdits");
    assert_eq!(data["effective"], "auto_edit");

    // A bare id is the same pick, stored with its prefix.
    let bare = put_mode(&server, &admin, &sid, "bypassPermissions").await;
    assert_eq!(bare.status(), 200);
    let modes = get_modes(&server, &admin, &sid).await;
    assert_eq!(modes["desired"], "agent:bypassPermissions");
    assert_eq!(modes["current_mode_id"], "bypassPermissions");
    assert_eq!(modes["effective"], "auto");

    for unknown in ["agent:nope", "agent:dontAsk"] {
        let resp = put_mode(&server, &admin, &sid, unknown).await;
        assert_eq!(resp.status(), 400, "{unknown}");
        assert_eq!(code_of(resp).await, "unknown_agent_mode");
    }
    server.cleanup().await;
}

/// A level name picks the harness's mode at that level and is stored as the name, so CLI and A2A
/// callers keep working; a stored one from before the tables reads the same way.
#[tokio::test]
#[serial]
async fn a_level_name_picks_the_harness_mode_at_that_level() {
    let (server, admin) = server_with_admin().await;
    let sid = create_session(&server, &admin, "codex").await;

    let resp = put_mode(&server, &admin, &sid, "auto").await;
    assert_eq!(resp.status(), 200);
    let data = resp.json::<Value>().await.unwrap()["data"].clone();
    assert_eq!(data["desired"], "auto");
    assert_eq!(
        data["mode_id"], "agent-full-access",
        "a bare level name is the level"
    );

    // Codex's own mode, named by its id.
    assert_eq!(
        put_mode(&server, &admin, &sid, "agent:workspace-write")
            .await
            .status(),
        200
    );
    let modes = get_modes(&server, &admin, &sid).await;
    assert_eq!(modes["current_mode_id"], "workspace-write");
    assert_eq!(modes["effective"], "auto_edit");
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
async fn a_harness_mode_above_the_cap_cannot_be_picked() {
    let (server, admin) = server_with_admin().await;
    set_cap(&server, &admin, "claude-code", "ask").await;
    let sid = create_session(&server, &admin, "claude-code").await;

    for pick in ["agent:bypassPermissions", "acceptEdits"] {
        let resp = put_mode(&server, &admin, &sid, pick).await;
        assert_eq!(resp.status(), 403, "{pick}");
        assert_eq!(code_of(resp).await, "mode_above_ceiling");
    }
    assert!(get_modes(&server, &admin, &sid).await["desired"].is_null());
    server.cleanup().await;
}

/// Codex's modes are its adapter's own, switched to every turn, each counting as its level; its
/// Auto review, where Codex's own model answers its approval requests, is not offered.
#[tokio::test]
#[serial]
async fn codex_modes_can_be_picked_and_count_as_their_level() {
    let (server, admin) = server_with_admin().await;
    let sid = create_session(&server, &admin, "codex").await;

    let resp = put_mode(&server, &admin, &sid, "agent:read-only").await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.json::<Value>().await.unwrap()["data"]["effective"],
        "plan"
    );
    assert_eq!(
        put_mode(&server, &admin, &sid, "agent-full-access")
            .await
            .status(),
        200
    );
    assert_eq!(get_modes(&server, &admin, &sid).await["effective"], "auto");
    let refused = put_mode(&server, &admin, &sid, "agent:agent").await;
    assert_eq!(refused.status(), 400);
    assert_eq!(code_of(refused).await, "unknown_agent_mode");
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

    // Opened without a mode, a session runs in OpenCode's default, auto-edit, which is below auto,
    // so its sandbox is set up with the agent forced to ask too.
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
        ("agent:auto-edit", 403, "mode_above_ceiling"),
        ("ask", 400, "mode_unsupported_harness"),
        ("agent:nope", 400, "unknown_agent_mode"),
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
        ("agent:nope", 400, "unknown_agent_mode"),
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

    // With no cap, a first open may ask for `auto` (DECISIONS #47).
    let resp = open_with(&server, &admin, json!({ "mode": "auto" })).await;
    assert_eq!(resp.status(), 201);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["data"]["desired_mode"], "auto");
    server.cleanup().await;
}

/// `POST /api/chat/sessions` with `mode` (the web's New chat) for the caller's own harness agent.
async fn open_chat(
    server: &common::TestServer,
    admin: &str,
    agent: Uuid,
    mode: &str,
) -> reqwest::Response {
    common::as_superuser(
        server.client.post(server.url("/api/chat/sessions")),
        admin,
        "admin",
    )
    .json(&json!({ "agent_id": agent.to_string(), "mode": mode }))
    .send()
    .await
    .unwrap()
}

/// The web's New chat picks one of the harness's own modes before its first message: the pick is
/// stored with the row and is the mode the session runs in; one above the cap is refused and
/// creates no session.
#[tokio::test]
#[serial]
async fn a_new_chat_is_opened_in_a_harness_mode_held_to_the_cap() {
    let (server, admin) = server_with_admin().await;
    let agent = harness_agent_id(&server, "claude-code").await;

    let resp = open_chat(&server, &admin, agent, "agent:acceptEdits").await;
    assert!(resp.status().is_success(), "{}", resp.status());
    let body: Value = resp.json().await.unwrap();
    let sid = body["data"]["session_id"].as_str().unwrap().to_owned();
    let stored: Option<String> =
        sqlx::query_scalar("SELECT desired_mode FROM chat_sessions WHERE session_id = $1")
            .bind(&sid)
            .fetch_one(&server.db)
            .await
            .unwrap();
    assert_eq!(stored.as_deref(), Some("agent:acceptEdits"));
    let modes = get_modes(&server, &admin, &sid).await;
    assert_eq!(modes["current_mode_id"], "acceptEdits");
    assert_eq!(modes["effective"], "auto_edit");

    set_cap(&server, &admin, "claude-code", "ask").await;
    let refused = open_chat(&server, &admin, agent, "agent:bypassPermissions").await;
    assert_eq!(refused.status(), 403);
    assert_eq!(code_of(refused).await, "mode_above_ceiling");
    let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM chat_sessions")
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(sessions, 1, "the refused open created nothing");
    server.cleanup().await;
}

/// A session can be opened in one of its harness's own modes: they are known without a turn.
#[tokio::test]
#[serial]
async fn a_session_can_be_opened_in_one_of_its_harness_modes() {
    let (server, admin) = server_with_admin().await;
    let resp = open_with(&server, &admin, json!({ "mode": "agent:build" })).await;
    assert_eq!(resp.status(), 201);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["data"]["desired_mode"], "agent:build");
    let sid = body["data"]["session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        after_the_start(&server, &sid).await,
        (Some("agent:build".to_owned()), false),
        "build is at auto: the agent is not forced to ask"
    );
    let modes = get_modes(&server, &admin, &sid).await;
    assert_eq!(modes["current_mode_id"], "build");
    assert_eq!(modes["effective"], "auto");
    server.cleanup().await;
}

/// With no cap `auto` can be picked (DECISIONS #47: everything then runs inside the session's
/// sandbox); a superuser can still keep it off with a cap below it.
#[tokio::test]
#[serial]
async fn auto_can_be_picked_by_default_and_a_superuser_can_keep_it_off() {
    let (server, admin) = server_with_admin().await;
    let sid = create_session(&server, &admin, "claude-code").await;
    assert_eq!(put_mode(&server, &admin, &sid, "auto").await.status(), 200);
    assert_eq!(get_modes(&server, &admin, &sid).await["effective"], "auto");

    set_cap(&server, &admin, "claude-code", "auto_edit").await;
    let refused = put_mode(&server, &admin, &sid, "auto").await;
    assert_eq!(refused.status(), 403);
    assert_eq!(code_of(refused).await, "mode_above_ceiling");
    assert_eq!(
        put_mode(&server, &admin, &sid, "auto_edit").await.status(),
        200
    );
    server.cleanup().await;
}
