//! The insights tools over REST (TECH-2026-050 §6, INS-1): `POST /api/insights/{catalog,pg,lance}`.
//!
//! Requires infra (Postgres :5432, Redis, MinIO):
//!   cargo test -p nasiko-server --test insights_rest -- --test-threads=1

mod common;

use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

async fn seed_user(server: &common::TestServer, username: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO users (username, email) VALUES ($1, $2) RETURNING id")
        .bind(username)
        .bind(format!("{username}@insights.test"))
        .fetch_one(&server.db)
        .await
        .expect("seed user")
}

async fn seed_calls(server: &common::TestServer, user: Uuid, calls: usize) {
    for _ in 0..calls {
        sqlx::query(
            "INSERT INTO tool_calls (trace_id, call_id, user_id, agent_name, tool_name, status,
                 duration_ms, started_at)
             VALUES ($1, 'c', $2, 'claude', 'Bash', 'ok', 5, now() - interval '1 hour')",
        )
        .bind(format!("trace-{}", Uuid::new_v4()))
        .bind(user)
        .execute(&server.db)
        .await
        .expect("seed tool_calls");
    }
}

async fn post(
    server: &common::TestServer,
    path: &str,
    bearer: Option<&str>,
    body: Value,
) -> (u16, Value) {
    let mut req = server.client.post(server.url(path)).json(&body);
    if let Some(bearer) = bearer {
        req = req.bearer_auth(bearer);
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    (status, res.json::<Value>().await.unwrap_or(Value::Null))
}

#[tokio::test]
#[serial]
async fn every_insights_route_needs_a_session() {
    let server = common::TestServer::start().await;
    for path in [
        "/api/insights/catalog",
        "/api/insights/pg",
        "/api/insights/lance",
    ] {
        let (status, _) = post(&server, path, None, json!({ "sql": "SELECT 1" })).await;
        assert_eq!(status, 401, "{path}");
    }
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_member_reads_only_their_own_rows_and_a_superuser_reads_everyones() {
    let server = common::TestServer::start().await;
    let me = seed_user(&server, "ins-me").await;
    let other = seed_user(&server, "ins-other").await;
    seed_calls(&server, me, 2).await;
    seed_calls(&server, other, 3).await;
    let sql = json!({ "sql": "SELECT count(*) AS n FROM insights.tool_calls" });

    let member = common::sign_token(&me.to_string(), "ins-me", false, "member");
    let (status, body) = post(&server, "/api/insights/pg", Some(&member), sql.clone()).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["rows"][0]["n"], 2, "{body}");
    assert_eq!(
        body["data"]["meta"]["source"], "postgres:insights.tool_calls",
        "{body}"
    );

    // The role is read from the database, not the token: a token that says superuser for a
    // member is still a member.
    let claims_superuser = common::sign_token(&me.to_string(), "ins-me", true, "member");
    let (_, body) = post(
        &server,
        "/api/insights/pg",
        Some(&claims_superuser),
        sql.clone(),
    )
    .await;
    assert_eq!(body["data"]["rows"][0]["n"], 2, "{body}");

    sqlx::query("UPDATE users SET is_superuser = true WHERE id = $1")
        .bind(other)
        .execute(&server.db)
        .await
        .unwrap();
    let admin = common::sign_token(&other.to_string(), "ins-other", true, "member");
    let (status, body) = post(&server, "/api/insights/pg", Some(&admin), sql).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body["data"]["rows"][0]["n"].as_i64().unwrap() >= 5,
        "{body}"
    );
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_role_admin_reads_everyones_rows_and_the_role_comes_from_the_database() {
    let server = common::TestServer::start().await;
    let admin = seed_user(&server, "ins-roleadmin").await;
    let other = seed_user(&server, "ins-roleother").await;
    seed_calls(&server, admin, 1).await;
    seed_calls(&server, other, 3).await;
    let sql = json!({ "sql": "SELECT count(*) AS n FROM insights.tool_calls" });

    // A token that says admin for a member does not make one.
    let claimed = common::sign_token(&admin.to_string(), "ins-roleadmin", false, "admin");
    let (_, body) = post(&server, "/api/insights/pg", Some(&claimed), sql.clone()).await;
    assert_eq!(body["data"]["rows"][0]["n"], 1, "{body}");

    sqlx::query("UPDATE users SET role = 'admin' WHERE id = $1")
        .bind(admin)
        .execute(&server.db)
        .await
        .unwrap();
    let bearer = common::sign_token(&admin.to_string(), "ins-roleadmin", false, "member");
    let (status, body) = post(&server, "/api/insights/pg", Some(&bearer), sql).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body["data"]["rows"][0]["n"].as_i64().unwrap() >= 4,
        "{body}"
    );
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_query_mistake_is_a_400_with_the_contract_fields() {
    let server = common::TestServer::start().await;
    let me = seed_user(&server, "ins-mistake").await;
    let bearer = common::sign_token(&me.to_string(), "ins-mistake", false, "member");

    let (status, body) = post(
        &server,
        "/api/insights/pg",
        Some(&bearer),
        json!({ "sql": "SELECT no_such_column FROM insights.tool_calls" }),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["code"], "unknown_column", "{body}");
    assert_eq!(body["sqlstate"], "42703", "{body}");
    assert_eq!(body["position"], 8, "{body}");
    assert!(
        body["hint"].as_str().unwrap().contains("valid columns"),
        "{body}"
    );

    let (status, body) = post(
        &server,
        "/api/insights/pg",
        Some(&bearer),
        json!({ "sql": "SELECT * FROM public.users" }),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["code"], "unknown_relation", "{body}");

    let (status, body) = post(
        &server,
        "/api/insights/pg",
        Some(&bearer),
        json!({ "query": "x" }),
    )
    .await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["code"], "invalid_arguments", "{body}");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn the_catalog_and_a_lance_query_answer_in_the_data_envelope() {
    let server = common::TestServer::start().await;
    let me = seed_user(&server, "ins-lance").await;
    let bearer = common::sign_token(&me.to_string(), "ins-lance", false, "member");

    let (status, body) = post(&server, "/api/insights/catalog", Some(&bearer), json!({})).await;
    assert_eq!(status, 200, "{body}");
    assert!(body["data"].is_object(), "{body}");
    assert!(
        body.to_string().contains("insights.tool_calls_daily"),
        "the catalog lists the new rollup"
    );

    let (status, body) = post(
        &server,
        "/api/insights/lance",
        Some(&bearer),
        json!({ "sql": "SELECT count(*) AS n FROM tool_calls WHERE started_at > now() - interval '7 days'" }),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["rows"][0]["n"], 0, "{body}");
    assert_eq!(body["data"]["meta"]["source"], "lance:tool_calls", "{body}");
    server.cleanup().await;
}
