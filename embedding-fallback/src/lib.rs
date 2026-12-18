//! Keeps embedding search working while the embedding provider is down.
//!
//! An [`EmbeddingFallback`] holds verified assets and a local model. For a provider whose space
//! the assets cover, its embedding calls follow four rules:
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
//! question, plus [`nasiko_config::STORAGE_TIME_PER_TEXT`] for each item in a batch (items to
//! store, or earlier messages compared with a question), so a large batch on a healthy provider is
//! never taken for an outage. After that, calls of the same kind (questions, history batches, or
//! items to store) go straight to the local model for the breaker's window; each kind has its own
//! breaker, so a slow batch never moves questions to the local model. A history batch also goes
//! straight to the local model while the question breaker is open: the provider is known to be
//! down, and the batch would only wait to find out again.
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
//!
//! The provider is anything that implements [`EmbeddingProvider`]; whose key it embeds with is a
//! [`KeyOwner`].
//!
//! A provider that answers a covered identity at another width than the assets were fitted to
//! (something between us and it serves another model under that name, or asks for fewer
//! dimensions) gets an error naming both widths, logged once, whether the vectors were for a
//! question or to store: they could neither be shrunk nor searched beside the provider's own.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use nasiko_config::{EmbeddingFallbackConfig, embedding_storage_timeout};
use nasiko_embedder::{
    Breaker, EmbedFailure, EmbedFailureKind, EmbedRole, EmbeddingAssets, LocalModel, ProviderSpace,
    SearchEmbeddings, StoredEmbeddings, TwoStepSearchEmbeddings,
};
use tokio::sync::Semaphore;
use uuid::Uuid;

/// Most users' keys whose breakers are kept between requests. When the map is full, keys whose
/// breakers are idle make room first; past that, a key gets breakers for its request only.
const MAX_KEY_BREAKERS: usize = 10_000;

/// The provider's embedding call, as the fallback asks it.
#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    /// `texts` embedded by the provider, in input order; a failure sorted by what it means.
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbedFailure>;
}

/// One breaker per call kind, so a failure of one kind never moves another to the local model.
pub struct Breakers {
    search: Breaker,
    /// Batches of earlier messages compared with a question
    /// ([`EmbeddingFallback::embed_history_for_search`]).
    history: Breaker,
    storage: Breaker,
}

impl Breakers {
    fn new(open_for: Duration) -> Self {
        Self {
            search: Breaker::new(open_for),
            history: Breaker::new(open_for),
            storage: Breaker::new(open_for),
        }
    }

    /// All idle: closed, or past their window with no probe out. Idle breakers act exactly as new
    /// ones, so dropping them loses nothing.
    fn idle(&self) -> bool {
        self.search.is_idle() && self.history.is_idle() && self.storage.is_idle()
    }
}

/// Which search call is asking: a question, or a batch of earlier messages compared with one.
#[derive(Clone, Copy)]
enum SearchCall {
    Question,
    History,
}

impl SearchCall {
    /// The call kind a failure log names.
    fn label(self) -> &'static str {
        match self {
            Self::Question => "search",
            Self::History => "history",
        }
    }
}

/// Whose key a call embeds with: which breakers it runs under, and whom a failure log names.
#[derive(Clone, Copy)]
pub enum KeyOwner<'a> {
    /// The platform's key, under the fallback's own breakers.
    Platform,
    /// A user's own key, under its breakers from [`EmbeddingFallback::breakers_for_key`].
    User {
        breakers: &'a Breakers,
        user_id: Uuid,
    },
}

/// The verified assets, the local model, and when to use it.
pub struct EmbeddingFallback {
    assets: EmbeddingAssets,
    local_model: Arc<dyn LocalModel>,
    /// Local-model runs at once, one per CPU: in an outage every search lands on the model, and
    /// more runs than cores only queue on the blocking pool, crowding out its other work.
    local_runs: Arc<Semaphore>,
    /// The platform provider's breakers. A user's own key has its own, kept in `key_breakers`, so
    /// one failing key never sends everyone else's calls to the local model.
    breakers: Breakers,
    /// Each user key's breakers, by its credential fingerprint, kept between requests: a key that
    /// failed stays on the local model for its window, however many requests follow.
    key_breakers: Mutex<HashMap<u64, Arc<Breakers>>>,
    max_key_breakers: usize,
    breaker_open: Duration,
    provider_timeout: Duration,
    /// Whether a provider answering at the wrong width was already logged.
    wrong_width_logged: AtomicBool,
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

