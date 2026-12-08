-- The price a provider's own /models list states for a model that is not billed per token:
-- Together's speech-to-text models (USD per audio minute) and text-to-speech models (USD
-- per 1M characters). For display only.
--
-- It lives here, not in model_pricing: that table holds USD per 1M tokens and is read by the
-- tier ranking, the price gate and the cost math, none of which can use a per-minute or
-- per-character rate (and input/output there are NOT NULL, so a row would carry a fake 0).
--
-- NULL means the list states no such price. A re-synced model takes its value from the new
-- listing, so one the provider stops stating goes back to NULL (same as supports_chat).

ALTER TABLE provider_models
    ADD COLUMN unit_price NUMERIC(14, 6) CHECK (unit_price > 0),
    ADD COLUMN price_unit TEXT CHECK (price_unit IN ('audio_minute', '1m_characters')),
    ADD CONSTRAINT provider_models_unit_price_pair
        CHECK ((unit_price IS NULL) = (price_unit IS NULL));

COMMENT ON COLUMN provider_models.unit_price IS
    'Price per price_unit in USD, as the provider''s /models list states it. NULL = none stated.';
COMMENT ON COLUMN provider_models.price_unit IS
    'What unit_price is per: audio_minute (speech-to-text) or 1m_characters (text-to-speech).';
