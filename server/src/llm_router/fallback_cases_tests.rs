//! Every write/read case of the embedding fallback, through the agent store.
//!
//! An agent is saved with the provider up or down (written by the provider, or by the local model
//! and lifted), reloaded the way a server start reloads `agents.embedding`, and searched with a
//! question embedded by the provider or by the local model:
//!
//! | case | saved with | searched with |
//! |---|---|---|
//! | O→O, G→G | provider | provider |
//! | O→A, G→A | provider | local |
//! | A→O, A→G | local (lifted) | provider |
//! | A→A | local (lifted) | local |
//!
//! The local model here is perfectly aligned with the provider (its vector, rotated, is the
//! provider's shrunk vector), so every case must put the right agent first; what is tested is the
//! plumbing: which vector is stored under which identity, that a lifted row is reloaded without a
//! provider call, and that every question lands in the one index's space. The Gemini cases run the
//! tiny space relabelled as Gemini's.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use nasiko_embedder::testing::{
    TINY_DIM, TINY_ROTATED_FLOOR, TINY_SHRUNK_FLOOR, TINY_STORED_DIM, TinyAssets, sample_rotation,
};
use nasiko_embedder::{EmbedRole, EmbeddingAssets, LocalModel, LocalModelError};
use nasiko_orchestrator::AgentCard;
use nasiko_orchestrator::llm_backend::{LlmBackend, LlmCallContext, LlmError, SharedLlmBackend};
use nasiko_orchestrator::vector_store::{
    RoutedEmbedder, VectorStore, agent_content_hash, embed_and_store_agent_routed,
};

use super::fallback_backend::{EmbeddingFallback, EmbeddingFallbackSlot, FallbackBackend};

const OPENAI: &str = "openai/text-embedding-3-small";
const GEMINI: &str = "gemini/gemini-embedding-001";
const MODEL: &str = "embedding-model";
/// The agents, each about one topic; a question names its topic.
const TOPICS: [&str; 3] = ["weather", "github", "books"];

/// The topic a text is about.
fn topic(text: &str) -> usize {
    TOPICS
        .iter()
        .position(|t| text.contains(t))
        .unwrap_or_else(|| panic!("no topic in {text:?}"))
}

/// The provider's vector for a topic: distinct, and full width.
fn provider_vector(topic: usize) -> Vec<f32> {
    (0..TINY_STORED_DIM)
        .map(|j| {
            if j % TOPICS.len() == topic {
                1.0
            } else {
                ((j + topic) % 5) as f32 * 0.1
            }
        })
        .collect()
}

/// The tiny assets as `identity`'s space, with these shortlist floors (shrunk, rotated).
fn assets_for(identity: &str, (shrunk_floor, rotated_floor): (f32, f32)) -> EmbeddingAssets {
    let mut assets = TinyAssets::new();
    assets.entry("P_openai.bin")["source_identity"] = identity.into();
    assets.entry("P_openai.bin")["score_floor"] = shrunk_floor.into();
    assets.entry("R_O.bin")["score_floor"] = rotated_floor.into();
    assets.load().expect("tiny assets")
}

/// The tiny assets' own floors, which every aligned question clears.
const TINY_FLOORS: (f32, f32) = (TINY_SHRUNK_FLOOR, TINY_ROTATED_FLOOR);

/// A provider that can be switched down, counting its embedding calls.
struct Provider {
    identity: String,
    down: AtomicBool,
    calls: AtomicUsize,
}

#[async_trait]
impl LlmBackend for Provider {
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
        if self.down.load(Ordering::SeqCst) {
            return Err("provider is down".into());
        }
        Ok(texts.iter().map(|t| provider_vector(topic(t))).collect())
    }

    fn embedding_identity(&self, _model: &str) -> String {
        self.identity.clone()
    }

    fn provider(&self) -> String {
        "fake".into()
    }
}

/// A local model whose vector, rotated, is exactly the provider's shrunk vector: `Rᵀ · shrink(p)`.
struct AlignedLocalModel {
    assets: EmbeddingAssets,
    identity: String,
}

