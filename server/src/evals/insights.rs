//! What the Evals pages read besides evals themselves: the models a person can test and their
//! prices, whether their Claude Code goes through a router (and what it saved), their Claude Code
//! spend over the last 30 days, and how long their own build steps usually take.

use std::collections::BTreeMap;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use super::view::{StepTimes, provider_name};

/// Claude Code's integration id.
pub const CLAUDE: &str = "claude";
/// Tokens one replayed task is assumed to take when no eval says (the agent reads a lot).
const DEFAULT_TASK_TOKENS: (f64, f64) = (300_000.0, 6_000.0);
/// Spend over the window above which TokenOps suggests testing cheaper models.
const HINT_MIN_SPEND_USD: f64 = 20.0;
/// The card's window: a rolling 30 days, not the calendar month, which would empty it on the 1st.
const HINT_WINDOW_DAYS: i64 = 30;
/// Models the Models panel ticks for a first run.
const SUGGESTED: usize = 2;

/// One model a person can test: one of their LLM configs.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ModelOption {
    /// The `llm_configs.id`; the baseline's is its model name when no config serves it.
    pub id: String,
    /// The model, as runs and results name it.
    pub name: String,
    pub provider: String,
    /// The LLM config's name.
    pub setup: Option<String>,
    /// Dollars per million tokens; `None` when the router has no price (it can't be picked).
    pub input: Option<f64>,
    pub output: Option<f64>,
    /// Rough dollars per task and attempt.
    pub per_task: f64,
    /// Ticked for a first run: the cheapest priced models.
    pub suggested: bool,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ModelsList {
    /// The model the sessions used, the one every other is compared with.
    pub baseline: ModelOption,
    /// Whether one of the person's configs serves the baseline, so it can be re-run.
    pub baseline_connected: bool,
    pub models: Vec<ModelOption>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Config {
    pub id: Uuid,
    pub name: String,
    pub provider: String,
    pub model: Option<String>,
}

impl Config {
    /// The name runs and results use: the model, else the config's name.
    pub fn display(&self) -> &str {
        self.model.as_deref().unwrap_or(&self.name)
    }
}

pub async fn configs(db: &PgPool, user_id: Uuid) -> Result<Vec<Config>> {
    Ok(sqlx::query_as(
        "SELECT id, name, provider, model FROM llm_configs \
         WHERE created_by = $1 AND deleted_at IS NULL ORDER BY name",
    )
    .bind(user_id)
    .fetch_all(db)
    .await?)
}

/// The config a run names: by config name first, then by model (the name the page shows).
pub fn config_named<'a>(configs: &'a [Config], name: &str) -> Option<&'a Config> {
    configs
        .iter()
        .find(|c| c.name == name)
        .or_else(|| configs.iter().find(|c| c.model.as_deref() == Some(name)))
}

#[derive(sqlx::FromRow)]
struct Price {
    provider: String,
    model: String,
    input: f64,
    output: f64,
}

/// Today's price of each model, any provider; a config's own provider is preferred by the
/// caller.
async fn prices(db: &PgPool, models: &[String]) -> Result<Vec<Price>> {
    Ok(sqlx::query_as(
        "SELECT DISTINCT ON (provider, model) provider, model, \
                input_price_per_1m::float8 AS input, output_price_per_1m::float8 AS output \
         FROM model_pricing \
         WHERE model = ANY($1) AND effective_from <= now() \
           AND (effective_until IS NULL OR effective_until > now()) \
         ORDER BY provider, model, effective_from DESC",
    )
    .bind(models)
    .fetch_all(db)
    .await?)
}

fn price_of<'a>(prices: &'a [Price], provider: &str, model: &str) -> Option<&'a Price> {
    prices
        .iter()
        .find(|p| p.model == model && p.provider == provider)
        .or_else(|| prices.iter().find(|p| p.model == model))
}

