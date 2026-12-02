//! [`LlmBackend`] that keeps embedding search working while the embedding provider is down.
//!
//! [`FallbackBackend`] wraps the router backend. Once an [`EmbeddingFallback`] is installed in
//! its [`EmbeddingFallbackSlot`] (a binary that carries the model and matrices installs one at
//! startup), the embedding calls follow four rules for a provider whose space the assets cover:
//!
//! - a question, provider up: the provider's vector, shrunk to 384 numbers;
//! - a question, provider down: the local model's vector, rotated into the same space;
//! - an item to store, provider up: the provider's vector, as today;
//! - an item to store, provider down: the local vector lifted to the provider's width, under
//!   the space's lifted identity, so it is never re-embedded and shrinks back to its rotation.
//!
//! "Down" means the call failed or took longer than the timeout; after that, every call goes
//! straight to the local model for the breaker's window. With nothing installed, or for a
//! provider the assets don't cover, every call passes through unchanged.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use nasiko_config::EmbeddingFallbackConfig;
use nasiko_embedder::{Breaker, EmbedRole, EmbeddingAssets, LocalModel, ProviderSpace};
use nasiko_orchestrator::llm_backend::{
    LlmBackend, LlmCallContext, LlmError, SearchEmbeddings, SharedLlmBackend, StoredEmbeddings,
};

/// The verified assets, the local model, and when to use it.
pub struct EmbeddingFallback {
    assets: EmbeddingAssets,
    local_model: Arc<dyn LocalModel>,
    /// The platform provider's breaker. A backend wrapped through
    /// [`LlmBackend::wrap_embeddings`] (a user's own key) keeps its own, so one failing key never
    /// sends everyone else's calls to the local model.
    breaker: Breaker,
    breaker_open: Duration,
    provider_timeout: Duration,
}

/// What came of asking the provider.
enum ProviderAnswer {
    Vectors(Vec<Vec<f32>>),
    /// It failed or timed out just now.
    Failed(String),
    /// It failed recently, so it wasn't asked.
    Skipped,
}

impl EmbeddingFallback {
    pub fn new(
        assets: EmbeddingAssets,
        local_model: Arc<dyn LocalModel>,
        config: &EmbeddingFallbackConfig,
    ) -> Self {
        Self::with_timings(
            assets,
            local_model,
            config.provider_timeout,
            config.breaker_open,
        )
    }

    pub(crate) fn with_timings(
        assets: EmbeddingAssets,
        local_model: Arc<dyn LocalModel>,
        provider_timeout: Duration,
        breaker_open: Duration,
    ) -> Self {
        Self {
            assets,
            local_model,
            breaker: Breaker::new(breaker_open),
            breaker_open,
            provider_timeout,
        }
    }

    fn space(&self, identity: &str) -> Option<&ProviderSpace> {
        self.assets.space_storing(identity)
    }

    async fn ask_provider(
        &self,
        breaker: &Breaker,
        provider: &dyn LlmBackend,
        call: &LlmCallContext,
        model: &str,
        texts: &[String],
    ) -> ProviderAnswer {
        if !breaker.should_try_provider() {
            return ProviderAnswer::Skipped;
        }
        match tokio::time::timeout(self.provider_timeout, provider.embed(call, model, texts)).await
        {
            Ok(Ok(vectors)) => {
                breaker.record_success();
                ProviderAnswer::Vectors(vectors)
            }
            Ok(Err(error)) => {
                breaker.record_failure();
                ProviderAnswer::Failed(error)
            }
            Err(_) => {
                breaker.record_failure();
                ProviderAnswer::Failed(format!(
                    "no answer within {} s",
                    self.provider_timeout.as_secs_f32()
                ))
            }
        }
    }

    /// The local model's vectors, run on a blocking thread: a text takes milliseconds of CPU.
    async fn local_vectors(
        &self,
        texts: &[String],
        role: EmbedRole,
    ) -> Result<Vec<Vec<f32>>, String> {
        let model = Arc::clone(&self.local_model);
        let texts = texts.to_vec();
        tokio::task::spawn_blocking(move || model.embed(&texts, role))
            .await
            .map_err(|error| format!("local embedding task failed: {error}"))?
            .map_err(|error| error.to_string())
    }
}

/// Where the installed [`EmbeddingFallback`] lives, shared by every [`FallbackBackend`] of an
/// `AppState`. Empty until a binary that carries the assets installs one.
#[derive(Default)]
pub struct EmbeddingFallbackSlot(RwLock<Option<Arc<EmbeddingFallback>>>);

impl EmbeddingFallbackSlot {
    pub fn install(&self, fallback: EmbeddingFallback) {
        *self.0.write().expect("embedding fallback lock poisoned") = Some(Arc::new(fallback));
    }

    fn current(&self) -> Option<Arc<EmbeddingFallback>> {
        self.0
            .read()
            .expect("embedding fallback lock poisoned")
            .clone()
    }
}

/// The router backend, with the embedding fallback in front of its embedding calls.
pub struct FallbackBackend {
    inner: SharedLlmBackend,
    slot: Arc<EmbeddingFallbackSlot>,
    /// Set for a backend wrapped through [`LlmBackend::wrap_embeddings`]: its own breaker, so its
    /// failures don't open the platform's. `None` uses the installed fallback's.
    own_breaker: Option<Breaker>,
}

