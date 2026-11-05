//! Prices a person checked against the provider's own published page, for the models no
//! automatic source prices correctly.
//!
//! The sync's automatic sources are the provider's model list and Portkey's book, and neither
//! is right for every model: Fireworks' list carries no prices, Mistral's carries none for its
//! newest models, and Together's lags its own price cuts. A correction is the reviewed answer
//! for one model. It lives in the repo, so every deployment's sync rebuilds it and no database
//! depends on a hand-entered row, which would exist in one deployment only and never update.
//!
//! Each page states where its numbers were read and when, beside the numbers. When a provider's
//! list catches up with a correction the sync logs the difference, which is also how a
//! correction gone stale is noticed. Pure data: applying it is [`super::pricing_sync`]'s job.

use std::collections::HashMap;

use super::price_provenance::CORRECTION_PREFIX;
use super::pricing_sync::{ModelPrices, round4};

/// The prices read off one provider page on one day.
struct ReviewedPage {
    /// The provider's Portkey slug, as `pricing_sync` resolves it.
    slug: &'static str,
    url: &'static str,
    /// `YYYY-MM-DD`.
    read_on: &'static str,
    /// `(model, [input, output, cache read])`, USD per 1M tokens. The model is named as the
    /// pricing engine looks it up under the provider's label.
    models: &'static [(&'static str, [f64; 3])],
}

const REVIEWED_PAGES: &[ReviewedPage] = &[
    ReviewedPage {
        slug: "together-ai",
        url: "https://www.together.ai/pricing",
        read_on: "2026-11-05",
        models: &[
            ("Qwen/Qwen3.5-397B-A17B", [0.60, 3.60, 0.35]),
            ("Qwen/Qwen3.7-Max", [1.50, 4.50, 0.30]),
        ],
    },
    // Together's list and pricing page still show this model's launch price ($0.15 / $0.47); its
    // changelog entry of 2026-09-22 records the cut, billed from that date. It lists no cached
    // tier, and Together bills a model without one at the input rate
    // (https://docs.together.ai/docs/inference/chat/prompt-caching).
    ReviewedPage {
        slug: "together-ai",
        url: "https://docs.together.ai/docs/changelog",
        read_on: "2026-11-05",
        models: &[("Qwen/Qwen3.8-Flash", [0.09, 0.282, 0.09])],
    },
    // Mistral Large 4 is billed as `mistral-large-4-0-a`, which neither Portkey's book nor
    // OpenRouter's catalog has. Cached input is a tenth of input, as for every Mistral model.
    // The embedding models are not read from Mistral's list (they bill per input token only).
    ReviewedPage {
        slug: "mistral-ai",
        url: "https://docs.mistral.ai/inference/pricing",
        read_on: "2026-11-05",
        models: &[
            ("mistral-large-4", [0.70, 2.10, 0.07]),
            ("mistral-large-4-0", [0.70, 2.10, 0.07]),
            ("mistral-large-4-0-a", [0.70, 2.10, 0.07]),
            ("mistral-embed", [0.10, 0.0, 0.01]),
            ("mistral-embed-2312", [0.10, 0.0, 0.01]),
            ("codestral-embed", [0.15, 0.0, 0.015]),
            ("codestral-embed-2505", [0.15, 0.0, 0.015]),
        ],
    },
    // Fireworks' list carries no prices, and its page prices by name only the models below
    // (Standard rates); every other model is "priced by size".
    ReviewedPage {
        slug: "fireworks-ai",
        url: "https://fireworks.ai/pricing",
        read_on: "2026-11-05",
        models: &[
            ("ember-1", [3.00, 15.00, 0.30]),
            ("kimi-k3", [3.00, 15.00, 0.30]),
            ("qwen3p8-max", [2.00, 6.00, 0.25]),
            ("glm-5p3", [1.40, 4.40, 0.26]),
            ("muse-spark-open", [1.25, 4.25, 0.15]),
            ("nemotron-3-ultra-nvfp4", [0.60, 2.40, 0.12]),
            ("deepseek-v4p1-flash", [0.30, 1.20, 0.006]),
            ("deepseek-v4p1-flash-1017", [0.30, 1.20, 0.006]),
            ("minimax-m3", [0.30, 1.20, 0.06]),
            ("glm-5p3-flash", [0.15, 0.50, 0.03]),
            ("gpt-oss-120b", [0.15, 0.60, 0.015]),
            ("nemotron-lightning-3p5-30b-a3b", [0.05, 0.20, 0.01]),
        ],
    },
];

