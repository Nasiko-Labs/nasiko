#![recursion_limit = "256"]
//! Who sees what through the insights tools (TECH-2026-050 §7), and what the daily rollups say
//! failed: two organisations' rows in one database, moved by a real tiering run, then read through
//! both query tools as a member, an org admin and a superuser. Every rule is checked on the hot
//! rows, the daily rollups and the cold tier, because each is scoped by its own code.
//! Needs Postgres at `TEST_PG_URL` (default the infra compose one).

use std::collections::{BTreeMap, BTreeSet};

use chrono::{NaiveTime, TimeDelta, Utc};
use nasiko_event_store::{EventStore, TieringConfig};
use nasiko_insights::catalog::TierBounds;
use nasiko_insights::lance_query::{self, LanceQueryInput};
use nasiko_insights::pg_query::{self, PgQueryInput};
use nasiko_insights::result::{QueryError, Row, code};
use nasiko_insights::scope::Scope;
use nasiko_insights::spec::{LANCE_DATASETS, PG_VIEWS};
use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

/// Tiering keeps 90 days hot: rows this old go cold, rows [`HOT`] days old stay.
const COLD: i64 = 95;
const HOT: i64 = 5;
const FAILED: &str = "status IN ('error', 'failed', 'timed_out')";
/// The other organisation's agent. Its name must never reach anyone in org A, not even in an error.
const OTHER_ORG_AGENT: &str = "org-b-secret-bot";

/// `(user, agent, tool, status, days ago, calls)`; user `None` is a call nobody could be named for.
type Calls = (
    Option<usize>,
    &'static str,
    &'static str,
    &'static str,
    i64,
    i64,
);
const ADA: usize = 0;
const ANN: usize = 1;
const BOB: usize = 2;
const BEN: usize = 3;
const CALLS: [Calls; 11] = [
    (Some(ADA), "writer", "search", "ok", COLD, 3),
    (Some(ADA), "writer", "search", "error", COLD, 1),
    (Some(ADA), "writer", "fetch", "ok", HOT, 2),
    (Some(ANN), "coder", "Bash", "failed", COLD, 2),
    // The user said no: not a failure.
    (Some(ANN), "coder", "Bash", "denied", COLD, 1),
    (Some(ANN), "coder", "Bash", "timed_out", HOT, 1),
    (Some(ANN), "coder", "Bash", "succeeded", HOT, 4),
    (Some(BOB), OTHER_ORG_AGENT, "Bash", "failed", COLD, 5),
    (Some(BEN), OTHER_ORG_AGENT, "search", "succeeded", HOT, 2),
    (None, "mystery", "lookup", "error", COLD, 1),
    (None, "mystery", "lookup", "ok", HOT, 1),
];

fn admin_url() -> String {
    std::env::var("TEST_PG_URL")
        .unwrap_or_else(|_| "postgres://nasiko:nasiko@localhost:5432/nasiko_dev".into())
}

/// Org A is Ada (its admin) and Ann, org B is Bob and Ben.
struct World {
    db: PgPool,
    store: EventStore,
    bounds: TierBounds,
    users: [Uuid; 4],
    _cold: tempfile::TempDir,
}

