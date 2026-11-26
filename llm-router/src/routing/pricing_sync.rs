//! Pricing sync from the Portkey models database (`github.com/Portkey-AI/models`,
//! MIT) — a community-maintained price book for 2,000+ models across 40+ providers,
//! served over a free, no-auth JSON API. Most providers' list endpoints don't expose
//! pricing, so without this the platform is stuck hand-seeding `model_pricing` rows that
//! go stale (the "stale by Friday" problem).
//!
//! The book lags the providers, so a custom provider whose own model list carries prices
//! (Together, Novita) or names the model an alias bills as (Mistral) is read from that list
//! too (`listing_prices`). Where both price a model, the provider's own list wins; rows it
//! wrote carry their own `notes` prefix, and an operator's row still beats both. For the few
//! models neither prices right, a reviewed correction shipped in the repo
//! (`price_corrections`) beats the list and the book alike.
//!
//! For every provider with a platform key configured (same set as the model-catalog
//! sync), we resolve the upstream's Portkey slug — env override
//! `PORTKEY_PROVIDER_<LABEL>`, then a host mapping of the configured base URL
//! (`api.deepseek.com` → `deepseek`), then the label itself — fetch
//! `{PORTKEY_PRICING_BASE_URL}/pricing/{slug}.json`, and upsert into `model_pricing`
//! with real price history: a model whose prices changed gets its current row closed
//! (`effective_until`) and a new row opened; unchanged prices are left untouched, so a
//! sync is a no-op when nothing moved.
//!
//! Rows are written under the router's own provider label (e.g. `openai` even when the
//! upstream is DeepSeek) so exact `(provider, model)` cost lookups hit; the model-only
//! fallback keeps them visible to the other pricing paths. Curated seed rows stay as
//! the offline baseline — a failed sync changes nothing to the price rows.
//!
//! What a pass did is not left to the logs: every entry point records its outcome on
//! the provider's `custom_providers` row (`last_pricing_sync_*` for the latest attempt,
//! `last_pricing_success_*` for the latest book actually applied), so an admin can see
//! a provider whose book could not be applied. A sync that finds nothing to change is
//! `ok`; only a book that was not applied is `failed`.
//!
//! Unit conversion: Portkey prices are **cents per token**; `model_pricing` is USD
//! per 1M tokens — multiply by 10,000.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use sqlx::PgPool;

use super::catalog::{self, CustomProviderEntry};
use super::listing_prices::ListingKind;
use super::price_corrections::{self, CorrectionBook};
use super::price_provenance::{LISTING_PREFIX, OPENROUTER_PREFIX, PORTKEY_PREFIX, Provenance};
use crate::config::GatewayConfig;

/// Upper bound on a pricing fetch.
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// Delay before the first sync so it never competes with boot-critical work.
const INITIAL_DELAY: Duration = Duration::from_secs(10);

/// `tokio::time::interval` panics on a zero period, and `PRICING_SYNC_INTERVAL_SECS`
/// is operator-supplied, so floor it rather than trusting the input.
const MIN_INTERVAL: Duration = Duration::from_secs(60);

/// Default Portkey pricing API base (no auth required).
const DEFAULT_PRICING_BASE: &str = "https://configs.portkey.ai";

/// Providers whose Portkey price book is fetched on every pass whether or not a
/// platform key is configured for them: `(label, canonical base URL)`.
const PUBLIC_PRICE_BOOKS: &[(&str, &str)] = &[
    ("anthropic", "https://api.anthropic.com"),
    ("openai", "https://api.openai.com"),
    // The free plane has no platform Gemini key (users bring their own), so without
    // this its Gemini picker showed only migration-seeded 1.5-era models.
    ("gemini", "https://generativelanguage.googleapis.com"),
];

/// How a provider bills a model's cached input when its price book lists no cached price.
#[derive(Debug, Clone, Copy, PartialEq)]
enum UnlistedCachedRate {
    /// Every input token at the standard rate: the model has no cached tier.
    AtInputRate,
    /// This share of the input rate.
    ShareOfInput(f64),
}

impl UnlistedCachedRate {
    fn for_input(self, input_per_1m: f64) -> f64 {
        match self {
            Self::AtInputRate => input_per_1m,
            Self::ShareOfInput(share) => round4(input_per_1m * share),
        }
    }
}

/// Each provider's own documented rule, by Portkey slug. Portkey's book just omits the
/// cached price for the models a rule covers, and the pricing engine would fill the gap
/// with a guessed discount. A model Portkey lags the provider on is priced by the rule until
/// the book carries its cached price, which the next sync picks up; an operator row
/// overrides either.
const UNLISTED_CACHED_RATES: &[(&str, UnlistedCachedRate)] = &[
    // "Models without a cached input price bill every input token at the standard rate"
    // (https://docs.together.ai/docs/inference/chat/prompt-caching).
    ("together-ai", UnlistedCachedRate::AtInputRate),
    // "Cached tokens are billed at 10% of the standard input token price"
    // (https://docs.mistral.ai/studio/conversations/advanced/prompt-caching); every cached
    // price on Mistral's pricing page is exactly a tenth of its input price.
    ("mistral-ai", UnlistedCachedRate::ShareOfInput(0.10)),
];

/// OpenRouter's own model catalog (public, no auth) — it publishes live per-token
/// pricing directly, so unlike the other spokes this needs no Portkey slug lookup.
const DEFAULT_OPENROUTER_MODELS_URL: &str = "https://openrouter.ai/api/v1/models";

/// One model's converted prices, USD per 1M tokens. Cache columns are
/// both-or-neither (see [`ModelPrices::cache`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPrices {
    pub input_per_1m: f64,
    pub output_per_1m: f64,
    pub cache_creation_per_1m: Option<f64>,
    pub cache_creation_1h_per_1m: Option<f64>,
    pub cache_read_per_1m: Option<f64>,
}

impl ModelPrices {
    /// From Portkey's `pay_as_you_go` object (cents per token). `None` when the
    /// required input/output prices are missing.
    fn from_pay_as_you_go(payg: &serde_json::Value) -> Option<Self> {
        let cents_to_usd_per_1m = |v: &serde_json::Value| {
            v.get("price")
                .and_then(|p| p.as_f64())
                .map(|c| c * 10_000.0)
                .filter(|rate| rate.is_finite() && *rate >= 0.0 && *rate < 1_000_000.0)
        };
        let input = cents_to_usd_per_1m(payg.get("request_token")?)?;
        let output = cents_to_usd_per_1m(payg.get("response_token")?)?;
        Some(Self {
            input_per_1m: round4(input),
            output_per_1m: round4(output),
            cache_creation_1h_per_1m: cents_to_usd_per_1m(
                &payg["additional_units"]["cache_write_1h"],
            )
            .map(round4),
            ..Self::cache(
                cents_to_usd_per_1m(&payg["cache_write_input_token"]),
                cents_to_usd_per_1m(&payg["cache_read_input_token"]),
            )
        })
    }

    /// Absence means unknown, not free. Each cache class resolves independently.
    fn cache(write: Option<f64>, read: Option<f64>) -> Self {
        let creation = write.map(round4);
        let read = read.map(round4);
        Self {
            input_per_1m: 0.0,
            output_per_1m: 0.0,
            cache_creation_per_1m: creation,
            cache_creation_1h_per_1m: None,
            cache_read_per_1m: read,
        }
    }
}

/// model_pricing is DECIMAL(10,4) — round to 4dp so change detection compares what
/// would actually be stored (no churn from sub-4dp noise).
pub(super) fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

/// For a provider in [`UNLISTED_CACHED_RATES`], price each model's unlisted cached-input
/// rate by its rule. Cache-write rates are left as the book has them.
fn apply_unlisted_cache_rule(slug: &str, book: &mut HashMap<String, ModelPrices>) {
    let Some((_, rule)) = UNLISTED_CACHED_RATES
        .iter()
        .find(|(known, _)| *known == slug)
    else {
        return;
    };
    for prices in book.values_mut() {
        let input = prices.input_per_1m;
        prices
            .cache_read_per_1m
            .get_or_insert_with(|| rule.for_input(input));
    }
}

/// Resolve the Portkey pricing slug for one of our provider labels: explicit env
/// override (`PORTKEY_PROVIDER_OPENAI=deepseek`), then a host mapping of the
/// configured base URL, then the label itself (correct for canonical endpoints).
///
/// The host mapping is what lets a DB-registered provider price itself with no
/// operator configuration, which is the common case: a label is chosen for the
/// UI, not to match an upstream price book, so falling through to it usually
/// misses. A Bedrock provider labelled `aws-bedrock` asked Portkey for
/// `aws-bedrock.json` and got a 403 — the book is served as `bedrock.json` — so
/// every Bedrock model went unpriced, and its traffic was costed against
/// whichever other book happened to carry the same model name.
pub(super) fn portkey_slug(label: &str, api_base: &str) -> String {
    if let Some(slug) = slug_from_env(label) {
        return slug;
    }
    let host = reqwest::Url::parse(api_base)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default();
    // Matched by suffix rather than exact host: both live on hostnames that vary
    // per customer (Azure) or per region (Bedrock).
    if host.ends_with(".openai.azure.com") {
        return "azure-openai".to_string();
    }
    if host.ends_with(".amazonaws.com") {
        return "bedrock".to_string();
    }
    match host.as_str() {
        "api.openai.com" => "openai",
        "api.deepseek.com" => "deepseek",
        "api.anthropic.com" => "anthropic",
        "generativelanguage.googleapis.com" => "google",
        "api.mistral.ai" => "mistral-ai",
        "api.groq.com" => "groq",
        // Together answers on both its historical and current host; one book covers both.
        "api.together.xyz" | "api.together.ai" => "together-ai",
        "api.novita.ai" => "novita-ai",
        "api.fireworks.ai" => "fireworks-ai",
        "api.x.ai" => "x-ai",
        "api.tokenfactory.nebius.com" => "nebius",
        _ => label,
    }
    .to_string()
}

