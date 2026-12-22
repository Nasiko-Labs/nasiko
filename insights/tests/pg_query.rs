//! `insights_pg_query`'s runner against a real Postgres (TECH-2026-050 A2, NAS-2059): the guarded,
//! scoped, read-only execution path. Fresh DB per test, all oss migrations.
//! Needs Postgres at `TEST_PG_URL` (default the infra compose one).

use nasiko_insights::pg_query::{self, PgQueryInput};
use nasiko_insights::scope::Scope;
use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

fn admin_url() -> String {
    std::env::var("TEST_PG_URL")
        .unwrap_or_else(|_| "postgres://nasiko:nasiko@localhost:5432/nasiko_dev".into())
}

async fn fresh_db() -> PgPool {
    let admin = admin_url();
    let name = format!("pgquery_{}", Uuid::new_v4().simple());
    let mut c = PgConnection::connect(&admin).await.expect("postgres up?");
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&mut c)
        .await
        .unwrap();
    let base = admin.rsplit_once('/').unwrap().0;
    let pool = PgPool::connect(&format!("{base}/{name}")).await.unwrap();
    sqlx::migrate!("../migrations").run(&pool).await.unwrap();
    pool
}

async fn add_user(db: &PgPool) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id, username, email) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(id.to_string())
        .bind(format!("{id}@t"))
        .execute(db)
        .await
        .unwrap();
    id
}

async fn add_trace(db: &PgPool, trace_id: &str, user_id: Option<Uuid>, cost: f64) {
    sqlx::query(
        "INSERT INTO trace_usage (trace_id, agent_name, user_id, cost_usd, started_at) \
         VALUES ($1, 'agent-x', $2, $3, now())",
    )
    .bind(trace_id)
    .bind(user_id)
    .bind(cost)
    .execute(db)
    .await
    .unwrap();
}

/// A, B and one unattributed row; A has two traces.
async fn seed(db: &PgPool) -> (Uuid, Uuid) {
    let a = add_user(db).await;
    let b = add_user(db).await;
    add_trace(db, "a-1", Some(a), 1.0).await;
    add_trace(db, "a-2", Some(a), 2.0).await;
    add_trace(db, "b-1", Some(b), 4.0).await;
    add_trace(db, "nobody-1", None, 8.0).await;
    (a, b)
}

fn query(sql: &str) -> PgQueryInput {
    PgQueryInput {
        sql: sql.into(),
        validate: false,
    }
}

async fn count(db: &PgPool, scope: &Scope) -> i64 {
    let result = pg_query::run(
        db,
        &query("SELECT count(*) AS n FROM insights.trace_usage"),
        scope,
    )
    .await
    .expect("query ran");
    result.rows[0]["n"].as_i64().expect("n is a number")
}

#[tokio::test]
async fn member_sees_only_their_rows() {
    let db = fresh_db().await;
    let (a, _b) = seed(&db).await;
    assert_eq!(count(&db, &Scope::member(a)).await, 2);
}

/// A caller's failing cast must only ever run on rows inside the scope: otherwise its error quotes
/// another user's value. Holds only while every view is a `security_barrier`.
#[tokio::test]
async fn a_failing_cast_cannot_reveal_another_users_row() {
    let db = fresh_db().await;
    let a = add_user(&db).await;
    let b = add_user(&db).await;
    add_trace(&db, "1", Some(a), 1.0).await;
    add_trace(&db, "secret-of-b", Some(b), 2.0).await;
    let result = pg_query::run(
        &db,
        &query("SELECT count(*) AS n FROM insights.trace_usage WHERE CAST(trace_id AS int) = 1"),
        &Scope::member(a),
    )
    .await
    .expect("the cast never runs on b's row");
    assert_eq!(result.rows[0]["n"], 1);

    let open: Vec<String> = sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'insights' AND c.relkind = 'v' \
           AND NOT coalesce(c.reloptions::text[] && ARRAY['security_barrier=true', 'security_barrier'], false)",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert!(open.is_empty(), "views without security_barrier: {open:?}");
}