impl World {
    /// Both organisations' rows, still all hot.
    async fn untiered() -> Self {
        let admin = admin_url();
        let name = format!("visibility_{}", Uuid::new_v4().simple());
        let mut c = PgConnection::connect(&admin).await.expect("postgres up?");
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&mut c)
            .await
            .unwrap();
        let base = admin.rsplit_once('/').unwrap().0;
        let db = PgPool::connect(&format!("{base}/{name}")).await.unwrap();
        sqlx::migrate!("../migrations").run(&db).await.unwrap();
        let mut users = [Uuid::nil(); 4];
        for (i, who) in ["ada", "ann", "bob", "ben"].into_iter().enumerate() {
            users[i] = sqlx::query_scalar(
                "INSERT INTO users (username, email) VALUES ($1, $1 || '@t') RETURNING id",
            )
            .bind(who)
            .fetch_one(&db)
            .await
            .unwrap();
        }
        let cold = tempfile::tempdir().unwrap();
        let store = EventStore::new(
            db.clone(),
            TieringConfig {
                cold_path: cold.path().to_str().unwrap().into(),
                ..Default::default()
            },
        );
        let world = Self {
            db,
            store,
            bounds: TierBounds::default(),
            users,
            _cold: cold,
        };
        world.seed().await;
        world
    }

    /// The same after one real tiering run.
    async fn tiered() -> Self {
        let mut world = Self::untiered().await;
        world.tier().await;
        world
    }

    async fn tier(&mut self) {
        let report = self.store.run_once(Utc::now()).await.unwrap().unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        self.bounds = TierBounds::load(&self.db).await.unwrap();
    }

    async fn seed(&self) {
        for (i, (user, agent, tool, status, days, calls)) in CALLS.into_iter().enumerate() {
            sqlx::query(
                "INSERT INTO tool_calls (trace_id, call_id, user_id, agent_name, tool_name, status,
                     duration_ms, started_at)
                 SELECT 't' || $1, 'c' || n, $2, $3, $4, $5, 10,
                        now() - make_interval(days => $6::int)
                   FROM generate_series(1, $7) n",
            )
            .bind(i as i32)
            .bind(user.map(|u| self.users[u]))
            .bind(agent)
            .bind(tool)
            .bind(status)
            .bind(days as i32)
            .bind(calls)
            .execute(&self.db)
            .await
            .unwrap();
            // One trace per group; org B's cost far more than anyone in org A spends.
            sqlx::query(
                "INSERT INTO trace_usage (trace_id, agent_name, user_id, cost_usd, error_count,
                     input_tokens, started_at)
                 VALUES ('t' || $1, $2, $3, $4, $5, 100, now() - make_interval(days => $6::int))",
            )
            .bind(i as i32)
            .bind(agent)
            .bind(user.map(|u| self.users[u]))
            .bind(if agent == OTHER_ORG_AGENT {
                1000.0
            } else {
                1.0
            })
            .bind(i32::from(status == "error"))
            .bind(days as i32)
            .execute(&self.db)
            .await
            .unwrap();
        }
        for user in self.users {
            for days in [COLD, HOT] {
                self.seed_other_tables(user, days as i32).await;
            }
        }
    }

    /// One row in every other table behind an `insights.*` view.
    async fn seed_other_tables(&self, user: Uuid, days: i32) {
        let key = format!("{user}-{days}");
        for sql in [
            "INSERT INTO token_savings (user_id, session_id, layer, program, method, created_at)
             VALUES ($1, $2, 'brevity', 'p', 'measured_bytes', now() - make_interval(days => $3))",
            "INSERT INTO context_reports (user_id, session_id, strategy, level, pool_messages,
                 pool_tokens, kept_messages, kept_tokens, created_at)
             VALUES ($1, $2, 'topk', 'low', 2, 20, 1, 10, now() - make_interval(days => $3))",
            "INSERT INTO user_setting_changes (user_id, field, from_value, to_value, changed_at)
             SELECT $1, 'level', 'low', 'high', now() - make_interval(days => $3)
              WHERE $2::text IS NOT NULL",
            "INSERT INTO chat_sessions (session_id, user_id, title, created_at, updated_at)
             VALUES ($2, $1, 't', now() - make_interval(days => $3),
                     now() - make_interval(days => $3))",
            "INSERT INTO chat_messages (session_id, role, content, timestamp)
             SELECT session_id, 'user', 'hi', now() - make_interval(days => $3)
               FROM chat_sessions WHERE user_id = $1 AND session_id = $2",
            "INSERT INTO flows (flow_id, user_id, session_id, status, created_at, completed_at)
             VALUES ($2, $1, $2, 'completed', now() - make_interval(days => $3),
                     now() - make_interval(days => $3))",
        ] {
            sqlx::query(sql)
                .bind(user)
                .bind(&key)
                .bind(days)
                .execute(&self.db)
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        let agent: Uuid =
            sqlx::query_scalar("INSERT INTO agents (name, owner_id) VALUES ($1, $2) RETURNING id")
                .bind(format!("a-{key}"))
                .bind(user)
                .fetch_one(&self.db)
                .await
                .unwrap();
        sqlx::query(
            "INSERT INTO flow_participants (flow_id, agent_id, created_at)
             VALUES ($1, $2, now() - make_interval(days => $3))",
        )
        .bind(&key)
        .bind(agent)
        .bind(days)
        .execute(&self.db)
        .await
        .unwrap();
    }

    fn org_a(&self) -> Scope {
        Scope::members(vec![self.users[ADA], self.users[ANN]])
    }

    fn org_b(&self) -> Scope {
        Scope::members(vec![self.users[BOB], self.users[BEN]])
    }

    async fn pg(&self, sql: &str, scope: &Scope) -> Result<Vec<Row>, QueryError> {
        let input = PgQueryInput {
            sql: sql.into(),
            validate: false,
        };
        pg_query::run(&self.db, &input, scope).await.map(|r| r.rows)
    }

    async fn lance(&self, sql: &str, scope: &Scope) -> Result<Vec<Row>, QueryError> {
        let input = LanceQueryInput {
            sql: sql.into(),
            validate: false,
        };
        lance_query::run(&self.store, &self.bounds, &input, scope)
            .await
            .map(|r| r.rows)
    }

    /// The distinct users in `relation`, as `scope` sees it.
    async fn pg_users(&self, relation: &str, scope: &Scope) -> BTreeSet<Option<Uuid>> {
        let sql = format!("SELECT DISTINCT user_id FROM {relation}");
        ids(&self
            .pg(&sql, scope)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e:?}")))
    }

    async fn lance_users(&self, dataset: &str, scope: &Scope) -> BTreeSet<Option<Uuid>> {
        let time = LANCE_DATASETS
            .iter()
            .find(|d| d.name == dataset)
            .unwrap()
            .time_column;
        let sql = format!(
            "SELECT DISTINCT user_id FROM {dataset} WHERE {}",
            cold_days(time)
        );
        ids(&self
            .lance(&sql, scope)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e:?}")))
    }

    fn some(&self, who: &[usize]) -> BTreeSet<Option<Uuid>> {
        who.iter().map(|u| Some(self.users[*u])).collect()
    }
}

