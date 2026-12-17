//! Embeddings with a user's own OpenAI key, behind the [`LlmBackend`] seam.
//!
//! A user who saved a key from the UI embeds with it directly, not through the router. Serving
//! those calls through the same trait lets the platform backend wrap them in its embedding
//! fallback ([`LlmBackend::wrap_embeddings`]), so they follow the same rules as platform calls.

use std::hash::{Hash, Hasher};

use async_trait::async_trait;
use reqwest::Client;

use crate::llm_backend::{
    EmbedFailure, LlmBackend, LlmCallContext, LlmError, provider_model_identity,
};
use crate::providers::is_official_openai;

/// The OpenAI embeddings API with a user's key. Embeddings only: the router serves chat.
pub struct DirectOpenAiBackend {
    client: Client,
    api_key: String,
    base_url: String,
}

impl DirectOpenAiBackend {
    pub fn new(client: Client, api_key: String, base_url: String) -> Self {
        Self {
            client,
            api_key,
            base_url,
        }
    }
}

#[async_trait]
impl LlmBackend for DirectOpenAiBackend {
    async fn chat(
        &self,
        _call: &LlmCallContext,
        _body: serde_json::Value,
    ) -> Result<serde_json::Value, LlmError> {
        Err(LlmError::failed(
            None,
            "a direct OpenAI key backend serves embeddings only",
        ))
    }

    async fn embed(
        &self,
        call: &LlmCallContext,
        model: &str,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, String> {
        self.embed_sorted(call, model, texts)
            .await
            .map_err(|failure| failure.message)
    }

    async fn embed_sorted(
        &self,
        _call: &LlmCallContext,
        model: &str,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, EmbedFailure> {
        crate::vector_store::embed_texts_sorted(
            &self.client,
            &self.api_key,
            &self.base_url,
            model,
            texts,
        )
        .await
    }

    /// On the official endpoint, `openai/<model>`, the identity the router gives the same OpenAI
    /// model, so the two paths' vectors share one space. On any other endpoint, `model` unchanged:
    /// a proxy can serve another model, at another width, under an OpenAI model's name, and the
    /// embedding fallback must not take its vectors for OpenAI's.
    fn embedding_identity(&self, model: &str) -> String {
        if is_official_openai(&self.base_url) {
            provider_model_identity(&self.provider(), model)
        } else {
            model.to_owned()
        }
    }

    fn can_embed(&self, _model: &str) -> bool {
        !self.api_key.is_empty()
    }

    /// The key and endpoint hashed with std's fixed-key hasher: stable within the process, kept
    /// only in memory, never logged.
    fn credential_fingerprint(&self) -> Option<u64> {
        if self.api_key.is_empty() {
            return None;
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.base_url.hash(&mut hasher);
        self.api_key.hash(&mut hasher);
        Some(hasher.finish())
    }

    fn provider(&self) -> String {
        "openai".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OFFICIAL: &str = "https://api.openai.com";

    #[test]
    fn identity_matches_the_routers_openai_identity() {
        for url in [OFFICIAL, "https://api.openai.com/v1"] {
            let backend = DirectOpenAiBackend::new(Client::new(), "sk".into(), url.into());
            assert_eq!(
                backend.embedding_identity("text-embedding-3-small"),
                "openai/text-embedding-3-small",
                "{url}"
            );
        }
        let backend = DirectOpenAiBackend::new(Client::new(), "sk".into(), OFFICIAL.into());
        assert!(backend.can_embed("text-embedding-3-small"));
        let keyless = DirectOpenAiBackend::new(Client::new(), String::new(), OFFICIAL.into());
        assert!(!keyless.can_embed("text-embedding-3-small"));
    }

    #[test]
    fn another_endpoint_keeps_the_bare_model_name() {
        for url in [
            "https://llm-proxy.example.com/v1",
            "http://localhost:4000",
            "",
        ] {
            let backend = DirectOpenAiBackend::new(Client::new(), "sk".into(), url.into());
            assert_eq!(
                backend.embedding_identity("text-embedding-3-small"),
                "text-embedding-3-small",
                "{url:?}"
            );
        }
    }

    #[test]
    fn the_same_key_and_endpoint_give_the_same_fingerprint() {
        let backend =
            |key: &str, url: &str| DirectOpenAiBackend::new(Client::new(), key.into(), url.into());
        let fingerprint = backend("sk-a", "https://api.openai.com").credential_fingerprint();
        assert!(fingerprint.is_some());
        assert_eq!(
            backend("sk-a", "https://api.openai.com").credential_fingerprint(),
            fingerprint,
            "a new instance per request keeps the fingerprint"
        );
        assert_ne!(
            backend("sk-b", "https://api.openai.com").credential_fingerprint(),
            fingerprint
        );
        assert_ne!(
            backend("sk-a", "https://example.com").credential_fingerprint(),
            fingerprint
        );
        assert_eq!(
            backend("", "https://api.openai.com").credential_fingerprint(),
            None
        );
    }
}
