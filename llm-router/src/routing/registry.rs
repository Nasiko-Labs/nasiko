//! Tier registry — maps `(provider, tier)` to a concrete model id.
//!
//! Once the classifier picks a [`Tier`] and the resolver has fixed the destination
//! provider, this is where the two combine into the actual model to call.
//!
//! [`PgTierRegistry`] resolves a tier in two steps, most-explicit first:
//!
//! 1. **Operator override** — a `model_registry` row for `(provider, tier)`
//!    (`PUT /api/model-registry`). Always honored: it is explicit operator config.
//! 2. **Catalog-derived** — the provider's live model catalog (`provider_models`,
//!    synced from the provider's `GET /models` by [`super::catalog`]) ranked by price
//!    (`model_pricing`) as the strength signal: Tier 1 = priciest, Tier 3 = cheapest,
//!    Tier 2 = the median. Only models with a pricing row participate — without a
//!    price there is no strength signal and no way to meter cost. On a gated provider a
//!    model must also pass the [price gate](super::price_gate): a tier is never a model the
//!    gateway would then refuse.
//!
//! There is deliberately **no hardcoded model list**: a catalog miss (no rows, DB
//! error, unpriced models) returns `None`, which makes the router fall through to the
//! request's own model. Routing to a model the provider doesn't serve would be
//! strictly worse than not routing at all.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use sqlx::PgPool;

use super::classifier::Tier;
use super::price_gate::PriceGate;

impl Tier {
    /// The `model_registry.tier` SMALLINT value (1 = strongest … 3 = smallest).
    pub fn as_level(self) -> i16 {
        match self {
            Tier::Tier1 => 1,
            Tier::Tier2 => 2,
            Tier::Tier3 => 3,
        }
    }

    /// Inverse of [`Tier::as_level`]; `None` for out-of-range values.
    pub fn from_level(level: i16) -> Option<Tier> {
        match level {
            1 => Some(Tier::Tier1),
            2 => Some(Tier::Tier2),
            3 => Some(Tier::Tier3),
            _ => None,
        }
    }
}

/// Looks up the model for a `(provider, tier)` pair.
#[async_trait]
pub trait TierRegistry: Send + Sync {
    /// The model id for `(provider, tier)`, or `None` if no mapping can be derived
    /// (caller falls through to the configured/default model). With `needs_tools`, a
    /// catalog-derived pick skips models the provider lists as unable to call tools.
    async fn model_for(&self, provider: &str, tier: Tier, needs_tools: bool) -> Option<String>;
}

/// The tokens of a lowercased model name, split on `/ - _ . :` and whitespace.
fn name_tokens(lowercased: &str) -> impl Iterator<Item = &str> {
    lowercased.split(|c: char| matches!(c, '/' | '-' | '_' | '.' | ':') || c.is_whitespace())
}

/// Model names that are never chat-completion models — excluded from tier candidacy.
/// Provider catalogs mix modalities (embeddings, images, video, audio); without this filter a
/// cheap embedding model would win Tier 3 and break every classified chat request. This is the
/// backstop for a listing that states no model kind: the provider's own `supports_chat` flag
/// decides first.
fn is_chat_model(model: &str) -> bool {
    /// Image and video generators, matched as whole name tokens like [`is_voice_model`]: a
    /// substring `video` or `flux` would also catch chat models that merely read video or
    /// carry the letters inside another word.
    const NON_CHAT_TOKENS: &[&str] = &["video", "flux", "diffusion"];
    const NON_CHAT: &[&str] = &[
        "embed",
        "whisper",
        "tts",
        "dall-e",
        "moderation",
        "realtime",
        "audio",
        "image",
        "transcribe",
        "babbage",
        "davinci",
        "sora",
    ];
    let m = model.to_ascii_lowercase();
    !NON_CHAT.iter().any(|s| m.contains(s))
        && !name_tokens(&m).any(|token| NON_CHAT_TOKENS.contains(&token))
}