    /// [`Self::new`] with the provider timeout and breaker window given directly.
    pub fn with_timings(
        assets: EmbeddingAssets,
        local_model: Arc<dyn LocalModel>,
        provider_timeout: Duration,
        breaker_open: Duration,
    ) -> Self {
        let cpus = std::thread::available_parallelism().map_or(1, |cpus| cpus.get());
        Self {
            assets,
            local_model,
            local_runs: Arc::new(Semaphore::new(cpus)),
            breakers: Breakers::new(breaker_open),
            key_breakers: Mutex::new(HashMap::new()),
            max_key_breakers: MAX_KEY_BREAKERS,
            breaker_open,
            provider_timeout,
            wrong_width_logged: AtomicBool::new(false),
        }
    }

    /// Keeps at most `max` users' keys' breakers, for tests of a full map.
    #[cfg(any(test, feature = "testing"))]
    pub fn with_max_key_breakers(mut self, max: usize) -> Self {
        self.max_key_breakers = max;
        self
    }

    /// Runs the local model at most `runs` at once, for tests of the cap.
    #[cfg(test)]
    fn with_local_runs(mut self, runs: usize) -> Self {
        self.local_runs = Arc::new(Semaphore::new(runs));
        self
    }

    /// The space of the provider identity `identity` stores under, if the assets cover it.
    pub fn space(&self, identity: &str) -> Option<&ProviderSpace> {
        self.assets.space_storing(identity)
    }