/// The models list. `baseline` is the model the eval's sessions used (else the person's most
/// used Claude Code model lately); `task_tokens` the mean input and output tokens of its tasks.
pub async fn models(
    db: &PgPool,
    user_id: Uuid,
    baseline: Option<String>,
    task_tokens: Option<(f64, f64)>,
) -> Result<ModelsList> {
    let configs = configs(db, user_id).await?;
    let baseline = match baseline {
        Some(m) => m,
        None => recent_claude_model(db, user_id).await?.unwrap_or_default(),
    };
    let mut names: Vec<String> = configs.iter().map(|c| c.display().to_string()).collect();
    names.push(baseline.clone());
    let prices = prices(db, &names).await?;
    let (tin, tout) = task_tokens.unwrap_or(DEFAULT_TASK_TOKENS);
    let option = |id: String, name: &str, provider: &str, setup: Option<String>| {
        let price = price_of(&prices, provider, name);
        let provider = match (provider, price) {
            ("", Some(p)) => p.provider.as_str(),
            _ => provider,
        };
        ModelOption {
            id,
            name: name.to_string(),
            provider: provider_name(provider),
            setup,
            input: price.map(|p| p.input),
            output: price.map(|p| p.output),
            per_task: price.map_or(0.0, |p| {
                ((tin * p.input + tout * p.output) / 1e6 * 100.0).round() / 100.0
            }),
            suggested: false,
        }
    };
    let serving = configs
        .iter()
        .find(|c| c.model.as_deref() == Some(baseline.as_str()));
    let base = match serving {
        Some(c) => option(
            c.id.to_string(),
            &baseline,
            &c.provider,
            Some(c.name.clone()),
        ),
        None => option(baseline.clone(), &baseline, "", None),
    };
    let mut models: Vec<ModelOption> = Vec::new();
    for c in &configs {
        let name = c.display();
        if name == baseline || models.iter().any(|m| m.name == name) {
            continue;
        }
        models.push(option(
            c.id.to_string(),
            name,
            &c.provider,
            Some(c.name.clone()),
        ));
    }
    let mut cheapest: Vec<usize> = (0..models.len())
        .filter(|i| models[*i].input.is_some())
        .collect();
    cheapest.sort_by(|a, b| models[*a].per_task.total_cmp(&models[*b].per_task));
    for i in cheapest.into_iter().take(SUGGESTED) {
        models[i].suggested = true;
    }
    Ok(ModelsList {
        baseline: base,
        baseline_connected: serving.is_some(),
        models,
    })
}

/// The model the person's Claude Code used most (output tokens) in the last 30 days.
async fn recent_claude_model(db: &PgPool, user_id: Uuid) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT u.model FROM trace_usage u JOIN agents a ON a.id = u.agent_id \
         WHERE u.user_id = $1 AND a.coding_agent_integration_id = $2 \
           AND u.started_at > now() - interval '30 days' AND u.model IS NOT NULL \
         GROUP BY u.model ORDER BY sum(u.output_tokens) DESC LIMIT 1",
    )
    .bind(user_id)
    .bind(CLAUDE)
    .persistent(false)
    .fetch_optional(db)
    .await?)
}

/// The routing banner: whether Claude Code goes through one of the person's routers, and what
/// it did since.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Routing {
    /// `not_connected`, `connected` or `model_in_router` (the router can serve a model this
    /// eval tested).
    pub state: &'static str,
    pub router: Option<String>,
    pub router_models: Vec<String>,
    pub since: Option<DateTime<Utc>>,
    pub requests: i64,
    /// Dollars saved against sending every call to the baseline model.
    pub saved: f64,
    pub fell_back_pct: f64,
}

#[derive(sqlx::FromRow)]
struct Attached {
    agent_id: Uuid,
    name: String,
    model: Option<String>,
    tier1_model: Option<String>,
    tier2_model: Option<String>,
    tier3_model: Option<String>,
}

#[derive(sqlx::FromRow)]
struct RoutedCalls {
    since: Option<DateTime<Utc>>,
    requests: i64,
    cost: f64,
    at_baseline: Option<f64>,
    fell_back: i64,
}

/// `tested`: the models an eval ran (by model name); `baseline`: the model it compares with.
pub async fn routing(
    db: &PgPool,
    user_id: Uuid,
    tested: &[String],
    baseline: Option<&str>,
) -> Result<Routing> {
    let attached: Option<Attached> = sqlx::query_as(
        "SELECT a.id AS agent_id, c.name, c.model, c.tier1_model, c.tier2_model, c.tier3_model \
         FROM agents a JOIN llm_configs c ON c.id = a.llm_config_id AND c.deleted_at IS NULL \
         WHERE a.owner_id = $1 AND a.coding_agent_integration_id = $2 AND a.deleted_at IS NULL \
           AND a.llm_tokens_revoked_at IS NULL \
         LIMIT 1",
    )
    .bind(user_id)
    .bind(CLAUDE)
    .fetch_optional(db)
    .await?;
    let Some(attached) = attached else {
        return Ok(Routing {
            state: "not_connected",
            router: None,
            router_models: Vec::new(),
            since: None,
            requests: 0,
            saved: 0.0,
            fell_back_pct: 0.0,
        });
    };
    let tiers: Vec<String> = [
        &attached.tier1_model,
        &attached.tier2_model,
        &attached.tier3_model,
    ]
    .into_iter()
    .flatten()
    .cloned()
    .collect();
    let router_models = if tiers.is_empty() {
        attached.model.iter().cloned().collect()
    } else {
        tiers.clone()
    };
    let calls: RoutedCalls = sqlx::query_as(
        "WITH base AS ( \
             SELECT input_price_per_1m::float8 AS i, output_price_per_1m::float8 AS o, \
                    COALESCE(cache_read_price_per_1m, input_price_per_1m)::float8 AS r, \
                    COALESCE(cache_creation_price_per_1m, input_price_per_1m)::float8 AS w \
             FROM model_pricing WHERE model = $2 AND effective_from <= now() \
               AND (effective_until IS NULL OR effective_until > now()) \
             ORDER BY (provider = 'anthropic') DESC, effective_from DESC LIMIT 1) \
         SELECT min(u.started_at) AS since, count(*)::bigint AS requests, \
                COALESCE(sum(u.router_cost_usd), 0)::float8 AS cost, \
                sum((u.router_input_tokens * b.i + u.router_output_tokens * b.o \
                     + u.router_cache_read_tokens * b.r \
                     + u.router_cache_creation_tokens * b.w) / 1e6)::float8 AS at_baseline, \
                count(*) FILTER (WHERE u.router_error_count > 0)::bigint AS fell_back \
         FROM trace_usage u LEFT JOIN base b ON true \
         WHERE u.agent_id = $1 AND u.priced_by = 'router'",
    )
    .bind(attached.agent_id)
    .bind(baseline.unwrap_or_default())
    .persistent(false)
    .fetch_one(db)
    .await?;
    let in_router = !tiers.is_empty() && tested.iter().any(|m| tiers.contains(m));
    Ok(Routing {
        state: if in_router {
            "model_in_router"
        } else {
            "connected"
        },
        router: Some(attached.name),
        router_models,
        since: calls.since,
        requests: calls.requests,
        saved: calls
            .at_baseline
            .map_or(0.0, |b| ((b - calls.cost).max(0.0) * 100.0).round() / 100.0),
        fell_back_pct: if calls.requests > 0 {
            (calls.fell_back as f64 * 1000.0 / calls.requests as f64).round() / 10.0
        } else {
            0.0
        },
    })
}