/// Whether `model` is a dedicated voice model (speech-to-text or text-to-speech), so the
/// catalog can mark it for the user. Display only: tier eligibility is decided by the
/// provider's own `supports_chat` flag and [`is_chat_model`], never by this.
///
/// Matches whole name tokens (split on `/ - _ . :` and whitespace), not substrings, so `tts`
/// never fires inside another word. A model published under a vendor that makes only voice
/// models (`deepgram/nova-3-en`, `rime-labs/rime-mist-v3`) is also a voice model, since its
/// own name need not say so and a token like `nova` or `mist` would catch chat models too.
/// Chat models that merely take audio input (`gpt-4o-audio-preview`) and chat models in voice
/// families (`voxtral-small`) are deliberately not voice models.
pub fn is_voice_model(model: &str) -> bool {
    /// Vendors whose whole catalog is voice models.
    const VOICE_VENDORS: &[&str] = &["deepgram/", "rime-labs/", "cartesia/", "elevenlabs/"];
    const VOICE_TOKENS: &[&str] = &[
        "whisper",
        "tts",
        "stt",
        "asr",
        "transcribe",
        "transcription",
        "speech",
        "kokoro",
        "orpheus",
        "parakeet",
        "sonic",
        "arcana",
    ];
    let m = model.to_ascii_lowercase();
    VOICE_VENDORS.iter().any(|vendor| m.starts_with(vendor))
        || name_tokens(&m).any(|token| VOICE_TOKENS.contains(&token))
}

/// Pick tier models from a price-ranked catalog (sorted by price DESC).
///
/// Price is the strength signal: within one provider, a more expensive model is the
/// stronger one. Tier 1 takes the priciest, Tier 3 the cheapest, Tier 2 the median;
/// with fewer than three models the cheapest tiers collapse onto what exists.
fn tiers_from_priced_catalog(mut priced: Vec<(String, f64)>) -> Option<(String, String, String)> {
    priced.retain(|(m, _)| is_chat_model(m));
    // Stable sort keeps a deterministic order for equal prices.
    priced.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    match priced.len() {
        0 => None,
        1 => {
            let only = priced[0].0.clone();
            Some((only.clone(), only.clone(), only))
        }
        2 => {
            let (strong, cheap) = (priced[0].0.clone(), priced[1].0.clone());
            Some((strong, cheap.clone(), cheap))
        }
        n => {
            let t1 = priced[0].0.clone();
            let t2 = priced[n / 2].0.clone();
            let t3 = priced[n - 1].0.clone();
            Some((t1, t2, t3))
        }
    }
}

/// `priced` narrowed to the models the price gate lets `provider` offer. Membership only: the
/// price that ranks a tier is still the catalog's.
async fn narrow_priced(
    gate: &PriceGate,
    provider: &str,
    priced: Vec<(String, f64)>,
) -> Vec<(String, f64)> {
    let models = priced.iter().map(|(model, _)| model.clone()).collect();
    let offered: HashSet<String> = gate.narrow(provider, models).await.into_iter().collect();
    priced
        .into_iter()
        .filter(|(model, _)| offered.contains(model))
        .collect()
}

/// Postgres-backed registry: operator `model_registry` overrides first, then the
/// price-ranked live catalog.
pub struct PgTierRegistry {
    db: PgPool,
    gate: Arc<PriceGate>,
}

impl PgTierRegistry {
    pub fn new(db: PgPool, gate: Arc<PriceGate>) -> Self {
        Self { db, gate }
    }

    /// Operator override for `(provider, tier)`, if any.
    async fn operator_override(&self, provider: &str, tier: Tier) -> Option<String> {
        sqlx::query_scalar("SELECT model FROM model_registry WHERE provider = $1 AND tier = $2")
            .bind(provider)
            .bind(tier.as_level())
            .fetch_optional(&self.db)
            .await
            .map_err(|e| {
                tracing::warn!(
                    target: "nasiko::llm_router::registry",
                    error = %e, provider = %provider, tier = ?tier,
                    "model_registry read failed; trying catalog-derived mapping"
                );
                e
            })
            .ok()
            .flatten()
    }

