-- How hard a reasoning model thinks, per LLM config: the router sends it in each provider's own
-- form (OpenAI-compatible `reasoning_effort`, Anthropic `output_config.effort`). NULL leaves the
-- model's default. Lets an eval compare one model at several efforts as separate run models.
--
-- cold: compatible (llm_configs is never tiered)

ALTER TABLE llm_configs
    ADD COLUMN reasoning_effort TEXT
        CHECK (reasoning_effort IN ('low', 'medium', 'high', 'xhigh', 'max'));
