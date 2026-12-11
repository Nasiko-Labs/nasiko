//! Agent X-ray's own accuracy (PRD 009, the five metrics): `GET /api/xray/metrics`, for
//! superusers. Every number is read from `agent_xray_reports` and `agent_xray_findings` over the
//! last `days` days; nothing here reads a finding's detail or the source it quotes.
//!
//! These numbers decide, rule by rule, whether a rule may one day stop an upload: a rule whose
//! files say "cannot run" while the running agent works (a false alarm) must not.
//!
//! External agents are left out of every metric: no file was read for them, so there is nothing
//! to be right or wrong about.

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use nasiko_xray::rules::{self, Effect};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use super::xray::internal_error;
use crate::auth::Claims;
use crate::refusal::{Refusal, data};
use crate::state::AppState;

/// How far back the metrics look by default: the PRD's one-month gate.
const DEFAULT_DAYS: i32 = 30;
const MAX_DAYS: i32 = 365;

#[derive(Deserialize)]
pub(crate) struct MetricsQuery {
    days: Option<i32>,
}

/// The five PRD metrics.
#[derive(Debug, Serialize)]
pub struct Metrics {
    pub days: i32,
    pub rules_version: &'static str,
    /// Reports of every way in but external agents.
    pub reports: i64,
    pub false_passes: FalsePasses,
    /// Per rule: file findings the live check then passed.
    pub false_alarms: Vec<RuleCount>,
    /// Per rule and rules version: how often it fired (a gap) or could not be decided.
    pub rules_fired: Vec<RuleFired>,
    pub time_to_running: TimeToRunning,
    pub fixed_after_report: FixedAfterReport,
}

/// The files said the agent can run; the running agent said it cannot.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct FalsePasses {
    /// Reports the live check has added to.
    pub checked_live: i64,
    pub false_passes: i64,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct RuleCount {
    pub rule_id: String,
    pub count: i64,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct RuleFired {
    pub rule_version: String,
    pub rule_id: String,
    pub gaps: i64,
    pub unknowns: i64,
}

/// From a build's start to the live check that saw its agent answer, in seconds.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct TimeToRunning {
    pub builds: i64,
    pub median_secs: Option<f64>,
    pub p90_secs: Option<f64>,
}

/// Successive reports of one agent, after one with a blocking problem.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct FixedAfterReport {
    /// Reports that followed one with a blocking problem.
    pub after_a_problem: i64,
    /// Of those, the ones with fewer blocking problems.
    pub fewer_problems: i64,
    /// Of those, the ones with none left.
    pub no_problems: i64,
}

/// `GET /api/xray/metrics?days=30`. Superusers only: the numbers span every user's agents.
pub(crate) async fn get_metrics(
    State(state): State<AppState>,
    claims: Claims,
    Query(query): Query<MetricsQuery>,
) -> Response {
    if !claims.is_superuser {
        return Refusal::new(
            StatusCode::FORBIDDEN,
            "superuser_only",
            "X-ray metrics are for superusers",
        )
        .into_response();
    }
    let days = query.days.unwrap_or(DEFAULT_DAYS).clamp(1, MAX_DAYS);
    match read(&state.db, days).await {
        Ok(metrics) => data(StatusCode::OK, metrics),
        Err(e) => {
            tracing::error!(error = %e, "agent x-ray: could not read the metrics");
            internal_error()
        }
    }
}

/// The reports this window covers, as a CTE the queries below share.
const IN_WINDOW: &str = "WITH r AS ( \
     SELECT * FROM agent_xray_reports \
     WHERE way_in <> 'external' AND created_at > now() - make_interval(days => $1))";