/// TokenOps' card: the last 30 days' Claude Code spend.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct MonitorHint {
    pub spend: f64,
    pub sessions: i64,
    /// Whether the spend is worth testing cheaper models for.
    pub show: bool,
}

pub async fn monitor_hint(db: &PgPool, user_id: Uuid, now: DateTime<Utc>) -> Result<MonitorHint> {
    let since = now - chrono::Duration::days(HINT_WINDOW_DAYS);
    let (spend, sessions): (f64, i64) = sqlx::query_as(
        "SELECT COALESCE(sum(u.cost_usd), 0)::float8, count(DISTINCT u.session_id)::bigint \
         FROM trace_usage u JOIN agents a ON a.id = u.agent_id \
         WHERE u.user_id = $1 AND a.coding_agent_integration_id = $2 AND u.started_at >= $3",
    )
    .bind(user_id)
    .bind(CLAUDE)
    .bind(since)
    .persistent(false)
    .fetch_one(db)
    .await?;
    let spend = (spend * 100.0).round() / 100.0;
    Ok(MonitorHint {
        spend,
        sessions,
        show: spend >= HINT_MIN_SPEND_USD,
    })
}

/// How long this person's last steps of each kind took (the median of the last 20), to tell
/// how long a build has left; a kind with none keeps its default.
pub async fn step_times(db: &PgPool, user_id: Uuid) -> Result<StepTimes> {
    let rows: Vec<(String, f64)> = sqlx::query_as(
        "SELECT kind, percentile_cont(0.5) WITHIN GROUP (ORDER BY secs)::float8 FROM ( \
             SELECT kind, extract(epoch FROM finished_at - started_at)::float8 AS secs, \
                    row_number() OVER (PARTITION BY kind ORDER BY finished_at DESC) AS n \
             FROM eval_jobs \
             WHERE user_id = $1 AND status = 'done' AND started_at IS NOT NULL \
               AND kind IN ('harvest', 'task_rewrite', 'task_build', 'task_screen')) recent \
         WHERE n <= 20 GROUP BY kind",
    )
    .bind(user_id)
    .fetch_all(db)
    .await?;
    let found: BTreeMap<String, f64> = rows.into_iter().collect();
    let mut times = StepTimes::default();
    for (kind, slot) in [
        ("harvest", &mut times.harvest),
        ("task_rewrite", &mut times.rewrite),
        ("task_build", &mut times.build),
        ("task_screen", &mut times.screen),
    ] {
        if let Some(secs) = found.get(kind).filter(|s| **s > 0.0) {
            *slot = *secs;
        }
    }
    Ok(times)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(name: &str, model: Option<&str>) -> Config {
        Config {
            id: Uuid::new_v4(),
            name: name.into(),
            provider: "openai".into(),
            model: model.map(str::to_string),
        }
    }

    #[test]
    fn runs_name_configs_by_name_then_by_model() {
        let list = vec![config("cheap", Some("gpt-5.2")), config("gpt-5.2", None)];
        assert_eq!(config_named(&list, "gpt-5.2").unwrap().model, None);
        assert_eq!(config_named(&list, "cheap").unwrap().name, "cheap");
        assert!(config_named(&list, "nope").is_none());
        assert_eq!(list[0].display(), "gpt-5.2");
    }
}
