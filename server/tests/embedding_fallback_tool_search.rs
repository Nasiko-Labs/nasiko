//! Every write/read case of the embedding fallback through MCP tool search, on a real database
//! (needs infra up: `just infra`; override the admin connection with `TEST_PG_URL`).
//!
//! Tools are indexed (and their vectors stored in `mcp_tool_embeddings`) with the provider up or
//! down, a fresh index then rebuilds from the database as a server start does, and a query is
//! searched with the provider up or down:
//!
//! | case | stored by | query by |
//! |---|---|---|
//! | O→O, G→G | provider | provider |
//! | O→A, G→A | provider | local |
//! | A→O, A→G | local (lifted) | provider |
//! | A→A | local (lifted) | local |
//!
//! As in the agent-store cases (`llm_router::fallback_cases_tests`), the local model is perfectly
//! aligned with the provider, so every case must find the right tool; what's tested is the store:
//! the identity each row is stored under, that a restart reloads rows without a provider call, and
//! that every query lands in the one index's space. Queries use a synonym no tool text contains,
//! so keyword search (BM25) can't find the tool and only the vector path can.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use nasiko_config::EmbeddingFallbackConfig;
use nasiko_embedder::testing::{TINY_DIM, TINY_STORED_DIM, TinyAssets, sample_rotation};
use nasiko_embedder::{EmbedRole, EmbeddingAssets, LocalModel, LocalModelError};
use nasiko_mcp_gateway::permissions::{EffectiveAccess, PermissionContext};
use nasiko_mcp_gateway::search::{SemanticSearchIndex, ToolSearchIndex};
use nasiko_orchestrator::llm_backend::{LlmBackend, LlmCallContext, LlmError, SharedLlmBackend};
use nasiko_server::llm_router::fallback_backend::{
    EmbeddingFallback, EmbeddingFallbackSlot, FallbackBackend,
};
use sqlx::PgPool;
use uuid::Uuid;

mod common;

const OPENAI: &str = "openai/text-embedding-3-small";
const GEMINI: &str = "gemini/gemini-embedding-001";
const MODEL: &str = "embedding-model";
/// Each topic: the word in its tool's text, and the synonym a query uses instead.
const TOPICS: [(&str, &str); 3] = [
    ("weather", "rain"),
    ("github", "repository"),
    ("books", "novel"),
];

fn topic(text: &str) -> usize {
    TOPICS
        .iter()
        .position(|(word, synonym)| text.contains(word) || text.contains(synonym))
        .unwrap_or_else(|| panic!("no topic in {text:?}"))
}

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

fn assets_for(identity: &str) -> EmbeddingAssets {
    let mut assets = TinyAssets::new();
    assets.entry("P_openai.bin")["source_identity"] = identity.into();
    assets.load().expect("tiny assets")
}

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

/// A scratch database with one connector and its three tools, and the fallback in front of the
/// fake provider.
struct World {
    db: PgPool,
    admin: PgPool,
    db_name: String,
    connector_id: Uuid,
    provider: Arc<Provider>,
    backend: SharedLlmBackend,
}

impl World {
    async fn new(identity: &str) -> Self {
        let admin = common::minimal_pool_opts()
            .connect(&common::pg_admin_url())
            .await
            .expect(
                "connect to postgres — is the DB available? (`just infra`, or set TEST_PG_URL)",
            );
        let name = format!("nasiko_test_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE \"{name}\""))
            .execute(&admin)
            .await
            .expect("create test database");
        let admin_url = common::pg_admin_url();
        let base = admin_url.rsplitn(2, '/').last().unwrap_or(&admin_url);
        let db = common::minimal_pool_opts()
            .connect(&format!("{base}/{name}"))
            .await
            .expect("connect to test database");
        nasiko_server::state::AppState::run_migrations(&db).await;

        let connector_id: Uuid = sqlx::query_scalar(
            "INSERT INTO mcp_connectors (provider_type, name, url) \
             VALUES ('mcp_server', $1, 'http://127.0.0.1:1/mcp') RETURNING id",
        )
        .bind(format!("fallback-{}", Uuid::new_v4().simple()))
        .fetch_one(&db)
        .await
        .expect("seed connector");
        for (word, _) in TOPICS {
            sqlx::query(
                "INSERT INTO mcp_connector_tools (connector_id, tool_name, description) \
                 VALUES ($1, $2, $3)",
            )
            .bind(connector_id)
            .bind(format!("{word}_tool"))
            .bind(format!("everything about {word}"))
            .execute(&db)
            .await
            .expect("seed tool");
        }