    /// The catalog-derived tier mapping for `provider`: live `provider_models` joined
    /// to their current prices (model-name match, mirroring `DbPricing` semantics),
    /// price-ranked and reduced to three tiers. Models the listing says serve no chat
    /// (embedding, image, audio) are never candidates; with `needs_tools`, nor are those it
    /// says cannot call tools. A model the listing said nothing about stays, as most
    /// providers publish no capabilities.
    async fn catalog_derived(
        &self,
        provider: &str,
        tier: Tier,
        needs_tools: bool,
    ) -> Option<String> {
        let rows: Vec<(String, f64)> = sqlx::query_as(
            r#"SELECT pm.model,
                      (mp.input_price_per_1m + mp.output_price_per_1m)::float8 AS price
               FROM provider_models pm
               JOIN LATERAL (
                   SELECT input_price_per_1m, output_price_per_1m
                   FROM model_pricing mp
                   WHERE mp.model = pm.model
                     AND mp.effective_from <= now()
                     AND (mp.effective_until IS NULL OR mp.effective_until > now())
                   ORDER BY mp.effective_from DESC
                   LIMIT 1
               ) mp ON true
               WHERE pm.provider = $1
                 AND pm.supports_chat IS NOT FALSE
                 AND (NOT $2 OR pm.supports_tools IS NOT FALSE)"#,
        )
        .bind(provider)
        .bind(needs_tools)
        .fetch_all(&self.db)
        .await
        .map_err(|e| {
            tracing::warn!(
                target: "nasiko::llm_router::registry",
                error = %e, provider = %provider,
                "provider_models read failed; no tier mapping available"
            );
            e
        })
        .ok()?;
        let rows = narrow_priced(&self.gate, provider, rows).await;
        let (t1, t2, t3) = tiers_from_priced_catalog(rows)?;
        let model = match tier {
            Tier::Tier1 => t1,
            Tier::Tier2 => t2,
            Tier::Tier3 => t3,
        };
        tracing::info!(
            target: "nasiko::llm_router::registry",
            provider = %provider, tier = ?tier, tier_level = tier.as_level(), model = %model,
            needs_tools,
            "tier registry lookup — derived from live provider catalog (price-ranked)"
        );
        Some(model)
    }
}