/// One page's corrections, with the `notes` their rows are stamped with.
pub(super) struct CorrectionBook {
    pub(super) notes: String,
    pub(super) prices: HashMap<String, ModelPrices>,
}

/// The corrections for the provider with this Portkey slug, one book per page read. Empty for a
/// provider with none.
pub(super) fn books_for(slug: &str) -> Vec<CorrectionBook> {
    REVIEWED_PAGES
        .iter()
        .filter(|page| page.slug == slug)
        .map(ReviewedPage::book)
        .collect()
}

impl ReviewedPage {
    fn book(&self) -> CorrectionBook {
        CorrectionBook {
            notes: format!("{CORRECTION_PREFIX}: {}, read {}", self.url, self.read_on),
            prices: self
                .models
                .iter()
                .map(|(model, rates)| (model.to_string(), prices_of(*rates)))
                .collect(),
        }
    }
}

fn prices_of([input, output, cache_read]: [f64; 3]) -> ModelPrices {
    ModelPrices {
        input_per_1m: round4(input),
        output_per_1m: round4(output),
        cache_creation_per_1m: None,
        cache_creation_1h_per_1m: None,
        cache_read_per_1m: Some(round4(cache_read)),
    }
}

/// Every slug that has a correction, for the gate's cross-check.
#[cfg(test)]
pub(super) fn corrected_slugs() -> std::collections::BTreeSet<&'static str> {
    REVIEWED_PAGES.iter().map(|page| page.slug).collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn all_entries() -> impl Iterator<Item = (&'static ReviewedPage, &'static str, [f64; 3])> {
        REVIEWED_PAGES.iter().flat_map(|page| {
            page.models
                .iter()
                .map(move |(model, rates)| (page, *model, *rates))
        })
    }

    #[test]
    fn every_correction_is_a_price_the_engine_can_use() {
        for (page, model, [input, output, cache_read]) in all_entries() {
            let name = format!("{}/{model}", page.slug);
            assert!(input > 0.0, "{name}: no input price");
            assert!(output >= 0.0, "{name}: negative output price");
            assert!(
                cache_read <= input,
                "{name}: a cached token costs more than a fresh one"
            );
            assert!(
                [input, output, cache_read]
                    .iter()
                    .all(|rate| rate.is_finite()),
                "{name}"
            );
        }
    }

    #[test]
    fn every_page_names_a_source_and_the_day_it_was_read() {
        for page in REVIEWED_PAGES {
            assert!(page.url.starts_with("https://"), "{}", page.url);
            assert!(
                chrono::NaiveDate::parse_from_str(page.read_on, "%Y-%m-%d").is_ok(),
                "{}: {}",
                page.url,
                page.read_on
            );
        }
    }

    #[test]
    fn no_model_is_corrected_twice_for_one_provider() {
        let mut seen = HashSet::new();
        for (page, model, _) in all_entries() {
            assert!(seen.insert((page.slug, model)), "{}/{model}", page.slug);
        }
    }

    #[test]
    fn a_provider_gets_one_book_per_page_stamped_with_its_source() {
        let books = books_for("together-ai");
        assert_eq!(books.len(), 2);
        let changelog = books
            .iter()
            .find(|book| book.prices.contains_key("Qwen/Qwen3.8-Flash"))
            .expect("the changelog's book");
        assert_eq!(
            changelog.notes,
            "reviewed price correction: https://docs.together.ai/docs/changelog, read 2026-11-05"
        );
        assert_eq!(
            changelog.prices["Qwen/Qwen3.8-Flash"],
            ModelPrices {
                input_per_1m: 0.09,
                output_per_1m: 0.282,
                cache_creation_per_1m: None,
                cache_creation_1h_per_1m: None,
                cache_read_per_1m: Some(0.09),
            }
        );
    }

    #[test]
    fn an_embedding_model_is_priced_by_its_input_alone() {
        let books = books_for("mistral-ai");
        let embed = &books[0].prices["mistral-embed"];
        assert_eq!((embed.input_per_1m, embed.output_per_1m), (0.10, 0.0));
        assert_eq!(embed.cache_read_per_1m, Some(0.01));
    }

    #[test]
    fn a_provider_without_corrections_has_no_books() {
        assert!(books_for("novita-ai").is_empty());
        assert!(books_for("openai").is_empty());
    }
}