        let provider = Arc::new(Provider {
            identity: identity.to_owned(),
            down: AtomicBool::new(false),
            calls: AtomicUsize::new(0),
        });
        let slot = Arc::new(EmbeddingFallbackSlot::default());
        slot.install(EmbeddingFallback::new(
            assets_for(identity),
            Arc::new(AlignedLocalModel {
                assets: assets_for(identity),
                identity: identity.to_owned(),
            }),
            &EmbeddingFallbackConfig {
                enabled: true,
                provider_timeout: Duration::from_secs(5),
                // No window, so switching the provider back up takes effect at once.
                breaker_open: Duration::ZERO,
            },
        ));
        let backend: SharedLlmBackend = Arc::new(FallbackBackend::new(
            Arc::clone(&provider) as SharedLlmBackend,
            slot,
        ));
        Self {
            db,
            admin,
            db_name: name,
            connector_id,
            provider,
            backend,
        }
    }

    /// Drops the scratch database, as the server tests' `TestServer::cleanup` does.
    async fn cleanup(self) {
        self.db.close().await;
        sqlx::query(&format!(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{}'",
            self.db_name
        ))
        .execute(&self.admin)
        .await
        .ok();
        sqlx::query(&format!("DROP DATABASE IF EXISTS \"{}\"", self.db_name))
            .execute(&self.admin)
            .await
            .ok();
        self.admin.close().await;
    }

    fn set_down(&self, down: bool) {
        self.provider.down.store(down, Ordering::SeqCst);
    }

    /// A fresh index (as a server start builds it) over what the database holds.
    async fn rebuilt_index(&self) -> SemanticSearchIndex {
        // Nothing listens on port 1: the query cache misses without leaving the machine.
        let redis = nasiko_redis::SharedRedis::new(
            redis::Client::open("redis://127.0.0.1:1").expect("redis url"),
        );
        let index = SemanticSearchIndex::new(redis, Arc::clone(&self.backend), MODEL.into());
        index.rebuild(&self.db).await.expect("rebuild");
        index
    }

    async fn stored_identities(&self) -> HashSet<String> {
        sqlx::query_scalar("SELECT model FROM mcp_tool_embeddings")
            .fetch_all(&self.db)
            .await
            .expect("read stored identities")
            .into_iter()
            .collect()
    }

    async fn top_tool(&self, index: &SemanticSearchIndex, query: &str) -> String {
        let perms = PermissionContext {
            agent_id: Uuid::nil(),
            enabled_connectors: HashSet::from([self.connector_id]),
            rules: vec![],
            hash: "h".into(),
        };
        let found = index
            .search_tools(
                query,
                &[self.connector_id],
                &EffectiveAccess::unrestricted(&perms),
                1,
            )
            .await;
        found
            .first()
            .unwrap_or_else(|| panic!("no tool found for {query:?}"))
            .tool_name
            .clone()
    }
}

async fn case(identity: &str, stored_down: bool, searched_down: bool) {
    let world = World::new(identity).await;

    world.set_down(stored_down);
    world.rebuilt_index().await;
    let lifted = world.backend.stored_identities(MODEL)[1].clone();
    let expected = if stored_down {
        lifted
    } else {
        identity.to_owned()
    };
    assert_eq!(
        world.stored_identities().await,
        HashSet::from([expected]),
        "rows stored under the right identity"
    );

    world.set_down(searched_down);
    let calls_before = world.provider.calls.load(Ordering::SeqCst);
    let index = world.rebuilt_index().await;
    assert_eq!(
        world.provider.calls.load(Ordering::SeqCst),
        calls_before,
        "a restart reloads stored vectors without re-embedding them"
    );
    for (word, synonym) in TOPICS {
        let found = world
            .top_tool(&index, &format!("anything on {synonym}?"))
            .await;
        assert_eq!(
            found,
            format!("{word}_tool"),
            "{identity}: stored down {stored_down}, searched down {searched_down}"
        );
    }
    world.cleanup().await;
}

#[tokio::test]
async fn o_to_o_stored_and_searched_with_the_provider() {
    case(OPENAI, false, false).await;
}

#[tokio::test]
async fn g_to_g_stored_and_searched_with_the_provider() {
    case(GEMINI, false, false).await;
}

#[tokio::test]
async fn o_to_a_stored_with_the_provider_searched_during_an_outage() {
    case(OPENAI, false, true).await;
}

#[tokio::test]
async fn g_to_a_stored_with_the_provider_searched_during_an_outage() {
    case(GEMINI, false, true).await;
}

#[tokio::test]
async fn a_to_o_stored_during_an_outage_searched_with_the_provider() {
    case(OPENAI, true, false).await;
}

#[tokio::test]
async fn a_to_g_stored_during_an_outage_searched_with_the_provider() {
    case(GEMINI, true, false).await;
}

#[tokio::test]
async fn a_to_a_stored_and_searched_during_an_outage_openai_workspace() {
    case(OPENAI, true, true).await;
}

#[tokio::test]
async fn a_to_a_stored_and_searched_during_an_outage_gemini_workspace() {
    case(GEMINI, true, true).await;
}

