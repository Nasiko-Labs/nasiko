-- What a provider's own /models listing says each catalog model can do, so the tier
-- router derives a model that can serve the request.
--
-- supports_tools: whether the model can call tools. Novita `features`
--   ("function-calling"), OpenRouter `supported_parameters` ("tools"), Fireworks
--   `supports_tools`, Mistral `capabilities.function_calling`.
-- supports_chat: whether the model serves chat completions at all. Fireworks
--   `supports_chat`, Mistral `capabilities.completion_chat`, Novita `model_type`,
--   Together `type` (an embedding or image model is never a tier candidate).
--
-- NULL means the listing said nothing (OpenAI, Anthropic and most others), and such a
-- model stays a candidate: only a provider's explicit "no" excludes it.
ALTER TABLE provider_models
    ADD COLUMN supports_tools BOOLEAN,
    ADD COLUMN supports_chat BOOLEAN;
