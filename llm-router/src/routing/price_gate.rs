//! The price gate: which of a gated provider's models the gateway offers and serves.
//!
//! A model's cost is only as good as the price it is billed at, and prices come from sources of
//! unequal quality. Portkey's book lags the providers and has gross errors, a seed is an offline
//! baseline, and an operator's hand-entered row exists in one database only and never updates.
//! What the sync can rebuild on any deployment, and a source checked, is the provider's own
//! model list and the corrections shipped in the repo ([`Provenance::is_trusted`]).
//!
//! A custom provider is **gated** when its Portkey slug is in [`GATED_SLUGS`]: it has such a
//! source. On a gated provider a model is **admitted** only when its own price row is trusted
//! ([`is_trusted`]); a model that is not is skipped by tier routing and refused at call time (the
//! user-facing catalog still lists it, unpriced). Every other provider is untouched, since it has
//! nothing to be judged against.
//!
//! The gate fails open where it cannot judge: a gated provider with no trusted price at all
//! (its first sync has not run, or its list is unreachable) is treated as ungated, so a fresh
//! registration or an outage never empties a provider.
//!
//! [`PriceGate`] is the policy the callers hold (see [`GateMode`]); [`ModelAdmission`] is the
//! seam it asks, with [`PgModelAdmission`] the production answer.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dashmap::DashMap;
use sqlx::PgPool;

use super::price_provenance::Provenance;
use super::pricing_sync::portkey_slug;
use crate::error::GatewayError;

/// Portkey slugs of the providers the gate covers. Each has a source the sync rebuilds
/// anywhere — its own model list or a shipped correction — which a test below ties to it, so a
/// provider is gated by a decision here and never by a correction added for another reason.
const GATED_SLUGS: &[&str] = &["together-ai", "novita-ai", "mistral-ai", "fireworks-ai"];

/// Whether the custom provider registered as `label` at `base_url` is gated. Its slug is
/// resolved as the pricing sync resolves it, env override included.
pub fn is_gated(label: &str, base_url: &str) -> bool {
    GATED_SLUGS.contains(&portkey_slug(label, base_url).as_str())
}

/// How the gateway applies the gate, from `PRICE_GATE_MODE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GateMode {
    /// Skip a model without a trusted price in tier routing and refuse calls to it.
    #[default]
    Enforce,
    /// Change nothing, but log each call that `enforce` would have refused, so an operator
    /// can see which agents it would break before turning it on.
    Warn,
    /// Offer and serve every model, as before the gate existed.
    Off,
}

#[derive(Debug, thiserror::Error)]
#[error("'{0}' is not a price gate mode: expected enforce, warn or off")]
pub struct UnknownGateMode(String);

impl FromStr for GateMode {
    type Err = UnknownGateMode;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "enforce" => Ok(Self::Enforce),
            "warn" => Ok(Self::Warn),
            "off" => Ok(Self::Off),
            _ => Err(UnknownGateMode(value.to_string())),
        }
    }
}

/// What the gate needs to know of one stored price.
pub struct PriceFacts<'a> {
    pub notes: Option<&'a str>,
    pub input_per_1m: f64,
    pub cache_read_per_1m: Option<f64>,
}

/// Whether a stored price may bill a call: it came from a trusted source and is sane. A model
/// has to cost something to be told from an unpriced one, and a cached token never costs more
/// than a fresh one.
pub fn is_trusted(price: &PriceFacts<'_>) -> bool {
    Provenance::of(price.notes).is_trusted()
        && price.input_per_1m > 0.0
        && price
            .cache_read_per_1m
            .is_none_or(|cached| cached <= price.input_per_1m)
}

/// Which of a provider's models may be used. The seam [`PriceGate`] asks; tests supply their own.
#[async_trait]
pub trait ModelAdmission: Send + Sync {
    /// The members of `models` that may be offered and served on the provider labelled `label`,
    /// in their given order. A provider the gate does not cover admits every model.
    async fn admit(&self, label: &str, models: &[String]) -> Vec<String>;
}

/// The gate as its callers see it: a verdict source and the mode that decides what a verdict
/// changes.
pub struct PriceGate {
    admission: Arc<dyn ModelAdmission>,
    mode: GateMode,
}

impl PriceGate {
    pub fn new(admission: Arc<dyn ModelAdmission>, mode: GateMode) -> Self {
        Self { admission, mode }
    }

