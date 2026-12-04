//! Prices read from a provider's own `GET /models` list.
//!
//! Portkey's price book lags the providers: some of their current models have no row, some
//! rows are wrong, and cached prices are often missing. Reading the list the provider itself
//! serves lets a newly registered custom provider price itself:
//!
//! - **Together** and **Novita** list per-token prices, and a cached-input price on the
//!   models that have one.
//! - **Mistral** lists no prices but names the model each alias bills as
//!   (`mistral-small-latest` → `mistral-small-2603`). An alias is priced as the model it
//!   bills as, from Portkey's book or else OpenRouter's catalog, because Portkey's row for an
//!   alias goes stale when Mistral repoints it.
//!
//! Everything here is pure. Fetching a list, and combining it with Portkey's book, is
//! [`super::pricing_sync`]'s job.

use std::collections::HashMap;

use serde_json::Value;

use super::catalog::model_entries;
use super::pricing_sync::{ModelPrices, round4};

/// OpenRouter lists a Mistral-hosted model as `mistralai/<the name Mistral bills it as>`.
const OPENROUTER_MISTRAL_PREFIX: &str = "mistralai/";

/// Which provider's list this is, by the Portkey slug its host resolves to. Each answers in
/// its own shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ListingKind {
    Together,
    Novita,
    Mistral,
}

impl ListingKind {
    pub(super) fn for_slug(slug: &str) -> Option<Self> {
        match slug {
            "together-ai" => Some(Self::Together),
            "novita-ai" => Some(Self::Novita),
            "mistral-ai" => Some(Self::Mistral),
            _ => None,
        }
    }

    /// Mistral's list holds no prices, so an alias whose billed model Portkey's book lacks is
    /// priced from OpenRouter's catalog.
    pub(super) fn needs_openrouter(self) -> bool {
        self == Self::Mistral
    }

    /// The prices this provider's list `body` yields, by model id.
    pub(super) fn prices(
        self,
        body: &Value,
        portkey: &HashMap<String, ModelPrices>,
        openrouter: &HashMap<String, ModelPrices>,
    ) -> HashMap<String, ModelPrices> {
        match self {
            Self::Together => together_prices(body),
            Self::Novita => novita_prices(body),
            Self::Mistral => mistral_alias_prices(body, portkey, openrouter),
        }
    }
}

fn string<'a>(entry: &'a Value, key: &str) -> Option<&'a str> {
    entry.get(key)?.as_str()
}

/// What a price is per, for a model not billed per token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PriceUnit {
    /// USD per minute of audio (speech-to-text).
    AudioMinute,
    /// USD per 1M input characters (text-to-speech).
    MillionCharacters,
}

impl PriceUnit {
    /// The value stored in `provider_models.price_unit` and returned by the catalog API.
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::AudioMinute => "audio_minute",
            Self::MillionCharacters => "1m_characters",
        }
    }
}

/// A price a list states for a model not billed per token. Display only: it is stored on
/// the catalog row, never in `model_pricing`, so the price gate, tier ranking and cost math
/// never see it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct UnitPrice {
    pub amount: f64,
    pub unit: PriceUnit,
}

impl UnitPrice {
    /// `None` unless `amount` is a positive, finite, plausible rate. Rounded to 6 places, the
    /// precision `provider_models.unit_price` stores (a per-minute rate is a fraction of a cent).
    fn new(amount: f64, unit: PriceUnit) -> Option<Self> {
        if !amount.is_finite() || amount >= 1_000_000.0 {
            return None;
        }
        // Round first: a rate too small for six places must not be stored as a zero price.
        let amount = (amount * 1_000_000.0).round() / 1_000_000.0;
        (amount > 0.0).then_some(Self { amount, unit })
    }
}

impl ListingKind {
    /// The per-unit prices this provider's list states, by model id. Only Together states any
    /// today; the other lists price per token or not at all.
    pub(super) fn unit_prices(self, body: &Value) -> HashMap<String, UnitPrice> {
        match self {
            Self::Together => together_unit_prices(body),
            Self::Novita | Self::Mistral => HashMap::new(),
        }
    }
}

