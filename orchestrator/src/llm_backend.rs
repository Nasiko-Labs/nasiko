//! The seam through which the orchestrator's own LLM calls reach the LLM router.
//!
//! The router lives in the same process (the server), so calls go through this trait
//! instead of HTTP: no token, no traceparent. The orchestrator does not depend on the
//! router crate; the server implements [`LlmBackend`] on `nasiko_llm_router::platform`.
//! The router picks the provider (OpenAI, Vertex, Anthropic, …) and writes `trace_usage`,
//! so callers going through a backend must not record usage themselves.

use std::sync::Arc;

use async_trait::async_trait;
use uuid::Uuid;

/// The platform's own model-call components: the `trace_usage.agent_name` of usage that
/// belongs to no registered agent. FinOps scoped queries match [`PlatformComponent::ALL`], so a
/// new component only needs a variant here. MAF per-step rows are `maf:step<i>`
/// ([`PlatformComponent::MAF_STEP_PREFIX`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlatformComponent {
    Orchestrator,
    RouterSelection,
    Maf,
    MafPlanner,
    Titling,
    Transcription,
    CapabilityGeneration,
    HistoryEmbedding,
    AgentEmbedding,
    FinopsInsights,
}

impl PlatformComponent {
    pub const ALL: [PlatformComponent; 10] = [
        Self::Orchestrator,
        Self::RouterSelection,
        Self::Maf,
        Self::MafPlanner,
        Self::Titling,
        Self::Transcription,
        Self::CapabilityGeneration,
        Self::HistoryEmbedding,
        Self::AgentEmbedding,
        Self::FinopsInsights,
    ];

    /// Prefix of MAF per-step rows, `maf:step<i>`.
    pub const MAF_STEP_PREFIX: &'static str = "maf:step";

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Orchestrator => "orchestrator",
            Self::RouterSelection => "router_selection",
            Self::Maf => "maf",
            Self::MafPlanner => "maf_planner",
            Self::Titling => "titling",
            Self::Transcription => "transcription",
            Self::CapabilityGeneration => "capability_generation",
            Self::HistoryEmbedding => "history_embedding",
            Self::AgentEmbedding => "agent_embedding",
            Self::FinopsInsights => "finops_insights",
        }
    }

    /// Every component label, for SQL `= ANY($1)` filters.
    pub fn all_names() -> Vec<&'static str> {
        Self::ALL.iter().map(|c| c.as_str()).collect()
    }

    /// Whether `agent_name` is a platform row: a component label or a MAF step row.
    pub fn is_platform_row(agent_name: &str) -> bool {
        Self::ALL.iter().any(|c| c.as_str() == agent_name)
            || agent_name.starts_with(Self::MAF_STEP_PREFIX)
    }
}

impl std::fmt::Display for PlatformComponent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod component_tests {
    use super::PlatformComponent;

    #[test]
    fn all_lists_every_variant_once() {
        let names: Vec<&str> = PlatformComponent::all_names();
        let unique: std::collections::HashSet<&str> = names.iter().copied().collect();
        assert_eq!(unique.len(), names.len());
        assert!(PlatformComponent::is_platform_row("titling"));
        assert!(PlatformComponent::is_platform_row("maf:step3"));
        assert!(!PlatformComponent::is_platform_row("my-agent"));
    }
}

/// Who a call is billed to and how its usage row is labelled.
#[derive(Debug, Clone)]
pub struct LlmCallContext {
    /// Run owner; `trace_usage.user_id`.
    pub user_id: Uuid,
    /// `trace_usage.agent_name`, e.g. `maf`, `maf:step2`, `orchestrator:selector`.
    pub component: String,
    /// `trace_usage.session_id`; `None` writes a `direct:` row.
    pub session_id: Option<String>,
}

/// A failed backend chat call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmError {
    pub kind: LlmFailure,
    pub message: String,
}

/// Why a backend chat call failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmFailure {
    /// The upstream provider rejected the request with this HTTP status (e.g. 400 for an
    /// unsupported `response_format`), so a caller can retry with a different request.
    Provider(u16),
    /// No answer from a provider: a transport or config failure.
    Transport,
    /// The platform refused the call before any provider saw it (a limit of the caller's), and
    /// the message says why in words meant for them. Not worth retrying: the same call is
    /// refused again.
    Refused,
}

impl LlmError {
    /// A failure of the call itself: the provider's answer (`status`) or a transport or
    /// config failure (`None`).
    pub fn failed(status: Option<u16>, message: impl Into<String>) -> Self {
        Self {
            kind: status.map_or(LlmFailure::Transport, LlmFailure::Provider),
            message: message.into(),
        }
    }

    /// A call the platform refused before making it, for `reason`.
    pub fn refused(reason: impl Into<String>) -> Self {
        Self {
            kind: LlmFailure::Refused,
            message: reason.into(),
        }
    }
}