/// `PORTKEY_PROVIDER_<LABEL>`, with hyphens folded to underscores.
///
/// Labels routinely contain hyphens (`aws-bedrock`, `nebius-token-factory`), and
/// `PORTKEY_PROVIDER_AWS-BEDROCK` is not a name a shell can export — so the
/// override was unusable for exactly the providers most likely to need it. The
/// hyphenated spelling is still accepted: a container runtime can set it, and an
/// operator may already have.
fn slug_from_env(label: &str) -> Option<String> {
    let upper = label.to_ascii_uppercase();
    [upper.replace('-', "_"), upper]
        .iter()
        .filter_map(|name| std::env::var(format!("PORTKEY_PROVIDER_{name}")).ok())
        .find(|slug| !slug.is_empty())
}

/// Why a provider's price book was not applied. Fail open: the existing price rows stay.
///
/// The `Display` text is what gets persisted to `custom_providers.last_pricing_sync_error`,
/// which every signed-in user can read. It names the slug that was tried — what an admin
/// needs to set a `PORTKEY_PROVIDER_<LABEL>` override — but never the pricing base URL,
/// a response body or a database error.
#[derive(Debug, thiserror::Error)]
enum PricingSyncError {
    /// No usable book came back: a transport failure, a non-2xx status (Portkey answers
    /// 403 for a slug it has no book for), or a body that is not a JSON object.
    #[error("price book '{slug}' could not be fetched: {reason}")]
    Fetch { slug: String, reason: String },
    /// A well-formed book in which no model carries a valid price.
    #[error("price book '{slug}' contains no valid models")]
    Empty { slug: String },
    /// The book was fine but writing its rows failed.
    #[error("price rows could not be written (database error)")]
    Write(#[source] sqlx::Error),
}

/// What one applied price book amounted to.
struct PriceSync {
    /// Rows written. 0 when the book matched what was already stored — a success, so it
    /// cannot stand in for one.
    rows_inserted: usize,
    /// Models in the book, whether or not their rows changed.
    models_priced: usize,
}

/// A reason for a failed price-book request that is safe to persist. reqwest's own
/// message carries the request URL, which can be an operator's internal
/// `PORTKEY_PRICING_BASE_URL`.
fn request_failure_reason(error: &reqwest::Error) -> String {
    if let Some(status) = error.status() {
        format!("HTTP {}", status.as_u16())
    } else if error.is_timeout() {
        "timed out".into()
    } else if error.is_connect() {
        "connection failed".into()
    } else if error.is_decode() {
        "response was not valid JSON".into()
    } else {
        "request failed".into()
    }
}

/// Fetch and convert one provider's price book. The book may be empty; deciding that
/// is a failure is [`apply_price_book`]'s job.
async fn fetch_price_book(
    http: &reqwest::Client,
    pricing_base: &str,
    slug: &str,
) -> Result<HashMap<String, ModelPrices>, PricingSyncError> {
    let fetch_failed = |reason: String| PricingSyncError::Fetch {
        slug: slug.to_string(),
        reason,
    };
    let url = format!("{pricing_base}/pricing/{slug}.json");
    let body: serde_json::Value = http
        .get(&url)
        .timeout(FETCH_TIMEOUT)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| {
            tracing::warn!(
                target: "nasiko::llm_router::pricing_sync",
                slug = %slug, error = %e,
                "pricing sync: fetch failed — keeping existing pricing"
            );
            fetch_failed(request_failure_reason(&e))
        })?
        .json()
        .await
        .map_err(|e| {
            tracing::warn!(
                target: "nasiko::llm_router::pricing_sync",
                slug = %slug, error = %e,
                "pricing sync: response parse failed — keeping existing pricing"
            );
            fetch_failed(request_failure_reason(&e))
        })?;
    let map = body
        .as_object()
        .ok_or_else(|| fetch_failed("response was not a JSON object".into()))?;
    let prices: HashMap<String, ModelPrices> = map
        .iter()
        // `default` is Portkey's per-provider fallback stanza, not a model anyone can
        // call; ingesting it writes a bogus `model = 'default'` price row.
        .filter(|(model, _)| model.as_str() != "default")
        .filter_map(|(model, entry)| {
            let payg = &entry["pricing_config"]["pay_as_you_go"];
            ModelPrices::from_pay_as_you_go(payg).map(|p| (model.clone(), p))
        })
        .collect();
    let prices = with_bare_tier_names(prices);
    tracing::info!(
        target: "nasiko::llm_router::pricing_sync",
        slug = %slug, models = prices.len(),
        "pricing sync: fetched price book"
    );
    Ok(prices)
}

/// Add each context-tiered model under its bare name too.
///
/// Portkey keys Google by prompt-length tier (`gemini-4-hydrogen-lte-128k`,
/// `gemini-4-hydrogen-gt-128k`), while calls report the bare `gemini-4-hydrogen`, so no
/// `model_pricing` row matched and every exact lookup (the savings view's among them)
/// priced those calls at nothing. The bare name takes the smallest "up to" tier, the
/// rate a prompt of ordinary length pays. A bare name the book lists itself is kept.
fn with_bare_tier_names(mut prices: HashMap<String, ModelPrices>) -> HashMap<String, ModelPrices> {
    let mut lowest: HashMap<String, (u32, ModelPrices)> = HashMap::new();
    for (model, price) in &prices {
        let Some((bare, limit)) = lte_tier(model) else {
            continue;
        };
        if lowest.get(bare).is_none_or(|(seen, _)| limit < *seen) {
            lowest.insert(bare.to_string(), (limit, *price));
        }
    }
    for (bare, (_, price)) in lowest {
        prices.entry(bare).or_insert(price);
    }
    prices
}

/// `("gemini-4-hydrogen", 128)` for `gemini-4-hydrogen-lte-128k`.
fn lte_tier(model: &str) -> Option<(&str, u32)> {
    let (bare, tier) = model.rsplit_once("-lte-")?;
    let limit = tier.strip_suffix('k')?.parse().ok()?;
    (!bare.is_empty()).then_some((bare, limit))
}

/// OpenRouter's `pricing` object is USD **per token** as decimal strings (e.g.
/// `"0.00000003"`), not cents like Portkey — multiply by 1e6 for USD per 1M tokens.
/// Some entries (its own meta/auto-routers) report a `"-1"` sentinel for "variable,
/// not a fixed rate" — those aren't real prices, so they're excluded rather than
/// stored as a nonsensical negative cost.
///
/// The cache keys (`input_cache_read`, `input_cache_write`, `input_cache_write_1h`) are
/// listed only for the models that have them. Like Portkey's, each is optional and
/// independent: a missing or invalid one is unknown, never free, and never costs the
/// model its input/output price.
fn openrouter_prices_from_pricing(pricing: &serde_json::Value) -> Option<ModelPrices> {
    let per_token = |key: &str| -> Option<f64> { pricing.get(key)?.as_str()?.parse().ok() };
    let input = per_token("prompt")? * 1_000_000.0;
    let output = per_token("completion")? * 1_000_000.0;
    if input < 0.0 || output < 0.0 {
        return None;
    }
    let cache_per_1m = |key: &str| {
        per_token(key)
            .map(|rate| rate * 1_000_000.0)
            .filter(|rate| rate.is_finite() && *rate >= 0.0 && *rate < 1_000_000.0)
    };
    Some(ModelPrices {
        input_per_1m: round4(input),
        output_per_1m: round4(output),
        cache_creation_1h_per_1m: cache_per_1m("input_cache_write_1h").map(round4),
        ..ModelPrices::cache(
            cache_per_1m("input_cache_write"),
            cache_per_1m("input_cache_read"),
        )
    })
}

/// Fetch OpenRouter's full model catalog and convert every model's pricing. `None`
/// on any failure (fail open — existing pricing rows stay).
async fn fetch_openrouter_catalog(
    http: &reqwest::Client,
    models_url: &str,
) -> Option<HashMap<String, ModelPrices>> {
    let body: serde_json::Value = http
        .get(models_url)
        .timeout(FETCH_TIMEOUT)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| {
            tracing::warn!(
                target: "nasiko::llm_router::pricing_sync",
                error = %e,
                "openrouter pricing sync: fetch failed — keeping existing pricing"
            );
            e
        })
        .ok()?
        .json()
        .await
        .map_err(|e| {
            tracing::warn!(
                target: "nasiko::llm_router::pricing_sync",
                error = %e,
                "openrouter pricing sync: response parse failed — keeping existing pricing"
            );
            e
        })
        .ok()?;
    let models = body.get("data")?.as_array()?;
    let prices: HashMap<String, ModelPrices> = models
        .iter()
        .filter_map(|m| {
            let id = m.get("id")?.as_str()?;
            let priced = openrouter_prices_from_pricing(m.get("pricing")?)?;
            Some((id.to_string(), priced))
        })
        .collect();
    tracing::info!(
        target: "nasiko::llm_router::pricing_sync",
        models = prices.len(),
        "openrouter pricing sync: fetched catalog"
    );
    Some(prices)
}

/// Current active prices per model (latest effective row, any provider label — a
/// model whose seed row already matches needs no new row).
async fn current_prices(
    db: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    label: &str,
    models: &[&str],
) -> Result<HashMap<String, ModelPrices>, sqlx::Error> {
    #[derive(sqlx::FromRow)]
    struct Row {
        model: String,
        input: f64,
        output: f64,
        cache_creation: Option<f64>,
        cache_creation_1h: Option<f64>,
        cache_read: Option<f64>,
    }
    let rows: Vec<Row> = sqlx::query_as(
        r#"SELECT DISTINCT ON (model)
                  model,
                  input_price_per_1m::float8 AS input,
                  output_price_per_1m::float8 AS output,
                  cache_creation_price_per_1m::float8 AS cache_creation,
                  cache_creation_1h_price_per_1m::float8 AS cache_creation_1h,
                  cache_read_price_per_1m::float8 AS cache_read
           FROM model_pricing
           WHERE model = ANY($1::text[]) AND provider = $2 AND effective_until IS NULL
           ORDER BY model, effective_from DESC"#,
    )
    .bind(models)
    .bind(label)
    .fetch_all(&mut **db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.model,
                ModelPrices {
                    input_per_1m: r.input,
                    output_per_1m: r.output,
                    cache_creation_per_1m: r.cache_creation,
                    cache_creation_1h_per_1m: r.cache_creation_1h,
                    cache_read_per_1m: r.cache_read,
                },
            )
        })
        .collect())
}