/// The tool searched first for `query` by the server's own index, and its score.
async fn server_top_match(
    state: &nasiko_server::state::AppState,
    connector_id: Uuid,
    query: &str,
) -> (String, f32) {
    let perms = PermissionContext {
        agent_id: Uuid::nil(),
        enabled_connectors: HashSet::from([connector_id]),
        rules: vec![],
        hash: "h".into(),
    };
    let found = state
        .mcp
        .search_index
        .search_tools(
            query,
            &[connector_id],
            &EffectiveAccess::unrestricted(&perms),
            1,
        )
        .await;
    let top = found
        .first()
        .unwrap_or_else(|| panic!("no tool found for {query:?}"));
    (top.tool_name.clone(), top.score)
}

/// A server builds its tool index with its state, before the composition root installs the
/// fallback, so that index holds every row at the provider's full width, and a tool whose vector
/// the provider couldn't make at startup has none. Installing the fallback through
/// `AppState::install_embedding_fallback` rebuilds the index into the fallback's space, lifting
/// that tool's vector: something only a rebuild can do (converting the index in memory, the
/// search's safety net, has no vector to convert for it).
#[tokio::test]
async fn installing_the_fallback_rebuilds_the_index_the_server_built_before_it() {
    // A model no provider serves: every provider call fails without leaving the machine, so each
    // query is embedded by the local model.
    let server = common::TestServer::start_with(|config| {
        config.embedding_model = "fallback-test-model".into();
    })
    .await;
    let state = &server.state;
    let identity = state
        .llm_backend
        .embedding_identity(&state.config.embedding_model);

    let connector_id: Uuid = sqlx::query_scalar(
        "INSERT INTO mcp_connectors (provider_type, name, url) \
         VALUES ('mcp_server', 'fallback-install', 'http://127.0.0.1:1/mcp') RETURNING id",
    )
    .fetch_one(&state.db)
    .await
    .expect("seed connector");
    for (i, (word, _)) in TOPICS.iter().enumerate() {
        let tool = format!("{word}_tool");
        sqlx::query(
            "INSERT INTO mcp_connector_tools (connector_id, tool_name, description) \
             VALUES ($1, $2, $3)",
        )
        .bind(connector_id)
        .bind(&tool)
        .bind(format!("everything about {word}"))
        .execute(&state.db)
        .await
        .expect("seed tool");
        if *word == "books" {
            continue; // no vector yet: the provider was down when it was added
        }
        let bytes: Vec<u8> = provider_vector(i)
            .iter()
            .flat_map(|f| f.to_le_bytes())
            .collect();
        sqlx::query(
            "INSERT INTO mcp_tool_embeddings (connector_id, tool_name, embedding, model) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(connector_id)
        .bind(&tool)
        .bind(bytes)
        .bind(&identity)
        .execute(&state.db)
        .await
        .expect("seed provider vector");
    }
    // The index as the server's state builds it: no fallback yet, so rows stay at full width.
    state
        .mcp
        .search_index
        .rebuild(&state.db)
        .await
        .expect("rebuild");

    let fallback = || {
        EmbeddingFallback::new(
            assets_for(&identity),
            Arc::new(AlignedLocalModel {
                assets: assets_for(&identity),
                identity: identity.clone(),
            }),
            &EmbeddingFallbackConfig {
                enabled: true,
                provider_timeout: Duration::from_secs(5),
                breaker_open: Duration::ZERO,
            },
        )
    };

    state.install_embedding_fallback(fallback()).await;
    let lifted = state
        .llm_backend
        .stored_identities(&state.config.embedding_model)[1]
        .clone();
    let stored_as: String =
        sqlx::query_scalar("SELECT model FROM mcp_tool_embeddings WHERE tool_name = 'books_tool'")
            .fetch_one(&state.db)
            .await
            .expect("the rebuild stored the missing tool's vector");
    assert_eq!(stored_as, lifted, "lifted, since the provider is down");
    for (word, synonym) in TOPICS {
        let (tool, score) =
            server_top_match(state, connector_id, &format!("anything on {synonym}?")).await;
        assert_eq!(tool, format!("{word}_tool"));
        assert!(score > 0.0, "{tool} scored {score}");
    }
    server.cleanup().await;
}

/// The fallback backend, counting the stored vectors it turns into index vectors.
struct CountingShrinks {
    inner: SharedLlmBackend,
    shrinks: AtomicUsize,
}

#[async_trait]
impl LlmBackend for CountingShrinks {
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

    async fn embed_for_search(
        &self,
        call: &LlmCallContext,
        model: &str,
        texts: &[String],
        role: EmbedRole,
    ) -> Result<nasiko_orchestrator::llm_backend::SearchEmbeddings, String> {
        self.inner.embed_for_search(call, model, texts, role).await
    }

    async fn embed_for_storage(
        &self,
        call: &LlmCallContext,
        model: &str,
        texts: &[String],
    ) -> Result<nasiko_orchestrator::llm_backend::StoredEmbeddings, String> {
        self.inner.embed_for_storage(call, model, texts).await
    }

    fn embedding_identity(&self, model: &str) -> String {
        self.inner.embedding_identity(model)
    }

    fn search_identity(&self, model: &str) -> String {
        self.inner.search_identity(model)
    }

    fn stored_identities(&self, model: &str) -> Vec<String> {
        self.inner.stored_identities(model)
    }

    fn to_search_space(&self, identity: &str, stored: Vec<f32>) -> Option<Vec<f32>> {
        self.shrinks.fetch_add(1, Ordering::SeqCst);
        self.inner.to_search_space(identity, stored)
    }

    fn provider(&self) -> String {
        self.inner.provider()
    }
}

/// A rebuild turns only stored rows that changed into index vectors: the rest keep the vectors the
/// previous build made, and every query still finds its tool.
#[tokio::test]
async fn a_rebuild_shrinks_only_the_tools_whose_stored_vector_changed() {
    let world = World::new(OPENAI).await;
    let counting = Arc::new(CountingShrinks {
        inner: Arc::clone(&world.backend),
        shrinks: AtomicUsize::new(0),
    });
    let shrinks = || counting.shrinks.load(Ordering::SeqCst);
    let redis =
        nasiko_redis::SharedRedis::new(redis::Client::open("redis://127.0.0.1:1").expect("url"));
    let index = SemanticSearchIndex::new(
        redis,
        Arc::clone(&counting) as SharedLlmBackend,
        MODEL.into(),
    );

    index.rebuild(&world.db).await.expect("first rebuild");
    assert_eq!(shrinks(), TOPICS.len(), "every new tool's vector, once");

    index.rebuild(&world.db).await.expect("second rebuild");
    assert_eq!(shrinks(), TOPICS.len(), "nothing changed, nothing shrunk");

    let changed: Vec<u8> = provider_vector(2)
        .iter()
        .map(|v| v * 0.5)
        .flat_map(f32::to_le_bytes)
        .collect();
    sqlx::query("UPDATE mcp_tool_embeddings SET embedding = $1 WHERE tool_name = 'books_tool'")
        .bind(changed)
        .execute(&world.db)
        .await
        .expect("change one stored vector");
    index.rebuild(&world.db).await.expect("third rebuild");
    assert_eq!(shrinks(), TOPICS.len() + 1, "only the changed tool");

    for (word, synonym) in TOPICS {
        let found = world
            .top_tool(&index, &format!("anything on {synonym}?"))
            .await;
        assert_eq!(found, format!("{word}_tool"));
    }
    world.cleanup().await;
}

/// The fallback for `identity`'s tiny assets, with the aligned local model.
fn fallback_for(identity: &str) -> EmbeddingFallback {
    EmbeddingFallback::new(
        assets_for(identity),
        Arc::new(AlignedLocalModel {
            assets: assets_for(identity),
            identity: identity.to_owned(),
        }),
        &EmbeddingFallbackConfig {
            enabled: true,
            provider_timeout: Duration::from_secs(5),
            breaker_open: Duration::ZERO,
        },
    )
}

/// The rebuild after the fallback is installed can't read the database: the index, built before
/// the fallback at the provider's full width, is converted from memory into the space questions
/// are in, so every query still finds its tool instead of scoring 0 against all of them.
#[tokio::test]
async fn a_rebuild_that_cannot_read_the_database_converts_the_index_in_memory() {
    let world = World::new(OPENAI).await;
    let slot = Arc::new(EmbeddingFallbackSlot::default());
    let backend: SharedLlmBackend = Arc::new(FallbackBackend::new(
        Arc::clone(&world.provider) as SharedLlmBackend,
        Arc::clone(&slot),
    ));
    let redis =
        nasiko_redis::SharedRedis::new(redis::Client::open("redis://127.0.0.1:1").expect("url"));
    let index = SemanticSearchIndex::new(redis, backend, MODEL.into());
    index
        .rebuild(&world.db)
        .await
        .expect("the build before any fallback");

    slot.install(fallback_for(OPENAI));
    // Nothing listens on port 1: every read fails at once.
    let unreachable = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(2))
        .connect_lazy("postgres://nasiko:nasiko@127.0.0.1:1/none")
        .expect("lazy pool");
    assert!(index.rebuild(&unreachable).await.is_err());

    for down in [true, false] {
        world.set_down(down);
        for (word, synonym) in TOPICS {
            let found = world
                .top_tool(&index, &format!("anything on {synonym}?"))
                .await;
            assert_eq!(found, format!("{word}_tool"), "provider down: {down}");
        }
    }
    world.cleanup().await;
}