impl std::fmt::Display for LlmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<LlmError> for String {
    fn from(e: LlmError) -> Self {
        e.message
    }
}

/// The one spelling of an embedding identity, `provider/model`. Every backend builds its
/// [`LlmBackend::embedding_identity`] here, so the same model served by different backends
/// (the router, a user's own key) stays one identity and its vectors one space.
pub fn provider_model_identity(provider: &str, model: &str) -> String {
    format!("{provider}/{model}")
}

/// An OpenAI-shaped chat/embeddings endpoint served in-process.
#[async_trait]
pub trait LlmBackend: Send + Sync {
    /// `body` is an OpenAI `/v1/chat/completions` request (non-streaming); the reply is
    /// the OpenAI response JSON. A missing/empty `model` uses the platform default.
    async fn chat(
        &self,
        call: &LlmCallContext,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, LlmError>;

    /// `texts` embedded with `model`; vectors in input order.
    async fn embed(
        &self,
        call: &LlmCallContext,
        model: &str,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, String>;

    /// [`Self::embed`], with a failure sorted by what it means (the provider is down, our setup is
    /// wrong, or this request is), so an embedding fallback can tell them apart. Default: every
    /// failure counts as the provider being down.
    async fn embed_sorted(
        &self,
        call: &LlmCallContext,
        model: &str,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, EmbedFailure> {
        self.embed(call, model, texts)
            .await
            .map_err(EmbedFailure::unsorted)
    }

    /// `provider/model` an [`LlmBackend::embed`] call for `model` actually runs on, spelled by
    /// [`provider_model_identity`]. Embedding caches key by it, so vectors from different
    /// providers or models (different dimensions) never mix. Default: `model` unchanged.
    fn embedding_identity(&self, model: &str) -> String {
        model.to_string()
    }

    /// Whether an [`LlmBackend::embed`] call for `model` can succeed (some provider
    /// serves embeddings). Default: `true`.
    fn can_embed(&self, _model: &str) -> bool {
        true
    }

    /// `texts` as vectors to search an index with: in the space of [`Self::search_identity`],
    /// and marked when the provider was down and a local model made them. Default: the
    /// provider's vectors, as [`LlmBackend::embed`] returns them.
    async fn embed_for_search(
        &self,
        call: &LlmCallContext,
        model: &str,
        texts: &[String],
        _role: EmbedRole,
    ) -> Result<SearchEmbeddings, String> {
        Ok(SearchEmbeddings {
            vectors: self.embed(call, model, texts).await?,
            local: false,
        })
    }

    /// `texts` as vectors for a search in two steps, from one embedding call: a first pass that
    /// compares them with stored vectors as stored, then a re-rank of its results in the search
    /// space. Default: the provider's vectors for the first pass, and no re-rank.
    async fn embed_for_two_step_search(
        &self,
        call: &LlmCallContext,
        model: &str,
        texts: &[String],
        _role: EmbedRole,
    ) -> Result<TwoStepSearchEmbeddings, String> {
        Ok(TwoStepSearchEmbeddings {
            stored: self.embed(call, model, texts).await?,
            search: None,
            local: false,
        })
    }

    /// `texts` as vectors to store, with the identity to store them under. Default: the
    /// provider's vectors under [`LlmBackend::embedding_identity`].
    async fn embed_for_storage(
        &self,
        call: &LlmCallContext,
        model: &str,
        texts: &[String],
    ) -> Result<StoredEmbeddings, String> {
        Ok(StoredEmbeddings {
            vectors: self.embed(call, model, texts).await?,
            identity: self.embedding_identity(model),
        })
    }

    /// The space search vectors for `model` live in: what [`Self::embed_for_search`] returns and
    /// [`Self::to_search_space`] makes. Query caches key by it. Default: the provider identity.
    fn search_identity(&self, model: &str) -> String {
        self.embedding_identity(model)
    }

    /// Identities a stored vector for `model` may carry and still be current, so a store doesn't
    /// re-embed it. Default: the provider identity alone.
    fn stored_identities(&self, model: &str) -> Vec<String> {
        vec![self.embedding_identity(model)]
    }

    /// A stored vector, carrying one of [`Self::stored_identities`], as an index vector in the
    /// space of [`Self::search_identity`]. `None` if it can't be used. Default: unchanged.
    fn to_search_space(&self, _identity: &str, stored: Vec<f32>) -> Option<Vec<f32>> {
        Some(stored)
    }

    /// `texts` embedded by the local model behind the search space of `identity` (the space
    /// [`Self::to_search_space`] uses), whether the provider is up or not: as the model makes them,
    /// in no space. For comparing texts saved by different models. Default: an error, there is no
    /// local model.
    async fn embed_with_local_model(
        &self,
        _identity: &str,
        _texts: &[String],
        _role: EmbedRole,
    ) -> Result<Vec<Vec<f32>>, String> {
        Err("no local embedding model".into())
    }

    /// The lowest best score at which a search for `model` still counts as a match, for a
    /// question from [`Self::embed_for_search`] (`local` as it returned). `None`: the caller's own
    /// floor, for vectors as the provider returns them.
    fn score_floor(&self, _model: &str, _local: bool) -> Option<f32> {
        None
    }

    /// `other`'s embeddings behind whatever embedding fallback this backend applies, so a user's
    /// own provider key gets the same rules as the platform's. Default: `other` unchanged.
    fn wrap_embeddings(&self, other: SharedLlmBackend) -> SharedLlmBackend {
        other
    }

    /// A fingerprint of the credential this backend embeds with (never the credential itself),
    /// the same for every instance that uses it, so an embedding fallback that wraps a new
    /// instance per request can keep one set of breakers per credential. Default: none, so each
    /// wrapper gets breakers of its own.
    fn credential_fingerprint(&self) -> Option<u64> {
        None
    }

    /// Speech to text. `mime_type` is the upload content type (e.g. `audio/webm`).
    /// The default rejects, so backends without audio support need no change.
    async fn transcribe(
        &self,
        _call: &LlmCallContext,
        _audio: Vec<u8>,
        _mime_type: &str,
    ) -> Result<String, String> {
        Err("transcription not supported by this backend".into())
    }

    /// Provider label platform calls go to (for logs and spans).
    fn provider(&self) -> String;
}

pub type SharedLlmBackend = Arc<dyn LlmBackend>;

pub use nasiko_embedder::EmbedRole;

/// What an embedding failure says about the provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedFailureKind {
    /// The provider couldn't answer: a timeout, a failed connection, 408, 409, 429 or a 5xx.
    /// It may answer again soon.
    Outage,
    /// The provider answered that our setup is wrong: 401, 402, 403 or 404 (a bad key, no access,
    /// an unknown model). It won't pass on its own; someone has to fix the setup.
    Setup,
    /// The provider refused this request: any other 4xx (400, 413, 422...). The request is at
    /// fault, not the provider.
    Request,
}

impl EmbedFailureKind {
    /// The kind of failure an HTTP status from the provider means.
    pub fn from_status(status: u16) -> Self {
        match status {
            408 | 409 | 429 => Self::Outage,
            401..=404 => Self::Setup,
            400..=499 => Self::Request,
            _ => Self::Outage,
        }
    }
}

/// A failed embedding call, sorted by [`EmbedFailureKind`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbedFailure {
    pub kind: EmbedFailureKind,
    pub message: String,
}

impl EmbedFailure {
    pub fn new(kind: EmbedFailureKind, message: String) -> Self {
        Self { kind, message }
    }

