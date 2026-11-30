//! User-facing model catalog for the LLM router (`GET /api/llm-router/providers`).
//!
//! Backs a UI provider/model dropdown. Unlike the OpenAI-compat `/v1/models` egress
//! endpoint (a flat `{id, provider}` list for agent SDKs) and `/api/model-registry`
//! (admin tier→model config), this lists every `(provider, model)` the platform knows
//! — the union of what each endpoint actually **serves** (`provider_models`, synced
//! from its `GET /models`) and what carries a **currently-effective price**
//! (`model_pricing`) — so a served-but-unpriced model (a custom provider with no
//! Portkey price book) still appears, with null prices and `pricing_available: false`,
//! and a priced-but-unlisted provider (Gemini, whose `/models` shape the catalog sync
//! can't speak) is not dropped. No metadata beyond what the DB stores is invented.
//!
//! **Custom providers are the exception: for them `provider_models` is authoritative.**
//! We asked the endpoint what it serves and it answered, so pricing may only annotate
//! that answer — never extend it. The union would otherwise let a price book invent
//! models the endpoint has never heard of: registering an Azure resource pulls Portkey's
//! whole `azure-openai` book (Grok, `text-davinci-001`, every `.ft` variant) into
//! `model_pricing` under the provider's label, and every one of those names would be
//! offered for tier routing despite resolving to nothing but a 404 at call time. Azure
//! routes by *deployment* name, which no price book can know.
//!
//! **A gated custom provider shows only the models a trusted source prices.** For Together,
//! Novita, Mistral and Fireworks a model whose price comes from Portkey's lagging book, a
//! seed or a hand-entered row is hidden, as tier routing skips it and a call to it is refused
//! (`nasiko_llm_router::routing::price_gate`). A gated provider with no trusted price at all
//! cannot be judged yet and shows everything, as the gate does.

use axum::{Router, extract::State, http::StatusCode, response::IntoResponse, routing::get};
use chrono::{DateTime, Utc};
use nasiko_llm_router::routing::price_gate::{self, GateMode, LabelPrices, PriceFacts};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::Serialize;
use serde_json::json;
use utoipa::ToSchema;

use crate::auth::Claims;
use crate::mcp::ApiResponse;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
    // Read-only catalog; any authenticated user may list it (matches model_registry::list).
    Router::new().route("/llm-router/providers", get(list_providers))
}

/// The raw joined shape we read; `Decimal` prices are projected to `f64` for the
/// response (as [`crate::llm_router::model_registry`]'s neighbours and `DbPricing` do).
/// Every pricing column is optional: a `provider_models` row with no matching price
/// carries all-null prices.
#[derive(sqlx::FromRow)]
struct PricingRow {
    provider: String,
    model: String,
    input_price_per_1m: Option<Decimal>,
    output_price_per_1m: Option<Decimal>,
    cache_creation_price_per_1m: Option<Decimal>,
    cache_read_price_per_1m: Option<Decimal>,
    currency: Option<String>,
    notes: Option<String>,
    effective_from: Option<DateTime<Utc>>,
    effective_until: Option<DateTime<Utc>>,
    /// Whether `provider_models` vouches for this row — i.e. the provider's own model
    /// listing returned it. False ⇒ the row exists only because something priced it.
    /// The `COALESCE`d `provider`/`model` above cannot tell the two apart.
    served: bool,
    /// What the provider's own listing says about tool calling; `None` when it said nothing.
    supports_tools: Option<bool>,
}

/// One model within a provider group. Field names mirror the `model_pricing` columns;
/// prices are null when the model has no currently-effective price row.
#[derive(Serialize, ToSchema)]
pub(crate) struct ModelEntry {
    model: String,
    input_price_per_1m: Option<f64>,
    output_price_per_1m: Option<f64>,
    cache_creation_price_per_1m: Option<f64>,
    cache_read_price_per_1m: Option<f64>,
    currency: Option<String>,
    notes: Option<String>,
    effective_from: Option<DateTime<Utc>>,
    effective_until: Option<DateTime<Utc>>,
    /// Whether a currently-effective price row backs this model. `false` ⇒ the model is
    /// served but its cost is not tracked (shown as "cost not tracked" in the UI, not $0).
    pricing_available: bool,
    /// Whether the model can call tools, as the provider's own listing states it. Absent
    /// when the listing says nothing (most providers), which is not a "no".
    #[serde(skip_serializing_if = "Option::is_none")]
    supports_tools: Option<bool>,
}