/// A window around the cold rows, narrow enough for a superuser's 31-day limit.
fn cold_days(time_column: &str) -> String {
    let day = |ago: i64| (Utc::now() - TimeDelta::days(ago)).format("%Y-%m-%d");
    format!(
        "{time_column} >= TIMESTAMP '{}' AND {time_column} < TIMESTAMP '{}'",
        day(COLD + 5),
        day(COLD - 5)
    )
}

fn ids(rows: &[Row]) -> BTreeSet<Option<Uuid>> {
    rows.iter()
        .map(|r| r["user_id"].as_str().map(|s| s.parse().unwrap()))
        .collect()
}

fn int(row: &Row, name: &str) -> i64 {
    row[name]
        .as_i64()
        .unwrap_or_else(|| panic!("{name} in {row:?}"))
}

/// `name -> (calls, failures)` from rows of `name, calls, failures`.
fn by_name(rows: &[Row]) -> BTreeMap<String, (i64, i64)> {
    rows.iter()
        .map(|r| {
            (
                r["name"].as_str().unwrap().to_string(),
                (int(r, "calls"), int(r, "failures")),
            )
        })
        .collect()
}

fn expected(entries: &[(&str, i64, i64)]) -> BTreeMap<String, (i64, i64)> {
    entries
        .iter()
        .map(|(name, calls, failures)| (name.to_string(), (*calls, *failures)))
        .collect()
}

/// Calls and failures by `column` over all history: the tiered days' totals plus the hot rows.
fn failures_by(column: &str) -> String {
    format!(
        "SELECT {column} AS name, sum(calls)::bigint AS calls, sum(failures)::bigint AS failures
           FROM (SELECT {column}, calls, failures FROM insights.tool_calls_daily
                 UNION ALL
                 SELECT {column}, 1, CASE WHEN {FAILED} THEN 1 ELSE 0 END FROM insights.tool_calls
                ) t GROUP BY 1"
    )
}

// ── daily rollups and failures ──────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn failures_by_agent_and_by_tool_count_hot_and_tiered_calls() {
    let w = World::tiered().await;
    let all = Scope::superuser();
    let agents = by_name(&w.pg(&failures_by("agent_name"), &all).await.unwrap());
    assert_eq!(
        agents,
        expected(&[
            ("coder", 8, 3),
            ("mystery", 2, 1),
            (OTHER_ORG_AGENT, 7, 5),
            ("writer", 6, 1),
        ])
    );
    let tools = by_name(&w.pg(&failures_by("tool_name"), &all).await.unwrap());
    assert_eq!(
        tools,
        expected(&[
            ("Bash", 13, 8),
            ("fetch", 2, 0),
            ("lookup", 2, 1),
            ("search", 6, 1),
        ]),
        "a denied call is a call but not a failure"
    );

    // Each person asking the same question counts only what they may see.
    let ann = by_name(
        &w.pg(&failures_by("agent_name"), &Scope::member(w.users[ANN]))
            .await
            .unwrap(),
    );
    assert_eq!(ann, expected(&[("coder", 8, 3)]));
    let org_a = by_name(&w.pg(&failures_by("agent_name"), &w.org_a()).await.unwrap());
    assert_eq!(
        org_a,
        expected(&[("coder", 8, 3), ("mystery", 2, 1), ("writer", 6, 1)])
    );
}

/// The rollups must say what the rows said: the same question before and after tiering, by every
/// key, for tool calls and for spend.
#[tokio::test(flavor = "multi_thread")]
async fn the_daily_rollups_equal_the_rows_they_replaced() {
    let mut w = World::untiered().await;
    let all = Scope::superuser();
    let calls_before = w
        .pg(
            &format!(
                "SELECT (started_at AT TIME ZONE 'UTC')::date AS day, user_id, agent_name,
                        tool_name, status, count(*) AS calls,
                        count(*) FILTER (WHERE {FAILED}) AS failures,
                        sum(duration_ms)::bigint AS total_ms
                   FROM insights.tool_calls WHERE started_at < now() - interval '90 days'
                  GROUP BY 1, 2, 3, 4, 5 ORDER BY 1, 3, 4, 5"
            ),
            &all,
        )
        .await
        .unwrap();
    assert_eq!(calls_before.len(), 6, "every cold group: {calls_before:?}");
    const SPEND: &str = "SELECT (ts AT TIME ZONE 'UTC')::date AS day, user_id, agent_name,
                                sum(traces)::bigint AS traces, sum(input_tokens)::bigint AS tokens,
                                sum(cost_usd) AS cost_usd, sum(error_count)::bigint AS errors
                           FROM insights.trace_spend GROUP BY 1, 2, 3 ORDER BY 1, 3, 2";
    let spend_before = w.pg(SPEND, &all).await.unwrap();

    w.tier().await;
    let calls_after = w
        .pg(
            "SELECT day, user_id, agent_name, tool_name, status, calls, failures, total_ms
               FROM insights.tool_calls_daily ORDER BY 1, 3, 4, 5",
            &all,
        )
        .await
        .unwrap();
    assert_eq!(calls_after, calls_before);
    assert_eq!(w.pg(SPEND, &all).await.unwrap(), spend_before);
}