/// Whether a row was written by us (and may be replaced by a newer book) or by an
/// operator (and must be preserved — a negotiated rate no public book carries).
fn sync_managed_note(note: Option<&str>) -> bool {
    Provenance::of(note).is_sync_managed()
}

/// What one pass does with a model whose active rows the sync itself wrote.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    /// Leave the rows as they are.
    Keep,
    /// The price is unchanged but a trusted source now vouches for it: record that source in
    /// place, so the history stays one row long.
    Restamp,
    /// Close the active row and open one at the new price.
    Replace,
}

/// A price a trusted source stated is never displaced by a lesser one: a pass in which the
/// provider's list did not answer would otherwise let Portkey's lagging price replace it, and
/// the model would lose its trust until the next pass.
fn action_for(
    stored: Option<&ModelPrices>,
    new: &ModelPrices,
    notes: &[Option<String>],
    source: &str,
) -> Action {
    let incoming = Provenance::of(Some(source));
    let stored_provenance = || notes.iter().map(|note| Provenance::of(note.as_deref()));
    if !incoming.is_trusted() && stored_provenance().any(Provenance::is_trusted) {
        return Action::Keep;
    }
    if stored != Some(new) {
        return Action::Replace;
    }
    if incoming.is_trusted() && stored_provenance().any(|stored| stored != incoming) {
        return Action::Restamp;
    }
    Action::Keep
}

/// Sync one provider label's price book into `model_pricing`, returning the number of
/// rows inserted (price changes + newly known models).
async fn sync_label(
    db: &PgPool,
    label: &str,
    book: &HashMap<String, ModelPrices>,
    source: &str,
) -> Result<usize, sqlx::Error> {
    let mut inserted = 0;
    for (model, new) in book {
        let mut tx = db.begin().await?;
        // Serialize overlapping boot/on-register passes before reading current prices.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("pricing-sync:{label}:{model}"))
            .execute(&mut *tx)
            .await?;
        let current = current_prices(&mut tx, label, &[model.as_str()]).await?;
        let notes: Vec<Option<String>> = sqlx::query_scalar(
            "SELECT notes FROM model_pricing WHERE provider=$1 AND model=$2 AND effective_until IS NULL",
        ).bind(label).bind(model).fetch_all(&mut *tx).await?;
        if notes.iter().any(|note| !sync_managed_note(note.as_deref())) {
            tracing::debug!(label, model, "pricing sync: preserving operator price row");
            tx.commit().await?;
            continue;
        }
        match action_for(current.get(model), new, &notes, source) {
            Action::Keep => {}
            Action::Restamp => restamp_row(&mut tx, label, model, source).await?,
            Action::Replace => {
                replace_row(&mut tx, label, model, new, source).await?;
                inserted += 1;
            }
        }
        tx.commit().await?;
    }
    Ok(inserted)
}

/// Record `source` on the active row of `(label, model)` without touching its price.
async fn restamp_row(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    label: &str,
    model: &str,
    source: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE model_pricing SET notes = $3 \
         WHERE provider = $1 AND model = $2 AND effective_until IS NULL",
    )
    .bind(label)
    .bind(model)
    .bind(source)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Close this label's active row for the model (history), then open the new one. Other
/// labels' rows are left alone — model-only lookups order by effective_from DESC, so this
/// newer row wins.
///
/// Both statements in one transaction, so a concurrent cost lookup never sees the model with
/// no active row. `now()` is the transaction timestamp, so the closed row's `effective_until`
/// equals the new row's `effective_from` exactly — the point-in-time lookup in
/// `calculate_token_cost` has no gap to fall into. Per model rather than per label: a failure
/// part-way through a price book keeps the changes already applied instead of discarding
/// them, and no single transaction holds locks across ~2000 models.
async fn replace_row(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    label: &str,
    model: &str,
    new: &ModelPrices,
    source: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE model_pricing SET effective_until = now() \
         WHERE provider = $1 AND model = $2 AND effective_until IS NULL",
    )
    .bind(label)
    .bind(model)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "INSERT INTO model_pricing \
         (provider, model, input_price_per_1m, output_price_per_1m, \
          cache_creation_price_per_1m, cache_read_price_per_1m, notes, cache_creation_1h_price_per_1m) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(label)
    .bind(model)
    .bind(new.input_per_1m)
    .bind(new.output_per_1m)
    .bind(new.cache_creation_per_1m)
    .bind(new.cache_read_per_1m)
    .bind(source)
    .bind(new.cache_creation_1h_per_1m)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// `custom_providers.last_pricing_sync_status` values.
const PRICING_STATUS_OK: &str = "ok";
const PRICING_STATUS_FAILED: &str = "failed";

/// A success refreshes both groups of columns and clears the error.
const RECORD_PRICING_OK_SQL: &str = "UPDATE custom_providers \
     SET last_pricing_sync_at = now(), last_pricing_sync_status = $2, \
         last_pricing_sync_error = NULL, \
         last_pricing_success_at = now(), last_pricing_success_models = $3 \
     WHERE label = $1 AND deleted_at IS NULL";

/// A failure leaves `last_pricing_success_*` alone: they describe the last book that
/// was actually applied, which is what an admin needs to judge how stale pricing is.
const RECORD_PRICING_FAILED_SQL: &str = "UPDATE custom_providers \
     SET last_pricing_sync_at = now(), last_pricing_sync_status = $2, \
         last_pricing_sync_error = $3 \
     WHERE label = $1 AND deleted_at IS NULL";

/// One provider's pricing pass: the label its rows are written under, the Portkey slug its
/// price book is fetched by and — for a custom provider — its registration, whose own model
/// list may carry prices.
struct PricingTarget<'a> {
    label: &'a str,
    slug: &'a str,
    provider: Option<&'a CustomProviderEntry>,
}

/// What one pass gathered, before any of it is combined.
struct Fetched {
    portkey: Result<HashMap<String, ModelPrices>, PricingSyncError>,
    /// The provider's own model list, when its provider is read for prices and it answered.
    listing: Option<serde_json::Value>,
    /// OpenRouter's catalog, fetched only for a list that prices aliases through it.
    openrouter: HashMap<String, ModelPrices>,
    /// The reviewed corrections shipped for the provider. Not fetched, and gathered only for a
    /// registered custom provider: a book handed in alone is applied as given.
    corrections: Vec<CorrectionBook>,
}

/// One pass's prices split by where each came from, since each group is stored with its
/// own `notes`. A model is in one group only.
struct SourcedBooks {
    portkey: HashMap<String, ModelPrices>,
    listed: HashMap<String, ModelPrices>,
    corrected: Vec<CorrectionBook>,
}

impl SourcedBooks {
    fn len(&self) -> usize {
        let corrected: usize = self.corrected.iter().map(|book| book.prices.len()).sum();
        self.portkey.len() + self.listed.len() + corrected
    }
}

/// The provider's own model list, for a provider that is read that way.
async fn fetch_listing(
    http: &reqwest::Client,
    provider: Option<&CustomProviderEntry>,
    kind: Option<ListingKind>,
) -> Option<serde_json::Value> {
    let (provider, _) = provider.zip(kind)?;
    let url = provider.dialect.models_url(&provider.base_url);
    catalog::fetch_models_body(
        http,
        &provider.label,
        &url,
        &provider.api_key,
        &provider.dialect,
    )
    .await
}

/// OpenRouter's catalog, for a list that prices aliases through it. Empty when the list
/// does not need it or it is unreachable.
async fn fetch_openrouter_for(
    http: &reqwest::Client,
    kind: Option<ListingKind>,
) -> HashMap<String, ModelPrices> {
    if !kind.is_some_and(ListingKind::needs_openrouter) {
        return HashMap::new();
    }
    fetch_openrouter_catalog(http, &openrouter_models_url())
        .await
        .unwrap_or_default()
}

/// Fetch every source for `target` at once, so a slow one does not add to the others'
/// wait: registration awaits this.
async fn fetch_sources(
    http: &reqwest::Client,
    pricing_base: &str,
    target: &PricingTarget<'_>,
) -> Fetched {
    let kind = target
        .provider
        .and_then(|_| ListingKind::for_slug(target.slug));
    let (portkey, listing, openrouter) = tokio::join!(
        fetch_price_book(http, pricing_base, target.slug),
        fetch_listing(http, target.provider, kind),
        fetch_openrouter_for(http, kind),
    );
    let corrections = if target.provider.is_some() {
        price_corrections::books_for(target.slug)
    } else {
        Vec::new()
    };
    Fetched {
        portkey,
        listing,
        openrouter,
        corrections,
    }
}

/// Combine what was gathered. A model the provider's own list prices is priced by the list,
/// not twice, and a reviewed correction beats the list and the book alike. A Portkey book
/// that failed is tolerated while the list priced something; nothing priced at all is an
/// error, not a no-op: it would otherwise look like a sync that found nothing to change.
/// Corrections count towards neither rule: they are shipped, so they say nothing about
/// whether a book was fetched.
fn combine(slug: &str, fetched: Fetched) -> Result<SourcedBooks, PricingSyncError> {
    let (mut portkey, portkey_error) = match fetched.portkey {
        Ok(book) => (book, None),
        Err(error) => (HashMap::new(), Some(error)),
    };
    let mut listed = match (ListingKind::for_slug(slug), &fetched.listing) {
        (Some(kind), Some(body)) => kind.prices(body, &portkey, &fetched.openrouter),
        _ => HashMap::new(),
    };
    if let Some(error) = portkey_error
        && listed.is_empty()
    {
        return Err(error);
    }
    if portkey.is_empty() && listed.is_empty() {
        return Err(PricingSyncError::Empty {
            slug: slug.to_string(),
        });
    }
    let corrected = fetched.corrections;
    log_corrections_the_list_disagrees_with(slug, &corrected, &listed);
    portkey.retain(|model, _| !listed.contains_key(model));
    for book in &corrected {
        portkey.retain(|model, _| !book.prices.contains_key(model));
        listed.retain(|model, _| !book.prices.contains_key(model));
    }
    Ok(SourcedBooks {
        portkey,
        listed,
        corrected,
    })
}