/// A registered custom provider, as the catalog groups it.
struct CustomProvider {
    id: uuid::Uuid,
    display_name: String,
    /// Whether the price gate hides this provider's models that no trusted source prices.
    gated: bool,
}

/// A provider and its models, e.g. `{ "provider": "openai", "models": [...] }`.
#[derive(Serialize, ToSchema)]
pub(crate) struct ProviderCatalog {
    provider: String,
    /// UUID of the custom provider, if this is a DB-registered custom endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    provider_id: Option<uuid::Uuid>,
    /// Human-friendly name of the custom provider, if this is a DB-registered custom endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    /// Whether the price gate is narrowing this provider to the models a trusted source prices.
    price_gated: bool,
    /// How many models the provider serves that the price gate left out of `models`.
    hidden_models: u32,
    models: Vec<ModelEntry>,
}

/// `crate::mcp::ApiResponse` envelope around a list of [`ProviderCatalog`] groups.
#[derive(Serialize, ToSchema)]
#[allow(dead_code)]
pub(crate) struct ProviderCatalogEnvelope {
    data: Vec<ProviderCatalog>,
    status_code: u16,
    message: String,
}

/// List every provider/model with a currently-effective `model_pricing` row,
/// grouped by provider. Backs the UI provider/model dropdown.
#[utoipa::path(
    get,
    path = "/api/llm-router/providers",
    tag = "llm-router",
    responses(
        (status = 200, description = "Currently-effective model catalog, grouped by provider", body = ProviderCatalogEnvelope),
        (status = 401, description = "Missing or invalid session"),
    ),
)]
pub(crate) async fn list_providers(
    State(state): State<AppState>,
    claims: Claims,
) -> impl IntoResponse {
    let caller = match claims.user_uuid() {
        Ok(u) => u,
        Err((status, msg)) => return (status, msg).into_response(),
    };
    // The union of served models (`provider_models`) and currently-effective priced
    // models (`model_pricing`). A served model with no price row shows with null
    // prices; a priced model that isn't in the catalog (e.g. Gemini) still shows.
    let rows = sqlx::query_as::<_, PricingRow>(
        r#"SELECT
               COALESCE(pm.provider, mp.provider) AS provider,
               COALESCE(pm.model, mp.model)       AS model,
               pm.provider IS NOT NULL            AS served,
               pm.supports_tools,
               mp.input_price_per_1m, mp.output_price_per_1m,
               mp.cache_creation_price_per_1m, mp.cache_read_price_per_1m,
               mp.currency, mp.notes, mp.effective_from, mp.effective_until
           FROM provider_models pm
           FULL OUTER JOIN (
               SELECT DISTINCT ON (provider, model)
                   provider, model,
                   input_price_per_1m, output_price_per_1m,
                   cache_creation_price_per_1m, cache_read_price_per_1m,
                   currency, notes, effective_from, effective_until
               FROM model_pricing
               WHERE effective_from <= now()
                 AND (effective_until IS NULL OR effective_until > now())
               ORDER BY provider, model, effective_from DESC
           ) mp ON pm.provider = mp.provider AND pm.model = mp.model
           ORDER BY provider, model"#,
    )
    .fetch_all(&state.db)
    .await;

    let mut rows = match rows {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(%e, "list_providers: db error");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };

    // Registered custom providers are never hidden, even if their label collides with
    // a `HIDDEN_PROVIDERS` entry (e.g. an admin registers "deepseek"); another member's
    // private one always is, models and all (`custom_providers::usable_by`).
    let enforcing =
        nasiko_llm_router::GatewayConfig::from_env().price_gate_mode == GateMode::Enforce;
    let custom = match sqlx::query_as::<_, (uuid::Uuid, String, String, String, bool)>(&format!(
        "SELECT id, label, display_name, base_url, {} FROM custom_providers \
         WHERE deleted_at IS NULL",
        super::custom_providers::usable_by(1)
    ))
    .bind(caller)
    .fetch_all(&state.db)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(%e, "list_providers: custom provider lookup failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };
    let others: std::collections::HashSet<String> = custom
        .iter()
        .filter(|c| !c.4)
        .map(|c| c.1.clone())
        .collect();
    rows.retain(|r| !others.contains(&r.provider));
    let custom_meta: std::collections::HashMap<String, CustomProvider> = custom
        .into_iter()
        .filter(|c| c.4)
        .map(|(id, label, display_name, base_url, _)| {
            let gated = enforcing && price_gate::is_gated(&label, &base_url);
            (
                label,
                CustomProvider {
                    id,
                    display_name,
                    gated,
                },
            )
        })
        .collect();
    let custom_labels: std::collections::HashSet<String> = custom_meta.keys().cloned().collect();

    ApiResponse::ok(
        json!(group_by_provider(rows, &custom_labels, &custom_meta)),
        "Providers retrieved successfully",
    )
    .into_response()
}

fn is_priced(row: &PricingRow) -> bool {
    row.input_price_per_1m.is_some() || row.output_price_per_1m.is_some()
}

/// The price columns of one row, to copy onto a served model that names the same model
/// differently.
struct Price {
    input: Option<Decimal>,
    output: Option<Decimal>,
    cache_creation: Option<Decimal>,
    cache_read: Option<Decimal>,
    currency: Option<String>,
    notes: Option<String>,
    effective_from: Option<DateTime<Utc>>,
    effective_until: Option<DateTime<Utc>>,
}

/// A custom provider can serve a model under its own resource name (Fireworks lists
/// `accounts/fireworks/models/gpt-oss-120b`) while the price book keys the plain
/// `gpt-oss-120b`, so the exact-name join above pairs neither and the catalog says "no
/// price" for a model that is priced. Give each such served model the price of the same
/// provider's row that the pricing engine resolves it to (`resolve_model`'s canonical
/// name), so the catalog shows what a call is billed at.
///
/// Only an existing price is copied, only within one provider, and only onto a model the
/// provider serves: a price-only row is still never listed (see the module doc).
fn price_served_models_by_canonical_name(
    rows: &mut [PricingRow],
    custom_labels: &std::collections::HashSet<String>,
) {
    let key = |row: &PricingRow| {
        let provider = normalize_provider(&row.provider).to_owned();
        let canonical = nasiko_pricing::resolve_model(Some(&provider), &row.model).canonical;
        (provider, canonical)
    };
    let mut priced: std::collections::HashMap<(String, String), Price> =
        std::collections::HashMap::new();
    for row in rows.iter().filter(|r| is_priced(r)) {
        let (provider, canonical) = key(row);
        if custom_labels.contains(&provider) {
            priced
                .entry((provider, canonical))
                .or_insert_with(|| Price {
                    input: row.input_price_per_1m,
                    output: row.output_price_per_1m,
                    cache_creation: row.cache_creation_price_per_1m,
                    cache_read: row.cache_read_price_per_1m,
                    currency: row.currency.clone(),
                    notes: row.notes.clone(),
                    effective_from: row.effective_from,
                    effective_until: row.effective_until,
                });
        }
    }
    for row in rows.iter_mut().filter(|r| r.served && !is_priced(r)) {
        let Some(price) = priced.get(&key(row)) else {
            continue;
        };
        row.input_price_per_1m = price.input;
        row.output_price_per_1m = price.output;
        row.cache_creation_price_per_1m = price.cache_creation;
        row.cache_read_price_per_1m = price.cache_read;
        row.currency = price.currency.clone();
        row.notes = price.notes.clone();
        row.effective_from = price.effective_from;
        row.effective_until = price.effective_until;
    }
}

/// Collapse provider-ordered rows into per-provider groups. Relies on the query's
/// `ORDER BY provider` so each provider's rows arrive contiguously.
/// Normalize legacy provider names so the API returns a single canonical name.
fn normalize_provider(name: &str) -> &str {
    match name {
        "google" => "gemini",
        other => other,
    }
}

/// Providers hidden from the catalog until their router integration is ready. A
/// registered custom provider under one of these labels is exempt (see `custom_labels`).
const HIDDEN_PROVIDERS: &[&str] = &["groq", "deepseek", "amazon-bedrock"];

/// The stored price of `row` as the price gate reads it. `None` for a row nothing prices.
fn price_facts(row: &PricingRow) -> Option<PriceFacts<'_>> {
    Some(PriceFacts {
        notes: row.notes.as_deref(),
        input_per_1m: row.input_price_per_1m?.to_f64()?,
        cache_read_per_1m: row.cache_read_price_per_1m.and_then(|rate| rate.to_f64()),
    })
}

