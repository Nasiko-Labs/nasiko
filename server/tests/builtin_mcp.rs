//! `GET/PUT /api/settings/mcp-catalog`: who may use it, how a built-in server is switched off
//! and on again by its public grant, and the logo a server at a built-in URL takes.
//!
//! Registering a server calls the vendor, so these tests seed the connector rows directly and
//! only switch servers that are already registered.
//!
//!   cargo test -p nasiko-server --test builtin_mcp -- --test-threads=1

mod common;

use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

use nasiko_mcp_gateway::builtin_catalog::BUILTIN_MCP;

const LINEAR_URL: &str = "https://mcp.linear.app/mcp";

async fn start() -> (common::TestServer, String) {
    let server = common::TestServer::start_with(|c| c.builtin_mcp_catalog = true).await;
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
    let admin = body["user_id"].as_str().unwrap().to_string();
    (server, admin)
}

/// The built-in Linear as boot leaves it: the admin's connector recorded as the built-in, switched on
/// and shared with everyone when `shared`, else switched off.
async fn seed_linear(server: &common::TestServer, admin: &str, shared: bool) -> Uuid {
    let id = insert_connector(server, admin, "linear", Some(LINEAR_URL)).await;
    record_builtin(server, "linear", id, shared).await;
    if shared {
        share_publicly(server, admin, id).await;
    }
    id
}

/// A connector the admin made themselves, never recorded as a built-in.
async fn insert_connector(
    server: &common::TestServer,
    admin: &str,
    name: &str,
    url: Option<&str>,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mcp_connectors (provider_type, owner_id, name, url, auth_type) \
         VALUES ('mcp_server', $1, $2, $3, 'oauth2') RETURNING id",
    )
    .bind(admin.parse::<Uuid>().unwrap())
    .bind(name)
    .bind(url)
    .fetch_one(&server.db)
    .await
    .unwrap()
}

async fn record_builtin(server: &common::TestServer, slug: &str, id: Uuid, enabled: bool) {
    sqlx::query(
        "INSERT INTO mcp_builtin_connectors (slug, connector_id, enabled) VALUES ($1, $2, $3)",
    )
    .bind(slug)
    .bind(id)
    .bind(enabled)
    .execute(&server.db)
    .await
    .unwrap();
}

async fn share_publicly(server: &common::TestServer, admin: &str, id: Uuid) {
    sqlx::query(
        "INSERT INTO mcp_connector_grants (connector_id, grant_type, grantee_id, granted_by) \
         VALUES ($1, 'public', '*', $2)",
    )
    .bind(id)
    .bind(admin.parse::<Uuid>().unwrap())
    .execute(&server.db)
    .await
    .unwrap();
}

async fn is_public(server: &common::TestServer, id: Uuid) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM mcp_connector_grants \
         WHERE connector_id = $1 AND grant_type = 'public')",
    )
    .bind(id)
    .fetch_one(&server.db)
    .await
    .unwrap()
}

async fn list(server: &common::TestServer, admin: &str) -> Vec<Value> {
    common::as_superuser(
        server.client.get(server.url("/api/settings/mcp-catalog")),
        admin,
        "admin",
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap()
}

async fn put(server: &common::TestServer, admin: &str, slug: &str, enabled: bool) -> (u16, Value) {
    let res = common::as_superuser(
        server
            .client
            .put(server.url(&format!("/api/settings/mcp-catalog/{slug}"))),
        admin,
        "admin",
    )
    .json(&json!({ "enabled": enabled }))
    .send()
    .await
    .unwrap();
    let status = res.status().as_u16();
    (status, res.json().await.unwrap_or(Value::Null))
}

fn entry<'a>(servers: &'a [Value], slug: &str) -> &'a Value {
    servers
        .iter()
        .find(|s| s["slug"] == slug)
        .unwrap_or_else(|| panic!("{slug} is not listed"))
}