    /// A failure nothing sorted: it counts as an outage.
    pub fn unsorted(message: String) -> Self {
        Self::new(EmbedFailureKind::Outage, message)
    }
}

/// Vectors to search with, from [`LlmBackend::embed_for_search`].
#[derive(Debug, Clone, PartialEq)]
pub struct SearchEmbeddings {
    pub vectors: Vec<Vec<f32>>,
    /// The provider was down and a local model made them. They are as comparable as the
    /// provider's, but a little less accurate, so callers don't cache them.
    pub local: bool,
}

/// Vectors for a search in two steps, from [`LlmBackend::embed_for_two_step_search`].
#[derive(Debug, Clone, PartialEq)]
pub struct TwoStepSearchEmbeddings {
    /// At the stored width, to compare with stored vectors as they are: the first pass.
    pub stored: Vec<Vec<f32>>,
    /// In the space of [`LlmBackend::search_identity`], to re-rank the first pass's results once
    /// [`LlmBackend::to_search_space`] has turned them into it. `None` when there is no separate
    /// search space: the first pass is the whole search.
    pub search: Option<Vec<Vec<f32>>>,
    /// As [`SearchEmbeddings::local`].
    pub local: bool,
}

/// Vectors to store, from [`LlmBackend::embed_for_storage`].
#[derive(Debug, Clone, PartialEq)]
pub struct StoredEmbeddings {
    pub vectors: Vec<Vec<f32>>,
    /// The identity to store them under: the provider's, or one that marks them as made while
    /// the provider was down.
    pub identity: String,
}

#[cfg(test)]
mod embed_failure_tests {
    use super::EmbedFailureKind::{self, Outage, Request, Setup};

    #[test]
    fn statuses_sort_into_outage_setup_and_request() {
        for (status, kind) in [
            (408, Outage),
            (409, Outage),
            (429, Outage),
            (500, Outage),
            (503, Outage),
            (401, Setup),
            (402, Setup),
            (403, Setup),
            (404, Setup),
            (400, Request),
            (413, Request),
            (422, Request),
        ] {
            assert_eq!(EmbedFailureKind::from_status(status), kind, "{status}");
        }
    }
}