    /// `models` narrowed to those that may be offered on provider `label`. Unchanged unless the
    /// gate enforces.
    pub async fn narrow(&self, label: &str, models: Vec<String>) -> Vec<String> {
        if self.mode != GateMode::Enforce {
            return models;
        }
        self.admission.admit(label, &models).await
    }

    /// Whether a call to `model` on provider `label` may go ahead. Only an enforcing gate says no;
    /// either way a model without a trusted price is logged, so an operator can see which calls
    /// the gate refuses (or, warning, would refuse).
    pub async fn permits(&self, label: &str, model: &str) -> bool {
        if self.mode == GateMode::Off {
            return true;
        }
        if !self
            .admission
            .admit(label, &[model.to_string()])
            .await
            .is_empty()
        {
            return true;
        }
        let refused = self.mode == GateMode::Enforce;
        tracing::warn!(
            target: "nasiko::llm_router::price_gate",
            provider = %label, model = %model, refused,
            "price gate: the model has no price from a trusted source"
        );
        !refused
    }

    /// `Ok` when a call to `model` on provider `label` may go ahead, else the client's
    /// refusal naming the model.
    pub async fn ensure(&self, label: &str, model: &str) -> Result<(), GatewayError> {
        if self.permits(label, model).await {
            return Ok(());
        }
        Err(GatewayError::BadRequest(format!(
            "model '{model}' on provider '{label}' is not available: its price cannot be \
             verified (neither the provider's own model list nor a reviewed correction prices \
             it). Choose another model from this provider."
        )))
    }

    /// A gate that never refuses, for tests that serve no custom provider.
    #[cfg(test)]
    pub(crate) fn off() -> Self {
        Self::new(Arc::new(StaticAdmission::admitting(&[])), GateMode::Off)
    }
}

/// The matching key for a model name: the pricing engine's canonical name, so a provider that
/// serves `accounts/fireworks/models/x` meets the price row stored as `x`.
fn canonical(model: &str) -> String {
    nasiko_pricing::resolve_model(None, model).canonical
}

/// One active price row of a gated provider's label.
#[derive(Debug, sqlx::FromRow)]
struct StoredPrice {
    model: String,
    notes: Option<String>,
    input: f64,
    cache_read: Option<f64>,
}

impl StoredPrice {
    fn as_price(&self) -> (&str, PriceFacts<'_>) {
        let facts = PriceFacts {
            notes: self.notes.as_deref(),
            input_per_1m: self.input,
            cache_read_per_1m: self.cache_read,
        };
        (&self.model, facts)
    }
}

/// Which of a gated label's price rows are trusted, looked up the way the pricing engine finds
/// a model's row: the row named exactly so, else the row sharing its canonical name. Never a
/// family match, which prices a model as a relative and so is an approximation.
#[derive(Debug)]
pub struct LabelPrices {
    exact: HashMap<String, bool>,
    /// Whether every row sharing a canonical name is trusted.
    canonical: HashMap<String, bool>,
}

impl LabelPrices {
    /// From the label's active price rows, `(model, price)`. `None` when no row is trusted: with
    /// no trusted price there is nothing to tell a verified model from the rest by.
    pub fn from_prices<'a>(
        prices: impl IntoIterator<Item = (&'a str, PriceFacts<'a>)>,
    ) -> Option<Self> {
        let rows: Vec<(&str, bool)> = prices
            .into_iter()
            .map(|(model, facts)| (model, is_trusted(&facts)))
            .collect();
        if !rows.iter().any(|(_, trusted)| *trusted) {
            return None;
        }
        let mut judged = Self {
            exact: HashMap::new(),
            canonical: HashMap::new(),
        };
        for (model, trusted) in rows {
            judged.exact.insert(model.to_string(), trusted);
            judged
                .canonical
                .entry(canonical(model))
                .and_modify(|all| *all &= trusted)
                .or_insert(trusted);
        }
        Some(judged)
    }

    /// Whether `model` has a trusted price of its own on this label.
    pub fn admits(&self, model: &str) -> bool {
        self.exact
            .get(model)
            .or_else(|| self.canonical.get(&canonical(model)))
            .copied()
            .unwrap_or(false)
    }
}

/// What the gate knows about one provider label.
#[derive(Debug)]
enum Loaded {
    /// Not a gated custom provider: every model is admitted.
    Ungated,
    /// Gated, but no price from a trusted source yet: every model is admitted.
    NoTrustedPrice,
    Gated(LabelPrices),
}

struct Cached {
    expires_at: Instant,
    loaded: Arc<Loaded>,
}