/// Together prices its audio models outside the token rates, and states them two ways:
/// - `type: "transcribe"` (speech-to-text) carries `pricing.transcribe.price_per_minute`. Its
///   `pricing.input` / `output` are leftovers (Whisper lists 0.27 / 0.85) and are not read.
/// - `type: "audio"` (text-to-speech) carries the rate in `pricing.input`, USD per 1M characters
///   (Kokoro 4, Cartesia Sonic 65, Qwen3-TTS 20, matching Together's serverless model table).
///   A zero is "not stated" (MiniMax, Rime Mist, Deepgram Aura list 0), never a free model.
fn together_unit_prices(body: &Value) -> HashMap<String, UnitPrice> {
    model_entries(body)
        .iter()
        .filter_map(|m| {
            let pricing = m.get("pricing")?;
            let price = match string(m, "type")? {
                "transcribe" => UnitPrice::new(
                    pricing
                        .get("transcribe")?
                        .get("price_per_minute")?
                        .as_f64()?,
                    PriceUnit::AudioMinute,
                ),
                "audio" => UnitPrice::new(
                    pricing.get("input")?.as_f64()?,
                    PriceUnit::MillionCharacters,
                ),
                _ => None,
            }?;
            Some((string(m, "id")?.to_string(), price))
        })
        .collect()
}

/// One model's rates as its provider's list states them, USD per 1M tokens.
struct Listed {
    input: f64,
    output: f64,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
    cache_write_1h: Option<f64>,
}

impl Listed {
    /// `None` when the list states no per-token price. A model priced at zero both ways has
    /// none (a legacy or dedicated-only entry), so Portkey's book and the engine's fallback
    /// decide. An out-of-range cache rate is dropped alone: it never costs the model its
    /// input and output prices.
    fn into_prices(self) -> Option<ModelPrices> {
        let usable = |rate: f64| (0.0..1_000_000.0).contains(&rate);
        let optional = |rate: Option<f64>| rate.filter(|r| usable(*r)).map(round4);
        if !usable(self.input) || !usable(self.output) || (self.input == 0.0 && self.output == 0.0)
        {
            return None;
        }
        Some(ModelPrices {
            input_per_1m: round4(self.input),
            output_per_1m: round4(self.output),
            cache_read_per_1m: optional(self.cache_read),
            cache_creation_per_1m: optional(self.cache_write),
            cache_creation_1h_per_1m: optional(self.cache_write_1h),
        })
    }
}

/// Together's list answers `pricing.input` / `pricing.output` in USD per 1M tokens, plus
/// `pricing.cached_input` on the models that have a cached tier. Only token-billed model
/// types are read — chat and embedding models: its image, video and audio entries price per
/// unit.
fn together_prices(body: &Value) -> HashMap<String, ModelPrices> {
    model_entries(body)
        .iter()
        .filter(|m| {
            matches!(
                string(m, "type"),
                Some("chat" | "language" | "code" | "embedding")
            )
        })
        .filter_map(|m| {
            let pricing = m.get("pricing")?;
            let listed = Listed {
                input: pricing.get("input")?.as_f64()?,
                output: pricing.get("output")?.as_f64()?,
                cache_read: pricing.get("cached_input").and_then(Value::as_f64),
                cache_write: None,
                cache_write_1h: None,
            };
            Some((string(m, "id")?.to_string(), listed.into_prices()?))
        })
        .collect()
}

/// Novita's list answers `pricing.prompt` / `pricing.completion` and, where there is one,
/// `pricing.input_cache_read` / `input_cache_write` / `input_cache_write_1h`, each with its
/// USD-per-1M price as a decimal string. A tiered-billing model is left out: one rate does
/// not describe it.
fn novita_prices(body: &Value) -> HashMap<String, ModelPrices> {
    model_entries(body)
        .iter()
        .filter(|m| string(m, "model_type") == Some("chat"))
        .filter(|m| m.get("is_tiered_billing").and_then(Value::as_bool) != Some(true))
        .filter_map(|m| {
            let pricing = m.get("pricing")?;
            let rate = |key: &str| {
                pricing
                    .get(key)?
                    .get("price_per_m_decimal")?
                    .as_str()?
                    .parse::<f64>()
                    .ok()
            };
            let listed = Listed {
                input: rate("prompt")?,
                output: rate("completion")?,
                cache_read: rate("input_cache_read"),
                cache_write: rate("input_cache_write"),
                cache_write_1h: rate("input_cache_write_1h"),
            };
            Some((string(m, "id")?.to_string(), listed.into_prices()?))
        })
        .collect()
}

