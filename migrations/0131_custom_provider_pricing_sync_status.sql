-- Health of the pricing sync (Portkey price book -> model_pricing) for a custom
-- provider, beside the catalog sync's last_sync_* columns, so a provider whose
-- price book could not be applied is visible to an admin instead of only in the
-- server logs.
--
-- Two groups, because "what happened last time" and "when did it last work" are
-- different questions:
--   last_pricing_sync_*     the latest attempt, whatever its outcome.
--   last_pricing_success_*  the latest attempt that applied a price book. Written
--                           only on success, so a later failure does not erase them.
--
-- 'ok' covers a sync that changed no prices; a zero count of changed rows is not a
-- failure and is not what 'failed' means. 'failed' means the price book was NOT
-- applied: that provider's calls are costed from whatever model_pricing rows already
-- exist (possibly stale) or, for a model with none, from the pricing crate's
-- unknown-model fallback estimate -- not from a price book this sync verified.
--
-- All nullable with no backfill: NULL means no pricing sync has recorded an outcome
-- for the row yet (including every row that predates this migration).
ALTER TABLE custom_providers
    ADD COLUMN last_pricing_sync_at        TIMESTAMPTZ,
    ADD COLUMN last_pricing_sync_status    TEXT,       -- 'ok' | 'failed'
    ADD COLUMN last_pricing_sync_error     TEXT,       -- NULL when status is 'ok'
    ADD COLUMN last_pricing_success_at     TIMESTAMPTZ,
    -- Models in the applied price book (not rows changed by that sync).
    ADD COLUMN last_pricing_success_models INTEGER;