impl LocalModel for AlignedLocalModel {
    fn embed(&self, texts: &[String], _role: EmbedRole) -> Result<Vec<Vec<f32>>, LocalModelError> {
        let space = self.assets.space_storing(&self.identity).expect("space");
        let rotation = sample_rotation();
        Ok(texts
            .iter()
            .map(|text| {
                let shrunk = space.shrink(&provider_vector(topic(text))).expect("width");
                (0..TINY_DIM)
                    .map(|j| {
                        (0..TINY_DIM)
                            .map(|i| rotation[i * TINY_DIM + j] * shrunk[i])
                            .sum()
                    })
                    .collect()
            })
            .collect())
    }
}

struct World {
    provider: Arc<Provider>,
    routed: RoutedEmbedder,
    /// Never connected: a save's database write fails and is logged, as the store allows.
    pool: sqlx::PgPool,
}

fn world(identity: &str) -> World {
    world_with_floors(identity, TINY_FLOORS)
}

fn world_with_floors(identity: &str, floors: (f32, f32)) -> World {
    let provider = Arc::new(Provider {
        identity: identity.to_owned(),
        down: AtomicBool::new(false),
        calls: AtomicUsize::new(0),
    });
    let slot = Arc::new(EmbeddingFallbackSlot::default());
    slot.install(EmbeddingFallback::with_timings(
        assets_for(identity, floors),
        Arc::new(AlignedLocalModel {
            assets: assets_for(identity, floors),
            identity: identity.to_owned(),
        }),
        Duration::from_secs(5),
        // No breaker window, so switching the provider back up takes effect at once.
        Duration::ZERO,
    ));
    let backend: SharedLlmBackend = Arc::new(FallbackBackend::new(
        Arc::clone(&provider) as SharedLlmBackend,
        slot,
    ));
    World {
        provider,
        routed: RoutedEmbedder {
            backend,
            call: LlmCallContext {
                user_id: uuid::Uuid::nil(),
                component: "test".into(),
                session_id: None,
            },
        },
        // A short acquire timeout: the pool otherwise retries the refused connection for 30 s.
        pool: sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(50))
            .connect_lazy("postgres://localhost:1/none")
            .expect("lazy pool"),
    }
}

fn agent(name: &str) -> AgentCard {
    AgentCard {
        id: uuid::Uuid::new_v4(),
        name: name.to_owned(),
        description: format!("{name} agent"),
        skills: vec![],
        tags: vec![],
        url: None,
        embedding: None,
        embedding_content_hash: None,
    }
}

impl World {
    fn set_down(&self, down: bool) {
        self.provider.down.store(down, Ordering::SeqCst);
    }

    /// Saves every agent, then gives them back as a server start reloads them: with the stored
    /// vector and the hash of the identity it was stored under.
    async fn save(&self, down: bool) -> Vec<AgentCard> {
        self.set_down(down);
        let identities = self.routed.backend.stored_identities(MODEL);
        let identity = if down { &identities[1] } else { &identities[0] };
        let mut saved = Vec::new();
        for topic in TOPICS {
            let mut card = agent(topic);
            let stored = embed_and_store_agent_routed(&self.pool, &card, &self.routed, MODEL)
                .await
                .expect("saved");
            assert_eq!(
                stored.len(),
                TINY_STORED_DIM,
                "stored at the provider's width"
            );
            let prompt = format!("{} {} {}", card.name, card.description, card.tags.join(" "));
            card.embedding_content_hash = Some(agent_content_hash(&prompt, identity));
            card.embedding = Some(stored);
            saved.push(card);
        }
        saved
    }

    /// Reloads the saved agents with the provider up or down, and asks about `topic`: the size of
    /// a one-agent shortlist, which is every agent when the best score is under the floor.
    async fn shortlist_size(
        &self,
        saved: Vec<AgentCard>,
        down: bool,
        question_topic: &str,
    ) -> usize {
        self.set_down(down);
        let store =
            VectorStore::build_routed(saved, self.routed.clone(), MODEL.into(), &self.pool).await;
        store
            .shortlist(&format!("which agent knows about {question_topic}?"), 1, 0)
            .await
            .len()
    }