/// A day is a UTC day, and a call that arrives after its day was rolled up is added to it.
#[tokio::test(flavor = "multi_thread")]
async fn rollup_days_are_utc_and_late_calls_add_to_their_day() {
    let mut w = World::untiered().await;
    let midnight = (Utc::now() - TimeDelta::days(200))
        .date_naive()
        .and_time(NaiveTime::MIN)
        .and_utc();
    let add = async |call: &str, at: chrono::DateTime<Utc>| {
        sqlx::query(
            "INSERT INTO tool_calls (trace_id, call_id, user_id, agent_name, tool_name, status,
                 started_at) VALUES ('edge', $1, $2, 'edge', 'edge', 'error', $3)",
        )
        .bind(call)
        .bind(w.users[ANN])
        .bind(at)
        .execute(&w.db)
        .await
        .unwrap();
    };
    add("last", midnight - TimeDelta::microseconds(1)).await;
    add("first", midnight).await;
    let days = "SELECT day AS name, calls, failures FROM insights.tool_calls_daily
                 WHERE agent_name = 'edge'";
    let (before, after) = (
        (midnight - TimeDelta::days(1)).date_naive().to_string(),
        midnight.date_naive().to_string(),
    );

    w.tier().await;
    let me = Scope::member(w.users[ANN]);
    assert_eq!(
        by_name(&w.pg(days, &me).await.unwrap()),
        expected(&[(&before, 1, 1), (&after, 1, 1)])
    );

    sqlx::query(
        "INSERT INTO tool_calls (trace_id, call_id, user_id, agent_name, tool_name, status,
             started_at) VALUES ('edge', 'late', $1, 'edge', 'edge', 'error', $2)",
    )
    .bind(w.users[ANN])
    .bind(midnight + TimeDelta::hours(1))
    .execute(&w.db)
    .await
    .unwrap();
    w.tier().await;
    w.tier().await;
    assert_eq!(
        by_name(&w.pg(days, &me).await.unwrap()),
        expected(&[(&before, 1, 1), (&after, 2, 2)]),
        "added once, however many runs follow"
    );
}

// ── org admin ───────────────────────────────────────────────────────────────