#[tokio::test]
async fn superuser_sees_every_row() {
    let db = fresh_db().await;
    seed(&db).await;
    assert_eq!(count(&db, &Scope::superuser()).await, 4);
}

#[tokio::test]
async fn result_carries_typed_columns_and_a_source() {
    let db = fresh_db().await;
    let (a, _b) = seed(&db).await;
    let result = pg_query::run(
        &db,
        &query("SELECT agent_name, sum(cost_usd) AS cost_usd FROM insights.trace_spend GROUP BY 1"),
        &Scope::member(a),
    )
    .await
    .unwrap();
    assert_eq!(result.rows[0]["cost_usd"].as_f64(), Some(3.0));
    // The unit comes from the view's own column, matched by name — the catalog's `usd`, the same
    // string the Lance tool returns (TECH-2026-050).
    let cost_col = result
        .columns
        .iter()
        .find(|c| c.name == "cost_usd")
        .unwrap();
    assert_eq!(cost_col.unit.as_deref(), Some("usd"));
    assert!(
        result.meta.source.contains("insights.trace_spend"),
        "{}",
        result.meta.source
    );
    assert!(!result.meta.truncated);
}

#[tokio::test]
async fn validate_explains_without_running() {
    let db = fresh_db().await;
    let (a, _b) = seed(&db).await;
    let input = PgQueryInput {
        sql: "SELECT user_id, count(*) FROM insights.trace_usage GROUP BY 1".into(),
        validate: true,
    };
    let result = pg_query::run(&db, &input, &Scope::member(a)).await.unwrap();
    assert!(result.rows.is_empty(), "validate runs nothing");
    assert!(result.plan.is_some(), "validate returns the plan estimate");
}

#[tokio::test]
async fn a_base_table_is_rejected_by_the_guard() {
    let db = fresh_db().await;
    let (a, _b) = seed(&db).await;
    let err = pg_query::run(
        &db,
        &query("SELECT * FROM public.trace_usage"),
        &Scope::member(a),
    )
    .await
    .expect_err("base tables are not allowed");
    assert_eq!(err.code, "unknown_relation");
    assert!(err.message.contains("not allowed"), "{}", err.message);
}

/// The A8 contract: our own code, Postgres's SQLSTATE beside it, and the position where the caller
/// wrote the name (not where it sits in the wrapped query that ran).
#[tokio::test]
async fn an_unknown_column_is_unknown_column_with_the_sqlstate_position_and_a_hint() {
    let db = fresh_db().await;
    let (a, _b) = seed(&db).await;
    let err = pg_query::run(
        &db,
        &query("SELECT  no_such_column FROM insights.trace_usage"),
        &Scope::member(a),
    )
    .await
    .expect_err("undefined column");
    assert_eq!(err.code, "unknown_column");
    assert_eq!(err.sqlstate.as_deref(), Some("42703"));
    assert_eq!(err.position, Some(9), "{err:?}");
    let hint = err.hint.unwrap_or_default();
    assert!(hint.contains("valid columns"), "{hint}");
}

/// What runs is the parsed query, so a trailing `;` or comment, which the guard accepts, no longer
/// breaks the row-cap wrapper or `validate`'s EXPLAIN.
#[tokio::test]
async fn a_trailing_semicolon_or_comment_runs() {
    let db = fresh_db().await;
    let (a, _b) = seed(&db).await;
    for sql in [
        "SELECT count(*) AS n FROM insights.trace_usage;",
        "SELECT count(*) AS n FROM insights.trace_usage -- mine",
        "SELECT count(*) AS n FROM insights.trace_usage; -- mine",
    ] {
        let ran = pg_query::run(&db, &query(sql), &Scope::member(a))
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert_eq!(ran.rows[0]["n"], 2, "{sql}");
        let validated = pg_query::run(
            &db,
            &PgQueryInput {
                sql: sql.into(),
                validate: true,
            },
            &Scope::member(a),
        )
        .await
        .unwrap_or_else(|e| panic!("validate {sql}: {e:?}"));
        assert!(validated.plan.is_some(), "{sql}");
    }
}