    /// Reloads the saved agents with the provider up or down, and asks about `topic`.
    async fn top_agent(&self, saved: Vec<AgentCard>, down: bool, question_topic: &str) -> String {
        self.set_down(down);
        let calls_before = self.provider.calls.load(Ordering::SeqCst);
        let store =
            VectorStore::build_routed(saved, self.routed.clone(), MODEL.into(), &self.pool).await;
        assert_eq!(
            self.provider.calls.load(Ordering::SeqCst),
            calls_before,
            "reloading stored vectors must not re-embed them"
        );
        let shortlist = store
            .shortlist(&format!("which agent knows about {question_topic}?"), 1, 0)
            .await;
        assert_eq!(
            shortlist.len(),
            1,
            "a one-agent shortlist, not the fallback to all"
        );
        shortlist[0].name.clone()
    }
}

async fn case(identity: &str, saved_down: bool, searched_down: bool) {
    let world = world(identity);
    let saved = world.save(saved_down).await;
    for topic in TOPICS {
        let found = world.top_agent(saved.clone(), searched_down, topic).await;
        assert_eq!(
            found, topic,
            "{identity}: saved down {saved_down}, searched down {searched_down}"
        );
    }
}

#[tokio::test]
async fn o_to_o_saved_and_searched_with_the_provider() {
    case(OPENAI, false, false).await;
}

#[tokio::test]
async fn g_to_g_saved_and_searched_with_the_provider() {
    case(GEMINI, false, false).await;
}

#[tokio::test]
async fn o_to_a_saved_with_the_provider_searched_during_an_outage() {
    case(OPENAI, false, true).await;
}

#[tokio::test]
async fn g_to_a_saved_with_the_provider_searched_during_an_outage() {
    case(GEMINI, false, true).await;
}

#[tokio::test]
async fn a_to_o_saved_during_an_outage_searched_with_the_provider() {
    case(OPENAI, true, false).await;
}

#[tokio::test]
async fn a_to_g_saved_during_an_outage_searched_with_the_provider() {
    case(GEMINI, true, false).await;
}

#[tokio::test]
async fn a_to_a_saved_and_searched_during_an_outage_openai_workspace() {
    case(OPENAI, true, true).await;
}

#[tokio::test]
async fn a_to_a_saved_and_searched_during_an_outage_gemini_workspace() {
    case(GEMINI, true, true).await;
}

#[tokio::test]
async fn an_item_saved_during_an_outage_is_stored_under_the_lifted_identity() {
    let world = world(OPENAI);
    world.set_down(true);
    let lifted = world.routed.backend.stored_identities(MODEL)[1].clone();
    assert!(lifted.starts_with("local/tiny+lift-into:openai/text-embedding-3-small:"));
    let stored = world
        .routed
        .backend
        .embed_for_storage(&world.routed.call, MODEL, &["weather".to_owned()])
        .await
        .expect("stored");
    assert_eq!(stored.identity, lifted);
}

/// The agents saved without the books agent, so a question about books is off-topic: its best
/// score is below a perfect match.
async fn saved_without_books(world: &World) -> Vec<AgentCard> {
    let mut saved = world.save(false).await;
    saved.retain(|card| card.name != "books");
    saved
}

/// A floor just under a perfect match: an exact topic clears it, an off-topic question doesn't.
const STRICT_FLOOR: f32 = 0.999;
const EASY_FLOOR: f32 = 0.01;

#[tokio::test]
async fn a_provider_question_is_held_to_the_shrunk_floor() {
    let world = world_with_floors(OPENAI, (STRICT_FLOOR, EASY_FLOOR));
    let saved = saved_without_books(&world).await;
    let everyone = saved.len();
    assert_eq!(
        world.shortlist_size(saved.clone(), false, "weather").await,
        1
    );
    assert_eq!(
        world.shortlist_size(saved.clone(), false, "books").await,
        everyone
    );
    assert_eq!(world.shortlist_size(saved, true, "books").await, 1);
}

#[tokio::test]
async fn an_outage_question_is_held_to_the_rotated_floor() {
    let world = world_with_floors(OPENAI, (EASY_FLOOR, STRICT_FLOOR));
    let saved = saved_without_books(&world).await;
    let everyone = saved.len();
    assert_eq!(
        world.shortlist_size(saved.clone(), true, "weather").await,
        1
    );
    assert_eq!(
        world.shortlist_size(saved.clone(), true, "books").await,
        everyone
    );
    assert_eq!(world.shortlist_size(saved, false, "books").await, 1);
}