/// Every view and every cold dataset, so one added without its scope filter fails here.
#[tokio::test(flavor = "multi_thread")]
async fn an_org_admin_sees_every_colleague_and_nobody_in_the_other_org() {
    let w = World::tiered().await;
    for (scope, own, other) in [
        (w.org_a(), [ADA, ANN], [BOB, BEN]),
        (w.org_b(), [BOB, BEN], [ADA, ANN]),
    ] {
        let mut seen = Vec::new();
        for view in PG_VIEWS {
            seen.push((view.name, w.pg_users(view.name, &scope).await));
        }
        for dataset in LANCE_DATASETS {
            // Tiering writes neither: participants stay in Postgres, token_usage is not tiered.
            if !matches!(dataset.name, "flow_participants" | "token_usage") {
                seen.push((dataset.name, w.lance_users(dataset.name, &scope).await));
            }
        }
        for (name, users) in seen {
            // The tool calls and traces give each user only some tiers; every other table has all.
            let sparse = name.contains("tool_calls") || name.contains("trace_");
            assert!(
                if sparse {
                    own.iter().any(|u| users.contains(&Some(w.users[*u])))
                } else {
                    w.some(&own).is_subset(&users)
                },
                "{name}: an admin must see their own organisation, saw {users:?}"
            );
            assert!(
                w.some(&other).is_disjoint(&users),
                "{name}: another organisation's rows are visible"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_org_admin_may_name_a_colleague_but_not_someone_in_the_other_org() {
    let w = World::tiered().await;
    let admin = w.org_a();
    let (ann, bob) = (w.users[ANN], w.users[BOB]);
    let cold = cold_days("started_at");

    let rows = w
        .pg(
            &format!(
                "SELECT sum(calls)::bigint AS n FROM insights.tool_calls_daily
                  WHERE user_id = '{ann}'"
            ),
            &admin,
        )
        .await
        .unwrap();
    assert_eq!(int(&rows[0], "n"), 3);
    let rows = w
        .lance(
            &format!("SELECT count(*) AS n FROM tool_calls WHERE user_id = '{ann}' AND {cold}"),
            &admin,
        )
        .await
        .unwrap();
    assert_eq!(int(&rows[0], "n"), 3);

    for filter in [
        format!("user_id = '{bob}'"),
        format!("user_id IN ('{ann}', '{bob}')"),
    ] {
        let pg = w
            .pg(
                &format!("SELECT count(*) FROM insights.tool_calls_daily WHERE {filter}"),
                &admin,
            )
            .await
            .unwrap_err();
        assert_eq!(pg.code, code::NOT_PERMITTED, "{filter}");
        let lance = w
            .lance(
                &format!("SELECT count(*) FROM tool_calls WHERE {filter} AND {cold}"),
                &admin,
            )
            .await
            .unwrap_err();
        assert_eq!(lance.code, code::NOT_PERMITTED, "{filter}");
    }
}

/// A workspace admin (`role = 'admin'`, not superuser) sees every user's rows (DECISIONS #46,
/// NAS-2057); a plain member sees only their own.
#[tokio::test(flavor = "multi_thread")]
async fn a_workspace_admin_sees_all_and_a_member_sees_own() {
    let w = World::tiered().await;
    sqlx::query("UPDATE users SET role = 'admin' WHERE id = $1")
        .bind(w.users[ADA])
        .execute(&w.db)
        .await
        .unwrap();
    let scope = Scope::for_user(&w.db, w.users[ADA]).await.unwrap();
    assert!(scope.all);
    let users = w.pg_users("insights.trace_spend", &scope).await;
    assert!(w.some(&[ADA, ANN, BOB]).is_subset(&users), "{users:?}");
    assert!(w.lance_users("trace_usage", &scope).await.len() > 1);
    let member = Scope::for_user(&w.db, w.users[ANN]).await.unwrap();
    assert_eq!(
        w.pg_users("insights.trace_spend", &member).await,
        w.some(&[ANN])
    );
    let err = w
        .pg(
            &format!(
                "SELECT count(*) FROM insights.trace_spend WHERE user_id = '{}'",
                w.users[ADA]
            ),
            &member,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, code::NOT_PERMITTED);
}

// ── usernames ───────────────────────────────────────────────────────────────

/// The usernames `insights.users` gives `scope`.
async fn names(w: &World, scope: &Scope) -> Vec<String> {
    w.pg("SELECT username FROM insights.users ORDER BY 1", scope)
        .await
        .unwrap()
        .iter()
        .map(|r| r["username"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn usernames_follow_the_same_scope_as_the_rows() {
    let w = World::untiered().await;
    assert_eq!(
        names(&w, &Scope::superuser()).await,
        ["ada", "ann", "ben", "bob"]
    );
    assert_eq!(names(&w, &w.org_a()).await, ["ada", "ann"]);
    assert_eq!(names(&w, &Scope::member(w.users[ANN])).await, ["ann"]);
    assert!(names(&w, &Scope::members(Vec::new())).await.is_empty());

    // Naming someone out of scope is not a way to learn whether they exist.
    let rows = w
        .pg(
            "SELECT user_id FROM insights.users WHERE username = 'bob'",
            &Scope::member(w.users[ANN]),
        )
        .await
        .unwrap();
    assert!(rows.is_empty(), "{rows:?}");
    for column in ["email", "password_hash", "role"] {
        let err = w
            .pg(
                &format!("SELECT {column} FROM insights.users"),
                &Scope::superuser(),
            )
            .await
            .expect_err(column);
        assert_eq!(err.code, code::UNKNOWN_COLUMN, "{column}");
    }
}

/// "Usage of every user by username": the names, and still every row, the deleted user's and the
/// ones no user is known for included.
#[tokio::test(flavor = "multi_thread")]
async fn spend_by_username_names_everyone_and_loses_no_row() {
    let w = World::tiered().await;
    sqlx::query("UPDATE users SET deleted_at = now(), is_active = false WHERE id = $1")
        .bind(w.users[BOB])
        .execute(&w.db)
        .await
        .unwrap();
    let sql = "SELECT u.username, sum(s.traces)::bigint AS n FROM insights.trace_spend s
                 LEFT JOIN insights.users u ON u.user_id = s.user_id GROUP BY 1";
    let by_user = async |scope: &Scope| -> BTreeMap<Option<String>, i64> {
        w.pg(sql, scope)
            .await
            .unwrap()
            .iter()
            .map(|r| (r["username"].as_str().map(String::from), int(r, "n")))
            .collect()
    };
    let named = |n: &str, traces: i64| (Some(n.to_string()), traces);
    assert_eq!(
        by_user(&Scope::superuser()).await,
        BTreeMap::from([
            named("ada", 3),
            named("ann", 4),
            named("bob", 1),
            named("ben", 1),
            (None, 2)
        ])
    );
    assert_eq!(
        by_user(&Scope::member(w.users[ANN])).await,
        BTreeMap::from([named("ann", 4)])
    );
}

// ── superuser ───────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn a_superuser_sees_every_organisation_and_the_unattributed_rows() {
    let w = World::tiered().await;
    sqlx::query("UPDATE users SET is_superuser = true WHERE id = $1")
        .bind(w.users[BEN])
        .execute(&w.db)
        .await
        .unwrap();
    let scope = Scope::for_user(&w.db, w.users[BEN]).await.unwrap();
    let everyone = w.some(&[ADA, ANN, BOB, BEN]);
    for view in PG_VIEWS {
        let mut users = w.pg_users(view.name, &scope).await;
        if view.name == "insights.tool_calls_daily" {
            // Ben has no tiered tool call.
            users.insert(Some(w.users[BEN]));
        }
        if matches!(view.name, "insights.tool_calls" | "insights.trace_usage") {
            // Bob has no hot one.
            users.insert(Some(w.users[BOB]));
        }
        assert!(everyone.is_subset(&users), "{}: {users:?}", view.name);
    }
    for name in [
        "insights.trace_spend",
        "insights.trace_usage",
        "insights.tool_calls",
        "insights.tool_calls_daily",
    ] {
        assert!(w.pg_users(name, &scope).await.contains(&None), "{name}");
    }
    for name in ["trace_usage", "tool_calls"] {
        let users = w.lance_users(name, &scope).await;
        assert!(users.contains(&None), "{name}");
        assert!(users.contains(&Some(w.users[BOB])), "{name}");
    }

    // The whole is its parts: both organisations plus the rows nobody could be named for.
    let sum = "SELECT sum(traces)::bigint AS n FROM insights.trace_spend";
    let count = async |sql: &str, scope: &Scope| int(&w.pg(sql, scope).await.unwrap()[0], "n");
    let mut parts = count(&format!("{sum} WHERE user_id IS NULL"), &scope).await;
    for user in w.users {
        parts += count(sum, &Scope::member(user)).await;
        let named = count(&format!("{sum} WHERE user_id = '{user}'"), &scope).await;
        assert_eq!(named, count(sum, &Scope::member(user)).await);
    }
    assert_eq!(count(sum, &scope).await, parts);
    assert_eq!(parts, CALLS.len() as i64);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_demoted_superuser_loses_the_fleet_on_the_next_call() {
    let w = World::tiered().await;
    let me = w.users[ADA];
    for (superuser, sees_all) in [(true, true), (false, false)] {
        sqlx::query("UPDATE users SET is_superuser = $2 WHERE id = $1")
            .bind(me)
            .bind(superuser)
            .execute(&w.db)
            .await
            .unwrap();
        let scope = Scope::for_user(&w.db, me).await.unwrap();
        let users = w.pg_users("insights.trace_spend", &scope).await;
        assert_eq!(users.contains(&Some(w.users[BOB])), sees_all);
    }
    assert!(
        Scope::for_user(&w.db, Uuid::new_v4()).await.is_err(),
        "an unknown user has no scope at all"
    );
}

// ── what must not work ──────────────────────────────────────────────────────

/// Asked as a superuser, so a refusal is about the query and not about whose rows they are.
#[tokio::test(flavor = "multi_thread")]
async fn a_superuser_cannot_write_or_leave_the_views() {
    let w = World::tiered().await;
    let all = Scope::superuser();
    let rows = async || -> i64 {
        sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM users) + (SELECT count(*) FROM tool_calls)
                  + (SELECT sum(calls) FROM tool_calls_daily)::bigint",
        )
        .fetch_one(&w.db)
        .await
        .unwrap()
    };
    let before = rows().await;
    for (sql, want) in [
        ("DELETE FROM insights.tool_calls", code::NOT_ALLOWED),
        ("DELETE FROM public.users", code::NOT_ALLOWED),
        (
            "UPDATE public.users SET is_superuser = true",
            code::NOT_ALLOWED,
        ),
        (
            "INSERT INTO public.users (username, email) VALUES ('x', 'x')",
            code::NOT_ALLOWED,
        ),
        ("DROP VIEW insights.tool_calls", code::NOT_ALLOWED),
        ("TRUNCATE public.tool_calls_daily", code::NOT_ALLOWED),
        ("SET ROLE nasiko", code::NOT_ALLOWED),
        ("SELECT 1; DELETE FROM public.users", code::NOT_ALLOWED),
        (
            "SELECT * INTO public.copy FROM insights.tool_calls",
            code::NOT_ALLOWED,
        ),
        (
            "SELECT set_config('insights.scope_all', '1', true)",
            code::NOT_ALLOWED,
        ),
        ("SELECT pg_sleep(1)", code::NOT_ALLOWED),
        ("SELECT pg_read_file('/etc/passwd')", code::NOT_ALLOWED),
        ("SELECT * FROM public.users", code::UNKNOWN_RELATION),
        ("SELECT * FROM users", code::UNKNOWN_RELATION),
        ("SELECT * FROM tool_calls_daily", code::UNKNOWN_RELATION),
        ("SELECT * FROM pg_catalog.pg_shadow", code::UNKNOWN_RELATION),
        (
            "SELECT * FROM information_schema.tables",
            code::UNKNOWN_RELATION,
        ),
        (
            "SELECT (SELECT password_hash FROM public.users LIMIT 1)",
            code::UNKNOWN_RELATION,
        ),
        (
            "SELECT arguments FROM insights.tool_calls",
            code::UNKNOWN_COLUMN,
        ),
        (
            "SELECT content FROM insights.chat_messages",
            code::UNKNOWN_COLUMN,
        ),
        ("SELEC 1", code::INVALID_SQL),
        ("", code::NOT_ALLOWED),
    ] {
        let err = w.pg(sql, &all).await.expect_err(sql);
        assert_eq!(err.code, want, "{sql}: {}", err.message);
    }
    let changing_cte = w
        .pg(
            "WITH gone AS (DELETE FROM public.users RETURNING id) SELECT count(*) FROM gone",
            &all,
        )
        .await;
    assert!(changing_cte.is_err(), "{changing_cte:?}");

    let cold = cold_days("started_at");
    for (sql, want) in [
        ("DELETE FROM tool_calls".into(), code::NOT_ALLOWED),
        ("DROP TABLE tool_calls".into(), code::NOT_ALLOWED),
        (
            "COPY tool_calls TO '/tmp/a7-copy.csv'".into(),
            code::NOT_ALLOWED,
        ),
        (
            "CREATE EXTERNAL TABLE t STORED AS CSV LOCATION '/etc/passwd'".into(),
            code::INVALID_SQL,
        ),
        (
            format!("SELECT count(*) FROM tool_calls WHERE {cold}; DROP TABLE tool_calls"),
            code::NOT_ALLOWED,
        ),
        ("SELECT * FROM '/etc/passwd'".into(), code::UNKNOWN_RELATION),
        ("SELECT * FROM users".into(), code::UNKNOWN_RELATION),
        ("SELECT count(*) FROM tool_calls".into(), code::NARROW_QUERY),
        (
            "SELECT count(*) FROM tool_calls WHERE started_at > now() - interval '365 days'".into(),
            code::NARROW_QUERY,
        ),
        (
            format!("SELECT nope FROM tool_calls WHERE {cold}"),
            code::UNKNOWN_COLUMN,
        ),
    ] {
        let err = w.lance(&sql, &all).await.expect_err(&sql);
        assert_eq!(err.code, want, "{sql}: {}", err.message);
    }
    for column in ["arguments", "output", "error"] {
        let sql = format!("SELECT {column} FROM tool_calls WHERE {cold}");
        assert!(w.lance(&sql, &all).await.is_err(), "{sql}");
    }
    assert_eq!(rows().await, before, "nothing was written");
}

/// Ways of asking for everyone that the `user_id` filter check does not recognise. The scoped
/// views must still hold: each runs, and returns the caller's own rows or none.
#[tokio::test(flavor = "multi_thread")]
async fn no_way_of_writing_the_filter_reaches_the_other_org() {
    let w = World::tiered().await;
    let bob = w.users[BOB];
    let half = &bob.to_string()[..18];
    let filters = [
        "true OR user_id IS NULL".to_string(),
        "user_id IS NOT NULL".to_string(),
        format!("CAST(user_id AS text) LIKE '{half}%'"),
        format!(
            "CAST(user_id AS text) = concat('{half}', '{}')",
            &bob.to_string()[18..]
        ),
        format!("CAST(user_id AS text) >= '{bob}' AND CAST(user_id AS text) <= '{bob}'"),
        format!("lower(CAST(user_id AS text)) = '{bob}'"),
        format!("agent_name = '{OTHER_ORG_AGENT}'"),
    ];
    for scope in [Scope::member(w.users[ANN]), w.org_a()] {
        let other = w.some(&[BOB, BEN]);
        for filter in &filters {
            for view in [
                "insights.trace_spend",
                "insights.trace_usage",
                "insights.tool_calls",
                "insights.tool_calls_daily",
            ] {
                let sql = format!("SELECT DISTINCT user_id FROM {view} WHERE {filter}");
                let users = ids(&w
                    .pg(&sql, &scope)
                    .await
                    .unwrap_or_else(|e| panic!("{sql}: {e:?}")));
                assert!(users.is_disjoint(&other), "{sql}: {users:?}");
            }
            let sql = format!(
                "SELECT DISTINCT user_id FROM tool_calls WHERE {} AND ({filter})",
                cold_days("started_at")
            );
            let users = ids(&w
                .lance(&sql, &scope)
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e:?}")));
            assert!(users.is_disjoint(&other), "{sql}: {users:?}");
        }
        for sql in [
            "SELECT DISTINCT b.user_id FROM insights.tool_calls a CROSS JOIN insights.trace_spend b",
            "SELECT user_id FROM insights.tool_calls UNION SELECT user_id FROM insights.trace_spend",
            "WITH tool_calls AS (SELECT * FROM insights.trace_spend) SELECT user_id FROM tool_calls",
            "SELECT user_id FROM insights.trace_spend s
              WHERE EXISTS (SELECT 1 FROM insights.tool_calls_daily d WHERE d.user_id <> s.user_id)",
        ] {
            let users = ids(&w.pg(sql, &scope).await.unwrap_or_else(|e| panic!("{sql}: {e:?}")));
            assert!(users.is_disjoint(&other), "{sql}: {users:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_in_scope_means_no_users_rows() {
    let w = World::tiered().await;
    let everyone = w.some(&[ADA, ANN, BOB, BEN]);
    for scope in [
        Scope::members(Vec::new()),
        Scope::member(Uuid::new_v4()),
        // The rollup's stand-in for "no user" is not a user anyone can be.
        Scope::member(Uuid::nil()),
    ] {
        for view in PG_VIEWS {
            let users = w.pg_users(view.name, &scope).await;
            assert!(users.is_disjoint(&everyone), "{}: {users:?}", view.name);
            assert!(scope.unattributed || users.is_empty(), "{}", view.name);
        }
        for dataset in LANCE_DATASETS {
            let users = w.lance_users(dataset.name, &scope).await;
            assert!(users.is_disjoint(&everyone), "{}: {users:?}", dataset.name);
            assert!(scope.unattributed || users.is_empty(), "{}", dataset.name);
        }
    }
}

/// The option behind the next test, on every view: one added later, or redefined with
/// `CREATE OR REPLACE VIEW` (which drops it), would quietly leak again.
#[tokio::test(flavor = "multi_thread")]
async fn every_view_checks_the_scope_before_the_callers_filter() {
    let w = World::untiered().await;
    let without: Vec<String> = sqlx::query_scalar(
        "SELECT relname::text FROM pg_class
          WHERE relnamespace = 'insights'::regnamespace AND relkind = 'v'
            AND NOT COALESCE('security_barrier=true' = ANY(reloptions), false)",
    )
    .fetch_all(&w.db)
    .await
    .unwrap();
    assert!(without.is_empty(), "not a security_barrier: {without:?}");
}

/// A filter that fails on a row must not be tried on rows the caller cannot see: its error would
/// quote their values, or answer a yes/no question about them. Both filters are fine on every row
/// Ann may see, so for her both must simply run.
#[tokio::test(flavor = "multi_thread")]
async fn an_error_never_tells_about_rows_out_of_scope() {
    let w = World::tiered().await;
    let ann = Scope::member(w.users[ANN]);
    let quotes_a_value = "CASE WHEN agent_name = 'coder' THEN 1 \
                          ELSE CAST(agent_name AS integer) END = 1";
    let answers_a_question = "1 / (CASE WHEN cost_usd > 500 THEN 0 ELSE 1 END) = 1";
    let mut leaks = Vec::new();
    for filter in [quotes_a_value, answers_a_question] {
        let pg = format!("SELECT count(*) AS n FROM insights.trace_usage WHERE {filter}");
        let lance = format!(
            "SELECT count(*) AS n FROM trace_usage WHERE {} AND {filter}",
            cold_days("started_at")
        );
        for (tool, result) in [
            ("postgres", w.pg(&pg, &ann).await),
            ("lance", w.lance(&lance, &ann).await),
        ] {
            if let Err(e) = result {
                leaks.push(format!(
                    "{tool}: {filter}\n    -> {}: {}",
                    e.code, e.message
                ));
            }
        }
    }
    assert!(leaks.is_empty(), "\n  {}", leaks.join("\n  "));
}

/// A planner's estimate counts every user's rows, so one that a filter moves says whether anyone
/// has such a row, and the rest say how much there is. Only who sees every row may be given it.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_estimate_never_tells_about_rows_out_of_scope() {
    let w = World::tiered().await;
    let pg = PgQueryInput {
        sql: format!(
            "SELECT cost_usd FROM insights.trace_usage WHERE agent_name = '{OTHER_ORG_AGENT}'"
        ),
        validate: true,
    };
    let select = format!(
        "SELECT cost_usd FROM trace_usage WHERE {}",
        cold_days("started_at")
    );
    let lance = LanceQueryInput {
        sql: select.clone(),
        validate: true,
    };
    let mut told = Vec::new();
    for (who, scope) in [
        ("member", Scope::member(w.users[ANN])),
        ("org admin", w.org_a()),
        ("superuser", Scope::superuser()),
    ] {
        let plans = [
            ("postgres", pg_query::run(&w.db, &pg, &scope).await),
            (
                "lance",
                lance_query::run(&w.store, &w.bounds, &lance, &scope).await,
            ),
        ];
        for (tool, result) in plans {
            // Still a plan, so the caller knows the query is valid.
            let plan = result.unwrap().plan.expect("validate returns a plan");
            if scope.all {
                assert!(plan.est_rows.is_some(), "{tool}: a superuser's estimate");
            } else if plan.est_rows.is_some() || plan.est_cost.is_some() {
                told.push(format!("{who}, {tool} validate: {plan:?}"));
            }
        }
        // A plan shows the same estimates once it is verbose.
        for explain in ["EXPLAIN", "EXPLAIN VERBOSE"] {
            match w.lance(&format!("{explain} {select}"), &scope).await {
                Ok(rows) if !scope.all && format!("{rows:?}").contains("Rows=") => {
                    told.push(format!("{who}, lance {explain}"));
                }
                Ok(_) => {}
                Err(e) => {
                    assert_eq!((explain, scope.all), ("EXPLAIN VERBOSE", false), "{e:?}");
                    assert_eq!(e.code, code::NOT_PERMITTED);
                }
            }
        }
    }
    assert!(told.is_empty(), "\n  {}", told.join("\n  "));
}