pub async fn read(db: &PgPool, days: i32) -> Result<Metrics, sqlx::Error> {
    let reports: i64 = sqlx::query_scalar(&format!("{IN_WINDOW} SELECT count(*) FROM r"))
        .bind(days)
        .fetch_one(db)
        .await?;

    let false_passes: FalsePasses = sqlx::query_as(&format!(
        "{IN_WINDOW} SELECT \
             count(*) FILTER (WHERE report->'attestation' IS NOT NULL \
                              AND report->'attestation' <> 'null') AS checked_live, \
             count(*) FILTER (WHERE report->>'static_verdict' \
                                    IN ('can_run_confirmed', 'can_run_unconfirmed') \
                              AND verdict = 'cannot_run') AS false_passes \
         FROM r"
    ))
    .bind(days)
    .fetch_one(db)
    .await?;

    let false_alarms: Vec<RuleCount> = sqlx::query_as(&format!(
        "{IN_WINDOW} SELECT f.rule_id, count(*) AS count \
         FROM r JOIN agent_xray_findings f ON f.report_id = r.id \
         WHERE f.stage <> 'after_deploy' AND f.outcome <> 'pass' \
           AND EXISTS (SELECT 1 FROM agent_xray_findings l \
                       WHERE l.report_id = r.id AND l.stage = 'after_deploy' \
                         AND l.rule_id = f.rule_id AND l.outcome = 'pass') \
         GROUP BY f.rule_id ORDER BY count DESC, f.rule_id"
    ))
    .bind(days)
    .fetch_all(db)
    .await?;

    let rules_fired: Vec<RuleFired> = sqlx::query_as(&format!(
        "{IN_WINDOW} SELECT r.rule_version, f.rule_id, \
             count(*) FILTER (WHERE f.outcome = 'gap') AS gaps, \
             count(*) FILTER (WHERE f.outcome = 'unknown') AS unknowns \
         FROM r JOIN agent_xray_findings f ON f.report_id = r.id \
         WHERE f.outcome <> 'pass' \
         GROUP BY r.rule_version, f.rule_id ORDER BY gaps DESC, f.rule_id"
    ))
    .bind(days)
    .fetch_all(db)
    .await?;

    let time_to_running: TimeToRunning = sqlx::query_as(&format!(
        "{IN_WINDOW}, t AS ( \
             SELECT extract(epoch FROM r.updated_at - b.created_at)::float8 AS secs \
             FROM r JOIN agent_builds b ON b.id = r.build_id \
             WHERE (r.report->'attestation'->>'reachable')::boolean) \
         SELECT count(*) AS builds, \
             percentile_cont(0.5) WITHIN GROUP (ORDER BY secs) AS median_secs, \
             percentile_cont(0.9) WITHIN GROUP (ORDER BY secs) AS p90_secs \
         FROM t"
    ))
    .bind(days)
    .fetch_one(db)
    .await?;

    // A report's blocking problems: its blocking rules with a gap that the live check did not
    // pass, each counted once.
    let fixed_after_report: FixedAfterReport = sqlx::query_as(&format!(
        "{IN_WINDOW}, n AS ( \
             SELECT r.agent_id, r.created_at, ( \
                 SELECT count(DISTINCT f.rule_id) FROM agent_xray_findings f \
                 WHERE f.report_id = r.id AND f.outcome = 'gap' AND f.rule_id = ANY($2) \
                   AND NOT EXISTS (SELECT 1 FROM agent_xray_findings l \
                                   WHERE l.report_id = r.id AND l.stage = 'after_deploy' \
                                     AND l.rule_id = f.rule_id AND l.outcome = 'pass') \
             ) AS problems \
             FROM r WHERE r.report IS NOT NULL), \
         s AS ( \
             SELECT problems, \
                 lag(problems) OVER (PARTITION BY agent_id ORDER BY created_at) AS before \
             FROM n) \
         SELECT count(*) FILTER (WHERE before > 0) AS after_a_problem, \
             count(*) FILTER (WHERE before > 0 AND problems < before) AS fewer_problems, \
             count(*) FILTER (WHERE before > 0 AND problems = 0) AS no_problems \
         FROM s"
    ))
    .bind(days)
    .bind(blocking_rules())
    .fetch_one(db)
    .await?;

    Ok(Metrics {
        days,
        rules_version: rules::RULE_VERSION,
        reports,
        false_passes,
        false_alarms,
        rules_fired,
        time_to_running,
        fixed_after_report,
    })
}

/// The ids of the rules that stop an agent from running.
fn blocking_rules() -> Vec<String> {
    rules::RULES
        .iter()
        .filter(|rule| rule.effect == Effect::Blocks)
        .map(|rule| rule.id.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_blocking_rules_count_as_problems() {
        let blocking = blocking_rules();
        assert!(blocking.contains(&rules::id::PORT_MISMATCH.to_string()));
        assert!(!blocking.contains(&rules::id::NO_SPAN_EXPORT.to_string()));
        assert!(!blocking.contains(&rules::id::UNSUPPORTED_LANGUAGE.to_string()));
    }
}
