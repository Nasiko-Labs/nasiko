//! [`LlmBackend`] for the orchestrator, served by the in-process LLM router.
//!
//! The orchestrator and router share this process, so the orchestrator's calls skip HTTP,
//! tokens and traceparents and go straight to [`PlatformLlm`]. The router picks the
//! provider from platform config and writes `trace_usage`.

use async_trait::async_trait;
use nasiko_llm_router::error::GatewayError;
use nasiko_llm_router::inbound::{InboundFormat, inbound_for};
use nasiko_llm_router::ir::{ChatRequest, EmbeddingsRequest, EmbeddingsResponse};
use nasiko_llm_router::platform::{
    EmbeddingRoute, PlatformCall, PlatformLlm, TranscribeRequest, Transcript,
};
use nasiko_llm_router::providers::upstream_status;
use nasiko_orchestrator::llm_backend::{
    EmbedFailure, EmbedFailureKind, LlmBackend, LlmCallContext, LlmError, provider_model_identity,
};

pub struct RouterBackend {
    llm: PlatformLlm,
}

impl RouterBackend {
    pub fn new(llm: PlatformLlm) -> Self {
        Self { llm }
    }
}

fn platform_call(call: &LlmCallContext) -> PlatformCall {
    PlatformCall {
        user_id: call.user_id.to_string(),
        component: call.component.clone(),
        session_id: call.session_id.clone(),
    }
}

/// Keeps the upstream status of a provider rejection (`GatewayError::Provider`) so callers
/// can tell "request rejected" from "provider unreachable".
pub(crate) fn llm_error(e: GatewayError) -> LlmError {
    let status: Option<u16> = match &e {
        GatewayError::Provider { status, .. } => Some(status.as_u16()),
        _ => None,
    };
    LlmError::failed(status, e.to_string())
}

/// What a failed platform embedding call means: the provider's own status when it answered; a
/// refusal at the router itself (no platform key for the provider) as our setup; anything else
/// (a failed connection, a timeout) as an outage.
fn sorted_failure(error: GatewayError) -> EmbedFailure {
    let kind = match upstream_status(&error) {
        Some(status) => EmbedFailureKind::from_status(status),
        None if matches!(error, GatewayError::BadRequest(_)) => EmbedFailureKind::Setup,
        None => EmbedFailureKind::Outage,
    };
    EmbedFailure::new(kind, error.to_string())
}

/// The identity of the provider and model an embedding call was routed to.
fn route_identity(route: &EmbeddingRoute) -> String {
    provider_model_identity(&route.provider, &route.model)
}

/// Vectors from an OpenAI-shaped embeddings response, in input order.
pub(crate) fn vectors(resp: EmbeddingsResponse, expected: usize) -> Result<Vec<Vec<f32>>, String> {
    let mut data = resp.data;
    data.sort_by_key(|d| d.index);
    if data.len() != expected {
        return Err(format!(
            "expected {expected} embeddings, got {}",
            data.len()
        ));
    }
    data.into_iter()
        .map(|d| {
            serde_json::from_value::<Vec<f32>>(d.embedding)
                .map_err(|e| format!("embedding is not a float array: {e}"))
        })
        .collect()
}

