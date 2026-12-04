//! Refuses a model a provider's own catalog says is not a chat model.
//!
//! A provider such as Together lists chat, image, video and voice models in one `/models`
//! answer. The catalog sync records what the listing says per model (`provider_models.supports_chat`,
//! `nasiko_llm_router::routing::catalog`), and tier routing already skips a model it says serves no
//! chat. A model *named by hand* (a config's model or tier models, an operator tier override, a
//! provider's `default_model`) reaches the router without that check, so a video model typed
//! into one of those fields would be sent every chat request. [`refusals`] is the write-time
//! check those routes share.
//!
//! Only an explicit "no" refuses. A model the listing said nothing about, or one the catalog never
//! listed (a manual-entry provider), passes: OpenAI-compatible endpoints rarely state a kind.

use sqlx::PgPool;

/// One refusal per model in `models` that `provider`'s catalog lists as `supports_chat = false`,
/// worded for the caller. A failed read refuses nothing (logged): a database hiccup must not block
/// a save, and the tier query's own filter still applies at routing time.
pub(crate) async fn refusals(db: &PgPool, provider: &str, models: &[&str]) -> Vec<String> {
    let wanted: Vec<&str> = models
        .iter()
        .map(|m| m.trim())
        .filter(|m| !m.is_empty())
        .collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    let not_chat: Vec<String> = sqlx::query_scalar(
        "SELECT model FROM provider_models \
         WHERE provider = $1 AND model = ANY($2) AND supports_chat = false \
         ORDER BY model",
    )
    .bind(provider)
    .bind(&wanted)
    .fetch_all(db)
    .await
    .unwrap_or_else(|e| {
        tracing::warn!(%provider, error = %e, "chat-model check could not read provider_models");
        Vec::new()
    });
    not_chat.iter().map(|m| refusal(provider, m)).collect()
}

fn refusal(provider: &str, model: &str) -> String {
    format!(
        "model '{model}' can't be used: '{provider}' lists it as a model that does not serve \
         chat (embedding, image, video or audio)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_refusal_names_the_model_and_the_provider() {
        let msg = refusal("together", "black-forest-labs/FLUX.1-schnell");
        assert!(msg.contains("'black-forest-labs/FLUX.1-schnell'"));
        assert!(msg.contains("'together'"));
    }
}