    /// The breakers of the key with this fingerprint, kept between requests; new ones, for this
    /// request only, without a fingerprint or when every kept key is still in a window.
    pub fn breakers_for_key(&self, fingerprint: Option<u64>) -> Arc<Breakers> {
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

    /// How many users' keys' breakers are kept, for tests.
    #[cfg(any(test, feature = "testing"))]
    pub fn kept_keys(&self) -> usize {
        self.key_breakers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// How long storing `texts` items may take before the provider counts as down.
    pub fn storage_timeout(&self, texts: usize) -> Duration {
        embedding_storage_timeout(self.provider_timeout, texts)
    }

    fn breakers<'a>(&'a self, key: KeyOwner<'a>) -> &'a Breakers {
        match key {
            KeyOwner::Platform => &self.breakers,
            KeyOwner::User { breakers, .. } => breakers,
        }
    }

    async fn ask_provider(
        &self,
        breaker: &Breaker,
        timeout: Duration,
        provider: &dyn EmbeddingProvider,
        texts: &[String],
    ) -> ProviderAnswer {
        if !breaker.should_try_provider() {
            return ProviderAnswer::Skipped;
        }
        match tokio::time::timeout(timeout, provider.embed(texts)).await {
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
    /// Waits for a free slot (one per CPU), held until the run ends, even if the caller stops
    /// waiting for it.
    pub async fn local_vectors(
        &self,
        texts: &[String],
        role: EmbedRole,
    ) -> Result<Vec<Vec<f32>>, String> {
        let slot = Arc::clone(&self.local_runs)
            .acquire_owned()
            .await
            .map_err(|error| format!("local embedding unavailable: {error}"))?;
        let model = Arc::clone(&self.local_model);
        let texts = texts.to_vec();
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            model.embed(&texts, role)
        })
        .await
        .map_err(|error| format!("local embedding task failed: {error}"))?
        .map_err(|error| error.to_string())
    }

    /// The space for `identity`, or an error for one the assets don't cover.
    fn covered(&self, identity: &str) -> Result<&ProviderSpace, String> {
        self.space(identity)
            .ok_or_else(|| format!("the embedding fallback doesn't cover {identity}"))
    }

    /// Logs a provider failure that moved `calls` (questions, or items to store) to the local
    /// model. The breaker then skips the provider for the rest of its window, so this logs at most
    /// once per window and call kind. Our setup being wrong won't pass on its own, so it's an
    /// error, naming whose key failed.
    fn log_failure(
        &self,
        identity: &str,
        owner: KeyOwner<'_>,
        calls: &'static str,
        failure: &EmbedFailure,
    ) {
        let (key, user_id) = match owner {
            KeyOwner::Platform => ("platform", None),
            KeyOwner::User { user_id, .. } => ("user", Some(user_id)),
        };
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

    /// `texts` to search with: the provider's vectors, or the local model's when the provider is
    /// down. A request the provider refused is the caller's error.
    ///
    /// A question waits the provider timeout, under the question breaker. A history batch waits
    /// as long as storing that many items would, under its own breaker, so a slow batch on a
    /// healthy provider never moves questions to the local model; and while the question breaker
    /// is open the provider is known to be down, so the batch goes to the local model at once
    /// rather than wait to find out again.
    async fn question_vectors(
        &self,
        provider: &dyn EmbeddingProvider,
        owner: KeyOwner<'_>,
        identity: &str,
        texts: &[String],
        role: EmbedRole,
        call: SearchCall,
    ) -> Result<QuestionVectors, String> {
        let breakers = self.breakers(owner);
        let answer = match call {
            SearchCall::Question => {
                self.ask_provider(&breakers.search, self.provider_timeout, provider, texts)
                    .await
            }
            SearchCall::History if !breakers.search.is_idle() => ProviderAnswer::Skipped,
            SearchCall::History => {
                self.ask_provider(
                    &breakers.history,
                    self.storage_timeout(texts.len()),
                    provider,
                    texts,
                )
                .await
            }
        };
        match answer {
            ProviderAnswer::Vectors(vectors) => Ok(QuestionVectors::Provider(vectors)),
            ProviderAnswer::Refused(message) => {
                self.log_refusal(identity, call.label(), &message);
                Err(message)
            }
            answer => {
                if let ProviderAnswer::Failed(failure) = &answer {
                    self.log_failure(identity, owner, call.label(), failure);
                }
                Ok(QuestionVectors::Local(
                    self.local_vectors(texts, role).await?,
                ))
            }
        }
    }

    /// `texts` as vectors to search the 384 space with, for a provider `identity` the assets
    /// cover: the provider's shrunk, or, with it down, the local model's rotated.
    pub async fn embed_for_search(
        &self,
        provider: &dyn EmbeddingProvider,
        owner: KeyOwner<'_>,
        identity: &str,
        texts: &[String],
        role: EmbedRole,
    ) -> Result<SearchEmbeddings, String> {
        let space = self.covered(identity)?;
        let vectors = self
            .question_vectors(provider, owner, identity, texts, role, SearchCall::Question)
            .await?;
        self.in_search_space(space, identity, vectors)
    }

    /// Earlier messages to compare with a question, as items in the same space as
    /// [`Self::embed_for_search`], but as a batch: it waits for the provider as long as storing
    /// them would, and its failures open its own breaker, never the questions'. While the
    /// questions' breaker is open it goes straight to the local model.
    pub async fn embed_history_for_search(
        &self,
        provider: &dyn EmbeddingProvider,
        owner: KeyOwner<'_>,
        identity: &str,
        texts: &[String],
    ) -> Result<SearchEmbeddings, String> {
        let space = self.covered(identity)?;
        let vectors = self
            .question_vectors(
                provider,
                owner,
                identity,
                texts,
                EmbedRole::Item,
                SearchCall::History,
            )
            .await?;
        self.in_search_space(space, identity, vectors)
    }

    /// The provider's vectors shrunk into `space`, or the local model's rotated into it.
    fn in_search_space(
        &self,
        space: &ProviderSpace,
        identity: &str,
        vectors: QuestionVectors,
    ) -> Result<SearchEmbeddings, String> {
        match vectors {
            QuestionVectors::Provider(vectors) => {
                self.check_width(space, identity, &vectors)?;
                Ok(SearchEmbeddings {
                    vectors: each(&vectors, |v| space.shrink(v))?,
                    local: false,
                })
            }
            QuestionVectors::Local(vectors) => Ok(SearchEmbeddings {
                vectors: each(&vectors, |v| space.rotate(v))?,
                local: true,
            }),
        }
    }

    /// The provider up: its own vectors for the first pass, shrunk for the re-rank. Down: the local
    /// vectors lifted to the stored width for the first pass (`P⁺ · R · a`, as a lifted item is
    /// stored), rotated for the re-rank. One call either way, under the question breaker.
    pub async fn embed_for_two_step_search(
        &self,
        provider: &dyn EmbeddingProvider,
        owner: KeyOwner<'_>,
        identity: &str,
        texts: &[String],
        role: EmbedRole,
    ) -> Result<TwoStepSearchEmbeddings, String> {
        let space = self.covered(identity)?;
        match self
            .question_vectors(provider, owner, identity, texts, role, SearchCall::Question)
            .await?
        {
            QuestionVectors::Provider(vectors) => {
                self.check_width(space, identity, &vectors)?;
                Ok(TwoStepSearchEmbeddings {
                    search: Some(each(&vectors, |v| space.shrink(v))?),
                    stored: vectors,
                    local: false,
                })
            }
            QuestionVectors::Local(vectors) => Ok(TwoStepSearchEmbeddings {
                stored: each(&vectors, |v| space.lift(v))?,
                search: Some(each(&vectors, |v| space.rotate(v))?),
                local: true,
            }),
        }
    }

    /// `texts` as vectors to store, for a provider `identity` the assets cover: the provider's
    /// under `identity`, or, with it down, the local model's lifted, under the lifted identity.
    pub async fn embed_for_storage(
        &self,
        provider: &dyn EmbeddingProvider,
        owner: KeyOwner<'_>,
        identity: &str,
        texts: &[String],
    ) -> Result<StoredEmbeddings, String> {
        let space = self.covered(identity)?;
        match self
            .ask_provider(
                &self.breakers(owner).storage,
                self.storage_timeout(texts.len()),
                provider,
                texts,
            )
            .await
        {
            ProviderAnswer::Vectors(vectors) => {
                self.check_width(space, identity, &vectors)?;
                Ok(StoredEmbeddings {
                    vectors,
                    identity: identity.to_owned(),
                })
            }
            ProviderAnswer::Refused(message) => {
                self.log_refusal(identity, "storage", &message);
                Err(message)
            }
            answer => {
                if let ProviderAnswer::Failed(failure) = &answer {
                    self.log_failure(identity, owner, "storage", failure);
                }
                let vectors = self.local_vectors(texts, EmbedRole::Item).await?;
                Ok(StoredEmbeddings {
                    vectors: each(&vectors, |v| space.lift(v))?,
                    identity: space.lifted_identity().to_owned(),
                })
            }
        }
    }
}

impl EmbeddingFallback {
    /// An error naming both widths when the provider's `vectors` for `identity` aren't the width
    /// `space` was fitted to, logged once. Its breaker still records a success: the provider
    /// answered, and the local model would not help, since the vectors already stored under
    /// `identity` are of the same wrong width.
    fn check_width(
        &self,
        space: &ProviderSpace,
        identity: &str,
        vectors: &[Vec<f32>],
    ) -> Result<(), String> {
        let expected = space.stored_dim();
        let Some(actual) = vectors.iter().map(Vec::len).find(|&n| n != expected) else {
            return Ok(());
        };
        let message = format!(
            "the embedding provider returned {actual}-wide vectors for {identity}, which is \
             {expected} wide: something serves another model under that name; point it at the \
             provider itself, or set EMBEDDING_FALLBACK=false to use its vectors as they are"
        );
        if !self.wrong_width_logged.swap(true, Ordering::Relaxed) {
            tracing::error!("{message}");
        }
        Err(message)
    }
}

/// Where the installed [`EmbeddingFallback`] lives, shared by everything that embeds through it.
/// Empty until a binary that carries the assets installs one.
#[derive(Default)]
pub struct EmbeddingFallbackSlot(RwLock<Option<Arc<EmbeddingFallback>>>);

impl EmbeddingFallbackSlot {
    pub fn install(&self, fallback: EmbeddingFallback) {
        *self.0.write().expect("embedding fallback lock poisoned") = Some(Arc::new(fallback));
    }

    /// The installed fallback, if any.
    pub fn current(&self) -> Option<Arc<EmbeddingFallback>> {
        self.0
            .read()
            .expect("embedding fallback lock poisoned")
            .clone()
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use nasiko_embedder::LocalModelError;
    use nasiko_embedder::testing::{TINY_DIM, TINY_SOURCE_IDENTITY, TINY_STORED_DIM, tiny_assets};

    use super::*;

    /// A local model that takes a while per call and records how many calls ran at once.
    #[derive(Default)]
    struct Slow {
        running: AtomicUsize,
        most_at_once: AtomicUsize,
    }

    impl LocalModel for Slow {
        fn embed(&self, texts: &[String], _: EmbedRole) -> Result<Vec<Vec<f32>>, LocalModelError> {
            let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.most_at_once.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(50));
            self.running.fetch_sub(1, Ordering::SeqCst);
            Ok(texts.iter().map(|_| vec![1.0]).collect())
        }
    }

    #[tokio::test]
    async fn the_local_model_runs_at_most_its_slots_at_once() {
        let model = Arc::new(Slow::default());
        let fallback = Arc::new(
            EmbeddingFallback::with_timings(
                tiny_assets(),
                Arc::clone(&model) as Arc<dyn LocalModel>,
                Duration::from_secs(1),
                Duration::from_secs(1),
            )
            .with_local_runs(2),
        );
        let mut calls = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let fallback = Arc::clone(&fallback);
            calls.spawn(async move {
                fallback
                    .local_vectors(&["a text".to_owned()], EmbedRole::Item)
                    .await
            });
        }
        while let Some(call) = calls.join_next().await {
            assert_eq!(call.expect("joins").expect("embeds"), vec![vec![1.0]]);
        }
        assert_eq!(model.most_at_once.load(Ordering::SeqCst), 2);
    }

    const PROVIDER_TIMEOUT: Duration = Duration::from_secs(10);
    const BREAKER_OPEN: Duration = Duration::from_secs(60);

    /// A provider that answers, fails with an HTTP status, or takes a set time, on demand, and
    /// counts its calls.
    #[derive(Default)]
    struct FakeProvider {
        status: Mutex<Option<u16>>,
        delay: Mutex<Duration>,
        calls: AtomicUsize,
    }

    impl FakeProvider {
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

    #[async_trait]
    impl EmbeddingProvider for FakeProvider {
        async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbedFailure> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let delay = *self.delay.lock().unwrap();
            tokio::time::sleep(delay).await;
            if let Some(status) = *self.status.lock().unwrap() {
                return Err(EmbedFailure::new(
                    EmbedFailureKind::from_status(status),
                    format!("provider returned {status}"),
                ));
            }
            Ok(texts.iter().map(|_| vec![0.5; TINY_STORED_DIM]).collect())
        }
    }

    /// A local model that answers at once and counts its calls.
    #[derive(Default)]
    struct CountingLocal {
        calls: AtomicUsize,
    }

    impl LocalModel for CountingLocal {
        fn embed(&self, texts: &[String], _: EmbedRole) -> Result<Vec<Vec<f32>>, LocalModelError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(texts.iter().map(|_| vec![0.5; TINY_DIM]).collect())
        }
    }

    struct Setup {
        provider: FakeProvider,
        local: Arc<CountingLocal>,
        fallback: EmbeddingFallback,
    }

    fn setup() -> Setup {
        let local = Arc::new(CountingLocal::default());
        let fallback = EmbeddingFallback::with_timings(
            tiny_assets(),
            Arc::clone(&local) as Arc<dyn LocalModel>,
            PROVIDER_TIMEOUT,
            BREAKER_OPEN,
        );
        Setup {
            provider: FakeProvider::default(),
            local,
            fallback,
        }
    }

    fn texts(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("text {i}")).collect()
    }

