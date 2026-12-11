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
//! A question for a search in two steps (a first pass over the stored vectors, then a re-rank in
//! the 384 space) gets both forms from the same call: the provider's vector and its shrink, or,
//! with the provider down, the local vector lifted (as an item would be stored) and rotated.
//!
//! "Down" means the call failed or took longer than its time limit: the provider timeout for a
//! question, plus [`STORAGE_TIME_PER_TEXT`] for each item stored, so a large batch on a healthy
//! provider is never taken for an outage. After that, calls of the same kind (questions, or items
//! to store) go straight to the local model for the breaker's window; each kind has its own
//! breaker, so a slow storage batch never moves questions to the local model. With nothing
//! installed, or for a provider the assets don't cover, every call passes through unchanged.
//!
//! What a failure means decides what happens next ([`EmbedFailureKind`]):
//!
//! - the provider is down (a timeout, a failed connection, 408, 409, 429 or a 5xx): the rules
//!   above, logged as a warning;
//! - our setup is wrong (401, 402, 403 or 404: a bad key, no access, an unknown model): the same
//!   rules, so search and storage keep working, but logged as an error, since it won't pass until
//!   someone fixes the key or the model;
//! - the provider refused this request (any other 4xx, such as an input that's too long): the
//!   caller gets the error, as without the fallback, and no breaker opens, so one bad request
//!   can't move everyone else's calls to the local model.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use nasiko_config::EmbeddingFallbackConfig;
use nasiko_embedder::{Breaker, EmbedRole, EmbeddingAssets, LocalModel, ProviderSpace};
use nasiko_orchestrator::llm_backend::{
    EmbedFailure, EmbedFailureKind, LlmBackend, LlmCallContext, LlmError, SearchEmbeddings,
    SharedLlmBackend, StoredEmbeddings, TwoStepSearchEmbeddings,
};

/// Extra time a storage call gets for each text, on top of the provider timeout. A healthy
/// provider took 4.6-7.8 s for a 256-text batch (about 0.03 s per text), so a full batch gets
/// 10 s + 25.6 s = 35.6 s before the provider counts as down.
pub const STORAGE_TIME_PER_TEXT: Duration = Duration::from_millis(100);

/// Most users' keys whose breakers are kept between requests. When the map is full, keys whose
/// breakers are idle make room first; past that, a key gets breakers for its request only.
const MAX_KEY_BREAKERS: usize = 10_000;

/// One breaker per call kind, so a failure of one kind never moves the other to the local model.
struct Breakers {
    search: Breaker,
    storage: Breaker,
}

impl Breakers {
    fn new(open_for: Duration) -> Self {
        Self {
            search: Breaker::new(open_for),
            storage: Breaker::new(open_for),
        }
    }

    /// Both idle: closed, or past their window with no probe out. Idle breakers act exactly as new
    /// ones, so dropping them loses nothing.
    fn idle(&self) -> bool {
        self.search.is_idle() && self.storage.is_idle()
    }
}

/// The verified assets, the local model, and when to use it.
pub struct EmbeddingFallback {
    assets: EmbeddingAssets,
    local_model: Arc<dyn LocalModel>,
    /// The platform provider's breakers. A backend wrapped through
    /// [`LlmBackend::wrap_embeddings`] (a user's own key) has its own, kept in `key_breakers`, so
    /// one failing key never sends everyone else's calls to the local model.
    breakers: Breakers,
    /// Each user key's breakers, by [`LlmBackend::credential_fingerprint`], kept between requests:
    /// a key that failed stays on the local model for its window, however many requests follow.
    key_breakers: Mutex<HashMap<u64, Arc<Breakers>>>,
    max_key_breakers: usize,
    breaker_open: Duration,
    provider_timeout: Duration,
}

/// What came of asking the provider.
enum ProviderAnswer {
    Vectors(Vec<Vec<f32>>),
    /// It's down, or our setup is wrong: it failed or timed out just now.
    Failed(EmbedFailure),
    /// It refused this request: the caller gets the error.
    Refused(String),
    /// It failed recently, so it wasn't asked.
    Skipped,
}