/// The models a correction prices differently from the provider's own list, as
/// `model (list in/out, correction in/out)`.
fn corrections_differing_from_the_list(
    corrected: &[CorrectionBook],
    listed: &HashMap<String, ModelPrices>,
) -> Vec<String> {
    let rates = |prices: &ModelPrices| (prices.input_per_1m, prices.output_per_1m);
    let mut differing: Vec<String> = corrected
        .iter()
        .flat_map(|book| &book.prices)
        .filter_map(|(model, correction)| {
            let list = listed.get(model)?;
            (rates(list) != rates(correction)).then(|| {
                let ((list_in, list_out), (fix_in, fix_out)) = (rates(list), rates(correction));
                format!("{model} (list {list_in}/{list_out}, correction {fix_in}/{fix_out})")
            })
        })
        .collect();
    differing.sort();
    differing
}

/// A correction the provider's list now disagrees with is either the list lagging a price cut
/// (why the correction exists) or the correction gone stale, and only a person can tell which.
fn log_corrections_the_list_disagrees_with(
    slug: &str,
    corrected: &[CorrectionBook],
    listed: &HashMap<String, ModelPrices>,
) {
    let differing = corrections_differing_from_the_list(corrected, listed);
    if differing.is_empty() {
        return;
    }
    tracing::info!(
        target: "nasiko::llm_router::pricing_sync",
        slug = %slug, models = %differing.join("; "),
        "pricing sync: a shipped price correction differs from the provider's own list — \
         the correction is applied; review it if the list has caught up"
    );
}

/// Write each group of `books` under the target's label, each with its provenance in
/// `notes`. Returns the rows inserted.
async fn store_books(
    db: &PgPool,
    pricing_base: &str,
    target: &PricingTarget<'_>,
    books: &SourcedBooks,
) -> Result<usize, PricingSyncError> {
    let fetched_at = chrono::Utc::now().to_rfc3339();
    let mut groups = vec![
        (
            &books.portkey,
            format!(
                "{PORTKEY_PREFIX}: {pricing_base}/pricing/{}.json; fetched_at={fetched_at}",
                target.slug
            ),
        ),
        (
            &books.listed,
            format!("{LISTING_PREFIX}: fetched_at={fetched_at}"),
        ),
    ];
    groups.extend(
        books
            .corrected
            .iter()
            .map(|book| (&book.prices, book.notes.clone())),
    );
    let mut rows_inserted = 0;
    for (book, source) in groups {
        rows_inserted += sync_label(db, target.label, book, &source)
            .await
            .map_err(|e| {
                tracing::warn!(
                    target: "nasiko::llm_router::pricing_sync",
                    label = %target.label, error = %e,
                    "pricing sync: DB write failed"
                );
                PricingSyncError::Write(e)
            })?;
    }
    Ok(rows_inserted)
}

/// Fetch the price sources for `target` and apply them under its label.
async fn apply_price_book(
    db: &PgPool,
    http: &reqwest::Client,
    pricing_base: &str,
    target: &PricingTarget<'_>,
) -> Result<PriceSync, PricingSyncError> {
    let fetched = fetch_sources(http, pricing_base, target).await;
    let mut books = combine(target.slug, fetched)?;
    apply_unlisted_cache_rule(target.slug, &mut books.portkey);
    apply_unlisted_cache_rule(target.slug, &mut books.listed);
    if !books.listed.is_empty() {
        tracing::info!(
            target: "nasiko::llm_router::pricing_sync",
            label = %target.label, priced_by_provider = books.listed.len(),
            "pricing sync: the provider's own model list priced models"
        );
    }
    let rows_inserted = store_books(db, pricing_base, target, &books).await?;
    Ok(PriceSync {
        rows_inserted,
        models_priced: books.len(),
    })
}

/// Record one pass's outcome on the provider's `custom_providers` row, so a failure is
/// visible to an admin and not only in the logs. Fail-soft, like the catalog's own
/// status write. A label with no such row (a built-in provider) matches nothing.
async fn record_pricing_status(
    db: &PgPool,
    label: &str,
    outcome: &Result<PriceSync, PricingSyncError>,
) {
    let update = match outcome {
        Ok(sync) => sqlx::query(RECORD_PRICING_OK_SQL)
            .bind(label)
            .bind(PRICING_STATUS_OK)
            // A book cannot approach i32::MAX models; saturate rather than lose the
            // status write over it.
            .bind(i32::try_from(sync.models_priced).unwrap_or(i32::MAX)),
        Err(error) => sqlx::query(RECORD_PRICING_FAILED_SQL)
            .bind(label)
            .bind(PRICING_STATUS_FAILED)
            .bind(error.to_string()),
    };
    if let Err(e) = update.execute(db).await {
        tracing::warn!(
            target: "nasiko::llm_router::pricing_sync",
            label = %label, error = %e,
            "failed to record custom provider pricing sync status"
        );
    }
}

/// [`apply_price_book`], then [`record_pricing_status`]. The one path every entry point
/// takes, so none can drop a failure or disagree with another about what counts as one.
async fn sync_and_record(
    db: &PgPool,
    http: &reqwest::Client,
    pricing_base: &str,
    target: &PricingTarget<'_>,
) -> Result<PriceSync, PricingSyncError> {
    let outcome = apply_price_book(db, http, pricing_base, target).await;
    record_pricing_status(db, target.label, &outcome).await;
    outcome
}