    impl Setup {
        fn local_calls(&self) -> usize {
            self.local.calls.load(Ordering::SeqCst)
        }

        async fn question(&self) -> Result<SearchEmbeddings, String> {
            self.fallback
                .embed_for_search(
                    &self.provider,
                    KeyOwner::Platform,
                    TINY_SOURCE_IDENTITY,
                    &texts(1),
                    EmbedRole::Query,
                )
                .await
        }

        async fn history(&self) -> SearchEmbeddings {
            self.fallback
                .embed_history_for_search(
                    &self.provider,
                    KeyOwner::Platform,
                    TINY_SOURCE_IDENTITY,
                    &texts(4),
                )
                .await
                .expect("a history batch is embedded")
        }

        async fn save(&self, n: usize) -> Result<StoredEmbeddings, String> {
            self.fallback
                .embed_for_storage(
                    &self.provider,
                    KeyOwner::Platform,
                    TINY_SOURCE_IDENTITY,
                    &texts(n),
                )
                .await
        }

        fn lifted_identity(&self) -> &str {
            self.fallback
                .space(TINY_SOURCE_IDENTITY)
                .expect("the tiny assets cover their provider")
                .lifted_identity()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_provider_that_never_answers_sends_the_next_question_local_without_asking() {
        let s = setup();
        s.provider.answer_after(Duration::from_secs(3600));

        assert!(s.question().await.unwrap().local, "local after the timeout");
        assert_eq!(s.provider.calls(), 1);

        assert!(s.question().await.unwrap().local);
        assert_eq!(s.provider.calls(), 1, "the open breaker skips the provider");
    }

    #[tokio::test(start_paused = true)]
    async fn after_the_window_one_question_probes_the_provider_and_the_others_stay_local() {
        let s = setup();
        s.provider.answer_with_status(Some(503));
        assert!(s.question().await.unwrap().local);
        s.provider.answer_with_status(None);

        tokio::time::advance(BREAKER_OPEN - Duration::from_secs(1)).await;
        assert!(s.question().await.unwrap().local, "still inside the window");
        assert_eq!(s.provider.calls(), 1);

        tokio::time::advance(Duration::from_secs(1)).await;
        s.provider.answer_after(Duration::from_secs(1));
        let (a, b) = tokio::join!(s.question(), s.question());
        let local = [a.unwrap().local, b.unwrap().local];
        assert_eq!(
            local.iter().filter(|&&l| l).count(),
            1,
            "one probes, the other stays local: {local:?}"
        );
        assert_eq!(s.provider.calls(), 2);

        assert!(!s.question().await.unwrap().local, "the probe closed it");
        assert_eq!(s.provider.calls(), 3);
    }

    #[tokio::test]
    async fn a_request_the_provider_refuses_is_the_callers_error_and_opens_no_breaker() {
        let s = setup();
        s.provider.answer_with_status(Some(400));
        assert!(s.save(2).await.unwrap_err().contains("400"));
        assert!(s.question().await.unwrap_err().contains("400"));
        assert_eq!(s.local_calls(), 0, "nothing lifted in its place");

        s.provider.answer_with_status(None);
        assert_eq!(s.save(2).await.unwrap().identity, TINY_SOURCE_IDENTITY);
        assert!(!s.question().await.unwrap().local);
        assert_eq!(
            s.provider.calls(),
            4,
            "the next calls still ask the provider"
        );
    }

    #[tokio::test]
    async fn in_an_outage_a_save_is_the_local_vector_lifted_under_the_lifted_identity() {
        let s = setup();
        s.provider.answer_with_status(Some(503));
        let saved = s.save(2).await.unwrap();
        assert_eq!(saved.identity, s.lifted_identity());
        assert_eq!(saved.vectors.len(), 2);
        assert!(saved.vectors.iter().all(|v| v.len() == TINY_STORED_DIM));
        assert_eq!(s.local_calls(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_batch_waits_for_the_provider_longer_the_more_texts_it_holds() {
        let s = setup();
        assert_eq!(
            s.fallback.storage_timeout(32),
            PROVIDER_TIMEOUT + Duration::from_millis(3200)
        );
        s.provider
            .answer_after(PROVIDER_TIMEOUT + Duration::from_secs(3));

        let saved = s.save(32).await.unwrap();
        assert_eq!(saved.identity, TINY_SOURCE_IDENTITY, "32 texts wait 13.2 s");
        assert!(s.question().await.unwrap().local, "a question waits 10 s");
        let saved = s.save(2).await.unwrap();
        assert_eq!(saved.identity, s.lifted_identity(), "2 texts wait 10.2 s");
    }

    #[tokio::test]
    async fn a_history_batch_goes_local_without_asking_while_the_question_breaker_is_open() {
        let s = setup();
        s.provider.answer_with_status(Some(503));
        assert!(s.question().await.unwrap().local);
        s.provider.answer_with_status(None);

        assert!(s.history().await.local);
        assert_eq!(s.provider.calls(), 1, "the provider is known to be down");
    }

    #[tokio::test]
    async fn a_failed_history_batch_leaves_questions_on_the_provider() {
        let s = setup();
        s.provider.answer_with_status(Some(503));
        assert!(s.history().await.local);
        s.provider.answer_with_status(None);

        assert!(!s.question().await.unwrap().local);
        assert_eq!(s.provider.calls(), 2);
    }

    #[tokio::test]
    async fn a_users_failing_key_leaves_the_platform_key_on_the_provider() {
        let s = setup();
        let users_provider = FakeProvider::default();
        users_provider.answer_with_status(Some(503));
        let user_question = || async {
            let breakers = s.fallback.breakers_for_key(Some(7));
            let owner = KeyOwner::User {
                breakers: &breakers,
                user_id: Uuid::nil(),
            };
            s.fallback
                .embed_for_search(
                    &users_provider,
                    owner,
                    TINY_SOURCE_IDENTITY,
                    &texts(1),
                    EmbedRole::Query,
                )
                .await
                .unwrap()
        };

        assert!(user_question().await.local);
        assert!(
            !s.question().await.unwrap().local,
            "the platform key is unaffected"
        );

        users_provider.answer_with_status(None);
        assert!(
            user_question().await.local,
            "the user's key stays in its window"
        );
        assert_eq!(users_provider.calls(), 1);
    }
}
