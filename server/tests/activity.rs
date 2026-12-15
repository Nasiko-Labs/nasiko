//! Integration tests for a person's own activity (NAS-2073).
//!
//! Covers:
//!   GET   /api/me/activity?since=&limit=
//!   PATCH /api/overview/problems/{id} {"handled": true|false} — writes, and takes back, a row
//!
//! Requires infra (Postgres :5432, Redis, MinIO):
//!   cargo test -p nasiko-server --test activity -- --test-threads=1

mod common;

use chrono::{Duration, SecondsFormat, Utc};
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

async fn seed_user(server: &common::TestServer, username: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO users (username, email) VALUES ($1, $2) RETURNING id")
        .bind(username)
        .bind(format!("{username}@activity.test"))
        .fetch_one(&server.db)
        .await
        .expect("seed user")
}

async fn seed_agent(server: &common::TestServer, owner: Uuid, name: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO agents (name, owner_id) VALUES ($1, $2) RETURNING id")
        .bind(name)
        .bind(owner)
        .fetch_one(&server.db)
        .await
        .expect("seed agent")
}

/// `runs` traces for `agent` two hours ago, the first `failed` of them with an error: a failing agent.
async fn seed_runs(server: &common::TestServer, agent: Uuid, user: Uuid, runs: i32, failed: i32) {
    for i in 0..runs {
        sqlx::query(
            "INSERT INTO trace_usage \
               (trace_id, agent_name, agent_id, user_id, session_id, model, provider, \
                input_tokens, output_tokens, cost_usd, latency_ms, error_count, started_at) \
             VALUES ($1, 'seeded', $2, $3, $4, 'gpt-4o', 'openai', 1000, 100, 0.05, 800, $5, \
                     now() - interval '2 hours')",
        )
        .bind(format!("trace-{}", Uuid::new_v4()))
        .bind(agent)
        .bind(user)
        .bind(format!("session-{}", i % 4))
        .bind(if i < failed { 1 } else { 0 })
        .execute(&server.db)
        .await
        .expect("seed trace_usage");
    }
}

/// A row as an action would have written it, `age` ago.
async fn seed_row(server: &common::TestServer, user: Uuid, subject: &str, age: Duration) {
    sqlx::query(
        "INSERT INTO user_activity (user_id, kind, subject_id, subject, created_at) \
         VALUES ($1, 'agent_restarted', $2, $2, now() - make_interval(secs => $3))",
    )
    .bind(user)
    .bind(subject)
    .bind(age.num_seconds() as f64)
    .execute(&server.db)
    .await
    .expect("seed activity");
}

fn token(user: Uuid, name: &str, superuser: bool) -> String {
    common::sign_token(&user.to_string(), name, superuser, "member")
}

fn iso(at: chrono::DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

async fn activity(server: &common::TestServer, bearer: &str, query: &str) -> (u16, Value) {
    let res = server
        .client
        .get(server.url(&format!("/api/me/activity{query}")))
        .bearer_auth(bearer)
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    (status, res.json::<Value>().await.unwrap_or(Value::Null))
}

fn subjects(body: &Value) -> Vec<String> {
    body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["subject"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
#[serial]
async fn activity_requires_auth() {
    let server = common::TestServer::start().await;
    let res = server
        .client
        .get(server.url("/api/me/activity"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 401);
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_problem_marked_handled_is_in_the_activity_of_who_marked_it_until_undone() {
    let server = common::TestServer::start().await;
    let admin = seed_user(&server, "act-admin").await;
    let teammate = seed_user(&server, "act-teammate").await;
    let agent = seed_agent(&server, admin, "doc-writer").await;
    seed_runs(&server, agent, admin, 30, 10).await;
    let bearer = token(admin, "act-admin", true);
    let id = format!("agent-failing:{agent}");
    let patch = |handled: bool| {
        server
            .client
            .patch(server.url(&format!("/api/overview/problems/{id}")))
            .bearer_auth(&bearer)
            .json(&json!({ "handled": handled }))
            .send()
    };

    assert_eq!(patch(true).await.unwrap().status(), 200);
    let (status, body) = activity(&server, &bearer, "").await;
    assert_eq!(status, 200, "{body}");
    let rows = body["data"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{body}");
    assert_eq!(rows[0]["kind"], "problem_handled");
    assert_eq!(rows[0]["subject_id"], id);
    assert_eq!(
        rows[0]["subject"], "doc-writer",
        "named as the phone names it"
    );
    assert!(
        rows[0]["device_id"].is_null(),
        "a browser session has no device"
    );
    assert!(rows[0]["at"].is_string());

    // Only the person who did it reads it.
    let (_, theirs) = activity(&server, &token(teammate, "act-teammate", false), "").await;
    assert!(subjects(&theirs).is_empty(), "{theirs}");

    // Nothing after a moment still to come.
    let later = iso(Utc::now() + Duration::hours(1));
    let (_, none) = activity(&server, &bearer, &format!("?since={later}")).await;
    assert!(subjects(&none).is_empty(), "{none}");

    // Taking "handled" back takes the record back.
    assert_eq!(patch(false).await.unwrap().status(), 200);
    let (_, after) = activity(&server, &bearer, "").await;
    assert!(subjects(&after).is_empty(), "{after}");

    // An owner is a decision, not something done: not recorded.
    let res = server
        .client
        .patch(server.url(&format!("/api/overview/problems/{id}")))
        .bearer_auth(&bearer)
        .json(&json!({ "owner_id": teammate }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let (_, owned) = activity(&server, &bearer, "").await;
    assert!(subjects(&owned).is_empty(), "{owned}");

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn the_list_is_newest_first_bounded_by_since_limit_and_what_is_kept() {
    let server = common::TestServer::start().await;
    let me = seed_user(&server, "act-me").await;
    seed_row(&server, me, "an-hour-ago", Duration::hours(1)).await;
    seed_row(&server, me, "two-days-ago", Duration::days(2)).await;
    seed_row(&server, me, "forty-days-ago", Duration::days(40)).await;
    let bearer = token(me, "act-me", false);

    // No `since`: the last day.
    let (_, today) = activity(&server, &bearer, "").await;
    assert_eq!(subjects(&today), ["an-hour-ago"]);

    // A `since` before what is kept reads only what is kept (30 days).
    let long_ago = iso(Utc::now() - Duration::days(60));
    let (_, kept) = activity(&server, &bearer, &format!("?since={long_ago}")).await;
    assert_eq!(subjects(&kept), ["an-hour-ago", "two-days-ago"]);

    let (_, one) = activity(&server, &bearer, &format!("?since={long_ago}&limit=1")).await;
    assert_eq!(subjects(&one), ["an-hour-ago"]);

    // A `since` that is not a time is refused.
    let (status, _) = activity(&server, &bearer, "?since=yesterday").await;
    assert_eq!(status, 400);

    server.cleanup().await;
}