/// [`ModelAdmission`] from the price rows in Postgres, one label's verdict cached for `ttl`
/// so a call costs a map lookup, not a query.
pub struct PgModelAdmission {
    db: PgPool,
    ttl: Duration,
    labels: DashMap<String, Cached>,
}

impl PgModelAdmission {
    pub fn new(db: PgPool, ttl: Duration) -> Self {
        Self {
            db,
            ttl,
            labels: DashMap::new(),
        }
    }

    async fn loaded(&self, label: &str) -> Arc<Loaded> {
        if let Some(hit) = self
            .labels
            .get(label)
            .filter(|c| c.expires_at > Instant::now())
        {
            return hit.loaded.clone();
        }
        let loaded = match load(&self.db, label).await {
            Ok(loaded) => Arc::new(loaded),
            Err(error) => {
                // Not cached, so the next call asks again.
                tracing::warn!(
                    target: "nasiko::llm_router::price_gate",
                    provider = %label, %error,
                    "price gate: could not read the provider's prices — admitting its models"
                );
                return Arc::new(Loaded::Ungated);
            }
        };
        self.note_a_provider_going_unjudged(label, &loaded);
        self.labels.insert(
            label.to_string(),
            Cached {
                expires_at: Instant::now() + self.ttl,
                loaded: loaded.clone(),
            },
        );
        loaded
    }

    /// Say so once when a gated provider cannot be judged, not on every refresh.
    fn note_a_provider_going_unjudged(&self, label: &str, loaded: &Loaded) {
        let was_unjudged = self
            .labels
            .get(label)
            .is_some_and(|c| matches!(*c.loaded, Loaded::NoTrustedPrice));
        if matches!(loaded, Loaded::NoTrustedPrice) && !was_unjudged {
            tracing::warn!(
                target: "nasiko::llm_router::price_gate",
                provider = %label,
                "price gate: the provider has no price from a trusted source yet — its models \
                 are admitted until its pricing sync has run"
            );
        }
    }
}

#[async_trait]
impl ModelAdmission for PgModelAdmission {
    async fn admit(&self, label: &str, models: &[String]) -> Vec<String> {
        match &*self.loaded(label).await {
            Loaded::Gated(prices) => models
                .iter()
                .filter(|model| prices.admits(model))
                .cloned()
                .collect(),
            Loaded::Ungated | Loaded::NoTrustedPrice => models.to_vec(),
        }
    }
}

async fn load(db: &PgPool, label: &str) -> Result<Loaded, sqlx::Error> {
    let base_url: Option<String> = sqlx::query_scalar(
        "SELECT base_url FROM custom_providers WHERE label = $1 AND deleted_at IS NULL",
    )
    .bind(label)
    .fetch_optional(db)
    .await?;
    if !base_url.is_some_and(|url| is_gated(label, &url)) {
        return Ok(Loaded::Ungated);
    }
    let rows = active_prices(db, label).await?;
    Ok(
        match LabelPrices::from_prices(rows.iter().map(StoredPrice::as_price)) {
            Some(prices) => Loaded::Gated(prices),
            None => Loaded::NoTrustedPrice,
        },
    )
}

async fn active_prices(db: &PgPool, label: &str) -> Result<Vec<StoredPrice>, sqlx::Error> {
    sqlx::query_as(
        r#"SELECT DISTINCT ON (model)
                  model, notes,
                  input_price_per_1m::float8 AS input,
                  cache_read_price_per_1m::float8 AS cache_read
           FROM model_pricing
           WHERE provider = $1
             AND effective_from <= now()
             AND (effective_until IS NULL OR effective_until > now())
           ORDER BY model, effective_from DESC"#,
    )
    .bind(label)
    .fetch_all(db)
    .await
}

/// A fixed verdict, for tests that exercise what a caller does with one.
#[cfg(test)]
pub(crate) struct StaticAdmission {
    admitted: std::collections::HashSet<String>,
}

#[cfg(test)]
impl StaticAdmission {
    pub(crate) fn admitting(models: &[&str]) -> Self {
        Self {
            admitted: models.iter().map(|model| model.to_string()).collect(),
        }
    }
}