/// `name`'s value when it is set and non-empty, else `default`.
fn env_or(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn pricing_base_url() -> String {
    env_or("PORTKEY_PRICING_BASE_URL", DEFAULT_PRICING_BASE)
}

fn openrouter_models_url() -> String {
    env_or("OPENROUTER_MODELS_URL", DEFAULT_OPENROUTER_MODELS_URL)
}

/// Sync pricing for a single provider by label and base URL. Resolves the Portkey
/// slug, fetches the price book — and, for a provider whose own model list carries
/// prices, that list — and upserts into `model_pricing`. Returns the number of rows
/// inserted. Called at registration time so a newly added custom provider has prices
/// immediately — without waiting for the 24h background loop.
///
/// The count is 0 both when nothing changed and when the sync failed; the difference
/// is on the provider's row (`last_pricing_sync_status`), not in the return value.
pub async fn sync_one_provider(
    db: &PgPool,
    http: &reqwest::Client,
    label: &str,
    api_base: &str,
) -> usize {
    let slug = portkey_slug(label, api_base);
    // A registration that cannot be read (removed meanwhile, key undecryptable) is priced
    // from Portkey's book alone.
    let provider = catalog::load_custom_provider(db, label)
        .await
        .ok()
        .flatten();
    let target = PricingTarget {
        label,
        slug: &slug,
        provider: provider.as_ref(),
    };
    match sync_and_record(db, http, &pricing_base_url(), &target).await {
        Ok(sync) => {
            tracing::info!(
                target: "nasiko::llm_router::pricing_sync",
                label = %label, slug = %slug, rows_inserted = sync.rows_inserted,
                "pricing sync (on-register): price book applied"
            );
            sync.rows_inserted
        }
        Err(e) => {
            tracing::warn!(
                target: "nasiko::llm_router::pricing_sync",
                label = %label, slug = %slug, error = %e,
                "pricing sync (on-register): price book not applied"
            );
            0
        }
    }
}

/// Sync a provider from an explicitly supplied public price-book endpoint alone, and
/// record the outcome on its `custom_providers` row. Returns the rows inserted — 0 when
/// the book matched what was stored, which is a success — or an error when the price book
/// could not be applied, so verification cannot mistake failure for a no-op.
///
/// Unlike [`sync_one_provider`] and [`sync_once`], this never reads the provider's own
/// model list or applies shipped corrections: what it applies is exactly the book it was
/// given.
pub async fn sync_provider_prices(
    db: &PgPool,
    http: &reqwest::Client,
    label: &str,
    api_base: &str,
    pricing_base: &str,
) -> Result<usize, String> {
    let slug = portkey_slug(label, api_base);
    let target = PricingTarget {
        label,
        slug: &slug,
        provider: None,
    };
    sync_and_record(db, http, pricing_base, &target)
        .await
        .map(|sync| sync.rows_inserted)
        .map_err(|error| error.to_string())
}

/// One pricing-sync pass over every configured provider. Returns rows inserted.
pub async fn sync_once(db: &PgPool, http: &reqwest::Client, cfg: &GatewayConfig) -> usize {
    let pricing_base = pricing_base_url();
    let mut inserted = 0;
    // Include DB-registered custom providers so a private gateway with a Portkey
    // price book gets real prices; most have none, which is expected and harmless.
    let custom = super::catalog::load_custom_providers(db).await;
    let mut providers = super::catalog::priceable_providers(cfg, &custom);
    // Public price books need no inference key, so coverage must not be gated on
    // one. This was conditional on a Claude coding-agent row existing, which made
    // the Anthropic book's coverage depend on *when* the integration was installed
    // relative to a pass: install it a minute after boot and every Claude call was
    // priced from the offline seed until the next tick, 24h later. Unconditional
    // matches how OpenRouter's book is already fetched below.
    //
    // OpenAI's book is ungated for the same reason, and its absence was more visible:
    // the model picker lists every priced model, so a server with no platform OpenAI
    // key (every desktop install — users add keys as LLM configs, which this pass
    // never reads) offered only the dozen migration-seeded OpenAI models, none newer
    // than o3. A label already configured keeps its own base URL and slug.
    for (label, api_base) in PUBLIC_PRICE_BOOKS {
        if !providers.iter().any(|(configured, _)| configured == label) {
            providers.push((label.to_string(), api_base.to_string()));
        }
    }
    for (label, api_base) in providers {
        let slug = portkey_slug(&label, &api_base);
        let target = PricingTarget {
            label: &label,
            slug: &slug,
            provider: custom.iter().find(|c| c.label == label),
        };
        match sync_and_record(db, http, &pricing_base, &target).await {
            Ok(sync) => {
                inserted += sync.rows_inserted;
                tracing::info!(
                    target: "nasiko::llm_router::pricing_sync",
                    label = %label, slug = %slug, rows_inserted = sync.rows_inserted,
                    models_priced = sync.models_priced,
                    "pricing sync: provider price book applied"
                );
            }
            Err(e) => tracing::warn!(
                target: "nasiko::llm_router::pricing_sync",
                label = %label, slug = %slug, error = %e,
                "pricing sync: provider price book not applied"
            ),
        }
    }

    // OpenRouter publishes its own catalog+pricing (public, no auth) — always synced
    // regardless of whether a platform key is configured, so the model picker is
    // populated even before an operator has wired up billing for it.
    if let Some(book) = fetch_openrouter_catalog(http, &openrouter_models_url()).await {
        match sync_label(db, "openrouter", &book, OPENROUTER_PREFIX).await {
            Ok(n) => {
                inserted += n;
                tracing::info!(
                    target: "nasiko::llm_router::pricing_sync",
                    rows_inserted = n,
                    "openrouter pricing sync: catalog applied"
                );
            }
            Err(e) => tracing::warn!(
                target: "nasiko::llm_router::pricing_sync",
                error = %e,
                "openrouter pricing sync: DB write failed"
            ),
        }
    }

    inserted
}

/// Spawn the background pricing-sync loop: a first sync shortly after boot, then every
/// `PRICING_SYNC_INTERVAL_SECS` (default 24h — prices move slowly, floored at
/// [`MIN_INTERVAL`]). Fail-open; never panics, never blocks serving.
///
/// Takes the already-resolved [`GatewayConfig`] rather than re-reading the environment,
/// so the router's effective config is decided once at the composition root. Whether to
/// spawn at all is the caller's decision (`MODEL_PRICING_SYNC_ENABLED`) — this loop
/// reaches the network on its first tick.
pub fn spawn_sync(db: PgPool, http: reqwest::Client, cfg: Arc<GatewayConfig>) {
    let interval = Duration::from_secs(cfg.pricing_sync_interval_secs).max(MIN_INTERVAL);
    tokio::spawn(async move {
        tokio::time::sleep(INITIAL_DELAY).await;
        let mut tick = tokio::time::interval(interval);
        // A pass that overruns the period must not then fire back-to-back.
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            // interval's first tick completes immediately → sync once boot has settled.
            tick.tick().await;
            let inserted = sync_once(&db, &http, &cfg).await;
            tracing::info!(
                target: "nasiko::llm_router::pricing_sync",
                rows_inserted = inserted, interval_secs = interval.as_secs(),
                "pricing sync pass complete"
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn converts_cents_per_token_to_usd_per_1m() {
        // DeepSeek v4-flash as served by Portkey: 1.4e-05 ¢/tok in → $0.14/1M.
        let payg = json!({
            "request_token": {"price": 1.4e-05},
            "response_token": {"price": 2.8e-05},
            "cache_write_input_token": {"price": 0},
            "cache_read_input_token": {"price": 2.8e-07}
        });
        let p = ModelPrices::from_pay_as_you_go(&payg).unwrap();
        assert_eq!(p.input_per_1m, 0.14);
        assert_eq!(p.output_per_1m, 0.28);
        assert_eq!(p.cache_creation_per_1m, Some(0.0));
        assert_eq!(p.cache_read_per_1m, Some(0.0028));
    }

    #[test]
    fn missing_cache_prices_remain_unknown_independently() {
        let payg = json!({
            "request_token": {"price": 0.00025},
            "response_token": {"price": 0.001}
        });
        let p = ModelPrices::from_pay_as_you_go(&payg).unwrap();
        assert_eq!(p.cache_creation_per_1m, None);
        assert_eq!(p.cache_read_per_1m, None);

        // A listed read price does not establish that writes are free.
        let payg = json!({
            "request_token": {"price": 0.00025},
            "response_token": {"price": 0.001},
            "cache_read_input_token": {"price": 0.000025}
        });
        let p = ModelPrices::from_pay_as_you_go(&payg).unwrap();
        assert_eq!(p.cache_creation_per_1m, None);
        assert_eq!(p.cache_read_per_1m, Some(0.25));
    }

    #[test]
    fn one_hour_write_rate_is_preserved_from_the_upstream_book() {
        let prices = ModelPrices::from_pay_as_you_go(&json!({
            "request_token": {"price": 0.0005}, "response_token": {"price": 0.0025},
            "cache_write_input_token": {"price": 0.000625},
            "cache_read_input_token": {"price": 0.00005},
            "additional_units": {"cache_write_1h": {"price": 0.001}}
        }))
        .unwrap();
        assert_eq!(prices.cache_creation_per_1m, Some(6.25));
        assert_eq!(prices.cache_creation_1h_per_1m, Some(10.0));
        assert_eq!(prices.cache_read_per_1m, Some(0.5));
    }

    #[test]
    fn invalid_prices_are_not_imported_as_rates() {
        for value in [-1.0, 1e100] {
            assert!(
                ModelPrices::from_pay_as_you_go(&json!({
                    "request_token": {"price": value}, "response_token": {"price": 0.001}
                }))
                .is_none()
            );
        }
    }

    fn price(input: f64) -> ModelPrices {
        ModelPrices {
            input_per_1m: input,
            output_per_1m: input * 5.0,
            cache_creation_per_1m: None,
            cache_creation_1h_per_1m: None,
            cache_read_per_1m: None,
        }
    }

    /// Portkey lists Google by context tier only; calls report the bare name.
    #[test]
    fn a_tiered_model_is_also_priced_under_its_bare_name_at_its_lowest_tier() {
        let book = HashMap::from([
            ("gemini-4-hydrogen-lte-128k".to_string(), price(1.5)),
            ("gemini-4-hydrogen-gt-128k".to_string(), price(3.0)),
            ("gemini-3.1-pro-lte-200k".to_string(), price(2.5)),
            ("gemini-3.1-pro-lte-128k".to_string(), price(2.0)),
        ]);

        let out = with_bare_tier_names(book);

        assert_eq!(out["gemini-4-hydrogen"], price(1.5));
        assert_eq!(out["gemini-3.1-pro"], price(2.0), "the smallest tier wins");
        assert!(
            out.contains_key("gemini-4-hydrogen-gt-128k"),
            "tiers are kept"
        );
    }

    #[test]
    fn a_bare_name_the_book_lists_itself_is_not_overwritten() {
        let book = HashMap::from([
            ("gemini-2.5-flash".to_string(), price(0.3)),
            ("gemini-2.5-flash-lte-128k".to_string(), price(9.0)),
            ("not-a-tier-lte-big".to_string(), price(1.0)),
        ]);

        let out = with_bare_tier_names(book);

        assert_eq!(out["gemini-2.5-flash"], price(0.3));
        assert!(
            !out.contains_key("not-a-tier"),
            "only `-lte-<n>k` is a tier"
        );
    }

    #[test]
    fn missing_input_or_output_price_skips_the_model() {
        assert!(
            ModelPrices::from_pay_as_you_go(&json!({"response_token": {"price": 1}})).is_none()
        );
        assert!(ModelPrices::from_pay_as_you_go(&json!({})).is_none());
    }

    fn priced(input: f64, cache_read: Option<f64>, cache_creation: Option<f64>) -> ModelPrices {
        ModelPrices {
            input_per_1m: input,
            output_per_1m: input * 4.0,
            cache_creation_per_1m: cache_creation,
            cache_creation_1h_per_1m: None,
            cache_read_per_1m: cache_read,
        }
    }

    fn book_of(model: &str, prices: ModelPrices) -> HashMap<String, ModelPrices> {
        HashMap::from([(model.to_string(), prices)])
    }

    #[test]
    fn together_prices_an_unlisted_cached_rate_at_the_input_rate() {
        let mut book = book_of("openai/gpt-oss-120b", priced(0.15, None, None));
        apply_unlisted_cache_rule("together-ai", &mut book);
        assert_eq!(book["openai/gpt-oss-120b"].cache_read_per_1m, Some(0.15));
    }

    #[test]
    fn together_keeps_a_cached_rate_the_book_lists() {
        let mut book = book_of(
            "deepseek-ai/DeepSeek-V4-Pro-0813",
            priced(1.32, Some(0.13), None),
        );
        apply_unlisted_cache_rule("together-ai", &mut book);
        assert_eq!(
            book["deepseek-ai/DeepSeek-V4-Pro-0813"].cache_read_per_1m,
            Some(0.13)
        );
    }

    #[test]
    fn the_input_rate_rule_leaves_cache_writes_as_the_book_has_them() {
        let mut book = HashMap::from([
            ("with-write".to_string(), priced(1.0, None, Some(1.25))),
            ("no-write".to_string(), priced(1.0, None, None)),
        ]);
        apply_unlisted_cache_rule("together-ai", &mut book);
        assert_eq!(book["with-write"].cache_creation_per_1m, Some(1.25));
        assert_eq!(book["no-write"].cache_creation_per_1m, None);
    }

    #[test]
    fn other_providers_keep_an_unlisted_cached_rate_unknown() {
        for slug in ["novita-ai", "fireworks-ai", "openai", "openrouter"] {
            let mut book = book_of("some-model", priced(0.15, None, None));
            apply_unlisted_cache_rule(slug, &mut book);
            assert_eq!(book["some-model"].cache_read_per_1m, None, "{slug}");
        }
    }

    #[test]
    fn mistral_prices_an_unlisted_cached_rate_at_a_tenth_of_input() {
        let mut book = HashMap::from([
            ("ministral-8b-2512".to_string(), priced(0.15, None, None)),
            ("ministral-3b-2512".to_string(), priced(0.10, None, None)),
            ("mistral-large".to_string(), priced(2.0, None, None)),
        ]);
        apply_unlisted_cache_rule("mistral-ai", &mut book);
        // The product is rounded to the 4dp a price is stored at: 0.15 x 0.1 is not exact.
        assert_eq!(book["ministral-8b-2512"].cache_read_per_1m, Some(0.015));
        assert_eq!(book["ministral-3b-2512"].cache_read_per_1m, Some(0.01));
        assert_eq!(book["mistral-large"].cache_read_per_1m, Some(0.2));
    }

    #[test]
    fn mistral_keeps_a_cached_rate_the_book_lists() {
        let mut book = book_of("model", priced(1.0, Some(0.5), None));
        apply_unlisted_cache_rule("mistral-ai", &mut book);
        assert_eq!(book["model"].cache_read_per_1m, Some(0.5));
    }

    #[test]
    fn a_rule_leaves_a_free_model_free() {
        for slug in ["together-ai", "mistral-ai"] {
            let mut book = book_of("free", priced(0.0, None, None));
            apply_unlisted_cache_rule(slug, &mut book);
            assert_eq!(book["free"].cache_read_per_1m, Some(0.0), "{slug}");
        }
    }

    // ── Combining Portkey's book with the provider's own list ───────────────

    fn fetched(
        portkey: Result<HashMap<String, ModelPrices>, PricingSyncError>,
        listing: Option<serde_json::Value>,
    ) -> Fetched {
        Fetched {
            portkey,
            listing,
            openrouter: HashMap::new(),
            corrections: Vec::new(),
        }
    }

    fn portkey_down() -> Result<HashMap<String, ModelPrices>, PricingSyncError> {
        Err(PricingSyncError::Fetch {
            slug: "together-ai".into(),
            reason: "HTTP 503".into(),
        })
    }

    fn listed_chat(id: &str, input: f64, output: f64) -> serde_json::Value {
        json!({"id": id, "type": "chat", "pricing": {"input": input, "output": output}})
    }

    #[test]
    fn a_model_the_provider_prices_is_priced_by_its_list_not_twice() {
        let portkey = HashMap::from([
            ("shared".to_string(), priced(1.0, None, None)),
            ("portkey-only".to_string(), priced(0.5, None, None)),
        ]);
        let list = Some(json!([
            listed_chat("shared", 3.0, 12.0),
            listed_chat("list-only", 0.15, 0.6)
        ]));

        let books = combine("together-ai", fetched(Ok(portkey), list)).unwrap();

        assert_eq!(books.listed["shared"].input_per_1m, 3.0, "the list wins");
        assert!(books.listed.contains_key("list-only"));
        assert!(
            !books.portkey.contains_key("shared"),
            "it is in one group only"
        );
        assert_eq!(books.portkey["portkey-only"], priced(0.5, None, None));
        assert_eq!(books.len(), 3);
    }

    #[test]
    fn a_list_that_would_not_answer_leaves_portkeys_book_whole() {
        let portkey = HashMap::from([("model".to_string(), priced(1.0, None, None))]);

        let books = combine("together-ai", fetched(Ok(portkey), None)).unwrap();

        assert!(books.listed.is_empty());
        assert_eq!(books.portkey.len(), 1);
    }

    #[test]
    fn a_provider_without_a_priced_list_ignores_a_list_it_is_given() {
        // Fireworks' list carries no prices, and the slug is not one that is read.
        let portkey = HashMap::from([("model".to_string(), priced(1.0, None, None))]);
        let list = Some(json!([listed_chat("model", 9.0, 9.0)]));

        let books = combine("fireworks-ai", fetched(Ok(portkey), list)).unwrap();

        assert!(books.listed.is_empty());
        assert_eq!(books.portkey["model"].input_per_1m, 1.0);
    }

    #[test]
    fn a_failed_portkey_book_is_tolerated_while_the_list_priced_models() {
        let list = Some(json!([listed_chat("only-in-list", 0.15, 0.6)]));

        let books = combine("together-ai", fetched(portkey_down(), list)).unwrap();

        assert!(books.portkey.is_empty());
        assert!(books.listed.contains_key("only-in-list"));
    }

    #[test]
    fn a_failed_portkey_book_is_the_error_when_nothing_else_priced_anything() {
        // A list that prices nothing (every entry zero-priced) does not hide the failure.
        let list = Some(json!([listed_chat("legacy", 0.0, 0.0)]));

        let error = combine("together-ai", fetched(portkey_down(), list))
            .err()
            .unwrap();

        assert_eq!(
            error.to_string(),
            "price book 'together-ai' could not be fetched: HTTP 503"
        );
        assert!(combine("together-ai", fetched(portkey_down(), None)).is_err());
    }

    #[test]
    fn nothing_priced_by_either_source_is_a_failure_not_a_no_op() {
        let error = combine("together-ai", fetched(Ok(HashMap::new()), None))
            .err()
            .unwrap();
        assert_eq!(
            error.to_string(),
            "price book 'together-ai' contains no valid models"
        );
    }

    #[test]
    fn mistral_aliases_are_priced_through_openrouter_when_portkey_lacks_the_billed_model() {
        let list = Some(json!({"data": [{
            "id": "mistral-small-latest",
            "billing_model_name": "mistral-small-2603",
            "capabilities": {"completion_chat": true}
        }]}));
        // Portkey still carries the stale alias row from before Mistral repointed it.
        let portkey =
            HashMap::from([("mistral-small-latest".to_string(), priced(0.1, None, None))]);
        let mut fetched = fetched(Ok(portkey), list);
        fetched.openrouter = HashMap::from([(
            "mistralai/mistral-small-2603".to_string(),
            priced(0.15, Some(0.015), None),
        )]);

        let books = combine("mistral-ai", fetched).unwrap();

        assert_eq!(books.listed["mistral-small-latest"].input_per_1m, 0.15);
        assert_eq!(
            books.listed["mistral-small-latest"].cache_read_per_1m,
            Some(0.015)
        );
        assert!(
            books.portkey.is_empty(),
            "the stale alias row is superseded"
        );
    }

    #[test]
    fn the_rule_reaches_rows_from_the_providers_list_as_well_as_portkeys() {
        let mut books = SourcedBooks {
            portkey: HashMap::from([("from-portkey".to_string(), priced(1.0, None, None))]),
            listed: HashMap::from([("from-list".to_string(), priced(2.0, None, None))]),
            corrected: Vec::new(),
        };
        apply_unlisted_cache_rule("together-ai", &mut books.portkey);
        apply_unlisted_cache_rule("together-ai", &mut books.listed);
        assert_eq!(books.portkey["from-portkey"].cache_read_per_1m, Some(1.0));
        assert_eq!(books.listed["from-list"].cache_read_per_1m, Some(2.0));
    }

    #[test]
    fn rows_written_from_the_providers_list_stay_sync_managed() {
        // Otherwise the next pass would mistake them for an operator's row and never update them.
        assert!(sync_managed_note(Some(
            "provider listing sync: fetched_at=2026-11-05T00:00:00Z"
        )));
        assert!(sync_managed_note(Some(
            "portkey pricing sync: https://x/pricing/y.json"
        )));
        assert!(!sync_managed_note(Some(
            "operator: Together published prices, 2026-11-05"
        )));
        assert!(!sync_managed_note(None));
    }

    #[test]
    fn rows_written_from_a_correction_stay_sync_managed() {
        // Otherwise a later release could never replace a correction it changed or dropped.
        assert!(sync_managed_note(Some(
            "reviewed price correction: https://fireworks.ai/pricing, read 2026-11-05"
        )));
    }

    // ── Reviewed corrections ────────────────────────────────────────────────

    fn correction_book(models: &[(&str, ModelPrices)]) -> CorrectionBook {
        CorrectionBook {
            notes: "reviewed price correction: https://example.test, read 2026-11-05".to_string(),
            prices: models.iter().map(|(m, p)| (m.to_string(), *p)).collect(),
        }
    }

    #[test]
    fn a_correction_beats_the_providers_list_and_the_book_alike() {
        let portkey = HashMap::from([
            ("everywhere".to_string(), priced(1.0, None, None)),
            ("book-only".to_string(), priced(0.5, None, None)),
        ]);
        let list = Some(json!([
            listed_chat("everywhere", 3.0, 12.0),
            listed_chat("list-only", 0.15, 0.6)
        ]));
        let mut gathered = fetched(Ok(portkey), list);
        gathered.corrections = vec![correction_book(&[(
            "everywhere",
            priced(0.09, Some(0.09), None),
        )])];

        let books = combine("together-ai", gathered).unwrap();

        assert_eq!(books.corrected[0].prices["everywhere"].input_per_1m, 0.09);
        assert!(!books.listed.contains_key("everywhere"), "one group only");
        assert!(!books.portkey.contains_key("everywhere"), "one group only");
        assert!(books.listed.contains_key("list-only"));
        assert!(books.portkey.contains_key("book-only"));
        assert_eq!(books.len(), 3);
    }

    #[test]
    fn a_correction_for_a_model_no_source_prices_is_kept() {
        let portkey = HashMap::from([("book-only".to_string(), priced(0.5, None, None))]);
        let mut gathered = fetched(Ok(portkey), None);
        gathered.corrections = vec![correction_book(&[(
            "only-corrected",
            priced(2.0, None, None),
        )])];

        let books = combine("fireworks-ai", gathered).unwrap();

        assert!(books.corrected[0].prices.contains_key("only-corrected"));
        assert!(books.portkey.contains_key("book-only"));
    }

    #[test]
    fn a_correction_does_not_turn_a_failed_book_into_a_success() {
        let mut gathered = fetched(portkey_down(), None);
        gathered.corrections = vec![correction_book(&[("model", priced(2.0, None, None))])];

        assert!(
            combine("fireworks-ai", gathered).is_err(),
            "shipped data says nothing about whether the book was fetched"
        );
    }

    #[test]
    fn a_correction_does_not_turn_an_empty_book_into_a_success() {
        let mut gathered = fetched(Ok(HashMap::new()), None);
        gathered.corrections = vec![correction_book(&[("model", priced(2.0, None, None))])];

        let error = combine("fireworks-ai", gathered).err().unwrap();

        assert_eq!(
            error.to_string(),
            "price book 'fireworks-ai' contains no valid models"
        );
    }

    #[test]
    fn a_correction_the_list_disagrees_with_is_reported_and_one_it_matches_is_not() {
        let corrected = vec![correction_book(&[
            ("lagging", priced(0.09, Some(0.09), None)),
            ("agreed", priced(1.0, Some(1.0), None)),
            ("unlisted", priced(5.0, Some(5.0), None)),
        ])];
        let listed = HashMap::from([
            ("lagging".to_string(), priced(0.15, None, None)),
            ("agreed".to_string(), priced(1.0, None, None)),
        ]);

        let differing = corrections_differing_from_the_list(&corrected, &listed);

        assert_eq!(
            differing,
            ["lagging (list 0.15/0.6, correction 0.09/0.36)".to_string()]
        );
    }

    // ── What a pass does with a model it already priced ─────────────────────

    const LISTING_SOURCE: &str = "provider listing sync: fetched_at=2026-11-05T00:00:00Z";
    const PORTKEY_SOURCE: &str = "portkey pricing sync: https://x/pricing/y.json; fetched_at=t";
    const CORRECTION_SOURCE: &str = "reviewed price correction: https://x, read 2026-11-05";

    fn noted(notes: &str) -> Vec<Option<String>> {
        vec![Some(notes.to_string())]
    }

    #[test]
    fn a_model_with_no_row_gets_one() {
        let new = priced(1.0, None, None);
        assert_eq!(action_for(None, &new, &[], PORTKEY_SOURCE), Action::Replace);
        assert_eq!(action_for(None, &new, &[], LISTING_SOURCE), Action::Replace);
    }

    #[test]
    fn a_changed_price_replaces_the_row_whatever_wrote_it() {
        let (stored, new) = (priced(1.0, None, None), priced(2.0, None, None));
        for (notes, source) in [
            (PORTKEY_SOURCE, PORTKEY_SOURCE),
            (PORTKEY_SOURCE, LISTING_SOURCE),
            (LISTING_SOURCE, LISTING_SOURCE),
            (LISTING_SOURCE, CORRECTION_SOURCE),
            ("seed: baseline", PORTKEY_SOURCE),
        ] {
            assert_eq!(
                action_for(Some(&stored), &new, &noted(notes), source),
                Action::Replace,
                "{notes} -> {source}"
            );
        }
    }

    #[test]
    fn an_unchanged_price_a_trusted_source_now_confirms_is_restamped_in_place() {
        let price = priced(1.0, None, None);
        for (notes, source) in [
            (PORTKEY_SOURCE, LISTING_SOURCE),
            ("seed: baseline", LISTING_SOURCE),
            (PORTKEY_SOURCE, CORRECTION_SOURCE),
            (LISTING_SOURCE, CORRECTION_SOURCE),
        ] {
            assert_eq!(
                action_for(Some(&price), &price, &noted(notes), source),
                Action::Restamp,
                "{notes} -> {source}"
            );
        }
    }

    #[test]
    fn an_unchanged_price_from_the_same_source_is_left_alone() {
        let price = priced(1.0, None, None);
        for source in [PORTKEY_SOURCE, LISTING_SOURCE, CORRECTION_SOURCE] {
            assert_eq!(
                action_for(Some(&price), &price, &noted(source), source),
                Action::Keep,
                "{source}"
            );
        }
    }

    #[test]
    fn an_untrusted_source_never_restamps_a_price() {
        // Portkey agreeing with a seed is no reason to rewrite the seed's note.
        let price = priced(1.0, None, None);
        assert_eq!(
            action_for(
                Some(&price),
                &price,
                &noted("seed: baseline"),
                PORTKEY_SOURCE
            ),
            Action::Keep
        );
    }

    #[test]
    fn a_lesser_source_never_displaces_a_price_a_trusted_one_stated() {
        let (stored, portkey_price) = (priced(1.0, None, None), priced(0.4, None, None));
        for trusted in [LISTING_SOURCE, CORRECTION_SOURCE] {
            assert_eq!(
                action_for(
                    Some(&stored),
                    &portkey_price,
                    &noted(trusted),
                    PORTKEY_SOURCE
                ),
                Action::Keep,
                "{trusted}"
            );
        }
    }

    #[test]
    fn a_trusted_source_replaces_a_price_a_lesser_one_stated() {
        let (stored, listed) = (priced(0.4, None, None), priced(1.0, None, None));
        assert_eq!(
            action_for(
                Some(&stored),
                &listed,
                &noted(PORTKEY_SOURCE),
                LISTING_SOURCE
            ),
            Action::Replace
        );
    }

    #[test]
    fn slug_resolution_prefers_env_then_host_then_label() {
        // Host mapping: DeepSeek behind the openai label.
        assert_eq!(
            portkey_slug("openai", "https://api.deepseek.com/v1"),
            "deepseek"
        );
        assert_eq!(
            portkey_slug("anthropic", "https://api.anthropic.com/v1"),
            "anthropic"
        );
        // Unknown host falls back to the label.
        assert_eq!(portkey_slug("openai", "http://localhost:9100/v1"), "openai");
        // Env override wins.
        unsafe { std::env::set_var("PORTKEY_PROVIDER_OPENAI", "azure-openai") };
        assert_eq!(
            portkey_slug("openai", "https://api.openai.com/v1"),
            "azure-openai"
        );
        unsafe { std::env::remove_var("PORTKEY_PROVIDER_OPENAI") };
    }

    #[test]
    fn bedrock_resolves_by_host_whatever_the_provider_is_labelled() {
        // The label is chosen for the UI, so the fallback is wrong here: Portkey
        // serves the book as `bedrock.json` and 403s on anything else, which left
        // every Bedrock model unpriced.
        for label in ["aws-bedrock", "amazon-bedrock", "my-bedrock-gateway"] {
            assert_eq!(
                portkey_slug(label, "https://bedrock-runtime.us-east-1.amazonaws.com"),
                "bedrock",
                "label {label} did not resolve by host"
            );
        }
        // Region is part of the host, and one book covers them all.
        assert_eq!(
            portkey_slug(
                "aws-bedrock",
                "https://bedrock-runtime.eu-west-1.amazonaws.com/v1"
            ),
            "bedrock"
        );
    }

    #[test]
    fn novita_resolves_by_host() {
        assert_eq!(
            portkey_slug("unrelated-label", "https://api.novita.ai/openai/v1"),
            "novita-ai"
        );
    }

    #[test]
    fn fireworks_resolves_by_host() {
        assert_eq!(
            portkey_slug("unrelated-label", "https://api.fireworks.ai/inference/v1"),
            "fireworks-ai"
        );
    }

    #[test]
    fn both_together_hosts_resolve_to_together_ai() {
        for base in ["https://api.together.xyz/v1", "https://api.together.ai/v1"] {
            assert_eq!(
                portkey_slug("unrelated-label", base),
                "together-ai",
                "{base} did not resolve by host"
            );
        }
    }

    #[test]
    fn display_name_does_not_change_host_based_resolution() {
        // `slugify("Novita AI")` happens to equal Portkey's `novita-ai`, which used to be
        // the only reason pricing worked. Any other name must resolve the same way.
        let cases = [
            ("https://api.novita.ai/openai/v1", "novita-ai"),
            ("https://api.fireworks.ai/inference/v1", "fireworks-ai"),
            ("https://api.together.xyz/v1", "together-ai"),
            ("https://api.together.ai/v1", "together-ai"),
        ];
        let labels = [
            "novita",
            "novita-provider",
            "fast-open-models",
            "together",
            "togetherai",
            "x",
        ];
        for (base, expected) in cases {
            for label in labels {
                assert_eq!(
                    portkey_slug(label, base),
                    expected,
                    "label {label} against {base} did not resolve by host"
                );
            }
        }
    }

    #[test]
    fn host_matching_ignores_path_port_case_and_lookalike_hosts() {
        assert_eq!(
            portkey_slug("x", "https://API.Novita.AI:443/openai/v1/"),
            "novita-ai"
        );
        // An exact-host match: a host that merely contains or starts with a known one
        // must not borrow its price book.
        assert_eq!(
            portkey_slug("x", "https://api.novita.ai.example.com/v1"),
            "x"
        );
        assert_eq!(portkey_slug("x", "https://evil-api.fireworks.ai/v1"), "x");
    }

    #[test]
    fn existing_host_mappings_are_unchanged() {
        let cases = [
            ("https://api.openai.com/v1", "openai"),
            ("https://api.deepseek.com/v1", "deepseek"),
            ("https://api.anthropic.com/v1", "anthropic"),
            ("https://generativelanguage.googleapis.com/v1beta", "google"),
            ("https://api.mistral.ai/v1", "mistral-ai"),
            ("https://api.groq.com/openai/v1", "groq"),
            ("https://api.together.xyz/v1", "together-ai"),
            ("https://api.x.ai/v1", "x-ai"),
            ("https://api.tokenfactory.nebius.com/v1", "nebius"),
            (
                "https://my-resource.openai.azure.com/openai",
                "azure-openai",
            ),
            ("https://bedrock-runtime.us-east-1.amazonaws.com", "bedrock"),
        ];
        // A label that is no slug's spelling, so only the host can produce the answer.
        for (base, expected) in cases {
            assert_eq!(portkey_slug("unrelated-label", base), expected, "{base}");
        }
        // Unknown host still falls back to the label.
        assert_eq!(
            portkey_slug("unrelated-label", "https://llm.internal.example/v1"),
            "unrelated-label"
        );
    }

    #[test]
    fn an_env_override_beats_the_new_host_mappings() {
        // One label per provider: env vars are process-global, so a shared label
        // would race the other slug tests when the suite runs in parallel.
        let cases = [
            ("spare-novita", "https://api.novita.ai/openai/v1"),
            ("spare-fireworks", "https://api.fireworks.ai/inference/v1"),
            ("spare-together", "https://api.together.ai/v1"),
        ];
        for (label, base) in cases {
            let var = format!(
                "PORTKEY_PROVIDER_{}",
                label.to_ascii_uppercase().replace('-', "_")
            );
            unsafe { std::env::set_var(&var, "private-book") };
            let overridden = portkey_slug(label, base);
            unsafe { std::env::remove_var(&var) };
            assert_eq!(overridden, "private-book", "{label} ignored its override");
            // With the override gone the host mapping is back in charge.
            assert_ne!(portkey_slug(label, base), "private-book");
            assert_ne!(portkey_slug(label, base), label);
        }
    }

    #[test]
    fn a_hyphenated_label_can_be_overridden_from_the_environment() {
        // `PORTKEY_PROVIDER_AWS-BEDROCK` is not exportable from a shell, so the
        // underscored spelling is what an operator can actually set.
        unsafe { std::env::set_var("PORTKEY_PROVIDER_AWS_BEDROCK", "bedrock") };
        assert_eq!(
            portkey_slug("aws-bedrock", "https://example.invalid/v1"),
            "bedrock"
        );
        unsafe { std::env::remove_var("PORTKEY_PROVIDER_AWS_BEDROCK") };

        // The hyphenated name still works where a runtime can set it.
        unsafe { std::env::set_var("PORTKEY_PROVIDER_AWS-BEDROCK", "bedrock") };
        assert_eq!(
            portkey_slug("aws-bedrock", "https://example.invalid/v1"),
            "bedrock"
        );
        unsafe { std::env::remove_var("PORTKEY_PROVIDER_AWS-BEDROCK") };
    }

    #[test]
    fn an_empty_override_does_not_shadow_the_host_mapping() {
        // A label of its own: env vars are process-global, so two tests sharing
        // one race when the suite runs in parallel.
        unsafe { std::env::set_var("PORTKEY_PROVIDER_SPARE_BEDROCK", "") };
        assert_eq!(
            portkey_slug(
                "spare-bedrock",
                "https://bedrock-runtime.us-east-1.amazonaws.com"
            ),
            "bedrock"
        );
        unsafe { std::env::remove_var("PORTKEY_PROVIDER_SPARE_BEDROCK") };
    }

    #[test]
    fn openrouter_converts_per_token_usd_strings_to_usd_per_1m() {
        // OpenRouter's own wire shape: decimal-string USD per token, not cents.
        let pricing = json!({"prompt": "0.00000015", "completion": "0.0000006"});
        let p = openrouter_prices_from_pricing(&pricing).unwrap();
        assert_eq!(p.input_per_1m, 0.15);
        assert_eq!(p.output_per_1m, 0.6);
        assert_eq!(p.cache_creation_per_1m, None);
        assert_eq!(p.cache_read_per_1m, None);
    }

    #[test]
    fn openrouter_reads_cache_prices_as_usd_per_1m() {
        let pricing = json!({
            "prompt": "0.000003",
            "completion": "0.000015",
            "input_cache_read": "0.0000003",
            "input_cache_write": "0.00000375",
            "input_cache_write_1h": "0.000006"
        });
        let p = openrouter_prices_from_pricing(&pricing).unwrap();
        assert_eq!(p.cache_read_per_1m, Some(0.3));
        assert_eq!(p.cache_creation_per_1m, Some(3.75));
        assert_eq!(p.cache_creation_1h_per_1m, Some(6.0));
    }

    #[test]
    fn openrouter_cache_classes_resolve_independently() {
        // Most models list a read rate and no write rate.
        let pricing = json!({
            "prompt": "0.00000015",
            "completion": "0.00000015",
            "input_cache_read": "0.000000015"
        });
        let p = openrouter_prices_from_pricing(&pricing).unwrap();
        assert_eq!(p.cache_read_per_1m, Some(0.015));
        assert_eq!(p.cache_creation_per_1m, None);
        assert_eq!(p.cache_creation_1h_per_1m, None);
    }

    #[test]
    fn openrouter_invalid_cache_price_is_unknown_and_keeps_the_model_priced() {
        for bad in [json!(null), json!("abc"), json!("-1"), json!("inf")] {
            let pricing = json!({
                "prompt": "0.00000015",
                "completion": "0.0000006",
                "input_cache_read": bad
            });
            let p = openrouter_prices_from_pricing(&pricing).unwrap();
            assert_eq!(p.input_per_1m, 0.15, "input price lost for {bad}");
            assert_eq!(p.cache_read_per_1m, None, "{bad} was accepted as a rate");
        }
    }

    #[test]
    fn openrouter_free_model_prices_as_zero() {
        let pricing = json!({"prompt": "0", "completion": "0"});
        let p = openrouter_prices_from_pricing(&pricing).unwrap();
        assert_eq!(p.input_per_1m, 0.0);
        assert_eq!(p.output_per_1m, 0.0);
    }

    #[test]
    fn openrouter_variable_pricing_sentinel_is_excluded() {
        // OpenRouter's own meta/auto-routers report "-1" for "not a fixed rate".
        let pricing = json!({"prompt": "-1", "completion": "-1"});
        assert!(openrouter_prices_from_pricing(&pricing).is_none());
    }

    #[test]
    fn openrouter_missing_or_unparseable_price_skips_the_model() {
        assert!(openrouter_prices_from_pricing(&json!({"completion": "0.001"})).is_none());
        assert!(
            openrouter_prices_from_pricing(&json!({"prompt": "abc", "completion": "0.001"}))
                .is_none()
        );
    }

    #[tokio::test]
    async fn fetch_openrouter_catalog_parses_models_and_skips_bad_entries() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/models")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "data": [
                        {"id": "openai/gpt-4o-mini", "pricing": {"prompt": "0.00000015", "completion": "0.0000006"}},
                        {"id": "openrouter/auto", "pricing": {"prompt": "-1", "completion": "-1"}},
                        {"id": "vendor/no-pricing"}
                    ]
                })
                .to_string(),
            )
            .create_async()
            .await;

        let http = reqwest::Client::new();
        let book = fetch_openrouter_catalog(&http, &format!("{}/models", server.url()))
            .await
            .unwrap();
        assert_eq!(book.len(), 1);
        assert_eq!(book["openai/gpt-4o-mini"].input_per_1m, 0.15);
    }

    #[tokio::test]
    async fn fetch_openrouter_catalog_returns_none_on_http_error() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/models")
            .with_status(500)
            .create_async()
            .await;
        let http = reqwest::Client::new();
        assert!(
            fetch_openrouter_catalog(&http, &format!("{}/models", server.url()))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn fetch_failure_names_the_slug_and_status_but_not_the_base_url() {
        // Portkey answers 403 for a slug it has no book for (what `aws-bedrock` got).
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/pricing/no-such-book.json")
            .with_status(403)
            .create_async()
            .await;
        let error = fetch_price_book(&reqwest::Client::new(), &server.url(), "no-such-book")
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "price book 'no-such-book' could not be fetched: HTTP 403"
        );
        assert!(!error.to_string().contains(&server.url()));
    }

    #[tokio::test]
    async fn an_unreachable_pricing_base_is_reported_without_its_address() {
        // Nothing listens on port 1; the persisted text must not echo the operator's
        // `PORTKEY_PRICING_BASE_URL`, which reqwest's own message would.
        let error = fetch_price_book(&reqwest::Client::new(), "http://127.0.0.1:1", "novita-ai")
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "price book 'novita-ai' could not be fetched: connection failed"
        );
    }

    #[tokio::test]
    async fn a_body_that_is_not_a_json_object_is_a_fetch_failure() {
        for (body, reason) in [
            ("not json at all", "response was not valid JSON"),
            ("[]", "response was not a JSON object"),
        ] {
            let mut server = mockito::Server::new_async().await;
            server
                .mock("GET", "/pricing/odd.json")
                .with_status(200)
                .with_body(body)
                .create_async()
                .await;
            let error = fetch_price_book(&reqwest::Client::new(), &server.url(), "odd")
                .await
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("price book 'odd' could not be fetched: {reason}"),
                "body {body:?}"
            );
        }
    }

    #[tokio::test]
    async fn only_priced_models_count_towards_the_book() {
        // The book's length is what is recorded as "models priced", so the `default`
        // stanza and a model with no price must not inflate it.
        let priced = json!({"pricing_config": {"pay_as_you_go": {
            "request_token": {"price": 5e-6}, "response_token": {"price": 2.5e-5}
        }}});
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/pricing/novita-ai.json")
            .with_status(200)
            .with_body(
                json!({
                    "default": priced,
                    "openai/gpt-oss-120b": priced,
                    "unpriced-model": {"pricing_config": {}}
                })
                .to_string(),
            )
            .create_async()
            .await;
        let book = fetch_price_book(&reqwest::Client::new(), &server.url(), "novita-ai")
            .await
            .unwrap();
        assert_eq!(book.len(), 1);
        assert_eq!(book["openai/gpt-oss-120b"].input_per_1m, 0.05);
        assert_eq!(book["openai/gpt-oss-120b"].output_per_1m, 0.25);
    }

    #[test]
    fn persisted_error_text_never_carries_database_detail() {
        // `last_pricing_sync_error` is readable by every signed-in user.
        let error = PricingSyncError::Write(sqlx::Error::PoolTimedOut);
        assert_eq!(
            error.to_string(),
            "price rows could not be written (database error)"
        );
    }

    #[test]
    fn an_empty_book_is_a_failure_that_names_its_slug() {
        let error = PricingSyncError::Empty {
            slug: "novita-ai".into(),
        };
        assert_eq!(
            error.to_string(),
            "price book 'novita-ai' contains no valid models"
        );
    }
}