#[async_trait]
impl LlmBackend for RouterBackend {
    async fn chat(
        &self,
        call: &LlmCallContext,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, LlmError> {
        let inbound = inbound_for(InboundFormat::OpenAi);
        let req: ChatRequest = inbound
            .parse_chat(body)
            .map_err(|e| LlmError::failed(Some(400), e.to_string()))?;
        let resp = self
            .llm
            .chat(&platform_call(call), req)
            .await
            .map_err(llm_error)?;
        Ok(inbound.render_chat_response(resp))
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
        call: &LlmCallContext,
        model: &str,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, EmbedFailure> {
        let req = EmbeddingsRequest {
            model: Some(model.to_string()),
            input: serde_json::json!(texts),
            extra: Default::default(),
        };
        let resp = self
            .llm
            .embed(&platform_call(call), None, req)
            .await
            .map_err(sorted_failure)?;
        vectors(resp, texts.len()).map_err(EmbedFailure::unsorted)
    }

    fn embedding_identity(&self, model: &str) -> String {
        route_identity(&self.llm.resolve_embedding(model))
    }

    fn can_embed(&self, model: &str) -> bool {
        self.llm.can_embed(model)
    }

    async fn transcribe(
        &self,
        call: &LlmCallContext,
        audio: Vec<u8>,
        mime_type: &str,
    ) -> Result<String, String> {
        let req = TranscribeRequest {
            audio,
            mime_type: mime_type.to_string(),
            model: std::env::var("TRANSCRIPTION_MODEL")
                .ok()
                .filter(|m| !m.trim().is_empty()),
        };
        let transcript: Transcript = self
            .llm
            .transcribe(&platform_call(call), req)
            .await
            .map_err(|e| e.to_string())?;
        Ok(transcript.text)
    }

    fn provider(&self) -> String {
        self.llm.default_provider().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nasiko_llm_router::providers::ProviderError;
    use nasiko_orchestrator::llm_backend::LlmFailure;

    fn provider_failure(status: u16) -> EmbedFailureKind {
        sorted_failure(GatewayError::from(ProviderError::Status {
            status,
            message: "refused".into(),
            retryable: false,
            headers: Default::default(),
        }))
        .kind
    }

    #[test]
    fn a_failed_embedding_is_sorted_by_what_the_provider_said() {
        assert_eq!(provider_failure(429), EmbedFailureKind::Outage);
        assert_eq!(provider_failure(503), EmbedFailureKind::Outage);
        assert_eq!(provider_failure(401), EmbedFailureKind::Setup);
        assert_eq!(provider_failure(403), EmbedFailureKind::Setup);
        assert_eq!(provider_failure(404), EmbedFailureKind::Setup);
        assert_eq!(provider_failure(400), EmbedFailureKind::Request);
        assert_eq!(provider_failure(413), EmbedFailureKind::Request);
        let unreachable = GatewayError::from(ProviderError::Transport("refused".into()));
        assert_eq!(sorted_failure(unreachable).kind, EmbedFailureKind::Outage);
        let no_key =
            GatewayError::BadRequest("no platform credentials for provider 'openai'".into());
        assert_eq!(sorted_failure(no_key).kind, EmbedFailureKind::Setup);
    }

    /// A user's own OpenAI key and the router serving the same OpenAI model must name it the
    /// same way, or that user's vectors look stale to the platform and lose the fallback.
    #[test]
    fn a_users_own_key_and_the_router_give_one_identity() {
        use nasiko_llm_router::GatewayConfig;
        use nasiko_llm_router::platform::embedding_route;
        use nasiko_orchestrator::direct_backend::DirectOpenAiBackend;

        let model = "text-embedding-3-small";
        let own_key = DirectOpenAiBackend::new(
            reqwest::Client::new(),
            "sk".into(),
            "https://api.openai.com".into(),
        );
        for chat_provider in ["openai", "gemini"] {
            let cfg = GatewayConfig {
                default_provider: chat_provider.into(),
                platform_openai_api_key: "sk".into(),
                platform_gemini_api_key: "g".into(),
                ..Default::default()
            };
            assert_eq!(
                route_identity(&embedding_route(&cfg, model)),
                own_key.embedding_identity(model),
                "chat on {chat_provider}"
            );
        }
    }

    fn resp(items: serde_json::Value) -> EmbeddingsResponse {
        serde_json::from_value(serde_json::json!({"data": items, "model": "m"})).unwrap()
    }

    #[test]
    fn vectors_sorted_by_index() {
        let r = resp(serde_json::json!([
            {"embedding": [2.0], "index": 1},
            {"embedding": [1.0], "index": 0}
        ]));
        assert_eq!(vectors(r, 2).unwrap(), vec![vec![1.0], vec![2.0]]);
    }

    #[test]
    fn provider_rejection_keeps_status() {
        let e = llm_error(GatewayError::Provider {
            status: axum::http::StatusCode::BAD_REQUEST,
            message: "response_format unavailable".into(),
        });
        assert_eq!(e.kind, LlmFailure::Provider(400));
        assert!(e.message.contains("response_format"));
        assert_eq!(
            llm_error(GatewayError::Upstream("down".into())).kind,
            LlmFailure::Transport
        );
    }

    #[test]
    fn vectors_count_mismatch_errors() {
        let r = resp(serde_json::json!([{"embedding": [1.0], "index": 0}]));
        assert!(vectors(r, 2).is_err());
    }
}