/// For each gated custom provider that can be judged, which of its models a trusted source
/// prices — read from its own price rows, as the call path reads them. A gated provider with no
/// trusted price is left out, so all its served models show (the gate fails open).
///
/// Read before [`price_served_models_by_canonical_name`] copies prices onto served rows, so a
/// copied price is never mistaken for a row of its own.
fn price_judges(
    rows: &[PricingRow],
    custom_meta: &std::collections::HashMap<String, CustomProvider>,
) -> std::collections::HashMap<String, LabelPrices> {
    custom_meta
        .iter()
        .filter(|(_, provider)| provider.gated)
        .filter_map(|(label, _)| {
            let priced = rows
                .iter()
                .filter(|row| row.provider == *label)
                .filter_map(|row| Some((row.model.as_str(), price_facts(row)?)));
            Some((label.clone(), LabelPrices::from_prices(priced)?))
        })
        .collect()
}

fn group_by_provider(
    mut rows: Vec<PricingRow>,
    custom_labels: &std::collections::HashSet<String>,
    custom_meta: &std::collections::HashMap<String, CustomProvider>,
) -> Vec<ProviderCatalog> {
    let judges = price_judges(&rows, custom_meta);
    price_served_models_by_canonical_name(&mut rows, custom_labels);
    // A built-in whose own listing has synced (any served row) is authoritative too:
    // price-only names (`gemini-4-argon-lte-128k`, retired 1.5 seeds) are dropped. A
    // built-in with no listing yet keeps the union so the dropdown is never empty.
    let listed: std::collections::HashSet<String> = rows
        .iter()
        .filter(|r| r.served)
        .map(|r| normalize_provider(&r.provider).to_owned())
        .collect();
    let mut out: Vec<ProviderCatalog> = Vec::new();
    let mut hidden: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    for row in rows {
        let provider = normalize_provider(&row.provider).to_owned();
        // Hide built-in-but-unready providers, but never a registered custom provider.
        if HIDDEN_PROVIDERS.contains(&provider.as_str()) && !custom_labels.contains(&provider) {
            continue;
        }
        // A custom provider's own listing is the whole truth (see the module doc): drop a
        // model only a price book claims. Built-ins keep the union — that is what carries
        // Gemini, which is priced but whose listing shape the catalog sync cannot read.
        if (custom_labels.contains(&provider) || listed.contains(&provider)) && !row.served {
            continue;
        }
        // A gated provider offers only the models a trusted source prices.
        if judges
            .get(&provider)
            .is_some_and(|prices| !prices.admits(&row.model))
        {
            *hidden.entry(provider).or_default() += 1;
            continue;
        }
        let input = row.input_price_per_1m.and_then(|d| d.to_f64());
        let output = row.output_price_per_1m.and_then(|d| d.to_f64());
        let entry = ModelEntry {
            model: row.model,
            // A price row provides both input and output; treat either present as priced.
            pricing_available: input.is_some() || output.is_some(),
            input_price_per_1m: input,
            output_price_per_1m: output,
            cache_creation_price_per_1m: row.cache_creation_price_per_1m.and_then(|d| d.to_f64()),
            cache_read_price_per_1m: row.cache_read_price_per_1m.and_then(|d| d.to_f64()),
            currency: row.currency,
            notes: row.notes,
            effective_from: row.effective_from,
            effective_until: row.effective_until,
            supports_tools: row.supports_tools,
        };
        if let Some(group) = out.iter_mut().find(|g| g.provider == provider) {
            // A model priced under both a legacy and a canonical name (`google` and `gemini`)
            // lands in the same group twice; keep the first. `ORDER BY provider` puts the
            // canonical `gemini` row ahead of `google`, so its price is the one shown.
            if !group.models.iter().any(|m| m.model == entry.model) {
                group.models.push(entry);
            }
        } else {
            let (provider_id, display_name) = custom_meta
                .get(&provider)
                .map(|custom| (Some(custom.id), Some(custom.display_name.clone())))
                .unwrap_or((None, None));
            out.push(ProviderCatalog {
                provider_id,
                display_name,
                price_gated: judges.contains_key(&provider),
                hidden_models: 0,
                provider,
                models: vec![entry],
            });
        }
    }
    for (provider, count) in hidden {
        match out.iter_mut().find(|g| g.provider == provider) {
            Some(group) => group.hidden_models = count,
            // Every served model is hidden: the provider still gets its row, to say so.
            None => out.push(ProviderCatalog {
                provider_id: custom_meta.get(&provider).map(|custom| custom.id),
                display_name: custom_meta.get(&provider).map(|c| c.display_name.clone()),
                price_gated: true,
                hidden_models: count,
                provider,
                models: Vec::new(),
            }),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    /// A priced row: it carries a price, so `pricing_available` is true.
    fn priced(provider: &str, model: &str, served: bool) -> PricingRow {
        PricingRow {
            provider: provider.into(),
            model: model.into(),
            served,
            input_price_per_1m: Some(Decimal::new(1, 0)),
            output_price_per_1m: Some(Decimal::new(2, 0)),
            cache_creation_price_per_1m: None,
            cache_read_price_per_1m: None,
            currency: Some("USD".into()),
            notes: None,
            effective_from: None,
            effective_until: None,
            supports_tools: None,
        }
    }

    /// A row the provider listed but nothing prices — the `FULL OUTER JOIN`'s left-only side.
    fn unpriced(provider: &str, model: &str) -> PricingRow {
        PricingRow {
            input_price_per_1m: None,
            output_price_per_1m: None,
            ..priced(provider, model, true)
        }
    }

    fn custom(labels: &[&str]) -> (HashSet<String>, HashMap<String, CustomProvider>) {
        let set: HashSet<String> = labels.iter().map(|s| (*s).to_string()).collect();
        let meta = labels
            .iter()
            .map(|l| {
                (
                    (*l).to_string(),
                    CustomProvider {
                        id: uuid::Uuid::nil(),
                        display_name: format!("{l} display"),
                        gated: false,
                    },
                )
            })
            .collect();
        (set, meta)
    }

    /// `custom`, with the price gate on for every label.
    fn gated(labels: &[&str]) -> (HashSet<String>, HashMap<String, CustomProvider>) {
        let (set, mut meta) = custom(labels);
        for provider in meta.values_mut() {
            provider.gated = true;
        }
        (set, meta)
    }

    /// `row`, its price stamped as `notes` says the sync (or an operator) wrote it.
    fn noted(notes: &str, row: PricingRow) -> PricingRow {
        PricingRow {
            notes: Some(notes.into()),
            ..row
        }
    }

    const LISTING: &str = "provider listing sync: fetched_at=2026-11-05T00:00:00Z";
    const CORRECTION: &str = "reviewed price correction: https://x, read 2026-11-05";
    const PORTKEY: &str = "portkey pricing sync: https://x/pricing/y.json; fetched_at=t";

    fn models_of(groups: &[ProviderCatalog], provider: &str) -> Vec<String> {
        groups
            .iter()
            .find(|g| g.provider == provider)
            .map(|g| g.models.iter().map(|m| m.model.clone()).collect())
            .unwrap_or_default()
    }

    /// The bug this guard exists for: registering an Azure resource pulls Portkey's whole
    /// `azure-openai` price book in under the provider's label, and every one of those
    /// names used to be offered for tier routing. Only the deployment the endpoint
    /// actually listed may survive.
    #[test]
    fn custom_provider_keeps_only_what_it_serves() {
        let (labels, meta) = custom(&["azure"]);
        let rows = vec![
            unpriced("azure", "gpt4o"),       // the one real deployment
            priced("azure", "grok-3", false), // price book only
            priced("azure", "text-davinci-001", false),
        ];
        assert_eq!(
            models_of(&group_by_provider(rows, &labels, &meta), "azure"),
            vec!["gpt4o"]
        );
    }

    /// Built-ins keep the union: Gemini is priced but its listing shape the catalog sync
    /// cannot read, so a price-only row is the only evidence it exists.
    #[test]
    fn builtin_provider_keeps_priced_but_unlisted_models() {
        let (labels, meta) = custom(&["azure"]);
        let rows = vec![priced("gemini", "gemini-2.0-flash", false)];
        assert_eq!(
            models_of(&group_by_provider(rows, &labels, &meta), "gemini"),
            vec!["gemini-2.0-flash"]
        );
    }

    /// Q3-7: a model priced under both `gemini` and the legacy `google` is listed once, with
    /// the `gemini` row's price (the query's order puts it first).
    #[test]
    fn model_priced_under_legacy_and_canonical_name_is_listed_once() {
        let (labels, meta) = custom(&[]);
        let mut legacy = priced("google", "gemini-2.0-flash", false);
        legacy.input_price_per_1m = Some(Decimal::new(9, 0));
        let rows = vec![
            priced("gemini", "gemini-2.0-flash", false),
            priced("gemini", "gemini-2.5-pro", false),
            legacy,
        ];
        let groups = group_by_provider(rows, &labels, &meta);
        assert_eq!(
            models_of(&groups, "gemini"),
            vec!["gemini-2.0-flash", "gemini-2.5-pro"]
        );
        assert_eq!(groups[0].models[0].input_price_per_1m, Some(1.0));
    }

    /// A custom provider's served model stays even when nothing prices it — the common
    /// case for Azure, whose deployment nicknames no price book can match.
    #[test]
    fn custom_provider_keeps_served_but_unpriced_model() {
        let (labels, meta) = custom(&["bdrock"]);
        let groups = group_by_provider(vec![unpriced("bdrock", "claude-sonnet-4")], &labels, &meta);
        let entry = &groups
            .iter()
            .find(|g| g.provider == "bdrock")
            .unwrap()
            .models[0];
        assert_eq!(entry.model, "claude-sonnet-4");
        assert!(!entry.pricing_available);
    }

    /// A custom provider under a hidden built-in's label keeps its exemption, and the new
    /// guard still applies to it.
    #[test]
    fn custom_provider_under_hidden_label_is_exempt_but_still_filtered() {
        let (labels, meta) = custom(&["deepseek"]);
        let rows = vec![
            unpriced("deepseek", "deepseek-chat"),
            priced("deepseek", "deepseek-phantom", false),
        ];
        assert_eq!(
            models_of(&group_by_provider(rows, &labels, &meta), "deepseek"),
            vec!["deepseek-chat"]
        );
    }

    /// Once Gemini's ListModels has synced, price-only names are dropped.
    #[test]
    fn builtin_with_listing_drops_price_only_models() {
        let (labels, meta) = custom(&[]);
        let rows = vec![
            unpriced("gemini", "gemini-4-argon"),
            priced("gemini", "gemini-4-argon-lte-128k", false),
            priced("gemini", "gemini-1.5-pro", false),
        ];
        assert_eq!(
            models_of(&group_by_provider(rows, &labels, &meta), "gemini"),
            vec!["gemini-4-argon"]
        );
    }

    /// A hidden built-in with no custom provider registered under its label stays hidden.
    #[test]
    fn hidden_builtin_without_custom_registration_is_dropped() {
        let (labels, meta) = custom(&[]);
        let groups = group_by_provider(vec![priced("groq", "llama-3", false)], &labels, &meta);
        assert!(groups.is_empty());
    }

    fn entry_of<'a>(groups: &'a [ProviderCatalog], provider: &str, model: &str) -> &'a ModelEntry {
        groups
            .iter()
            .find(|g| g.provider == provider)
            .and_then(|g| g.models.iter().find(|m| m.model == model))
            .unwrap_or_else(|| panic!("no {provider}/{model} in the catalog"))
    }

    /// Fireworks lists `accounts/fireworks/models/x` and its price book keys `x`: the
    /// exact-name join pairs neither, but the engine bills the served name at `x`'s price,
    /// so the catalog must show that price. The price-only row stays unlisted.
    #[test]
    fn served_resource_name_takes_the_price_of_its_plain_name() {
        let (labels, meta) = custom(&["fire"]);
        let rows = vec![
            unpriced("fire", "accounts/fireworks/models/gpt-oss-120b"),
            priced("fire", "gpt-oss-120b", false),
        ];
        let groups = group_by_provider(rows, &labels, &meta);
        assert_eq!(
            models_of(&groups, "fire"),
            vec!["accounts/fireworks/models/gpt-oss-120b"]
        );
        let entry = entry_of(&groups, "fire", "accounts/fireworks/models/gpt-oss-120b");
        assert!(entry.pricing_available);
        assert_eq!(entry.input_price_per_1m, Some(1.0));
        assert_eq!(entry.output_price_per_1m, Some(2.0));
    }

    /// A model nothing prices stays unpriced: the step copies an existing price, it
    /// never invents one for the served models that merely sit beside a priced row.
    #[test]
    fn a_served_model_with_no_matching_price_stays_unpriced() {
        let (labels, meta) = custom(&["fire"]);
        let rows = vec![
            unpriced("fire", "accounts/fireworks/models/qwen3-embedding-8b"),
            priced("fire", "gpt-oss-120b", false),
        ];
        let groups = group_by_provider(rows, &labels, &meta);
        assert!(
            !entry_of(
                &groups,
                "fire",
                "accounts/fireworks/models/qwen3-embedding-8b"
            )
            .pricing_available
        );
    }

    /// A customer's own deployment shares a name with a public model but not its price.
    #[test]
    fn another_accounts_model_does_not_take_the_public_price() {
        let (labels, meta) = custom(&["fire"]);
        let rows = vec![
            unpriced("fire", "accounts/acme/models/gpt-oss-120b"),
            priced("fire", "gpt-oss-120b", false),
        ];
        let groups = group_by_provider(rows, &labels, &meta);
        assert!(!entry_of(&groups, "fire", "accounts/acme/models/gpt-oss-120b").pricing_available);
    }

    /// Prices belong to a provider: another provider's row for the same name is never borrowed.
    #[test]
    fn a_price_is_never_borrowed_across_providers() {
        let (labels, meta) = custom(&["fire", "other"]);
        let rows = vec![
            unpriced("fire", "accounts/fireworks/models/gpt-oss-120b"),
            priced("other", "gpt-oss-120b", false),
        ];
        let groups = group_by_provider(rows, &labels, &meta);
        assert!(
            !entry_of(&groups, "fire", "accounts/fireworks/models/gpt-oss-120b").pricing_available
        );
    }
    // ── The price gate ──────────────────────────────────────────────────────

    /// The point of the gate: a gated provider offers only models a trusted source prices.
    #[test]
    fn a_gated_provider_shows_only_the_models_a_trusted_source_prices() {
        let (labels, meta) = gated(&["together"]);
        let rows = vec![
            noted(LISTING, priced("together", "from-the-list", true)),
            noted(CORRECTION, priced("together", "corrected", true)),
            noted(PORTKEY, priced("together", "from-portkey", true)),
            noted("operator: negotiated", priced("together", "by-hand", true)),
            unpriced("together", "never-priced"),
        ];
        let groups = group_by_provider(rows, &labels, &meta);
        assert_eq!(
            models_of(&groups, "together"),
            vec!["from-the-list", "corrected"]
        );
    }

    /// A gated provider the gate cannot judge yet (nothing trusted has been synced) is shown whole,
    /// so a fresh registration or a list outage never empties it.
    #[test]
    fn a_gated_provider_with_no_trusted_price_shows_everything() {
        let (labels, meta) = gated(&["together"]);
        let rows = vec![
            noted(PORTKEY, priced("together", "from-portkey", true)),
            unpriced("together", "never-priced"),
        ];
        let groups = group_by_provider(rows, &labels, &meta);
        assert_eq!(
            models_of(&groups, "together"),
            vec!["from-portkey", "never-priced"]
        );
    }

    /// The catalog says that it narrowed a provider and by how much, so the UI can explain
    /// the gap; a provider the gate leaves alone reports neither.
    #[test]
    fn a_gated_provider_reports_how_many_models_it_hides() {
        let (labels, meta) = gated(&["together", "fresh"]);
        let rows = vec![
            noted(PORTKEY, priced("fresh", "from-portkey", true)),
            noted(LISTING, priced("together", "from-the-list", true)),
            noted(PORTKEY, priced("together", "from-portkey", true)),
            unpriced("together", "never-priced"),
        ];
        let groups = group_by_provider(rows, &labels, &meta);
        let group = |p: &str| groups.iter().find(|g| g.provider == p).unwrap();
        assert!(group("together").price_gated);
        assert_eq!(group("together").hidden_models, 2);
        // No trusted price yet: the gate cannot judge, so nothing is narrowed.
        assert!(!group("fresh").price_gated);
        assert_eq!(group("fresh").hidden_models, 0);
    }

    #[test]
    fn a_model_carries_what_its_listing_says_about_tools() {
        let (labels, meta) = custom(&["novita"]);
        let rows = vec![
            PricingRow {
                supports_tools: Some(false),
                ..priced("novita", "no-tools", true)
            },
            priced("novita", "unknown", true),
        ];
        let groups = group_by_provider(rows, &labels, &meta);
        assert_eq!(
            entry_of(&groups, "novita", "no-tools").supports_tools,
            Some(false)
        );
        assert_eq!(entry_of(&groups, "novita", "unknown").supports_tools, None);
    }

    #[test]
    fn a_custom_provider_the_gate_does_not_cover_is_untouched() {
        let (labels, meta) = custom(&["my-gateway"]);
        let rows = vec![
            noted(LISTING, priced("my-gateway", "trusted", true)),
            noted(PORTKEY, priced("my-gateway", "from-portkey", true)),
            unpriced("my-gateway", "never-priced"),
        ];
        let groups = group_by_provider(rows, &labels, &meta);
        assert_eq!(models_of(&groups, "my-gateway").len(), 3);
    }

    #[test]
    fn a_builtin_provider_is_never_gated() {
        let (labels, meta) = gated(&["together"]);
        let rows = vec![
            noted(PORTKEY, priced("openai", "gpt-4o", true)),
            noted(LISTING, priced("together", "trusted", true)),
        ];
        let groups = group_by_provider(rows, &labels, &meta);
        assert_eq!(models_of(&groups, "openai"), vec!["gpt-4o"]);
    }

    /// Fireworks serves `accounts/fireworks/models/x`, and the shipped correction is keyed `x`.
    #[test]
    fn a_served_resource_name_is_admitted_by_a_trusted_price_on_its_plain_name() {
        let (labels, meta) = gated(&["fire"]);
        let rows = vec![
            unpriced("fire", "accounts/fireworks/models/gpt-oss-120b"),
            unpriced("fire", "accounts/fireworks/models/priced-by-size"),
            noted(CORRECTION, priced("fire", "gpt-oss-120b", false)),
        ];
        let groups = group_by_provider(rows, &labels, &meta);
        assert_eq!(
            models_of(&groups, "fire"),
            vec!["accounts/fireworks/models/gpt-oss-120b"]
        );
        let entry = entry_of(&groups, "fire", "accounts/fireworks/models/gpt-oss-120b");
        assert!(
            entry.pricing_available,
            "it still shows the price it is billed at"
        );
    }

    /// The gate hides a model; it does not invent one. A trusted price for a model the endpoint
    /// does not serve is still not offered.
    #[test]
    fn a_trusted_price_for_a_model_the_provider_does_not_serve_is_still_not_offered() {
        let (labels, meta) = gated(&["together"]);
        let rows = vec![
            noted(LISTING, priced("together", "served", true)),
            noted(CORRECTION, priced("together", "retired", false)),
        ];
        let groups = group_by_provider(rows, &labels, &meta);
        assert_eq!(models_of(&groups, "together"), vec!["served"]);
    }

    /// A price a trusted source stated but that could not be real is not trusted.
    #[test]
    fn a_trusted_price_with_a_cached_rate_above_its_input_rate_is_hidden() {
        let (labels, meta) = gated(&["together"]);
        let impossible = PricingRow {
            cache_read_price_per_1m: Some(Decimal::new(5, 0)),
            ..noted(LISTING, priced("together", "impossible", true))
        };
        let rows = vec![impossible, noted(LISTING, priced("together", "sane", true))];
        let groups = group_by_provider(rows, &labels, &meta);
        assert_eq!(models_of(&groups, "together"), vec!["sane"]);
    }
}