#[tokio::test]
#[serial]
async fn only_a_workspace_admin_can_read_or_change_it() {
    let (server, admin) = start().await;
    let member = new_member(&server, "m").await;

    let read = common::as_member(
        server.client.get(server.url("/api/settings/mcp-catalog")),
        &member,
        "m",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(read.status(), 403);

    let write = common::as_member(
        server
            .client
            .put(server.url("/api/settings/mcp-catalog/linear")),
        &member,
        "m",
    )
    .json(&json!({"enabled": false}))
    .send()
    .await
    .unwrap();
    assert_eq!(write.status(), 403);

    // `role = 'admin'` without the superuser flag passes.
    let read = common::as_member(
        server.client.get(server.url("/api/settings/mcp-catalog")),
        &admin,
        "admin",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(read.status(), 200);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn every_built_in_is_listed_and_a_fresh_install_has_none_registered() {
    let (server, admin) = start().await;

    let servers = list(&server, &admin).await;
    assert_eq!(servers.len(), BUILTIN_MCP.len());
    assert!(
        servers
            .iter()
            .all(|s| s["registered"] == false && s["enabled"] == false)
    );
    let linear = entry(&servers, "linear");
    assert_eq!(linear["display_name"], "Linear External");
    assert!(
        linear["logo_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/"),
        "the logo is an image stored with the entry"
    );
    assert_eq!(
        linear["tool_count"], 90,
        "the catalog's count shows before anyone connects"
    );
    assert!(servers.iter().all(|s| s["logo_url"].is_string()));

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn switching_a_server_off_removes_only_its_public_grant_and_on_restores_it() {
    let (server, admin) = start().await;
    let connector = seed_linear(&server, &admin, true).await;
    assert_eq!(
        entry(&list(&server, &admin).await, "linear")["enabled"],
        true
    );

    let (status, off) = put(&server, &admin, "linear", false).await;
    assert_eq!(status, 200);
    assert_eq!(off["enabled"], false);
    assert_eq!(off["registered"], true);

    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM mcp_connectors WHERE id = $1")
        .bind(connector)
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(kept, 1, "switching off keeps the connector");

    let (status, on) = put(&server, &admin, "linear", true).await;
    assert_eq!(status, 200);
    assert_eq!(on["enabled"], true);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn the_agents_using_a_server_are_counted_and_switching_off_is_repeatable() {
    let (server, admin) = start().await;
    let connector = seed_linear(&server, &admin, true).await;
    let agent: Uuid = sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, image, status, is_public) \
         VALUES ('uses-linear', $1, 'x:1.0.0', 'stopped', false) RETURNING id",
    )
    .bind(admin.parse::<Uuid>().unwrap())
    .fetch_one(&server.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO mcp_agent_connector_access (agent_id, connector_id, enabled) VALUES ($1, $2, true)",
    )
    .bind(agent)
    .bind(connector)
    .execute(&server.db)
    .await
    .unwrap();

    let listed = list(&server, &admin).await;
    assert_eq!(entry(&listed, "linear")["agents_using"], 1);
    let (status, first) = put(&server, &admin, "linear", false).await;
    assert_eq!(status, 200);
    assert_eq!(first["agents_using"], 1, "the access row is kept");
    let (status, again) = put(&server, &admin, "linear", false).await;
    assert_eq!(status, 200, "switching off twice is not an error");
    assert_eq!(again["enabled"], false);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn an_unknown_server_is_404_and_an_unregistered_one_switches_off_to_nothing() {
    let (server, admin) = start().await;

    let (status, _) = put(&server, &admin, "not-a-server", true).await;
    assert_eq!(status, 404);

    let (status, off) = put(&server, &admin, "notion", false).await;
    assert_eq!(status, 200);
    assert_eq!(off["registered"], false);
    assert_eq!(off["agents_using"], 0);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn the_catalog_switch_off_empties_the_list_and_refuses_changes() {
    let server = common::TestServer::start().await;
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
    let admin = body["user_id"].as_str().unwrap();

    assert!(list(&server, admin).await.is_empty());
    let (status, refused) = put(&server, admin, "linear", true).await;
    assert_eq!(status, 409);
    assert_eq!(refused["code"], "builtin_catalog_off");

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_hand_added_server_at_a_built_in_url_shows_the_built_in_logo() {
    let (server, admin) = start().await;
    sqlx::query(
        "INSERT INTO mcp_connectors (provider_type, owner_id, name, url, auth_type) \
         VALUES ('mcp_server', $1, 'Linear external', $2, 'oauth2')",
    )
    .bind(admin.parse::<Uuid>().unwrap())
    .bind(LINEAR_URL)
    .execute(&server.db)
    .await
    .unwrap();

    let body: Value = common::as_superuser(
        server.client.get(server.url("/api/mcp/connectors")),
        &admin,
        "admin",
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let mine = body["data"]["created_by_you"].as_array().unwrap();
    let linear = mine
        .iter()
        .find(|c| c["name"] == "Linear external")
        .unwrap();
    assert!(
        linear["logo_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/"),
        "a hand-added server at a built-in URL shows its logo"
    );
    assert_eq!(linear["tool_count"], 90);

    server.cleanup().await;
}

async fn listed_names(server: &common::TestServer, admin: &str) -> Vec<String> {
    let body: Value = common::as_superuser(
        server.client.get(server.url("/api/mcp/connectors")),
        admin,
        "admin",
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    ["created_by_you", "shared_with_you"]
        .iter()
        .flat_map(|k| body["data"][k].as_array().unwrap().iter())
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
#[serial]
async fn a_switched_off_built_in_leaves_its_owners_own_list_too() {
    let (server, admin) = start().await;
    seed_linear(&server, &admin, true).await;
    // The same URL under another name is the admin's own server, not the built-in.
    sqlx::query(
        "INSERT INTO mcp_connectors (provider_type, owner_id, name, url, auth_type) \
         VALUES ('mcp_server', $1, 'my-linear', $2, 'oauth2')",
    )
    .bind(admin.parse::<Uuid>().unwrap())
    .bind(LINEAR_URL)
    .execute(&server.db)
    .await
    .unwrap();
    let on = listed_names(&server, &admin).await;
    assert!(on.contains(&"linear".to_string()) && on.contains(&"my-linear".to_string()));

    put(&server, &admin, "linear", false).await;
    let off = listed_names(&server, &admin).await;
    assert!(
        !off.contains(&"linear".to_string()),
        "the admin no longer sees it: {off:?}"
    );
    assert!(
        off.contains(&"my-linear".to_string()),
        "their own server stays"
    );

    put(&server, &admin, "linear", true).await;
    assert!(
        listed_names(&server, &admin)
            .await
            .contains(&"linear".to_string())
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_switched_off_built_in_is_out_of_reach_of_its_owner_and_their_agents() {
    use nasiko_mcp_gateway::repo;

    let (server, admin) = start().await;
    let owner: Uuid = admin.parse().unwrap();
    let linear = seed_linear(&server, &admin, true).await;

    // The gateway builds an agent's tool set from these three, for the user the agent runs as.
    let reach = |server: &common::TestServer| {
        let db = server.db.clone();
        async move {
            let custom = repo::list_accessible_mcp_connectors(&db, owner)
                .await
                .unwrap();
            let all = repo::list_accessible_connectors(&db, owner).await.unwrap();
            let can = repo::can_access_connector(&db, owner, linear)
                .await
                .unwrap();
            (
                custom.iter().any(|c| c.id == linear),
                all.iter().any(|c| c.id == linear),
                can,
            )
        }
    };

    assert_eq!(reach(&server).await, (true, true, true));
    put(&server, &admin, "linear", false).await;
    assert_eq!(reach(&server).await, (false, false, false));
    put(&server, &admin, "linear", true).await;
    assert_eq!(reach(&server).await, (true, true, true));

    server.cleanup().await;
}

async fn stored_logo(server: &common::TestServer, id: Uuid) -> Option<String> {
    sqlx::query_scalar("SELECT logo_url FROM mcp_connectors WHERE id = $1")
        .bind(id)
        .fetch_one(&server.db)
        .await
        .unwrap()
}

async fn set_logo(server: &common::TestServer, id: Uuid, logo: Option<&str>) {
    sqlx::query("UPDATE mcp_connectors SET logo_url = $1 WHERE id = $2")
        .bind(logo)
        .bind(id)
        .execute(&server.db)
        .await
        .unwrap();
}

#[tokio::test]
#[serial]
async fn a_built_in_takes_the_catalogs_current_logo_unless_an_admin_linked_one() {
    use nasiko_mcp_gateway::logos;
    use nasiko_server::builtin_mcp::refresh_logo;

    let (server, admin) = start().await;
    let id = seed_linear(&server, &admin, true).await;
    let logo = logos::LINEAR;

    assert_eq!(refresh_logo(&server.db, id, logo).await.unwrap(), 1);
    assert_eq!(stored_logo(&server, id).await.as_deref(), Some(logo));
    assert_eq!(
        refresh_logo(&server.db, id, logo).await.unwrap(),
        0,
        "an up-to-date row is left alone"
    );

    set_logo(&server, id, Some("data:image/png;base64,AAAA")).await;
    assert_eq!(refresh_logo(&server.db, id, logo).await.unwrap(), 1);
    assert_eq!(stored_logo(&server, id).await.as_deref(), Some(logo));

    set_logo(&server, id, Some("https://example.com/own.png")).await;
    assert_eq!(refresh_logo(&server.db, id, logo).await.unwrap(), 0);
    assert_eq!(
        stored_logo(&server, id).await.as_deref(),
        Some("https://example.com/own.png"),
        "a link an admin set stays"
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn the_platforms_copy_is_flagged_builtin_and_a_look_alike_is_not() {
    let (server, admin) = start().await;
    let platform_copy = seed_linear(&server, &admin, true).await;
    let look_alike: Uuid = sqlx::query_scalar(
        "INSERT INTO mcp_connectors (provider_type, owner_id, name, url, auth_type) \
         VALUES ('mcp_server', $1, 'Linear external', $2, 'oauth2') RETURNING id",
    )
    .bind(admin.parse::<Uuid>().unwrap())
    .bind(LINEAR_URL)
    .fetch_one(&server.db)
    .await
    .unwrap();

    let body: Value = common::as_superuser(
        server.client.get(server.url("/api/mcp/connectors")),
        &admin,
        "admin",
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let flag = |name: &str| {
        body["data"]["created_by_you"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not listed"))["builtin"]
            .clone()
    };
    assert_eq!(flag("linear"), true, "the platform's own copy");
    assert_eq!(flag("Linear external"), false, "same URL, another name");

    for (id, expected) in [(platform_copy, true), (look_alike, false)] {
        let detail: Value = common::as_superuser(
            server
                .client
                .get(server.url(&format!("/api/mcp/connectors/{id}"))),
            &admin,
            "admin",
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
        assert_eq!(detail["data"]["builtin"], expected, "detail of {id}");
    }

    server.cleanup().await;
}

/// A user account created after the seeding, as sign-up or an admin's invite leaves it.
async fn new_member(server: &common::TestServer, name: &str) -> String {
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO users (username, email, is_superuser) VALUES ($1, $2, false) RETURNING id",
    )
    .bind(name)
    .bind(format!("{name}@test.local"))
    .fetch_one(&server.db)
    .await
    .unwrap();
    id.to_string()
}

/// Every built-in as boot seeding leaves it: the admin's own connector, shared with everyone.
async fn seed_every_built_in(server: &common::TestServer, admin: &str) {
    use nasiko_mcp_gateway::builtin_catalog::BUILTIN_MCP;
    let owner: Uuid = admin.parse().unwrap();
    for b in BUILTIN_MCP {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO mcp_connectors \
               (provider_type, owner_id, name, display_name, description, url, auth_type, logo_url) \
             VALUES ('mcp_server', $1, $2, $3, $4, $5, $6, $7) RETURNING id",
        )
        .bind(owner)
        .bind(b.slug)
        .bind(b.display_name)
        .bind(b.description)
        .bind(b.url)
        .bind(b.auth_type)
        .bind(b.logo)
        .fetch_one(&server.db)
        .await
        .unwrap();
        record_builtin(server, b.slug, id, true).await;
        share_publicly(server, admin, id).await;
    }
}

async fn member_view(server: &common::TestServer, member: &str, name: &str) -> Value {
    let body: Value = common::as_member(
        server.client.get(server.url("/api/mcp/connectors")),
        member,
        name,
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    body["data"].clone()
}

#[tokio::test]
#[serial]
async fn a_new_member_sees_every_built_in_with_its_tool_count_before_connecting() {
    use nasiko_mcp_gateway::builtin_catalog::BUILTIN_MCP;

    let (server, admin) = start().await;
    seed_every_built_in(&server, &admin).await;

    let alice = new_member(&server, "alice").await;
    let view = member_view(&server, &alice, "alice").await;
    assert!(
        view["created_by_you"].as_array().unwrap().is_empty(),
        "a new account owns nothing"
    );
    let shared = view["shared_with_you"].as_array().unwrap();
    assert_eq!(shared.len(), BUILTIN_MCP.len());
    for b in BUILTIN_MCP {
        let card = shared
            .iter()
            .find(|c| c["name"] == b.slug)
            .unwrap_or_else(|| panic!("{} is not listed for a new member", b.slug));
        assert_eq!(card["display_name"], b.display_name);
        assert_eq!(card["builtin"], true, "{} is flagged built-in", b.slug);
        assert_eq!(card["official"], true, "{} is the platform's own", b.slug);
        assert_eq!(card["is_owner"], false);
        assert_eq!(
            card["is_connected"], false,
            "{} is not connected yet",
            b.slug
        );
        assert_eq!(
            card["tool_count"], b.tool_count,
            "{} shows the catalog's count before anyone has connected",
            b.slug
        );
        assert!(
            card["logo_url"]
                .as_str()
                .is_some_and(|l| l.starts_with("data:image/")),
            "{} has its logo",
            b.slug
        );
    }

    // Nothing is per user: an account made later sees the same list.
    let bob = new_member(&server, "bob").await;
    let later = member_view(&server, &bob, "bob").await;
    assert_eq!(
        later["shared_with_you"].as_array().unwrap().len(),
        BUILTIN_MCP.len()
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_synced_tool_count_replaces_the_catalogs_for_everyone() {
    let (server, admin) = start().await;
    let linear = seed_linear(&server, &admin, true).await;
    for tool in ["create_issue", "get_issue", "list_issues"] {
        sqlx::query(
            "INSERT INTO mcp_connector_tools (connector_id, tool_name, last_synced_at) \
             VALUES ($1, $2, now())",
        )
        .bind(linear)
        .bind(tool)
        .execute(&server.db)
        .await
        .unwrap();
    }
    let alice = new_member(&server, "alice").await;
    let view = member_view(&server, &alice, "alice").await;
    let card = view["shared_with_you"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "linear")
        .unwrap();
    assert_eq!(
        card["tool_count"], 3,
        "what a sync found wins over the catalog's 90"
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn switching_a_built_in_off_hides_it_from_members_and_keeps_their_connections() {
    use nasiko_mcp_gateway::repo;

    let (server, admin) = start().await;
    seed_every_built_in(&server, &admin).await;
    let alice = new_member(&server, "alice").await;
    let alice_id: Uuid = alice.parse().unwrap();
    let linear: Uuid = sqlx::query_scalar("SELECT id FROM mcp_connectors WHERE name = 'linear'")
        .fetch_one(&server.db)
        .await
        .unwrap();
    repo::upsert_connection(&server.db, alice_id, linear, "ACTIVE")
        .await
        .unwrap();

    let names = |view: &Value| -> Vec<String> {
        view["shared_with_you"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap().to_string())
            .collect()
    };
    let before = member_view(&server, &alice, "alice").await;
    assert!(names(&before).contains(&"linear".to_string()));

    put(&server, &admin, "linear", false).await;
    let off = member_view(&server, &alice, "alice").await;
    assert!(
        !names(&off).contains(&"linear".to_string()),
        "a member no longer sees it"
    );
    assert_eq!(names(&off).len(), names(&before).len() - 1, "only that one");

    put(&server, &admin, "linear", true).await;
    let back = member_view(&server, &alice, "alice").await;
    let card = back["shared_with_you"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "linear")
        .expect("switched back on");
    assert_eq!(
        card["is_connected"], true,
        "her connection was kept while it was off"
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn switching_a_built_in_off_hides_it_from_a_user_who_holds_another_grant() {
    use nasiko_mcp_gateway::repo;

    let (server, admin) = start().await;
    let linear = seed_linear(&server, &admin, true).await;
    let alice = new_member(&server, "alice").await;
    let alice_id: Uuid = alice.parse().unwrap();
    sqlx::query(
        "INSERT INTO mcp_connector_grants (connector_id, grant_type, grantee_id, granted_by) \
         VALUES ($1, 'user', $2, $3)",
    )
    .bind(linear)
    .bind(alice_id.to_string())
    .bind(admin.parse::<Uuid>().unwrap())
    .execute(&server.db)
    .await
    .unwrap();

    put(&server, &admin, "linear", false).await;
    assert!(
        !repo::can_access_connector(&server.db, alice_id, linear)
            .await
            .unwrap()
    );
    let listed = repo::list_accessible_mcp_connectors(&server.db, alice_id)
        .await
        .unwrap();
    assert!(listed.iter().all(|c| c.id != linear));

    put(&server, &admin, "linear", true).await;
    assert!(
        repo::can_access_connector(&server.db, alice_id, linear)
            .await
            .unwrap()
    );

    server.cleanup().await;
}

async fn builtin_row(server: &common::TestServer, slug: &str) -> Option<(Uuid, bool)> {
    sqlx::query_as("SELECT connector_id, enabled FROM mcp_builtin_connectors WHERE slug = $1")
        .bind(slug)
        .fetch_optional(&server.db)
        .await
        .unwrap()
}

#[tokio::test]
#[serial]
async fn an_admins_own_connector_of_a_built_ins_name_is_never_taken_over() {
    use nasiko_mcp_gateway::repo;

    let (server, admin) = start().await;
    let owner: Uuid = admin.parse().unwrap();
    // The admin's private Linear, made before the catalog existed, shared with one colleague.
    let own = insert_connector(&server, &admin, "linear", Some(LINEAR_URL)).await;
    let alice = new_member(&server, "alice").await;
    let alice_id: Uuid = alice.parse().unwrap();
    sqlx::query(
        "INSERT INTO mcp_connector_grants (connector_id, grant_type, grantee_id, granted_by) \
         VALUES ($1, 'user', $2, $3)",
    )
    .bind(own)
    .bind(alice_id.to_string())
    .bind(owner)
    .execute(&server.db)
    .await
    .unwrap();

    let listed = entry(&list(&server, &admin).await, "linear").clone();
    assert_eq!(listed["registered"], false, "it is not the built-in");
    assert!(
        listed_names(&server, &admin)
            .await
            .contains(&"linear".to_string())
    );
    assert!(
        repo::can_access_connector(&server.db, owner, own)
            .await
            .unwrap()
    );
    assert!(
        repo::can_access_connector(&server.db, alice_id, own)
            .await
            .unwrap()
    );

    let (status, refused) = put(&server, &admin, "linear", true).await;
    assert_eq!(status, 409);
    assert_eq!(refused["code"], "name_taken");
    assert!(!is_public(&server, own).await, "never shared with everyone");
    assert!(builtin_row(&server, "linear").await.is_none());

    let (status, _) = put(&server, &admin, "linear", false).await;
    assert_eq!(status, 200);
    assert!(
        repo::can_access_connector(&server.db, alice_id, own)
            .await
            .unwrap(),
        "switching the built-in off leaves the admin's own connector alone"
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_superusers_upload_named_for_a_built_in_stays_listed_while_it_has_no_url() {
    let (server, admin) = start().await;
    // An uploaded server has no URL until its build deploys it, and keeps none if the build fails.
    insert_connector(&server, &admin, "github", None).await;
    assert!(
        listed_names(&server, &admin)
            .await
            .contains(&"github".to_string())
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_shared_connector_at_a_built_ins_name_and_url_is_adopted() {
    let (server, admin) = start().await;
    // A `SEED_CONNECTORS` entry, or a built-in seeded before built-ins were recorded.
    let seeded = insert_connector(&server, &admin, "linear", Some(LINEAR_URL)).await;
    share_publicly(&server, &admin, seeded).await;

    let (status, on) = put(&server, &admin, "linear", true).await;
    assert_eq!(status, 200);
    assert_eq!(on["enabled"], true);
    assert_eq!(builtin_row(&server, "linear").await, Some((seeded, true)));

    let (status, off) = put(&server, &admin, "linear", false).await;
    assert_eq!(status, 200);
    assert_eq!(off["enabled"], false);
    assert!(!is_public(&server, seeded).await);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_switched_on_built_in_that_lost_its_share_reads_off_and_switching_on_shares_it() {
    let (server, admin) = start().await;
    // Registered and recorded, but the share failed: still on, so boot shares it again.
    let linear = insert_connector(&server, &admin, "linear", Some(LINEAR_URL)).await;
    record_builtin(&server, "linear", linear, true).await;

    let listed = entry(&list(&server, &admin).await, "linear").clone();
    assert_eq!(listed["registered"], true);
    assert_eq!(
        listed["enabled"], false,
        "no one but its owner can reach it yet"
    );
    let alice = new_member(&server, "alice").await;
    let view = member_view(&server, &alice, "alice").await;
    assert!(view["shared_with_you"].as_array().unwrap().is_empty());

    let (status, on) = put(&server, &admin, "linear", true).await;
    assert_eq!(status, 200);
    assert_eq!(on["enabled"], true);
    assert!(is_public(&server, linear).await);

    server.cleanup().await;
}