#[tokio::test]
async fn a_filter_on_someone_else_is_refused_and_on_yourself_runs() {
    let db = fresh_db().await;
    let (a, b) = seed(&db).await;
    let err = pg_query::run(
        &db,
        &query(&format!(
            "SELECT count(*) AS n FROM insights.trace_usage WHERE user_id = '{b}'"
        )),
        &Scope::member(a),
    )
    .await
    .expect_err("another user's id is outside a member's scope");
    assert_eq!(err.code, "not_permitted");
    assert!(err.message.contains(&b.to_string()), "{}", err.message);

    let own = pg_query::run(
        &db,
        &query(&format!(
            "SELECT count(*) AS n FROM insights.trace_usage WHERE user_id IN ('{a}')"
        )),
        &Scope::member(a),
    )
    .await
    .expect("a member may filter on themselves");
    assert_eq!(own.rows[0]["n"], 2);

    let fleet = pg_query::run(
        &db,
        &query(&format!(
            "SELECT count(*) AS n FROM insights.trace_usage WHERE user_id = '{b}'"
        )),
        &Scope::superuser(),
    )
    .await
    .expect("fleet scope may name anyone");
    assert_eq!(fleet.rows[0]["n"], 1);
}

#[tokio::test]
async fn a_member_cannot_switch_the_scope_from_sql() {
    let db = fresh_db().await;
    let (a, _b) = seed(&db).await;
    for sql in [
        "SELECT set_config('insights.scope_all', '1', true)",
        "SELECT pg_catalog.set_config('insights.scope_all', '1', true), count(*) \
         FROM insights.trace_usage",
        "SET insights.scope_all = '1'",
        "SELECT 1; SET LOCAL insights.scope_all = '1'",
    ] {
        let err = pg_query::run(&db, &query(sql), &Scope::member(a))
            .await
            .expect_err(sql);
        assert_eq!(err.code, "not_allowed", "{sql}: {err:?}");
    }
    assert_eq!(count(&db, &Scope::member(a)).await, 2);
}

/// Migration 0142 promises each `insights.*` view is exactly one `spec::PG_VIEWS` entry, column
/// for column; the descriptions and the catalog are generated from the spec, so a column the
/// view lacks (or types differently) would be advertised to agents and then fail. Every view
/// in the schema has an entry, and each entry's columns are the view's, in order, same types.
#[tokio::test]
async fn every_insights_view_matches_its_spec_entry() {
    use nasiko_insights::spec::PG_VIEWS;
    let db = fresh_db().await;
    let mut gaps: Vec<String> = Vec::new();
    let in_db: Vec<String> = sqlx::query_scalar(
        "SELECT 'insights.' || table_name FROM information_schema.views
          WHERE table_schema = 'insights' ORDER BY 1",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    for name in &in_db {
        if !PG_VIEWS.iter().any(|v| v.name == name) {
            gaps.push(format!("{name} has no spec entry"));
        }
    }
    for v in PG_VIEWS {
        let table = v.name.trim_start_matches("insights.");
        let actual: Vec<(String, String)> = sqlx::query_as(
            "SELECT column_name::text,
                    CASE data_type WHEN 'timestamp with time zone' THEN 'timestamptz'
                                   ELSE data_type END::text
               FROM information_schema.columns
              WHERE table_schema = 'insights' AND table_name = $1
              ORDER BY ordinal_position",
        )
        .bind(table)
        .fetch_all(&db)
        .await
        .unwrap();
        let spec: Vec<(String, String)> = v
            .columns
            .iter()
            .map(|c| (c.doc.name.to_string(), c.sql_type.to_string()))
            .collect();
        if actual != spec {
            gaps.push(format!("{}:\n  view {actual:?}\n  spec {spec:?}", v.name));
        }
    }
    assert!(gaps.is_empty(), "{}", gaps.join("\n"));
}
