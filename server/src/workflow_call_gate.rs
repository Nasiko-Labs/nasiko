//! Whether a workflow may make a model call on the platform's key.
//!
//! Workflows call their model through the in-process router, not the `/v1` gateway an edition can
//! guard, so the backends they are given ask this before every chat call: the MAF worker's for its
//! runs, and the one that drafts a workflow from an instruction. The open-source gate is
//! [`NoWorkflowCallGate`], which never refuses. A distribution with limits of its own replaces it on
//! [`crate::state::AppState`] at its composition root, before the app is built (the worker takes
//! it then).
//!
//! A call on a user's own key never reaches a backend, so it is never asked about. A model call a
//! distribution makes on the platform's key some other way (not through one of these backends) is
//! not asked either: that distribution asks the gate itself.
//!
//! A refused call fails as [`LlmError::refused`]: a run ends at that step without being retried
//! (`RunError::Refused`), and drafting answers `403` with code `workflow_call_refused`. Either way
//! the gate's reason is what the user reads.

use std::sync::Arc;

use async_trait::async_trait;
use nasiko_orchestrator::llm_backend::{LlmBackend, LlmCallContext, LlmError, SharedLlmBackend};

#[async_trait]
pub trait WorkflowCallGate: Send + Sync {
    /// `Some(reason)` refuses the call: the run ends at that step, not retried, its error naming
    /// the step and `reason`; drafting answers `403` with `reason` as its message. `call` says
    /// whose run it is (`user_id`), which part of the workflow makes it (`component`: `maf`,
    /// `maf:step<i>`, `maf_planner`) and, for a run, its execution (`session_id`).
    async fn refuse(&self, call: &LlmCallContext) -> Option<String>;
}

/// The open-source gate: never refuses.
pub struct NoWorkflowCallGate;

#[async_trait]
impl WorkflowCallGate for NoWorkflowCallGate {
    async fn refuse(&self, _call: &LlmCallContext) -> Option<String> {
        None
    }
}

/// A backend whose chat calls ask `gate` first; everything else goes straight to `inner`.
pub(crate) struct GatedLlmBackend {
    inner: SharedLlmBackend,
    gate: Arc<dyn WorkflowCallGate>,
}

impl GatedLlmBackend {
    /// `inner`, asking `gate` before each chat call.
    pub(crate) fn wrap(
        inner: SharedLlmBackend,
        gate: Arc<dyn WorkflowCallGate>,
    ) -> SharedLlmBackend {
        Arc::new(Self { inner, gate })
    }
}

#[async_trait]
impl LlmBackend for GatedLlmBackend {
    async fn chat(
        &self,
        call: &LlmCallContext,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, LlmError> {
        if let Some(reason) = self.gate.refuse(call).await {
            // Not the provider's answer: marked refused, so the run is not retried.
            return Err(LlmError::refused(reason));
        }
        self.inner.chat(call, body).await
    }

    async fn embed(
        &self,
        call: &LlmCallContext,
        model: &str,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, String> {
        self.inner.embed(call, model, texts).await
    }

    fn embedding_identity(&self, model: &str) -> String {
        self.inner.embedding_identity(model)
    }

    fn can_embed(&self, model: &str) -> bool {
        self.inner.can_embed(model)
    }

    async fn transcribe(
        &self,
        call: &LlmCallContext,
        audio: Vec<u8>,
        mime_type: &str,
    ) -> Result<String, String> {
        self.inner.transcribe(call, audio, mime_type).await
    }

    fn provider(&self) -> String {
        self.inner.provider()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use uuid::Uuid;

    /// Counts the chat calls that reach it and answers each with an empty object.
    #[derive(Default)]
    struct CountingBackend {
        chats: AtomicUsize,
    }

    #[async_trait]
    impl LlmBackend for CountingBackend {
        async fn chat(
            &self,
            _call: &LlmCallContext,
            _body: serde_json::Value,
        ) -> Result<serde_json::Value, LlmError> {
            self.chats.fetch_add(1, Ordering::SeqCst);
            Ok(serde_json::json!({}))
        }

        async fn embed(
            &self,
            _call: &LlmCallContext,
            _model: &str,
            _texts: &[String],
        ) -> Result<Vec<Vec<f32>>, String> {
            Ok(Vec::new())
        }

        fn provider(&self) -> String {
            "counting".into()
        }
    }

    struct RefuseAll;

    #[async_trait]
    impl WorkflowCallGate for RefuseAll {
        async fn refuse(&self, _call: &LlmCallContext) -> Option<String> {
            Some("no more calls today".into())
        }
    }

    fn call() -> LlmCallContext {
        LlmCallContext {
            user_id: Uuid::new_v4(),
            component: "maf:step1".into(),
            session_id: Some(Uuid::new_v4().to_string()),
        }
    }

    #[tokio::test]
    async fn a_refused_call_never_reaches_the_model_and_fails_with_the_reason() {
        let inner = Arc::new(CountingBackend::default());
        let gated = GatedLlmBackend::wrap(inner.clone(), Arc::new(RefuseAll));
        let error = gated
            .chat(&call(), serde_json::json!({}))
            .await
            .unwrap_err();
        assert_eq!(error, LlmError::refused("no more calls today"));
        assert_eq!(inner.chats.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn the_open_source_gate_lets_every_call_through() {
        let inner = Arc::new(CountingBackend::default());
        let gated = GatedLlmBackend::wrap(inner.clone(), Arc::new(NoWorkflowCallGate));
        gated.chat(&call(), serde_json::json!({})).await.unwrap();
        assert_eq!(inner.chats.load(Ordering::SeqCst), 1);
        assert_eq!(gated.provider(), "counting");
    }
}
