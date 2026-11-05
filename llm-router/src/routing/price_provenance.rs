//! Where a `model_pricing` row's price came from, read back from its `notes`.
//!
//! The sync stamps every row it writes with a `notes` prefix naming its source; an operator's
//! row carries whatever the operator wrote. Two readers need that vocabulary — the sync, which
//! replaces only rows it wrote and re-stamps a price a better source confirms, and the price
//! gate, which trusts only some sources — so one module owns it and neither can drift from
//! the writers.

/// Notes prefixes the sync writes.
pub(super) const PORTKEY_PREFIX: &str = "portkey pricing sync";
pub(super) const OPENROUTER_PREFIX: &str = "openrouter pricing sync";
pub(super) const LISTING_PREFIX: &str = "provider listing sync";
pub(super) const CORRECTION_PREFIX: &str = "reviewed price correction";

/// `seed:` is the prefix every migration-seeded row carries, so correcting a seed rate needs no
/// new literal here. The bare sentences below predate it and still exist in deployed databases.
const SEED_PREFIX: &str = "seed:";
const SEED_NOTES: [&str; 3] = [
    "boot seed (static list)",
    "Claude Opus 5 - rate carried forward from Opus 4, verify",
    "Claude Sonnet 5 - rate carried forward from Sonnet 4, verify",
];

/// The source a stored price came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Provenance {
    Portkey,
    OpenRouter,
    /// The provider's own model list.
    Listing,
    /// A price a person checked against the provider's published page and shipped in the repo.
    Correction,
    /// A baseline row seeded by a migration or at boot.
    Seed,
    /// Anything the platform did not stamp: an operator's hand-entered row, or no note at all.
    Operator,
}

impl Provenance {
    pub(super) fn of(notes: Option<&str>) -> Self {
        let Some(notes) = notes else {
            return Self::Operator;
        };
        if notes.starts_with(PORTKEY_PREFIX) {
            Self::Portkey
        } else if notes.starts_with(OPENROUTER_PREFIX) {
            Self::OpenRouter
        } else if notes.starts_with(LISTING_PREFIX) {
            Self::Listing
        } else if notes.starts_with(CORRECTION_PREFIX) {
            Self::Correction
        } else if notes.starts_with(SEED_PREFIX) || SEED_NOTES.contains(&notes) {
            Self::Seed
        } else {
            Self::Operator
        }
    }

    /// Whether the sync wrote the row and may replace it. An operator's row is a negotiated rate
    /// no public book carries, so it is preserved.
    pub(super) fn is_sync_managed(self) -> bool {
        self != Self::Operator
    }

    /// Whether the price can be rebuilt on any deployment and a source checked it: the provider's
    /// own list, or a shipped correction. Portkey's book lags and has gross errors, a seed is an
    /// offline baseline, and an operator's row exists only in the database it was typed into.
    pub(super) fn is_trusted(self) -> bool {
        matches!(self, Self::Listing | Self::Correction)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_sync_prefix_names_its_source() {
        let cases = [
            (
                "portkey pricing sync: https://x/pricing/y.json",
                Provenance::Portkey,
            ),
            ("openrouter pricing sync", Provenance::OpenRouter),
            (
                "provider listing sync: fetched_at=2026-11-05T00:00:00Z",
                Provenance::Listing,
            ),
            (
                "reviewed price correction: https://x, read 2026-11-05",
                Provenance::Correction,
            ),
        ];
        for (notes, expected) in cases {
            assert_eq!(Provenance::of(Some(notes)), expected, "{notes}");
        }
    }

    #[test]
    fn migration_and_boot_seeds_are_seeds() {
        for notes in [
            "seed: Opus 5 launch rate",
            "boot seed (static list)",
            "Claude Opus 5 - rate carried forward from Opus 4, verify",
            "Claude Sonnet 5 - rate carried forward from Sonnet 4, verify",
        ] {
            assert_eq!(Provenance::of(Some(notes)), Provenance::Seed, "{notes}");
        }
    }

    #[test]
    fn a_note_the_platform_did_not_stamp_is_an_operators() {
        for notes in [
            Some("operator: negotiated rate"),
            Some("Together published prices, 2026-11-05"),
            Some(""),
            None,
        ] {
            assert_eq!(Provenance::of(notes), Provenance::Operator, "{notes:?}");
        }
    }

    #[test]
    fn only_an_operators_row_is_preserved_by_the_sync() {
        assert!(!Provenance::Operator.is_sync_managed());
        for source in [
            Provenance::Portkey,
            Provenance::OpenRouter,
            Provenance::Listing,
            Provenance::Correction,
            Provenance::Seed,
        ] {
            assert!(source.is_sync_managed(), "{source:?}");
        }
    }

    #[test]
    fn only_the_providers_list_and_a_shipped_correction_are_trusted() {
        assert!(Provenance::Listing.is_trusted());
        assert!(Provenance::Correction.is_trusted());
        for source in [
            Provenance::Portkey,
            Provenance::OpenRouter,
            Provenance::Seed,
            Provenance::Operator,
        ] {
            assert!(!source.is_trusted(), "{source:?}");
        }
    }
}