/// A question's vectors from one embedding call, before they are put into any space.
enum QuestionVectors {
    Provider(Vec<Vec<f32>>),
    /// The provider was down, so the local model made them.
    Local(Vec<Vec<f32>>),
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
            breakers: Breakers::new(breaker_open),
            key_breakers: Mutex::new(HashMap::new()),
            max_key_breakers: MAX_KEY_BREAKERS,
            breaker_open,
            provider_timeout,
        }
    }

    fn space(&self, identity: &str) -> Option<&ProviderSpace> {
        self.assets.space_storing(identity)
    }

    /// The breakers of the key with this fingerprint, kept between requests; new ones, for this
    /// request only, without a fingerprint or when every kept key is still in a window.
    fn breakers_for_key(&self, fingerprint: Option<u64>) -> Arc<Breakers> {
        let fresh = || Arc::new(Breakers::new(self.breaker_open));
        let Some(fingerprint) = fingerprint else {
            return fresh();
        };
        let mut kept = self
            .key_breakers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(breakers) = kept.get(&fingerprint) {
            return Arc::clone(breakers);
        }
        if kept.len() >= self.max_key_breakers {
            kept.retain(|_, breakers| !breakers.idle());
            if kept.len() >= self.max_key_breakers {
                return fresh();
            }
        }
        Arc::clone(kept.entry(fingerprint).or_insert_with(fresh))
    }

    #[cfg(test)]
    fn with_max_key_breakers(mut self, max: usize) -> Self {
        self.max_key_breakers = max;
        self
    }

    /// How long storing `texts` items may take before the provider counts as down.
    fn storage_timeout(&self, texts: usize) -> Duration {
        let per_text = u32::try_from(texts).unwrap_or(u32::MAX);
        self.provider_timeout
            .saturating_add(STORAGE_TIME_PER_TEXT.saturating_mul(per_text))
    }

    async fn ask_provider(
        &self,
        breaker: &Breaker,
        timeout: Duration,
        provider: &dyn LlmBackend,
        call: &LlmCallContext,
        model: &str,
        texts: &[String],
    ) -> ProviderAnswer {
        if !breaker.should_try_provider() {
            return ProviderAnswer::Skipped;
        }
        match tokio::time::timeout(timeout, provider.embed_sorted(call, model, texts)).await {
            Ok(Ok(vectors)) => {
                breaker.record_success();
                ProviderAnswer::Vectors(vectors)
            }
            // It answered, so it's up: the request was at fault, not the provider.
            Ok(Err(failure)) if failure.kind == EmbedFailureKind::Request => {
                breaker.record_success();
                ProviderAnswer::Refused(failure.message)
            }
            Ok(Err(failure)) => {
                breaker.record_failure();
                ProviderAnswer::Failed(failure)
            }
            Err(_) => {
                breaker.record_failure();
                ProviderAnswer::Failed(EmbedFailure::new(
                    EmbedFailureKind::Outage,
                    format!("no answer within {} s", timeout.as_secs_f32()),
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

    fn breakers<'a>(&'a self, fallback: &'a EmbeddingFallback) -> &'a Breakers {
        self.own_breakers.as_deref().unwrap_or(&fallback.breakers)
    }

    /// The installed fallback, if its assets cover `model`'s provider: the fallback and that
    /// provider's identity.
    fn covering(&self, model: &str) -> Option<(Arc<EmbeddingFallback>, String)> {
        let fallback = self.slot.current()?;
        let identity = self.inner.embedding_identity(model);
        fallback.space(&identity)?;
        Some((fallback, identity))
    }

    /// Logs a provider failure that moved `calls` (questions, or items to store) to the local
    /// model. The breaker then skips the provider for the rest of its window, so this logs at most
    /// once per window and call kind. Our setup being wrong won't pass on its own, so it's an
    /// error, naming whose key failed.
    fn log_failure(
        &self,
        identity: &str,
        call: &LlmCallContext,
        calls: &'static str,
        failure: &EmbedFailure,
    ) {
        let users_key = self.own_breakers.is_some();
        let key = if users_key { "user" } else { "platform" };
        let user_id = users_key.then_some(call.user_id);
        let reason = nasiko_utils::redact::redact_text(&failure.message);
        match failure.kind {
            EmbedFailureKind::Setup => tracing::error!(
                %identity, key, ?user_id, calls, %reason,
                "embedding provider rejected the key, its access or the model; using the local model until it's fixed"
            ),
            EmbedFailureKind::Outage | EmbedFailureKind::Request => tracing::warn!(
                %identity, key, ?user_id, calls, %reason,
                "embedding provider unavailable; using the local model"
            ),
        }
    }

    /// Logs a request the provider refused, which the caller gets as an error.
    fn log_refusal(&self, identity: &str, calls: &'static str, message: &str) {
        let reason = nasiko_utils::redact::redact_text(message);
        tracing::warn!(%identity, calls, %reason, "embedding provider refused the request");
    }

    /// `texts` as questions, under the question breaker: the provider's vectors, or the local
    /// model's when the provider is down. A request the provider refused is the caller's error.
    async fn question_vectors(
        &self,
        fallback: &EmbeddingFallback,
        identity: &str,
        call: &LlmCallContext,
        model: &str,
        texts: &[String],
        role: EmbedRole,
    ) -> Result<QuestionVectors, String> {
        match fallback
            .ask_provider(
                &self.breakers(fallback).search,
                fallback.provider_timeout,
                &*self.inner,
                call,
                model,
                texts,
            )
            .await
        {
            ProviderAnswer::Vectors(vectors) => Ok(QuestionVectors::Provider(vectors)),
            ProviderAnswer::Refused(message) => {
                self.log_refusal(identity, "search", &message);
                Err(message)
            }
            answer => {
                if let ProviderAnswer::Failed(failure) = &answer {
                    self.log_failure(identity, call, "search", failure);
                }
                Ok(QuestionVectors::Local(
                    fallback.local_vectors(texts, role).await?,
                ))
            }
        }
    }
}

/// Applies a space operation to every vector; the first one of the wrong width fails them all.
fn each<E: std::fmt::Display>(
    vectors: &[Vec<f32>],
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
        let space = fallback
            .space(&identity)
            .expect("covering checked the space");
        match self
            .question_vectors(&fallback, &identity, call, model, texts, role)
            .await?
        {
            QuestionVectors::Provider(vectors) => Ok(SearchEmbeddings {
                vectors: each(&vectors, |v| space.shrink(v))?,
                local: false,
            }),
            QuestionVectors::Local(vectors) => Ok(SearchEmbeddings {
                vectors: each(&vectors, |v| space.rotate(v))?,
                local: true,
            }),
        }
    }

    /// The provider up: its own vectors for the first pass, shrunk for the re-rank. Down: the local
    /// vectors lifted to the stored width for the first pass (`P⁺ · R · a`, as a lifted item is
    /// stored), rotated for the re-rank. One call either way, under the question breaker.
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
        let space = fallback
            .space(&identity)
            .expect("covering checked the space");
        match self
            .question_vectors(&fallback, &identity, call, model, texts, role)
            .await?
        {
            QuestionVectors::Provider(vectors) => Ok(TwoStepSearchEmbeddings {
                search: Some(each(&vectors, |v| space.shrink(v))?),
                stored: vectors,
                local: false,
            }),
            QuestionVectors::Local(vectors) => Ok(TwoStepSearchEmbeddings {
                stored: each(&vectors, |v| space.lift(v))?,
                search: Some(each(&vectors, |v| space.rotate(v))?),
                local: true,
            }),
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
            .ask_provider(
                &self.breakers(&fallback).storage,
                fallback.storage_timeout(texts.len()),
                &*self.inner,
                call,
                model,
                texts,
            )
            .await
        {
            ProviderAnswer::Vectors(vectors) => Ok(StoredEmbeddings { vectors, identity }),
            ProviderAnswer::Refused(message) => {
                self.log_refusal(&identity, "storage", &message);
                Err(message)
            }
            answer => {
                if let ProviderAnswer::Failed(failure) = &answer {
                    self.log_failure(&identity, call, "storage", failure);
                }
                let vectors = fallback.local_vectors(texts, EmbedRole::Item).await?;
                Ok(StoredEmbeddings {
                    vectors: each(&vectors, |v| space.lift(v))?,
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

    use nasiko_embedder::LocalModelError;
    use nasiko_embedder::testing::{TINY_DIM, TINY_SOURCE_IDENTITY, TINY_STORED_DIM, tiny_assets};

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
        s.backend
            .slot
            .current()
            .unwrap()
            .key_breakers
            .lock()
            .unwrap()
            .len()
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