#[async_trait]
impl TierRegistry for PgTierRegistry {
    async fn model_for(&self, provider: &str, tier: Tier, needs_tools: bool) -> Option<String> {
        let key = provider.trim().to_ascii_lowercase();
        if let Some(model) = self.operator_override(&key, tier).await {
            tracing::info!(
                target: "nasiko::llm_router::registry",
                provider = %key, tier = ?tier, tier_level = tier.as_level(), model = %model,
                "tier registry lookup — resolved from operator override (model_registry)"
            );
            return Some(model);
        }
        self.catalog_derived(&key, tier, needs_tools).await
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! A fixed stub registry for routing tests — production derives tiers from the
    //! live catalog, but classifier/precedence tests just need deterministic models.
    use super::*;

    pub struct StubRegistry;

    #[async_trait]
    impl TierRegistry for StubRegistry {
        async fn model_for(
            &self,
            provider: &str,
            tier: Tier,
            _needs_tools: bool,
        ) -> Option<String> {
            match provider.trim().to_ascii_lowercase().as_str() {
                "anthropic" => Some(
                    match tier {
                        Tier::Tier1 => "claude-opus-4-8",
                        Tier::Tier2 => "claude-sonnet-4-6",
                        Tier::Tier3 => "claude-haiku-4-5",
                    }
                    .to_string(),
                ),
                "openai" => Some(
                    match tier {
                        Tier::Tier1 => "gpt-5.5",
                        Tier::Tier2 => "gpt-5.4",
                        Tier::Tier3 => "gpt-4o-mini",
                    }
                    .to_string(),
                ),
                _ => None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::StubRegistry;
    use super::*;
    use crate::routing::price_gate::{GateMode, StaticAdmission};

    #[test]
    fn tier_levels_are_stable() {
        assert_eq!(Tier::Tier1.as_level(), 1);
        assert_eq!(Tier::Tier2.as_level(), 2);
        assert_eq!(Tier::Tier3.as_level(), 3);
        assert_eq!(Tier::from_level(2), Some(Tier::Tier2));
        assert_eq!(Tier::from_level(4), None);
    }

    #[test]
    fn tiers_rank_by_price_descending() {
        let priced = vec![
            ("deepseek-v4-flash".to_string(), 0.42),
            ("deepseek-v4-pro".to_string(), 2.74),
        ];
        let (t1, t2, t3) = tiers_from_priced_catalog(priced).unwrap();
        assert_eq!(t1, "deepseek-v4-pro");
        assert_eq!(t2, "deepseek-v4-flash");
        assert_eq!(t3, "deepseek-v4-flash");
    }

    #[test]
    fn tiers_collapse_with_a_single_model() {
        let priced = vec![("only-model".to_string(), 1.0)];
        let (t1, t2, t3) = tiers_from_priced_catalog(priced).unwrap();
        assert_eq!(t1, "only-model");
        assert_eq!(t2, "only-model");
        assert_eq!(t3, "only-model");
    }

    #[test]
    fn tier2_is_the_median_with_many_models() {
        let priced = vec![
            ("cheap".to_string(), 0.1),
            ("mid".to_string(), 1.0),
            ("pricey".to_string(), 10.0),
        ];
        let (t1, t2, t3) = tiers_from_priced_catalog(priced).unwrap();
        assert_eq!(t1, "pricey");
        assert_eq!(t2, "mid");
        assert_eq!(t3, "cheap");
    }

    #[test]
    fn non_chat_models_are_excluded() {
        let priced = vec![
            ("text-embedding-3-large".to_string(), 0.13),
            ("gpt-4o-mini".to_string(), 0.75),
            ("gpt-5.5".to_string(), 30.0),
            ("dall-e-3".to_string(), 0.04),
        ];
        let (t1, _, t3) = tiers_from_priced_catalog(priced).unwrap();
        assert_eq!(t1, "gpt-5.5");
        assert_eq!(t3, "gpt-4o-mini");
    }

    #[test]
    fn voice_models_are_detected_by_whole_token() {
        for id in [
            "voxtral-mini-tts-3-0",
            "voxtral-mini-transcribe-3-0",
            "whisper-v3",
            "Whisper-V3",
            "fireworks-asr-large",
            "speech-02-hd",
            "minimax-speech-2.8-turbo",
            "cartesia/sonic",
            "canopylabs/orpheus-3b-0.1-ft",
            "kokoro",
            // Voice-only vendors, whose model names say nothing about voice.
            "deepgram/aura-2",
            "deepgram/flux",
            "deepgram/nova-3-en",
            "deepgram/nova-3-multi",
            "rime-labs/rime-mist-v2",
            "rime-labs/rime-mist-v3-omni",
            "Deepgram/Nova-3-EN",
        ] {
            assert!(is_voice_model(id), "{id} should be a voice model");
        }
    }

    #[test]
    fn chat_and_other_models_are_not_voice_models() {
        for id in [
            "gpt-4o",
            "gpt-4o-audio-preview",
            "voxtral-small-latest",
            "mistral-small-latest",
            "qwen/qwen3-omni-30b-a3b-thinking",
            "text-embedding-3-small",
            "amazon.nova-pro",
            "outstanding-model",
            // Same words as voice models, but not a voice vendor's models.
            "black-forest-labs/FLUX.2-pro",
            "mistralai/mist-chat",
            "someone/deepgram-clone",
        ] {
            assert!(!is_voice_model(id), "{id} should not be a voice model");
        }
    }

    #[test]
    fn a_video_model_never_wins_a_tier() {
        assert!(!is_chat_model("sora-2"));
        assert!(!is_chat_model("Sora-2-Pro"));
        let priced = vec![
            ("sora-2-pro".to_string(), 120.0),
            ("gpt-5.5".to_string(), 30.0),
            ("gpt-4o-mini".to_string(), 0.75),
        ];
        let (t1, _, t3) = tiers_from_priced_catalog(priced).unwrap();
        assert_eq!(t1, "gpt-5.5");
        assert_eq!(t3, "gpt-4o-mini");
    }

    /// A listing that states no model kind leaves the name as the only signal, so image and
    /// video generators are caught by whole name tokens; chat models that share letters with
    /// those words are not.
    #[test]
    fn image_and_video_generators_are_caught_by_name_token() {
        for id in [
            "black-forest-labs/FLUX.1-schnell",
            "stabilityai/stable-diffusion-xl-base-1.0",
            "minimax/video-01",
            "Wan-AI/Wan2.2-T2V-A14B-video",
        ] {
            assert!(!is_chat_model(id), "{id} should not be a chat model");
        }
        for id in [
            "meta-llama/Llama-3.3-70B-Instruct-Turbo",
            "openai/gpt-oss-120b",
            "deepseek-ai/DeepSeek-V3",
            "mistral-small-latest",
        ] {
            assert!(is_chat_model(id), "{id} should be a chat model");
        }
    }

    #[test]
    fn empty_or_all_non_chat_catalog_yields_no_tiers() {
        assert!(tiers_from_priced_catalog(vec![]).is_none());
        assert!(
            tiers_from_priced_catalog(vec![("text-embedding-3-small".to_string(), 0.02)]).is_none()
        );
    }

    fn gate_admitting(models: &[&str], mode: GateMode) -> PriceGate {
        PriceGate::new(Arc::new(StaticAdmission::admitting(models)), mode)
    }

    fn catalog() -> Vec<(String, f64)> {
        vec![
            ("verified-cheap".to_string(), 0.5),
            ("unverified-dear".to_string(), 9.0),
            ("verified-mid".to_string(), 2.0),
        ]
    }

    #[tokio::test]
    async fn a_tier_is_never_a_model_the_gate_would_refuse() {
        let gate = gate_admitting(&["verified-cheap", "verified-mid"], GateMode::Enforce);

        let narrowed = narrow_priced(&gate, "together-demo", catalog()).await;

        let (t1, _, t3) = tiers_from_priced_catalog(narrowed).unwrap();
        assert_eq!(t1, "verified-mid", "the dearest model is not verified");
        assert_eq!(t3, "verified-cheap");
    }

    #[tokio::test]
    async fn a_gate_that_does_not_enforce_leaves_the_catalog_whole() {
        for mode in [GateMode::Warn, GateMode::Off] {
            let gate = gate_admitting(&["verified-cheap"], mode);
            assert_eq!(
                narrow_priced(&gate, "p", catalog()).await,
                catalog(),
                "{mode:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_catalog_with_nothing_verified_yields_no_tiers() {
        let gate = gate_admitting(&[], GateMode::Enforce);
        let narrowed = narrow_priced(&gate, "p", catalog()).await;
        assert!(tiers_from_priced_catalog(narrowed).is_none());
    }

    #[tokio::test]
    async fn stub_registry_serves_fixed_models() {
        let r = StubRegistry;
        assert_eq!(
            r.model_for("anthropic", Tier::Tier1, false)
                .await
                .as_deref(),
            Some("claude-opus-4-8")
        );
        assert_eq!(r.model_for("gemini", Tier::Tier1, false).await, None);
    }
}