/// Each chat model in Mistral's list priced as the model it bills as
/// (`billing_model_name`): from Portkey's book if it has that model, else OpenRouter's
/// catalog. The model's own id is included, so a current model the book lacks is priced too.
/// An alias with no price anywhere is left out and keeps whatever Portkey has for it.
///
/// Non-chat entries (embeddings, OCR, audio) are not read: their prices are per unit.
fn mistral_alias_prices(
    body: &Value,
    portkey: &HashMap<String, ModelPrices>,
    openrouter: &HashMap<String, ModelPrices>,
) -> HashMap<String, ModelPrices> {
    model_entries(body)
        .iter()
        .filter(|m| {
            m.pointer("/capabilities/completion_chat")
                .and_then(Value::as_bool)
                == Some(true)
        })
        .filter_map(|m| {
            let billed_as = string(m, "billing_model_name")?;
            let prices = portkey
                .get(billed_as)
                .or_else(|| openrouter.get(&format!("{OPENROUTER_MISTRAL_PREFIX}{billed_as}")))?;
            Some((string(m, "id")?.to_string(), *prices))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn prices(input: f64, output: f64, cache_read: Option<f64>) -> ModelPrices {
        ModelPrices {
            input_per_1m: input,
            output_per_1m: output,
            cache_creation_per_1m: None,
            cache_creation_1h_per_1m: None,
            cache_read_per_1m: cache_read,
        }
    }

    fn book(entries: &[(&str, ModelPrices)]) -> HashMap<String, ModelPrices> {
        entries.iter().map(|(m, p)| (m.to_string(), *p)).collect()
    }

    // ── Together ────────────────────────────────────────────────────────────

    /// Together answers with a bare array; these entries are trimmed from the live list.
    fn together_list() -> Value {
        json!([
            {"id": "deepseek-ai/DeepSeek-V4-Pro-0813", "type": "chat",
             "pricing": {"input": 1.32, "output": 3.96, "cached_input": 0.12999999999999998, "hourly": 0}},
            {"id": "openai/gpt-oss-120b", "type": "chat",
             "pricing": {"input": 0.15, "output": 0.6, "hourly": 0}},
            {"id": "moonshotai/Kimi-K3", "type": "chat",
             "pricing": {"input": 3, "output": 15, "cached_input": 0.3}},
            {"id": "meta-llama/Llama-2-7b-chat-hf", "type": "chat",
             "pricing": {"input": 0, "output": 0, "hourly": 0}},
            {"id": "together/Tev1-4B-experimental", "type": "chat",
             "pricing": {"input": 0.042, "output": 0.0}},
            {"id": "black-forest-labs/FLUX.1-kontext-pro", "type": "image",
             "pricing": {"input": 0, "output": 0, "image": 0.04}},
            {"id": "BAAI/bge-base-en-v1.5", "type": "embedding",
             "pricing": {"input": 0.008, "output": 0.008}}
        ])
    }

    #[test]
    fn together_reads_input_output_and_the_cached_input_price() {
        let listed = together_prices(&together_list());
        // The list carries float noise (0.12999999999999998); a price is stored to 4dp.
        assert_eq!(
            listed["deepseek-ai/DeepSeek-V4-Pro-0813"],
            prices(1.32, 3.96, Some(0.13))
        );
        // Integer JSON numbers are prices too.
        assert_eq!(listed["moonshotai/Kimi-K3"], prices(3.0, 15.0, Some(0.3)));
    }

    #[test]
    fn together_states_no_cached_price_for_a_model_without_a_cached_tier() {
        assert_eq!(
            together_prices(&together_list())["openai/gpt-oss-120b"],
            prices(0.15, 0.6, None)
        );
    }

    #[test]
    fn together_skips_entries_that_have_no_per_token_price() {
        let listed = together_prices(&together_list());
        assert!(
            !listed.contains_key("meta-llama/Llama-2-7b-chat-hf"),
            "priced zero both ways"
        );
        assert!(
            !listed.contains_key("black-forest-labs/FLUX.1-kontext-pro"),
            "billed per image"
        );
        // A model with a free output is still priced.
        assert_eq!(
            listed["together/Tev1-4B-experimental"],
            prices(0.042, 0.0, None)
        );
        assert_eq!(listed.len(), 5);
    }

    #[test]
    fn together_prices_an_embedding_model_as_the_list_states_it() {
        assert_eq!(
            together_prices(&together_list())["BAAI/bge-base-en-v1.5"],
            prices(0.008, 0.008, None)
        );
    }

    /// Audio entries as Together's live list states them (trimmed). Kept apart from
    /// `together_list()`, whose per-token tests count its entries.
    fn together_audio_list() -> Value {
        let zeros = |input: f64, transcribe: Value| {
            json!({"hourly": 0, "input": input, "output": 0, "base": 0, "finetune": 0,
                   "image_pixel": 0, "transcribe": transcribe, "image": 0, "video": 0})
        };
        let per_minute = || json!({"price_per_minute": 0.0015});
        json!([
            {"id": "hexgrad/Kokoro-82M", "type": "audio", "pricing": zeros(4.0, json!(0))},
            {"id": "cartesia/sonic-3", "type": "audio", "pricing": zeros(65.0, json!(0))},
            {"id": "Qwen/Qwen3-TTS-12Hz-1.7B", "type": "audio", "pricing": zeros(20.0, json!(0))},
            // Lists no rate: MiniMax, Rime Mist and Deepgram Aura all state 0.
            {"id": "deepgram/aura-2", "type": "audio", "pricing": zeros(0.0, json!(0))},
            // Speech-to-text: the per-minute rate is the price; `input` / `output` are leftovers.
            {"id": "openai/whisper-large-v3", "type": "transcribe",
             "pricing": {"input": 0.27, "output": 0.85, "transcribe": per_minute()}},
            {"id": "deepgram/nova-3-en", "type": "transcribe",
             "pricing": zeros(0.0, per_minute())},
            // A transcribe entry that states no per-minute rate has no price.
            {"id": "acme/asr-unpriced", "type": "transcribe", "pricing": zeros(0.0, json!(0))},
            // Chat and image entries are not read here, whatever else they list.
            {"id": "moonshotai/Kimi-K3", "type": "chat", "pricing": {"input": 3, "output": 15}},
            {"id": "black-forest-labs/FLUX.1-kontext-pro", "type": "image",
             "pricing": {"input": 0, "output": 0, "image": 0.04}}
        ])
    }

    fn unit(amount: f64, unit: PriceUnit) -> UnitPrice {
        UnitPrice { amount, unit }
    }

    #[test]
    fn together_text_to_speech_is_priced_per_million_characters_from_input() {
        let listed = together_unit_prices(&together_audio_list());
        assert_eq!(
            listed["hexgrad/Kokoro-82M"],
            unit(4.0, PriceUnit::MillionCharacters)
        );
        assert_eq!(
            listed["cartesia/sonic-3"],
            unit(65.0, PriceUnit::MillionCharacters)
        );
        assert_eq!(
            listed["Qwen/Qwen3-TTS-12Hz-1.7B"],
            unit(20.0, PriceUnit::MillionCharacters)
        );
    }

    #[test]
    fn together_speech_to_text_is_priced_per_minute_and_ignores_leftover_token_rates() {
        let listed = together_unit_prices(&together_audio_list());
        assert_eq!(
            listed["openai/whisper-large-v3"],
            unit(0.0015, PriceUnit::AudioMinute),
            "not the 0.27 / 0.85 token leftovers"
        );
        assert_eq!(
            listed["deepgram/nova-3-en"],
            unit(0.0015, PriceUnit::AudioMinute)
        );
    }

    #[test]
    fn together_audio_entries_that_state_no_rate_get_no_unit_price() {
        let listed = together_unit_prices(&together_audio_list());
        assert!(!listed.contains_key("deepgram/aura-2"), "states 0");
        assert!(
            !listed.contains_key("acme/asr-unpriced"),
            "no per-minute rate"
        );
    }

    #[test]
    fn together_unit_prices_leave_chat_and_image_entries_alone() {
        let listed = together_unit_prices(&together_audio_list());
        assert!(!listed.contains_key("moonshotai/Kimi-K3"));
        assert!(!listed.contains_key("black-forest-labs/FLUX.1-kontext-pro"));
        assert_eq!(listed.len(), 5);
    }

    #[test]
    fn unit_prices_reject_rates_that_are_not_plausible() {
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, 1_000_000.0] {
            assert_eq!(UnitPrice::new(bad, PriceUnit::AudioMinute), None, "{bad}");
        }
        // A per-minute rate is a fraction of a cent: it keeps six places.
        assert_eq!(
            UnitPrice::new(0.0015, PriceUnit::AudioMinute),
            Some(unit(0.0015, PriceUnit::AudioMinute))
        );
        assert_eq!(
            UnitPrice::new(0.000_000_4, PriceUnit::AudioMinute),
            None,
            "rounds to zero at six places, which is no price"
        );
    }

    #[test]
    fn only_together_states_unit_prices() {
        let body = together_audio_list();
        assert!(!ListingKind::Together.unit_prices(&body).is_empty());
        assert!(ListingKind::Novita.unit_prices(&body).is_empty());
        assert!(ListingKind::Mistral.unit_prices(&body).is_empty());
    }

    #[test]
    fn together_skips_an_entry_whose_price_is_malformed() {
        let body = json!([
            {"id": "a", "type": "chat", "pricing": {"input": "1.0", "output": 2.0}},
            {"id": "b", "type": "chat", "pricing": {"input": -1.0, "output": 2.0}},
            {"id": "c", "type": "chat", "pricing": {"output": 2.0}},
            {"id": "d", "type": "chat"}
        ]);
        assert!(together_prices(&body).is_empty());
    }

    #[test]
    fn an_out_of_range_cached_price_is_dropped_without_dropping_the_model() {
        let body = json!([
            {"id": "a", "type": "chat", "pricing": {"input": 1.0, "output": 2.0, "cached_input": -0.5}}
        ]);
        assert_eq!(together_prices(&body)["a"], prices(1.0, 2.0, None));
    }

    // ── Novita ──────────────────────────────────────────────────────────────

    fn novita_entry(id: &str, prompt: &str, completion: &str, extra: Value) -> Value {
        let mut pricing = json!({
            "prompt": {"price_per_m_decimal": prompt},
            "completion": {"price_per_m_decimal": completion}
        });
        pricing
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!({"id": id, "model_type": "chat", "is_tiered_billing": false, "pricing": pricing})
    }

    #[test]
    fn novita_reads_decimal_prices_and_the_cache_read_price() {
        let body = json!({"data": [
            novita_entry("openai/gpt-oss-120b", "0.05", "0.25", json!({})),
            novita_entry(
                "tencent/hy3", "0.14", "0.58",
                json!({"input_cache_read": {"price_per_m_decimal": "0.035"}})
            )
        ]});
        let listed = novita_prices(&body);
        assert_eq!(listed["openai/gpt-oss-120b"], prices(0.05, 0.25, None));
        assert_eq!(listed["tencent/hy3"], prices(0.14, 0.58, Some(0.035)));
    }

    #[test]
    fn novita_reads_both_cache_write_prices() {
        let body = json!({"data": [novita_entry(
            "some/claude", "3", "15",
            json!({
                "input_cache_read": {"price_per_m_decimal": "0.3"},
                "input_cache_write": {"price_per_m_decimal": "3.75"},
                "input_cache_write_1h": {"price_per_m_decimal": "6"}
            })
        )]});
        let listed = novita_prices(&body)["some/claude"];
        assert_eq!(listed.cache_read_per_1m, Some(0.3));
        assert_eq!(listed.cache_creation_per_1m, Some(3.75));
        assert_eq!(listed.cache_creation_1h_per_1m, Some(6.0));
    }

    #[test]
    fn novita_skips_tiered_models_unpriced_entries_and_other_types() {
        let mut tiered = novita_entry("minimax/minimax-m3", "0.3", "1.2", json!({}));
        tiered["is_tiered_billing"] = json!(true);
        let mut embedder = novita_entry("some/embedder", "0.01", "0", json!({}));
        embedder["model_type"] = json!("embedding");
        let body = json!({"data": [
            tiered,
            embedder,
            // No `pricing` block, only the integer fields a zero-priced gateway carries.
            {"id": "bunny", "model_type": "chat", "is_tiered_billing": false,
             "input_token_price_per_m": 0, "output_token_price_per_m": 0},
            novita_entry("zero/free", "0", "0", json!({})),
            novita_entry("kept/model", "0.1", "0.2", json!({}))
        ]});
        let listed = novita_prices(&body);
        assert_eq!(listed.keys().collect::<Vec<_>>(), vec!["kept/model"]);
    }

    // ── Mistral ─────────────────────────────────────────────────────────────

    fn mistral_entry(id: &str, billed_as: Option<&str>, chat: bool) -> Value {
        let mut entry = json!({"id": id, "capabilities": {"completion_chat": chat}});
        if let Some(billed_as) = billed_as {
            entry["billing_model_name"] = json!(billed_as);
        }
        entry
    }

    fn mistral_list() -> Value {
        json!({"data": [
            mistral_entry("mistral-small-latest", Some("mistral-small-2603"), true),
            mistral_entry("mistral-small-2603", Some("mistral-small-2603"), true),
            mistral_entry("ministral-8b-latest", Some("ministral-8b-2512"), true),
            mistral_entry("mistral-ocr-latest", Some("mistral-ocr-4"), false),
            mistral_entry("no-billing-name", None, true)
        ]})
    }

    #[test]
    fn an_alias_is_priced_as_the_model_it_bills_as_from_portkeys_book() {
        let portkey = book(&[("ministral-8b-2512", prices(0.15, 0.15, None))]);
        let listed = mistral_alias_prices(&mistral_list(), &portkey, &HashMap::new());
        assert_eq!(listed["ministral-8b-latest"], prices(0.15, 0.15, None));
    }

    #[test]
    fn a_billed_model_missing_from_portkey_is_priced_from_openrouter() {
        let openrouter = book(&[(
            "mistralai/mistral-small-2603",
            prices(0.15, 0.6, Some(0.015)),
        )]);
        let listed = mistral_alias_prices(&mistral_list(), &HashMap::new(), &openrouter);
        // The alias, and the billed model's own id, which the book lacks.
        assert_eq!(
            listed["mistral-small-latest"],
            prices(0.15, 0.6, Some(0.015))
        );
        assert_eq!(listed["mistral-small-2603"], prices(0.15, 0.6, Some(0.015)));
    }

    #[test]
    fn portkeys_price_for_the_billed_model_wins_over_openrouters() {
        let portkey = book(&[("mistral-small-2603", prices(0.2, 0.7, None))]);
        let openrouter = book(&[("mistralai/mistral-small-2603", prices(0.15, 0.6, None))]);
        let listed = mistral_alias_prices(&mistral_list(), &portkey, &openrouter);
        assert_eq!(listed["mistral-small-latest"], prices(0.2, 0.7, None));
    }

    #[test]
    fn an_alias_with_no_price_anywhere_is_left_out() {
        let listed = mistral_alias_prices(&mistral_list(), &HashMap::new(), &HashMap::new());
        assert!(listed.is_empty());
    }

    #[test]
    fn only_chat_models_with_a_billing_name_are_aliased() {
        let portkey = book(&[
            ("mistral-ocr-4", prices(4000.0, 0.0, None)),
            ("mistral-small-2603", prices(0.15, 0.6, None)),
        ]);
        let listed = mistral_alias_prices(&mistral_list(), &portkey, &HashMap::new());
        assert!(
            !listed.contains_key("mistral-ocr-latest"),
            "OCR bills per page"
        );
        assert!(!listed.contains_key("no-billing-name"));
        assert!(listed.contains_key("mistral-small-latest"));
    }

    // ── Kinds ───────────────────────────────────────────────────────────────

    #[test]
    fn a_list_is_read_by_the_slug_its_provider_resolves_to() {
        assert_eq!(
            ListingKind::for_slug("together-ai"),
            Some(ListingKind::Together)
        );
        assert_eq!(
            ListingKind::for_slug("novita-ai"),
            Some(ListingKind::Novita)
        );
        assert_eq!(
            ListingKind::for_slug("mistral-ai"),
            Some(ListingKind::Mistral)
        );
        assert_eq!(
            ListingKind::for_slug("fireworks-ai"),
            None,
            "its list carries no prices"
        );
        assert_eq!(ListingKind::for_slug("openai"), None);
    }

    #[test]
    fn only_mistrals_list_needs_openrouters_catalog() {
        assert!(ListingKind::Mistral.needs_openrouter());
        assert!(!ListingKind::Together.needs_openrouter());
        assert!(!ListingKind::Novita.needs_openrouter());
    }
}
