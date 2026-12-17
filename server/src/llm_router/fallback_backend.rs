//! [`LlmBackend`] that keeps embedding search working while the embedding provider is down.
//!
//! [`FallbackBackend`] wraps the router backend. Once an [`EmbeddingFallback`] is installed in
//! its [`EmbeddingFallbackSlot`] (a binary that carries the model and matrices installs one at
//! startup), its embedding calls for a provider the assets cover follow the fallback's rules
//! (`nasiko_embedding_fallback`); with nothing installed, or for a provider the assets don't
//! cover, every call passes through unchanged.

use std::sync::Arc;

use async_trait::async_trait;
use nasiko_embedder::EmbedRole;
use nasiko_embedding_fallback::{Breakers, EmbeddingProvider, KeyOwner};
pub use nasiko_embedding_fallback::{EmbeddingFallback, EmbeddingFallbackSlot};
use nasiko_orchestrator::llm_backend::{
    EmbedFailure, LlmBackend, LlmCallContext, LlmError, SearchEmbeddings, SharedLlmBackend,
    StoredEmbeddings, TwoStepSearchEmbeddings,
};

/// The wrapped backend's embedding call for one call context and model, as the fallback asks it.
struct Provider<'a> {
    backend: &'a dyn LlmBackend,
    call: &'a LlmCallContext,
    model: &'a str,
}

#[async_trait]
impl EmbeddingProvider for Provider<'_> {
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbedFailure> {
        self.backend
            .embed_sorted(self.call, self.model, texts)
            .await
    }
}

/// The router backend, with the embedding fallback in front of its embedding calls.
pub struct FallbackBackend {
    inner: SharedLlmBackend,
    slot: Arc<EmbeddingFallbackSlot>,
    /// Set for a backend wrapped through [`LlmBackend::wrap_embeddings`]: its key's breakers, so its
    /// failures don't open the platform's. `None` uses the installed fallback's.
    own_breakers: Option<Arc<Breakers>>,
}

impl FallbackBackend {
    pub fn new(inner: SharedLlmBackend, slot: Arc<EmbeddingFallbackSlot>) -> Self {
        Self {
            inner,
            slot,
            own_breakers: None,
        }
    }

    /// The installed fallback, if its assets cover `model`'s provider: the fallback and that
    /// provider's identity.
    fn covering(&self, model: &str) -> Option<(Arc<EmbeddingFallback>, String)> {
        let fallback = self.slot.current()?;
        let identity = self.inner.embedding_identity(model);
        fallback.space(&identity)?;
        Some((fallback, identity))
    }

    /// Whose key `call` embeds with: a user's when this backend wraps one, else the platform's.
    fn owner<'a>(&'a self, call: &LlmCallContext) -> KeyOwner<'a> {
        match &self.own_breakers {
            Some(breakers) => KeyOwner::User {
                breakers,
                user_id: call.user_id,
            },
            None => KeyOwner::Platform,
        }
    }

    fn provider<'a>(&'a self, call: &'a LlmCallContext, model: &'a str) -> Provider<'a> {
        Provider {
            backend: &*self.inner,
            call,
            model,
        }
    }
}