impl FallbackBackend {
    pub fn new(inner: SharedLlmBackend, slot: Arc<EmbeddingFallbackSlot>) -> Self {
        Self {
            inner,
            slot,
            own_breaker: None,
        }
    }

    fn breaker<'a>(&'a self, fallback: &'a EmbeddingFallback) -> &'a Breaker {
        self.own_breaker.as_ref().unwrap_or(&fallback.breaker)
    }

    /// The installed fallback, if its assets cover `model`'s provider: the fallback and that
    /// provider's identity.
    fn covering(&self, model: &str) -> Option<(Arc<EmbeddingFallback>, String)> {
        let fallback = self.slot.current()?;
        let identity = self.inner.embedding_identity(model);
        fallback.space(&identity)?;
        Some((fallback, identity))
    }
}

/// Applies a space operation to every vector; the first one of the wrong width fails them all.
fn each<E: std::fmt::Display>(
    vectors: Vec<Vec<f32>>,
    operation: impl Fn(&[f32]) -> Result<Vec<f32>, E>,
) -> Result<Vec<Vec<f32>>, String> {
    vectors
        .iter()
        .map(|vector| operation(vector).map_err(|error| error.to_string()))
        .collect()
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
        let space = fallback
            .space(&identity)
            .expect("covering checked the space");
        match fallback
            .ask_provider(self.breaker(&fallback), &*self.inner, call, model, texts)
            .await
        {
            ProviderAnswer::Vectors(vectors) => Ok(SearchEmbeddings {
                vectors: each(vectors, |v| space.shrink(v))?,
                local: false,
            }),
            answer => {
                if let ProviderAnswer::Failed(reason) = &answer {
                    tracing::warn!(%identity, %reason, "embedding provider unavailable; searching with the local model");
                }
                let vectors = fallback.local_vectors(texts, role).await?;
                Ok(SearchEmbeddings {
                    vectors: each(vectors, |v| space.rotate(v))?,
                    local: true,
                })
            }
        }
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
        let space = fallback
            .space(&identity)
            .expect("covering checked the space");
        match fallback
            .ask_provider(self.breaker(&fallback), &*self.inner, call, model, texts)
            .await
        {
            ProviderAnswer::Vectors(vectors) => Ok(StoredEmbeddings { vectors, identity }),
            answer => {
                if let ProviderAnswer::Failed(reason) = &answer {
                    tracing::warn!(%identity, %reason, "embedding provider unavailable; storing local vectors lifted to its width");
                }
                let vectors = fallback.local_vectors(texts, EmbedRole::Item).await?;
                Ok(StoredEmbeddings {
                    vectors: each(vectors, |v| space.lift(v))?,
                    identity: space.lifted_identity().to_owned(),
                })
            }
        }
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

    /// `other` behind the same installed fallback, with a breaker of its own: a user's key that
    /// fails opens only its own window.
    fn wrap_embeddings(&self, other: SharedLlmBackend) -> SharedLlmBackend {
        Arc::new(FallbackBackend {
            inner: other,
            slot: Arc::clone(&self.slot),
            own_breaker: self
                .slot
                .current()
                .map(|fallback| Breaker::new(fallback.breaker_open)),
        })
    }

    fn to_search_space(&self, identity: &str, stored: Vec<f32>) -> Option<Vec<f32>> {
        let fallback = self.slot.current();
        match fallback.as_deref().and_then(|f| f.space(identity)) {
            Some(space) => space.shrink(&stored).ok(),
            None => self.inner.to_search_space(identity, stored),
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

    use nasiko_embedder::LocalModelError;
    use nasiko_embedder::testing::{TINY_DIM, TINY_SOURCE_IDENTITY, TINY_STORED_DIM, tiny_assets};

    use super::*;

    /// A provider whose embeddings work, fail or hang on demand, and count their calls.
    struct FakeProvider {
        identity: String,
        failing: AtomicBool,
        hanging: AtomicBool,
        calls: AtomicUsize,
    }

    impl FakeProvider {
        fn new(identity: &str) -> Arc<Self> {
            Arc::new(Self {
                identity: identity.to_owned(),
                failing: AtomicBool::new(false),
                hanging: AtomicBool::new(false),
                calls: AtomicUsize::new(0),
            })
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
            if self.failing.load(Ordering::SeqCst) {
                return Err("provider is down".into());
            }
            Ok((0..texts.len()).map(stored_vector).collect())
        }

        fn embedding_identity(&self, _model: &str) -> String {
            self.identity.clone()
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
        let provider = FakeProvider::new(identity);
        let local = Arc::new(FakeLocalModel::default());
        let slot = Arc::new(EmbeddingFallbackSlot::default());
        if installed {
            slot.install(EmbeddingFallback::with_timings(
                tiny_assets(),
                Arc::clone(&local) as Arc<dyn LocalModel>,
                Duration::from_millis(100),
                Duration::from_secs(60),
            ));
        }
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
}