#[cfg(test)]
#[async_trait]
impl ModelAdmission for StaticAdmission {
    async fn admit(&self, _label: &str, models: &[String]) -> Vec<String> {
        models
            .iter()
            .filter(|model| self.admitted.contains(*model))
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::price_corrections;
    use crate::routing::pricing_sync;

    const LISTING: &str = "provider listing sync: fetched_at=2026-11-05T00:00:00Z";
    const CORRECTION: &str = "reviewed price correction: https://x, read 2026-11-05";
    const PORTKEY: &str = "portkey pricing sync: https://x/pricing/y.json; fetched_at=t";

    fn row(model: &str, notes: &str) -> StoredPrice {
        StoredPrice {
            model: model.to_string(),
            notes: Some(notes.to_string()),
            input: 1.0,
            cache_read: Some(0.1),
        }
    }

    fn judge(rows: &[StoredPrice]) -> Option<LabelPrices> {
        LabelPrices::from_prices(rows.iter().map(StoredPrice::as_price))
    }

    fn prices(rows: &[StoredPrice]) -> LabelPrices {
        judge(rows).expect("a trusted row")
    }

    fn facts<'a>(notes: Option<&'a str>, input: f64, cache_read: Option<f64>) -> PriceFacts<'a> {
        PriceFacts {
            notes,
            input_per_1m: input,
            cache_read_per_1m: cache_read,
        }
    }

    // ── What counts as a trusted price ──────────────────────────────────────

    #[test]
    fn a_price_from_the_providers_list_or_a_correction_is_trusted() {
        assert!(is_trusted(&facts(Some(LISTING), 1.0, Some(0.1))));
        assert!(is_trusted(&facts(Some(CORRECTION), 1.0, None)));
    }

    #[test]
    fn a_price_from_anywhere_else_is_not() {
        for notes in [
            Some(PORTKEY),
            Some("openrouter pricing sync"),
            Some("seed: baseline"),
            Some("operator: negotiated rate"),
            None,
        ] {
            assert!(!is_trusted(&facts(notes, 1.0, Some(0.1))), "{notes:?}");
        }
    }

    #[test]
    fn a_trusted_source_with_an_impossible_price_is_not_trusted() {
        assert!(
            !is_trusted(&facts(Some(LISTING), 0.0, None)),
            "no input price"
        );
        assert!(
            !is_trusted(&facts(Some(LISTING), 0.05, Some(0.15))),
            "a cached token dearer than a fresh one"
        );
    }

    #[test]
    fn an_embedding_model_is_priced_by_its_input_alone() {
        assert!(is_trusted(&facts(Some(LISTING), 0.008, None)));
    }

    #[test]
    fn a_cached_rate_equal_to_the_input_rate_is_possible() {
        // Together bills a model with no cached tier at the input rate.
        assert!(is_trusted(&facts(Some(CORRECTION), 0.09, Some(0.09))));
    }

    // ── Which providers are gated ───────────────────────────────────────────

    #[test]
    fn a_provider_is_gated_by_the_slug_its_host_resolves_to() {
        for base in [
            "https://api.together.xyz/v1",
            "https://api.together.ai/v1",
            "https://api.novita.ai/openai/v1",
            "https://api.mistral.ai/v1",
            "https://api.fireworks.ai/inference/v1",
        ] {
            assert!(is_gated("whatever-label", base), "{base}");
        }
    }

    #[test]
    fn other_providers_are_not_gated() {
        for (label, base) in [
            ("openai", "https://api.openai.com/v1"),
            ("my-azure", "https://res.openai.azure.com/openai"),
            ("my-gateway", "https://llm.internal.example/v1"),
            ("openrouter", "https://openrouter.ai/api/v1"),
        ] {
            assert!(!is_gated(label, base), "{label}");
        }
    }

    #[test]
    fn every_gated_provider_has_a_source_the_sync_rebuilds_and_every_correction_a_gate() {
        use crate::routing::listing_prices::ListingKind;
        for slug in GATED_SLUGS {
            let has_source = ListingKind::for_slug(slug).is_some()
                || !price_corrections::books_for(slug).is_empty();
            assert!(has_source, "{slug} is gated with nothing to judge it by");
        }
        for slug in price_corrections::corrected_slugs() {
            assert!(
                GATED_SLUGS.contains(&slug),
                "{slug} has corrections nothing would ever require"
            );
        }
    }

    #[test]
    fn the_slug_the_gate_reads_is_the_one_the_sync_resolves() {
        let (label, base) = ("x", "https://api.fireworks.ai/inference/v1");
        assert_eq!(pricing_sync::portkey_slug(label, base), "fireworks-ai");
        assert!(is_gated(label, base));
    }

    // ── Which of a gated provider's models are admitted ─────────────────────

    #[test]
    fn a_model_is_admitted_by_a_trusted_row_of_its_own() {
        let rows = [row("ember-1", CORRECTION), row("kimi-k3", PORTKEY)];
        let prices = prices(&rows);
        assert!(prices.admits("ember-1"));
        assert!(!prices.admits("kimi-k3"), "Portkey's price is not trusted");
        assert!(!prices.admits("never-priced"));
    }

    #[test]
    fn a_provider_naming_a_model_by_its_resource_path_meets_the_row_priced_by_the_bare_name() {
        let rows = [row("gpt-oss-120b", CORRECTION)];
        assert!(prices(&rows).admits("accounts/fireworks/models/gpt-oss-120b"));
    }

    #[test]
    fn the_row_named_exactly_so_decides_before_a_row_sharing_its_canonical_name() {
        // `-latest` is a variant marker the engine looks through, but its own row is checked first.
        let rows = [row("model", LISTING), row("model-latest", PORTKEY)];
        let prices = prices(&rows);
        assert!(!prices.admits("model-latest"));
        assert!(prices.admits("model"));
    }

    #[test]
    fn a_canonical_name_shared_with_an_untrusted_row_is_not_trusted() {
        let rows = [row("Vendor/Model", LISTING), row("vendor/model", PORTKEY)];
        assert!(!prices(&rows).admits("VENDOR/MODEL"));
    }

    #[test]
    fn a_relative_is_never_borrowed_from() {
        // `mistral-large-latest` resolves to the family `mistral-large`, not to Large 4.
        let rows = [row("mistral-large-4", CORRECTION)];
        assert!(!prices(&rows).admits("mistral-large-latest"));
    }

    #[test]
    fn a_provider_with_no_trusted_row_cannot_be_judged() {
        assert!(judge(&[row("a", PORTKEY), row("b", "operator: x")]).is_none());
        assert!(judge(&[]).is_none());
    }

    #[test]
    fn a_trusted_row_with_an_impossible_price_does_not_admit_its_model() {
        let mut dear_cache = row("model", LISTING);
        dear_cache.cache_read = Some(5.0);
        let rows = [dear_cache, row("other", LISTING)];
        assert!(!prices(&rows).admits("model"));
        assert!(prices(&rows).admits("other"));
    }

    // ── The modes ───────────────────────────────────────────────────────────

    fn gate(mode: GateMode) -> PriceGate {
        PriceGate::new(Arc::new(StaticAdmission::admitting(&["priced"])), mode)
    }

    fn names(models: &[&str]) -> Vec<String> {
        models.iter().map(|model| model.to_string()).collect()
    }

    #[tokio::test]
    async fn an_enforcing_gate_narrows_a_list_and_refuses_an_unadmitted_model() {
        let gate = gate(GateMode::Enforce);
        assert_eq!(
            gate.narrow("p", names(&["priced", "unpriced"])).await,
            names(&["priced"])
        );
        assert!(gate.ensure("p", "priced").await.is_ok());
        assert!(gate.ensure("p", "unpriced").await.is_err());
    }

    #[tokio::test]
    async fn the_refusal_is_a_client_error_that_names_the_model_and_the_provider() {
        let error = gate(GateMode::Enforce)
            .ensure("together-demo", "Some/Model")
            .await
            .unwrap_err();
        assert!(matches!(error, GatewayError::BadRequest(_)));
        let text = error.to_string();
        assert!(
            text.contains("'Some/Model'") && text.contains("'together-demo'"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_warning_gate_changes_nothing() {
        let gate = gate(GateMode::Warn);
        let all = names(&["priced", "unpriced"]);
        assert_eq!(gate.narrow("p", all.clone()).await, all);
        assert!(gate.ensure("p", "unpriced").await.is_ok());
    }

    #[tokio::test]
    async fn a_gate_that_is_off_changes_nothing() {
        let gate = gate(GateMode::Off);
        let all = names(&["priced", "unpriced"]);
        assert_eq!(gate.narrow("p", all.clone()).await, all);
        assert!(gate.ensure("p", "unpriced").await.is_ok());
    }

    #[test]
    fn the_mode_is_read_case_insensitively_and_a_typo_is_an_error() {
        assert_eq!("Enforce".parse::<GateMode>().unwrap(), GateMode::Enforce);
        assert_eq!(" warn ".parse::<GateMode>().unwrap(), GateMode::Warn);
        assert_eq!("OFF".parse::<GateMode>().unwrap(), GateMode::Off);
        assert!("disable".parse::<GateMode>().is_err());
        assert_eq!(GateMode::default(), GateMode::Enforce);
    }
}