#[async_trait]
impl LlmBackend for FallbackBackend {
    async fn chat(
        &self,
        call: &LlmCallContext,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, LlmError> {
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

    async fn embed_sorted(
        &self,
        call: &LlmCallContext,
        model: &str,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, EmbedFailure> {
        self.inner.embed_sorted(call, model, texts).await
    }

    fn embedding_identity(&self, model: &str) -> String {
        self.inner.embedding_identity(model)
    }

    fn can_embed(&self, model: &str) -> bool {
        self.inner.can_embed(model)
    }

    async fn embed_for_search(
        &self,
        call: &LlmCallContext,
        model: &str,
        texts: &[String],
        role: EmbedRole,
    ) -> Result<SearchEmbeddings, String> {
        let Some((fallback, identity)) = self.covering(model) else {
            return self.inner.embed_for_search(call, model, texts, role).await;
        };
        fallback
            .embed_for_search(
                &self.provider(call, model),
                self.owner(call),
                &identity,
                texts,
                role,
            )
            .await
    }

    async fn embed_history_for_search(
        &self,
        call: &LlmCallContext,
        model: &str,
        texts: &[String],
    ) -> Result<SearchEmbeddings, String> {
        let Some((fallback, identity)) = self.covering(model) else {
            return self
                .inner
                .embed_history_for_search(call, model, texts)
                .await;
        };
        fallback
            .embed_history_for_search(
                &self.provider(call, model),
                self.owner(call),
                &identity,
                texts,
            )
            .await
    }

    async fn embed_for_two_step_search(
        &self,
        call: &LlmCallContext,
        model: &str,
        texts: &[String],
        role: EmbedRole,
    ) -> Result<TwoStepSearchEmbeddings, String> {
        let Some((fallback, identity)) = self.covering(model) else {
            return self
                .inner
                .embed_for_two_step_search(call, model, texts, role)
                .await;
        };
        fallback
            .embed_for_two_step_search(
                &self.provider(call, model),
                self.owner(call),
                &identity,
                texts,
                role,
            )
            .await
    }

    async fn embed_for_storage(
        &self,
        call: &LlmCallContext,
        model: &str,
        texts: &[String],
    ) -> Result<StoredEmbeddings, String> {
        let Some((fallback, identity)) = self.covering(model) else {
            return self.inner.embed_for_storage(call, model, texts).await;
        };
        fallback
            .embed_for_storage(
                &self.provider(call, model),
                self.owner(call),
                &identity,
                texts,
            )
            .await
    }

    fn search_identity(&self, model: &str) -> String {
        match self.covering(model) {
            Some((fallback, identity)) => fallback
                .space(&identity)
                .expect("covering checked the space")
                .index_identity()
                .to_owned(),
            None => self.inner.search_identity(model),
        }
    }

    fn stored_identities(&self, model: &str) -> Vec<String> {
        match self.covering(model) {
            Some((fallback, identity)) => {
                let lifted = fallback
                    .space(&identity)
                    .expect("covering checked the space")
                    .lifted_identity()
                    .to_owned();
                vec![identity, lifted]
            }
            None => self.inner.stored_identities(model),
        }
    }

    fn score_floor(&self, model: &str, local: bool) -> Option<f32> {
        match self.covering(model) {
            Some((fallback, identity)) => fallback
                .space(&identity)
                .map(|space| space.score_floor(local)),
            None => self.inner.score_floor(model, local),
        }
    }

    /// `other` behind the same installed fallback, with its key's breakers: a user's key that
    /// fails opens only its own windows, and they hold across the requests that wrap it anew.
    fn wrap_embeddings(&self, other: SharedLlmBackend) -> SharedLlmBackend {
        let own_breakers = self
            .slot
            .current()
            .map(|fallback| fallback.breakers_for_key(other.credential_fingerprint()));
        Arc::new(FallbackBackend {
            inner: other,
            slot: Arc::clone(&self.slot),
            own_breakers,
        })
    }

    fn credential_fingerprint(&self) -> Option<u64> {
        self.inner.credential_fingerprint()
    }

    fn to_search_space(&self, identity: &str, stored: Vec<f32>) -> Option<Vec<f32>> {
        let fallback = self.slot.current();
        match fallback.as_deref().and_then(|f| f.space(identity)) {
            Some(space) => space.shrink(&stored).ok(),
            None => self.inner.to_search_space(identity, stored),
        }
    }

    async fn embed_with_local_model(
        &self,
        identity: &str,
        texts: &[String],
        role: EmbedRole,
    ) -> Result<Vec<Vec<f32>>, String> {
        match self.slot.current() {
            Some(fallback) if fallback.space(identity).is_some() => {
                fallback.local_vectors(texts, role).await
            }
            _ => {
                self.inner
                    .embed_with_local_model(identity, texts, role)
                    .await
            }
        }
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
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use nasiko_embedder::testing::{TINY_DIM, TINY_SOURCE_IDENTITY, TINY_STORED_DIM, tiny_assets};
    use nasiko_embedder::{EmbeddingAssets, LocalModel, LocalModelError};
    use nasiko_orchestrator::llm_backend::EmbedFailureKind;

    use super::*;

    /// A provider whose embeddings work, fail, hang or take a set time on demand, and count their
    /// calls.
    struct FakeProvider {
        identity: String,
        failing: AtomicBool,
        hanging: AtomicBool,
        delay: Mutex<Duration>,
        /// Answer every call with this HTTP status, sorted as a real backend sorts it.
        status: Mutex<Option<u16>>,
        /// The fingerprint of the key it stands for, as a user's key backend reports it.
        fingerprint: Option<u64>,
        calls: AtomicUsize,
    }

    impl FakeProvider {
        fn new(identity: &str) -> Arc<Self> {
            Self::build(identity, None)
        }

        /// A new instance for a user's key, as each request creates one.
        fn for_key(fingerprint: u64) -> Arc<Self> {
            Self::build(TINY_SOURCE_IDENTITY, Some(fingerprint))
        }

        fn build(identity: &str, fingerprint: Option<u64>) -> Arc<Self> {
            Arc::new(Self {
                identity: identity.to_owned(),
                failing: AtomicBool::new(false),
                hanging: AtomicBool::new(false),
                delay: Mutex::new(Duration::ZERO),
                status: Mutex::new(None),
                fingerprint,
                calls: AtomicUsize::new(0),
            })
        }

        fn answer_with_status(&self, status: Option<u16>) {
            *self.status.lock().unwrap() = status;
        }

        fn answer_after(&self, delay: Duration) {
            *self.delay.lock().unwrap() = delay;
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    fn stored_vector(seed: usize) -> Vec<f32> {
        (0..TINY_STORED_DIM)
            .map(|j| ((seed * 7 + j * 3) % 11) as f32 - 5.0)
            .collect()
    }

    #[async_trait]
    impl LlmBackend for FakeProvider {
        async fn chat(
            &self,
            _call: &LlmCallContext,
            _body: serde_json::Value,
        ) -> Result<serde_json::Value, LlmError> {
            Err(LlmError::failed(None, "no chat in this fake"))
        }

        async fn embed(
            &self,
            _call: &LlmCallContext,
            _model: &str,
            texts: &[String],
        ) -> Result<Vec<Vec<f32>>, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.hanging.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            let delay = *self.delay.lock().unwrap();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if self.failing.load(Ordering::SeqCst) {
                return Err("provider is down".into());
            }
            Ok((0..texts.len()).map(stored_vector).collect())
        }

        async fn embed_sorted(
            &self,
            call: &LlmCallContext,
            model: &str,
            texts: &[String],
        ) -> Result<Vec<Vec<f32>>, EmbedFailure> {
            let status = *self.status.lock().unwrap();
            match status {
                Some(status) => {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    Err(EmbedFailure::new(
                        EmbedFailureKind::from_status(status),
                        format!("provider returned {status}: refused, api_key=sk-test-secret"),
                    ))
                }
                None => self
                    .embed(call, model, texts)
                    .await
                    .map_err(EmbedFailure::unsorted),
            }
        }

        fn embedding_identity(&self, _model: &str) -> String {
            self.identity.clone()
        }

        fn credential_fingerprint(&self) -> Option<u64> {
            self.fingerprint
        }

        fn provider(&self) -> String {
            "fake".into()
        }
    }

    /// A local model that returns fixed unit vectors and records the roles it was called with.
    #[derive(Default)]
    struct FakeLocalModel {
        roles: Mutex<Vec<EmbedRole>>,
    }

    fn local_vector() -> Vec<f32> {
        vec![0.5, -0.5, 0.5, 0.5]
    }

    impl LocalModel for FakeLocalModel {
        fn embed(
            &self,
            texts: &[String],
            role: EmbedRole,
        ) -> Result<Vec<Vec<f32>>, LocalModelError> {
            self.roles.lock().unwrap().push(role);
            Ok(texts.iter().map(|_| local_vector()).collect())
        }
    }

    struct Setup {
        provider: Arc<FakeProvider>,
        local: Arc<FakeLocalModel>,
        backend: FallbackBackend,
    }

    fn setup(identity: &str, installed: bool) -> Setup {
        let timings = installed.then_some((Duration::from_millis(100), Duration::from_secs(60)));
        build(identity, timings)
    }

    /// The fallback installed for the tiny assets' provider, with these timings.
    fn setup_with(provider_timeout: Duration, breaker_open: Duration) -> Setup {
        build(TINY_SOURCE_IDENTITY, Some((provider_timeout, breaker_open)))
    }

    fn build(identity: &str, timings: Option<(Duration, Duration)>) -> Setup {
        let provider = FakeProvider::new(identity);
        let local = Arc::new(FakeLocalModel::default());
        let slot = Arc::new(EmbeddingFallbackSlot::default());
        if let Some((provider_timeout, breaker_open)) = timings {
            slot.install(EmbeddingFallback::with_timings(
                tiny_assets(),
                Arc::clone(&local) as Arc<dyn LocalModel>,
                provider_timeout,
                breaker_open,
            ));
        }
        let backend = FallbackBackend::new(Arc::clone(&provider) as SharedLlmBackend, slot);
        Setup {
            provider,
            local,
            backend,
        }
    }

    /// The fallback installed with the production timings, keeping at most `max_keys` users'
    /// keys' breakers.
    fn setup_with_key_cap(max_keys: usize) -> Setup {
        let provider = FakeProvider::new(TINY_SOURCE_IDENTITY);
        let local = Arc::new(FakeLocalModel::default());
        let slot = Arc::new(EmbeddingFallbackSlot::default());
        slot.install(
            EmbeddingFallback::with_timings(
                tiny_assets(),
                Arc::clone(&local) as Arc<dyn LocalModel>,
                PROVIDER_TIMEOUT,
                BREAKER_OPEN,
            )
            .with_max_key_breakers(max_keys),
        );
        let backend = FallbackBackend::new(Arc::clone(&provider) as SharedLlmBackend, slot);
        Setup {
            provider,
            local,
            backend,
        }
    }

    fn call() -> LlmCallContext {
        LlmCallContext {
            user_id: uuid::Uuid::nil(),
            component: "test".into(),
            session_id: None,
        }
    }

    fn texts() -> Vec<String> {
        vec!["first".into(), "second".into()]
    }

    fn space() -> EmbeddingAssets {
        tiny_assets()
    }

    fn close(a: &[f32], b: &[f32]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-5)
    }

    #[tokio::test]
    async fn with_nothing_installed_every_call_passes_through() {
        let s = setup(TINY_SOURCE_IDENTITY, false);
        let search = s
            .backend
            .embed_for_search(&call(), "m", &texts(), EmbedRole::Query)
            .await
            .unwrap();
        assert_eq!(search.vectors[0].len(), TINY_STORED_DIM);
        assert!(!search.local);
        let stored = s
            .backend
            .embed_for_storage(&call(), "m", &texts())
            .await
            .unwrap();
        assert_eq!(stored.identity, TINY_SOURCE_IDENTITY);
        assert_eq!(s.backend.search_identity("m"), TINY_SOURCE_IDENTITY);
        assert_eq!(
            s.backend.stored_identities("m"),
            vec![TINY_SOURCE_IDENTITY.to_owned()]
        );
    }

    #[tokio::test]
    async fn provider_up_questions_are_shrunk_and_items_stored_as_today() {
        let s = setup(TINY_SOURCE_IDENTITY, true);
        let assets = space();
        let tiny = assets.space_storing(TINY_SOURCE_IDENTITY).unwrap();
        let search = s
            .backend
            .embed_for_search(&call(), "m", &texts(), EmbedRole::Query)
            .await
            .unwrap();
        assert!(!search.local);
        assert!(close(
            &search.vectors[0],
            &tiny.shrink(&stored_vector(0)).unwrap()
        ));
        let stored = s
            .backend
            .embed_for_storage(&call(), "m", &texts())
            .await
            .unwrap();
        assert_eq!(stored.identity, TINY_SOURCE_IDENTITY);
        assert_eq!(stored.vectors[1], stored_vector(1));
        assert!(s.local.roles.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn provider_down_questions_are_rotated_local_vectors() {
        let s = setup(TINY_SOURCE_IDENTITY, true);
        s.provider.failing.store(true, Ordering::SeqCst);
        let assets = space();
        let tiny = assets.space_storing(TINY_SOURCE_IDENTITY).unwrap();
        let search = s
            .backend
            .embed_for_search(&call(), "m", &texts(), EmbedRole::Query)
            .await
            .unwrap();
        assert!(search.local);
        assert_eq!(search.vectors[0].len(), TINY_DIM);
        assert!(close(
            &search.vectors[0],
            &tiny.rotate(&local_vector()).unwrap()
        ));
        assert_eq!(*s.local.roles.lock().unwrap(), vec![EmbedRole::Query]);
    }

    #[tokio::test]
    async fn provider_down_items_are_lifted_and_shrink_back_to_their_rotation() {
        let s = setup(TINY_SOURCE_IDENTITY, true);
        s.provider.failing.store(true, Ordering::SeqCst);
        let assets = space();
        let tiny = assets.space_storing(TINY_SOURCE_IDENTITY).unwrap();
        let stored = s
            .backend
            .embed_for_storage(&call(), "m", &texts())
            .await
            .unwrap();
        assert_eq!(stored.identity, tiny.lifted_identity());
        assert_eq!(stored.vectors[0].len(), TINY_STORED_DIM);
        assert_eq!(*s.local.roles.lock().unwrap(), vec![EmbedRole::Item]);
        let indexed = s
            .backend
            .to_search_space(&stored.identity, stored.vectors[0].clone())
            .unwrap();
        assert!(close(&indexed, &tiny.rotate(&local_vector()).unwrap()));
    }

    #[tokio::test]
    async fn a_slow_provider_counts_as_down() {
        let s = setup(TINY_SOURCE_IDENTITY, true);
        s.provider.hanging.store(true, Ordering::SeqCst);
        let search = s
            .backend
            .embed_for_search(&call(), "m", &texts(), EmbedRole::Query)
            .await
            .unwrap();
        assert!(search.local);
    }

    #[tokio::test]
    async fn after_a_failure_the_provider_is_not_asked_during_the_window() {
        let s = setup(TINY_SOURCE_IDENTITY, true);
        s.provider.failing.store(true, Ordering::SeqCst);
        for _ in 0..3 {
            let search = s
                .backend
                .embed_for_search(&call(), "m", &texts(), EmbedRole::Query)
                .await
                .unwrap();
            assert!(search.local);
        }
        assert_eq!(s.provider.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_wrapped_backend_gets_the_fallback_with_its_own_breaker() {
        let s = setup(TINY_SOURCE_IDENTITY, true);
        let users_key = FakeProvider::new(TINY_SOURCE_IDENTITY);
        users_key.failing.store(true, Ordering::SeqCst);
        let wrapped = s
            .backend
            .wrap_embeddings(Arc::clone(&users_key) as SharedLlmBackend);
        let search = wrapped
            .embed_for_search(&call(), "m", &texts(), EmbedRole::Query)
            .await
            .unwrap();
        assert!(
            search.local,
            "the user's failing key falls back to the local model"
        );
        let platform = s
            .backend
            .embed_for_search(&call(), "m", &texts(), EmbedRole::Query)
            .await
            .unwrap();
        assert!(!platform.local, "the platform's breaker stayed closed");
        assert_eq!(s.provider.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stored_vectors_of_both_identities_are_current_and_shrunk() {
        let s = setup(TINY_SOURCE_IDENTITY, true);
        let assets = space();
        let tiny = assets.space_storing(TINY_SOURCE_IDENTITY).unwrap();
        assert_eq!(s.backend.search_identity("m"), tiny.index_identity());
        assert_eq!(
            s.backend.stored_identities("m"),
            vec![
                TINY_SOURCE_IDENTITY.to_owned(),
                tiny.lifted_identity().to_owned()
            ]
        );
        let indexed = s
            .backend
            .to_search_space(TINY_SOURCE_IDENTITY, stored_vector(3))
            .unwrap();
        assert!(close(&indexed, &tiny.shrink(&stored_vector(3)).unwrap()));
    }

    #[tokio::test]
    async fn a_provider_the_assets_dont_cover_passes_through() {
        let s = setup("vertex/text-embedding-005", true);
        s.provider.failing.store(true, Ordering::SeqCst);
        let result = s
            .backend
            .embed_for_search(&call(), "m", &texts(), EmbedRole::Query)
            .await;
        assert_eq!(result, Err("provider is down".to_owned()));
        assert_eq!(s.backend.search_identity("m"), "vertex/text-embedding-005");
        assert!(s.local.roles.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_local_model_embeds_for_a_covered_identity_with_the_provider_up() {
        let s = setup(TINY_SOURCE_IDENTITY, true);
        let assets = space();
        let tiny = assets.space_storing(TINY_SOURCE_IDENTITY).unwrap();
        for identity in [TINY_SOURCE_IDENTITY, tiny.lifted_identity()] {
            let vectors = s
                .backend
                .embed_with_local_model(identity, &texts(), EmbedRole::Item)
                .await
                .unwrap();
            assert_eq!(vectors, vec![local_vector(); 2], "{identity}");
        }
        assert_eq!(s.provider.calls.load(Ordering::SeqCst), 0);
        assert!(
            s.backend
                .embed_with_local_model("vertex/text-embedding-005", &texts(), EmbedRole::Item)
                .await
                .is_err()
        );
        let uninstalled = setup(TINY_SOURCE_IDENTITY, false);
        assert!(
            uninstalled
                .backend
                .embed_with_local_model(TINY_SOURCE_IDENTITY, &texts(), EmbedRole::Item)
                .await
                .is_err()
        );
    }

    async fn two_step(backend: &dyn LlmBackend) -> Result<TwoStepSearchEmbeddings, String> {
        backend
            .embed_for_two_step_search(&call(), "m", &texts(), EmbedRole::Query)
            .await
    }

    #[tokio::test]
    async fn two_step_with_nothing_installed_is_the_providers_vectors_with_no_rerank() {
        let s = setup(TINY_SOURCE_IDENTITY, false);
        let question = two_step(&s.backend).await.unwrap();
        assert_eq!(question.stored, vec![stored_vector(0), stored_vector(1)]);
        assert_eq!(question.search, None);
        assert!(!question.local);
    }

    #[tokio::test]
    async fn two_step_provider_up_is_its_vector_and_that_vector_shrunk() {
        let s = setup(TINY_SOURCE_IDENTITY, true);
        let assets = space();
        let tiny = assets.space_storing(TINY_SOURCE_IDENTITY).unwrap();
        let question = two_step(&s.backend).await.unwrap();
        assert!(!question.local);
        assert_eq!(question.stored, vec![stored_vector(0), stored_vector(1)]);
        let search = question.search.unwrap();
        assert!(close(&search[1], &tiny.shrink(&stored_vector(1)).unwrap()));
        assert_eq!(s.provider.calls(), 1);
        assert!(s.local.roles.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn two_step_provider_down_is_the_local_vector_lifted_and_rotated() {
        let s = setup(TINY_SOURCE_IDENTITY, true);
        s.provider.failing.store(true, Ordering::SeqCst);
        let assets = space();
        let tiny = assets.space_storing(TINY_SOURCE_IDENTITY).unwrap();
        let question = two_step(&s.backend).await.unwrap();
        assert!(question.local);
        assert_eq!(question.stored[0].len(), TINY_STORED_DIM);
        assert!(close(
            &question.stored[0],
            &tiny.lift(&local_vector()).unwrap()
        ));
        let search = question.search.unwrap();
        let rotated = tiny.rotate(&local_vector()).unwrap();
        assert!(close(&search[0], &rotated));
        // The first-pass form shrinks back to the re-rank form, as a lifted item does.
        assert!(close(&tiny.shrink(&question.stored[0]).unwrap(), &rotated));
        assert_eq!(*s.local.roles.lock().unwrap(), vec![EmbedRole::Query]);
    }

    #[tokio::test]
    async fn two_step_shares_the_question_breaker_with_search() {
        let s = setup(TINY_SOURCE_IDENTITY, true);
        s.provider.failing.store(true, Ordering::SeqCst);
        assert!(search(&s).await.local);
        assert!(two_step(&s.backend).await.unwrap().local);
        assert_eq!(
            s.provider.calls(),
            1,
            "the open breaker skipped the provider"
        );
    }

    #[tokio::test]
    async fn two_step_a_refused_request_is_the_callers_error() {
        let s = setup(TINY_SOURCE_IDENTITY, true);
        s.provider.answer_with_status(Some(400));
        assert!(two_step(&s.backend).await.is_err());
        s.provider.answer_with_status(None);
        assert!(
            !two_step(&s.backend).await.unwrap().local,
            "no breaker opened"
        );
        assert!(s.local.roles.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn two_step_for_a_provider_the_assets_dont_cover_passes_through() {
        let s = setup("vertex/text-embedding-005", true);
        s.provider.failing.store(true, Ordering::SeqCst);
        assert_eq!(
            two_step(&s.backend).await,
            Err("provider is down".to_owned())
        );
        assert!(s.local.roles.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn two_step_through_a_users_key_falls_back_with_that_keys_breaker() {
        let s = setup(TINY_SOURCE_IDENTITY, true);
        let users_key = FakeProvider::new(TINY_SOURCE_IDENTITY);
        users_key.failing.store(true, Ordering::SeqCst);
        let wrapped = s
            .backend
            .wrap_embeddings(Arc::clone(&users_key) as SharedLlmBackend);
        assert!(two_step(&*wrapped).await.unwrap().local);
        assert!(!two_step(&s.backend).await.unwrap().local);
        assert_eq!(s.provider.calls(), 1);
    }

    /// The production defaults: 10 s for a question, 60 s windows.
    const PROVIDER_TIMEOUT: Duration = Duration::from_secs(10);
    const BREAKER_OPEN: Duration = Duration::from_secs(60);
    /// A full tool-index batch, and the time it gets: 10 s + 256 × 0.1 s.
    const BATCH: usize = 256;
    const BATCH_TIMEOUT: Duration = Duration::from_millis(35_600);

    fn batch() -> Vec<String> {
        (0..BATCH).map(|i| format!("tool {i}")).collect()
    }

    async fn store(s: &Setup, texts: &[String]) -> StoredEmbeddings {
        s.backend
            .embed_for_storage(&call(), "m", texts)
            .await
            .unwrap()
    }

    async fn search(s: &Setup) -> SearchEmbeddings {
        s.backend
            .embed_for_search(&call(), "m", &texts(), EmbedRole::Query)
            .await
            .unwrap()
    }

    fn lifted_identity() -> String {
        space()
            .space_storing(TINY_SOURCE_IDENTITY)
            .unwrap()
            .lifted_identity()
            .to_owned()
    }

    #[test]
    fn a_storage_call_gets_the_provider_timeout_plus_time_per_text() {
        let s = setup_with(PROVIDER_TIMEOUT, BREAKER_OPEN);
        let fallback = s.backend.slot.current().unwrap();
        assert_eq!(fallback.storage_timeout(1), Duration::from_millis(10_100));
        assert_eq!(fallback.storage_timeout(BATCH), BATCH_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_but_healthy_storage_batch_is_stored_as_the_providers() {
        let s = setup_with(PROVIDER_TIMEOUT, BREAKER_OPEN);
        s.provider.answer_after(Duration::from_secs(12));
        let stored = store(&s, &batch()).await;
        assert_eq!(stored.identity, TINY_SOURCE_IDENTITY);
        assert_eq!(stored.vectors[1], stored_vector(1));

        s.provider.answer_after(Duration::ZERO);
        assert_eq!(
            store(&s, &texts()).await.identity,
            TINY_SOURCE_IDENTITY,
            "the storage breaker stayed closed"
        );
        assert!(!search(&s).await.local, "the search breaker stayed closed");
        assert_eq!(s.provider.calls(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_storage_batch_that_never_answers_is_lifted_after_its_scaled_timeout() {
        let s = setup_with(PROVIDER_TIMEOUT, BREAKER_OPEN);
        s.provider.answer_after(Duration::from_secs(3600));
        let started = tokio::time::Instant::now();
        let stored = store(&s, &batch()).await;
        let waited = started.elapsed();
        assert!(
            waited >= BATCH_TIMEOUT && waited < BATCH_TIMEOUT + Duration::from_millis(100),
            "waited {waited:?}"
        );
        assert_eq!(stored.identity, lifted_identity());
        assert_eq!(stored.vectors.len(), BATCH);

        s.provider.answer_after(Duration::ZERO);
        assert_eq!(
            store(&s, &texts()).await.identity,
            lifted_identity(),
            "the storage breaker is open: lifted without asking the provider"
        );
        assert_eq!(s.provider.calls(), 1);
        assert!(!search(&s).await.local, "the search breaker stayed closed");
        assert_eq!(s.provider.calls(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn after_a_storage_timeout_questions_still_reach_a_healthy_provider() {
        let s = setup_with(PROVIDER_TIMEOUT, BREAKER_OPEN);
        s.provider.answer_after(Duration::from_secs(3600));
        store(&s, &batch()).await;

        s.provider.answer_after(Duration::ZERO);
        let found = search(&s).await;
        assert!(!found.local);
        let assets = space();
        let tiny = assets.space_storing(TINY_SOURCE_IDENTITY).unwrap();
        assert!(close(
            &found.vectors[0],
            &tiny.shrink(&stored_vector(0)).unwrap()
        ));
    }

    #[tokio::test]
    async fn in_an_outage_each_kind_stops_asking_after_its_own_failure() {
        let s = setup_with(PROVIDER_TIMEOUT, BREAKER_OPEN);
        s.provider.failing.store(true, Ordering::SeqCst);

        assert_eq!(store(&s, &texts()).await.identity, lifted_identity());
        assert_eq!(store(&s, &texts()).await.identity, lifted_identity());
        assert_eq!(s.provider.calls(), 1, "the second batch didn't ask");

        assert!(search(&s).await.local);
        assert!(search(&s).await.local);
        assert_eq!(s.provider.calls(), 2, "one question asked, the next didn't");
    }

    /// The breakers read the system clock, not tokio's, so this one waits out a short window.
    #[tokio::test]
    async fn each_breaker_recovers_on_its_own_after_its_window() {
        let window = Duration::from_millis(50);
        let s = setup_with(Duration::from_millis(100), window);
        s.provider.failing.store(true, Ordering::SeqCst);
        assert_eq!(store(&s, &texts()).await.identity, lifted_identity());

        s.provider.failing.store(false, Ordering::SeqCst);
        assert!(!search(&s).await.local, "the search breaker never opened");
        assert_eq!(
            store(&s, &texts()).await.identity,
            lifted_identity(),
            "the storage breaker is still open"
        );
        assert_eq!(s.provider.calls(), 2);

        tokio::time::sleep(window + Duration::from_millis(20)).await;
        assert_eq!(store(&s, &texts()).await.identity, TINY_SOURCE_IDENTITY);
        assert_eq!(store(&s, &texts()).await.identity, TINY_SOURCE_IDENTITY);
        assert_eq!(s.provider.calls(), 4, "the storage breaker closed");
        assert!(!search(&s).await.local, "the search breaker is unchanged");
    }

    /// The most earlier messages one question compares (`PACMS_HISTORY_POOL_SIZE`'s default), and
    /// the time they get: 10 s + 150 × 0.1 s.
    const HISTORY: usize = 150;
    const HISTORY_TIMEOUT: Duration = Duration::from_secs(25);

    fn history_batch() -> Vec<String> {
        (0..HISTORY).map(|i| format!("message {i}")).collect()
    }

    async fn history(s: &Setup, texts: &[String]) -> SearchEmbeddings {
        s.backend
            .embed_history_for_search(&call(), "m", texts)
            .await
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_but_healthy_history_batch_is_the_providers_and_opens_no_breaker() {
        let s = setup_with(PROVIDER_TIMEOUT, BREAKER_OPEN);
        s.provider.answer_after(Duration::from_secs(12));
        let started = tokio::time::Instant::now();
        let found = history(&s, &history_batch()).await;
        assert_eq!(started.elapsed(), Duration::from_secs(12));
        assert!(!found.local);
        assert_eq!(found.vectors.len(), HISTORY);
        let assets = space();
        let tiny = assets.space_storing(TINY_SOURCE_IDENTITY).unwrap();
        assert!(close(
            &found.vectors[1],
            &tiny.shrink(&stored_vector(1)).unwrap()
        ));

        s.provider.answer_after(Duration::ZERO);
        assert!(
            !search(&s).await.local,
            "the question breaker stayed closed"
        );
        assert!(
            !history(&s, &texts()).await.local,
            "the history breaker stayed closed"
        );
        assert_eq!(s.provider.calls(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_history_batch_that_never_answers_goes_local_after_its_scaled_timeout() {
        let s = setup_with(PROVIDER_TIMEOUT, BREAKER_OPEN);
        s.provider.answer_after(Duration::from_secs(3600));
        let started = tokio::time::Instant::now();
        let found = history(&s, &history_batch()).await;
        let waited = started.elapsed();
        assert!(
            waited >= HISTORY_TIMEOUT && waited < HISTORY_TIMEOUT + Duration::from_millis(100),
            "waited {waited:?}"
        );
        assert!(found.local);
        assert_eq!(found.vectors.len(), HISTORY);
        assert_eq!(*s.local.roles.lock().unwrap(), vec![EmbedRole::Item]);
    }

    #[tokio::test]
    async fn a_failed_history_batch_leaves_questions_on_the_provider() {
        let s = setup_with(PROVIDER_TIMEOUT, BREAKER_OPEN);
        s.provider.failing.store(true, Ordering::SeqCst);
        assert!(history(&s, &texts()).await.local);

        s.provider.failing.store(false, Ordering::SeqCst);
        assert!(!search(&s).await.local, "the question breaker never opened");
        assert!(
            history(&s, &texts()).await.local,
            "the history breaker is open: local without asking the provider"
        );
        assert_eq!(s.provider.calls(), 2);
    }

    #[tokio::test]
    async fn while_the_question_breaker_is_open_history_goes_local_without_asking() {
        let s = setup_with(PROVIDER_TIMEOUT, BREAKER_OPEN);
        s.provider.failing.store(true, Ordering::SeqCst);
        assert!(search(&s).await.local);
        assert_eq!(s.provider.calls(), 1);

        s.provider.failing.store(false, Ordering::SeqCst);
        let found = history(&s, &history_batch()).await;
        assert!(found.local);
        assert_eq!(found.vectors.len(), HISTORY);
        assert_eq!(s.provider.calls(), 1, "the history batch didn't ask");
    }

    /// Log lines written on this thread while the guard lives.
    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Logs {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
        type Writer = Logs;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    impl Logs {
        fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
            let logs = Self::default();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_ansi(false)
                .finish();
            (logs, tracing::subscriber::set_default(subscriber))
        }

        fn lines(&self, level: &str) -> Vec<String> {
            String::from_utf8_lossy(&self.0.lock().unwrap())
                .lines()
                .filter(|line| line.contains(level))
                .map(str::to_owned)
                .collect()
        }
    }

    #[tokio::test]
    async fn a_rejected_key_access_or_model_falls_back_lifts_and_logs_an_error_once() {
        for status in [401, 403, 404] {
            let s = setup_with(PROVIDER_TIMEOUT, BREAKER_OPEN);
            let (logs, _guard) = Logs::capture();
            s.provider.answer_with_status(Some(status));

            assert!(search(&s).await.local, "{status}: search falls back");
            assert_eq!(
                store(&s, &texts()).await.identity,
                lifted_identity(),
                "{status}: storage lifts and saves"
            );
            assert_eq!(s.provider.calls(), 2, "{status}: one call per kind");
            assert!(search(&s).await.local);
            assert_eq!(store(&s, &texts()).await.identity, lifted_identity());
            assert_eq!(
                s.provider.calls(),
                2,
                "{status}: both breakers are open for the window"
            );

            let errors = logs.lines("ERROR");
            assert_eq!(errors.len(), 2, "{status}: one error per kind: {errors:?}");
            assert!(errors.iter().all(|line| line.contains(&status.to_string())
                && line.contains("key=\"platform\"")
                && !line.contains("sk-test-secret")));
        }
    }

    #[tokio::test]
    async fn a_users_rejected_key_is_named_in_the_error() {
        let s = setup_with(PROVIDER_TIMEOUT, BREAKER_OPEN);
        let users_key = FakeProvider::new(TINY_SOURCE_IDENTITY);
        users_key.answer_with_status(Some(401));
        let wrapped = s
            .backend
            .wrap_embeddings(Arc::clone(&users_key) as SharedLlmBackend);
        let (logs, _guard) = Logs::capture();
        let found = wrapped
            .embed_for_search(&call(), "m", &texts(), EmbedRole::Query)
            .await
            .unwrap();
        assert!(found.local);
        let errors = logs.lines("ERROR");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("key=\"user\"") && errors[0].contains("user_id=Some"));
    }

    #[tokio::test]
    async fn an_outage_falls_back_with_a_warning_not_an_error() {
        let s = setup_with(PROVIDER_TIMEOUT, BREAKER_OPEN);
        let (logs, _guard) = Logs::capture();
        s.provider.answer_with_status(Some(503));
        assert!(search(&s).await.local);
        assert_eq!(store(&s, &texts()).await.identity, lifted_identity());
        assert_eq!(logs.lines("WARN").len(), 2);
        assert!(logs.lines("ERROR").is_empty());
    }

    #[tokio::test]
    async fn a_refused_request_is_returned_and_opens_no_breaker() {
        for status in [400, 413, 422] {
            let s = setup_with(PROVIDER_TIMEOUT, BREAKER_OPEN);
            s.provider.answer_with_status(Some(status));
            let searched = s
                .backend
                .embed_for_search(&call(), "m", &texts(), EmbedRole::Query)
                .await;
            assert!(
                searched.is_err_and(|e| e.contains(&status.to_string())),
                "{status}: the caller gets the error"
            );
            let stored = s.backend.embed_for_storage(&call(), "m", &texts()).await;
            assert!(stored.is_err(), "{status}: nothing is lifted or saved");
            assert!(s.local.roles.lock().unwrap().is_empty(), "{status}");

            s.provider.answer_with_status(None);
            assert!(
                !search(&s).await.local,
                "{status}: the search breaker stayed closed"
            );
            assert_eq!(
                store(&s, &texts()).await.identity,
                TINY_SOURCE_IDENTITY,
                "{status}: the storage breaker stayed closed"
            );
        }
    }

    /// A user's key backend for `fingerprint`, answering with `status` (`None`: healthy), wrapped
    /// as each request wraps a new one.
    fn users_key(
        s: &Setup,
        fingerprint: u64,
        status: Option<u16>,
    ) -> (Arc<FakeProvider>, SharedLlmBackend) {
        let key = FakeProvider::for_key(fingerprint);
        key.answer_with_status(status);
        let wrapped = s
            .backend
            .wrap_embeddings(Arc::clone(&key) as SharedLlmBackend);
        (key, wrapped)
    }

    async fn search_with(backend: &SharedLlmBackend) -> SearchEmbeddings {
        backend
            .embed_for_search(&call(), "m", &texts(), EmbedRole::Query)
            .await
            .unwrap()
    }

    fn kept_keys(s: &Setup) -> usize {
        s.backend.slot.current().unwrap().kept_keys()
    }

    #[tokio::test]
    async fn a_users_key_keeps_its_breakers_between_requests() {
        let s = setup_with(PROVIDER_TIMEOUT, BREAKER_OPEN);
        let (logs, _guard) = Logs::capture();
        let (first_key, first_request) = users_key(&s, 7, Some(401));
        assert!(search_with(&first_request).await.local);
        assert_eq!(first_key.calls(), 1);

        let (second_key, second_request) = users_key(&s, 7, None);
        assert!(
            search_with(&second_request).await.local,
            "the next request is still in the key's window"
        );
        assert_eq!(
            second_key.calls(),
            0,
            "the next request didn't ask the provider"
        );
        assert_eq!(
            logs.lines("ERROR").len(),
            1,
            "one error for the window, not one per request"
        );
    }

    #[tokio::test]
    async fn each_users_key_and_the_platform_keep_their_own_breakers() {
        let s = setup_with(PROVIDER_TIMEOUT, BREAKER_OPEN);
        let (_, failing) = users_key(&s, 7, Some(503));
        assert!(search_with(&failing).await.local);

        let (other_key, other) = users_key(&s, 8, None);
        assert!(
            !search_with(&other).await.local,
            "another key's breakers are closed"
        );
        assert_eq!(other_key.calls(), 1);
        assert!(
            !search(&s).await.local,
            "the platform's breakers are closed"
        );
    }

    #[tokio::test]
    async fn a_backend_without_a_fingerprint_gets_breakers_for_its_request_only() {
        let s = setup_with(PROVIDER_TIMEOUT, BREAKER_OPEN);
        let failing = FakeProvider::new(TINY_SOURCE_IDENTITY);
        failing.answer_with_status(Some(503));
        let wrapped = s
            .backend
            .wrap_embeddings(Arc::clone(&failing) as SharedLlmBackend);
        assert!(search_with(&wrapped).await.local);

        let healthy = FakeProvider::new(TINY_SOURCE_IDENTITY);
        let wrapped = s
            .backend
            .wrap_embeddings(Arc::clone(&healthy) as SharedLlmBackend);
        assert!(!search_with(&wrapped).await.local);
        assert_eq!(healthy.calls(), 1);
        assert_eq!(kept_keys(&s), 0);
    }

    #[tokio::test]
    async fn when_the_map_is_full_idle_keys_make_room_and_open_ones_stay() {
        let s = setup_with_key_cap(2);
        let (_, failing) = users_key(&s, 1, Some(503));
        assert!(search_with(&failing).await.local, "key 1's breakers open");
        let (_, healthy) = users_key(&s, 2, None);
        assert!(!search_with(&healthy).await.local, "key 2's stay idle");
        assert_eq!(kept_keys(&s), 2);

        let (_, third) = users_key(&s, 3, Some(503));
        assert!(search_with(&third).await.local, "key 3's breakers open");
        assert_eq!(kept_keys(&s), 2);
        let (key_three, third_again) = users_key(&s, 3, None);
        assert!(
            search_with(&third_again).await.local,
            "idle key 2 made room, so key 3's open breakers were kept"
        );
        assert_eq!(key_three.calls(), 0);

        let (key_one, again) = users_key(&s, 1, None);
        assert!(
            search_with(&again).await.local,
            "key 1's open breakers were kept"
        );
        assert_eq!(key_one.calls(), 0);
    }

    #[tokio::test]
    async fn when_every_kept_key_is_open_a_new_key_gets_breakers_for_its_request_only() {
        let s = setup_with_key_cap(1);
        let (_, failing) = users_key(&s, 1, Some(503));
        assert!(search_with(&failing).await.local);

        let (_, second) = users_key(&s, 2, Some(503));
        assert!(search_with(&second).await.local);
        assert_eq!(kept_keys(&s), 1, "the map stays at its limit");

        let (key_two, again) = users_key(&s, 2, None);
        assert!(
            !search_with(&again).await.local,
            "key 2's breakers lived for its request only"
        );
        assert_eq!(key_two.calls(), 1);
    }

    /// Searches arriving together after a window send one probe to the provider; the others go
    /// to the local model at once instead of each waiting on a provider that may still hang.
    #[tokio::test]
    async fn after_a_window_one_call_probes_and_the_others_stay_local() {
        let window = Duration::from_millis(50);
        let s = setup_with(Duration::from_secs(1), window);
        s.provider.failing.store(true, Ordering::SeqCst);
        assert!(search(&s).await.local);
        assert_eq!(s.provider.calls(), 1);

        tokio::time::sleep(window + Duration::from_millis(20)).await;
        s.provider.failing.store(false, Ordering::SeqCst);
        s.provider.answer_after(Duration::from_millis(200));
        let (probe, second, third) = tokio::join!(search(&s), search(&s), search(&s));
        assert!(
            !probe.local,
            "the probe waited for the provider and got its answer"
        );
        assert!(second.local && third.local, "the others didn't wait");
        assert_eq!(s.provider.calls(), 2, "one probe, not one call per search");

        s.provider.answer_after(Duration::ZERO);
        assert!(!search(&s).await.local, "the probe closed the breaker");
        assert_eq!(s.provider.calls(), 3);
    }
}
