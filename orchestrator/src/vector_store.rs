use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use reqwest::Client;
use serde::Deserialize;
use sqlx::PgPool;
use uuid::Uuid;

use crate::error::RouterError;
use crate::llm_backend::{
    EmbedFailure, EmbedFailureKind, EmbedRole, LlmCallContext, SearchEmbeddings, SharedLlmBackend,
};
use crate::types::AgentCard;

/// In-process router route for embeddings: backend plus who the call is billed to.
#[derive(Clone)]
pub struct RoutedEmbedder {
    pub backend: SharedLlmBackend,
    pub call: LlmCallContext,
}

/// Hash stored in `agents.embedding_content_hash`. Includes the model so switching
/// `EMBEDDING_MODEL` (e.g. OpenAI -> Vertex, different dimensions) re-embeds agents
/// instead of silently comparing vectors of different lengths.
pub fn agent_content_hash(prompt: &str, model: &str) -> i64 {
    hash_prompt(&format!("{model}\n{prompt}"))
}

pub struct EmbeddedAgent {
    pub agent: AgentCard,
    pub embedding: Vec<f32>,
}

/// Text embedded for an agent: `name + description + tags`. Kept in one place
/// so the hash computed here always matches what gets stored and re-checked.
fn agent_prompt(agent: &AgentCard) -> String {
    format!(
        "{} {} {}",
        agent.name,
        agent.description,
        agent.tags.join(" ")
    )
}

/// One cached embedding for a piece of free-form text (e.g. a PACMS candidate
/// message), keyed by content hash in `TextEmbeddingCache`. The key already
/// identifies the content, so there's no separate `content_hash` field to
/// compare.
pub struct CachedTextEmbedding {
    embedding: Vec<f32>,
    cached_at: Instant,
}

/// Cache of text embeddings keyed by a hash of the text itself, shared across
/// `route()` calls (held on `OssRoutingEngine`). PACMS's history pool overlaps
/// heavily turn-to-turn within a session, so without this every call to
/// `SessionHistory::fetch_pacms` would re-embed messages already embedded on a
/// previous turn.
pub type TextEmbeddingCache = Arc<DashMap<i64, CachedTextEmbedding>>;

/// The shortlist floor for full-size provider vectors: when the best agent scores below it, no
/// agent counts as a match and every agent goes to the routing model.
pub const DEFAULT_SCORE_FLOOR: f32 = 0.2;

/// Agents' index vectors by (agent id, the content hash its stored vector was saved under, the
/// search space): a stored vector shrunk into a smaller space once, then reused by every later
/// store build until the agent's card or stored vector changes (its content hash) or the space
/// does. The routing engine keeps one across requests.
pub type IndexVectorCache = Arc<DashMap<(Uuid, i64, String), Vec<f32>>>;

/// Index vectors an [`IndexVectorCache`] keeps at most; past it the cache starts over. 384 numbers
/// each, so about 30 MB at the limit.
const MAX_CACHED_INDEX_VECTORS: usize = 20_000;

const EMBEDDING_CACHE_TTL: Duration = Duration::from_secs(15 * 60);

/// `TextEmbeddingCache` key: hash of the resolved `provider/model` and the text.
fn text_cache_key(identity: &str, text: &str) -> i64 {
    hash_prompt(&format!("{identity}\n{text}"))
}

pub fn hash_prompt(prompt: &str) -> i64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    prompt.hash(&mut hasher);
    hasher.finish() as i64
}

/// Embeds `agent`'s current name/description/tags and persists the result
/// (embedding + content hash) to `agents.embedding` /
/// `agents.embedding_content_hash`. Called both proactively — right after an
/// agent's card is fetched/updated — and lazily from `VectorStore::build` when
/// a stored embedding is missing or stale. Returns the embedding on success.
pub async fn embed_and_store_agent(
    pool: &PgPool,
    agent: &AgentCard,
    api_key: &str,
    base_url: &str,
    model: &str,
) -> Result<Vec<f32>, RouterError> {
    let client = Client::new();
    let prompt = agent_prompt(agent);
    let embedding = embed_text(&client, api_key, base_url, model, &prompt).await?;
    persist_agent_embedding(pool, agent, model, &prompt, &embedding).await;
    Ok(embedding)
}

/// [`embed_and_store_agent`] through the in-process LLM router. Returns the stored vector: the
/// provider's, or, while the provider is down, a local vector the backend lifted to its width.
pub async fn embed_and_store_agent_routed(
    pool: &PgPool,
    agent: &AgentCard,
    routed: &RoutedEmbedder,
    model: &str,
) -> Result<Vec<f32>, RouterError> {
    embed_and_store_agent_routed_tagged(pool, agent, routed, model)
        .await
        .map(|(_, embedding)| embedding)
}

/// [`embed_and_store_agent_routed`], with the identity the vector was stored under.
async fn embed_and_store_agent_routed_tagged(
    pool: &PgPool,
    agent: &AgentCard,
    routed: &RoutedEmbedder,
    model: &str,
) -> Result<(String, Vec<f32>), RouterError> {
    let prompt = agent_prompt(agent);
    let stored = routed
        .backend
        .embed_for_storage(&routed.call, model, std::slice::from_ref(&prompt))
        .await
        .map_err(|e| RouterError::Embedding(format!("router embeddings failed: {e}")))?;
    let embedding: Vec<f32> = exactly(stored.vectors, 1)?
        .into_iter()
        .next()
        .ok_or_else(|| RouterError::Embedding("empty embedding response".into()))?;
    persist_agent_embedding(pool, agent, &stored.identity, &prompt, &embedding).await;
    Ok((stored.identity, embedding))
}

/// Vectors to search with, through the router: in the backend's search space.
async fn routed_search(
    routed: &RoutedEmbedder,
    model: &str,
    texts: &[String],
    role: EmbedRole,
) -> Result<SearchEmbeddings, RouterError> {
    let mut found = routed
        .backend
        .embed_for_search(&routed.call, model, texts, role)
        .await
        .map_err(|e| RouterError::Embedding(format!("router embeddings failed: {e}")))?;
    found.vectors = exactly(found.vectors, texts.len())?;
    Ok(found)
}

/// Earlier messages to compare with a question, through the router as one batch: a slow batch is
/// not taken for the provider being down for questions.
async fn routed_history_search(
    routed: &RoutedEmbedder,
    model: &str,
    texts: &[String],
) -> Result<SearchEmbeddings, RouterError> {
    let mut found = routed
        .backend
        .embed_history_for_search(&routed.call, model, texts)
        .await
        .map_err(|e| RouterError::Embedding(format!("router embeddings failed: {e}")))?;
    found.vectors = exactly(found.vectors, texts.len())?;
    Ok(found)
}

fn exactly(vectors: Vec<Vec<f32>>, expected: usize) -> Result<Vec<Vec<f32>>, RouterError> {
    if vectors.len() == expected {
        Ok(vectors)
    } else {
        Err(RouterError::Embedding(format!(
            "expected {expected} embeddings, got {}",
            vectors.len()
        )))
    }
}

async fn persist_agent_embedding(
    pool: &PgPool,
    agent: &AgentCard,
    model: &str,
    prompt: &str,
    embedding: &[f32],
) {
    let content_hash = agent_content_hash(prompt, model);
    let embedding_f64: Vec<f64> = embedding.iter().map(|f| *f as f64).collect();
    if let Err(e) = sqlx::query(
        r#"UPDATE agents SET embedding = $1, embedding_content_hash = $2, embedded_at = now()
           WHERE id = $3"#,
    )
    .bind(&embedding_f64)
    .bind(content_hash)
    .bind(agent.id)
    .execute(pool)
    .await
    {
        tracing::warn!(agent_id = %agent.id, error = %e, "failed to persist agent embedding (non-fatal)");
    }
}

pub struct VectorStore {
    agents: Vec<EmbeddedAgent>,
    api_key: String,
    base_url: String,
    model: String,
    enabled: bool,
    /// Only set by `for_embedding` — the agent-catalog constructors reuse the
    /// embeddings persisted on the `agents` table instead.
    text_cache: Option<TextEmbeddingCache>,
    /// When set, embeddings go through the in-process router instead of OpenAI.
    routed: Option<RoutedEmbedder>,
}

#[derive(Deserialize)]
struct OpenAiEmbeddingResponse {
    data: Vec<OpenAiEmbeddingData>,
}

#[derive(Deserialize)]
struct OpenAiEmbeddingData {
    embedding: Vec<f32>,
}

impl VectorStore {
    /// Build an embedded store from a list of agents using the OpenAI embeddings API.
    /// If the API key is empty or the call fails, falls back to disabled mode —
    /// shortlist() returns all agents unchanged.
    ///
    /// Each agent's `embedding`/`embedding_content_hash` (loaded from the
    /// `agents` table by `agent_registry::get_agents_for_user`) is checked
    /// against a freshly computed hash of its current name/description/tags:
    /// a match skips the embeddings API entirely for that agent. A miss (never
    /// embedded, or the agent's card changed) re-embeds and persists the
    /// result via `embed_and_store_agent` so it's not recomputed next time.
    pub async fn build(
        agents: Vec<AgentCard>,
        api_key: String,
        base_url: String,
        model: String,
        pool: &PgPool,
    ) -> Self {
        Self::build_with(agents, api_key, base_url, model, None, None, pool).await
    }

    /// [`Self::build`] with embeddings served by the in-process router.
    pub async fn build_routed(
        agents: Vec<AgentCard>,
        routed: RoutedEmbedder,
        model: String,
        pool: &PgPool,
    ) -> Self {
        Self::build_with(
            agents,
            String::new(),
            String::new(),
            model,
            Some(routed),
            None,
            pool,
        )
        .await
    }

    /// [`Self::build_routed`], reusing the index vectors in `cache` and adding the ones it makes,
    /// so an agent's stored vector is shrunk once rather than on every build.
    pub async fn build_routed_cached(
        agents: Vec<AgentCard>,
        routed: RoutedEmbedder,
        model: String,
        cache: IndexVectorCache,
        pool: &PgPool,
    ) -> Self {
        Self::build_with(
            agents,
            String::new(),
            String::new(),
            model,
            Some(routed),
            Some(cache),
            pool,
        )
        .await
    }

    async fn build_with(
        agents: Vec<AgentCard>,
        api_key: String,
        base_url: String,
        model: String,
        routed: Option<RoutedEmbedder>,
        cache: Option<IndexVectorCache>,
        pool: &PgPool,
    ) -> Self {
        let can_embed: bool = match &routed {
            Some(r) => r.backend.can_embed(&model),
            None => !api_key.is_empty(),
        };
        if !can_embed {
            tracing::debug!("No embeddings backend configured — Stage 1 (vector store) disabled");
            return Self::disabled_from(agents);
        }
        // Hash with the identities a current vector may be stored under, matching what
        // `persist_agent_embedding` stores, so a provider switch re-embeds. Through the router
        // that's the provider's, plus the one a vector made while it was down is stored under.
        let identities: Vec<String> = match &routed {
            Some(r) => r.backend.stored_identities(&model),
            None => vec![model.clone()],
        };

        let mut embedded = Vec::with_capacity(agents.len());
        let mut stored_hits = 0usize;
        let mut stored_misses = 0usize;

        for agent in &agents {
            let prompt = agent_prompt(agent);
            let stored = match (&agent.embedding, agent.embedding_content_hash) {
                (Some(emb), Some(stored_hash)) => identities
                    .iter()
                    .find(|identity| agent_content_hash(&prompt, identity) == stored_hash)
                    .map(|identity| (identity, stored_hash, emb.clone())),
                _ => None,
            };
            let current = match stored {
                Some((identity, stored_hash, emb)) => {
                    let indexed = IndexedAgent {
                        agent_id: agent.id,
                        content_hash: stored_hash,
                        identity,
                    };
                    index_vector(&routed, cache.as_ref(), &model, indexed, emb).await
                }
                None => None,
            };
            if let Some(embedding) = current {
                stored_hits += 1;
                embedded.push(EmbeddedAgent {
                    agent: agent.clone(),
                    embedding,
                });
                continue;
            }

            stored_misses += 1;
            let embed_start = Instant::now();
            let result: Result<Vec<f32>, RouterError> = match &routed {
                Some(r) => {
                    match embed_and_store_agent_routed_tagged(pool, agent, r, &model).await {
                        Ok((identity, stored)) => {
                            let indexed = IndexedAgent {
                                agent_id: agent.id,
                                content_hash: agent_content_hash(&prompt, &identity),
                                identity: &identity,
                            };
                            index_vector(&routed, cache.as_ref(), &model, indexed, stored)
                                .await
                                .ok_or_else(|| {
                                    RouterError::Embedding(format!(
                                        "a vector stored as {identity} doesn't fit the search space"
                                    ))
                                })
                        }
                        Err(e) => Err(e),
                    }
                }
                None => embed_and_store_agent(pool, agent, &api_key, &base_url, &model).await,
            };
            match result {
                Ok(emb) => {
                    tracing::info!(
                        agent_name = %agent.name,
                        elapsed_ms = embed_start.elapsed().as_millis() as u64,
                        "vector_store: embedded agent (stored embedding missing/stale)"
                    );
                    embedded.push(EmbeddedAgent {
                        agent: agent.clone(),
                        embedding: emb,
                    });
                }
                Err(e) => {
                    tracing::warn!(%e, "OpenAI embeddings failed — disabling vector store, Stage 1 will be skipped");
                    return Self::disabled_from(agents);
                }
            }
        }

        tracing::info!(stored_hits, stored_misses, "vector_store: build() done");

        Self {
            agents: embedded,
            api_key,
            base_url,
            model,
            enabled: true,
            text_cache: None,
            routed,
        }
    }

    /// [`Self::for_embedding`] served by the in-process router.
    pub fn for_embedding_routed(
        routed: RoutedEmbedder,
        model: String,
        cache: TextEmbeddingCache,
    ) -> Self {
        Self {
            agents: vec![],
            api_key: String::new(),
            base_url: String::new(),
            model,
            enabled: true,
            text_cache: Some(cache),
            routed: Some(routed),
        }
    }

    /// A store with no agent catalog, usable only for `embed()`/`embed_batch()`
    /// — for callers (e.g. `SessionHistory::fetch_pacms`) that need text
    /// embeddings but have no agent shortlist to build. Disabled (falls back
    /// cleanly) when `api_key` is empty.
    ///
    /// `cache` is consulted per-text before making a network call, keyed by a
    /// hash of the text — see `TextEmbeddingCache` docs.
    pub fn for_embedding(
        api_key: String,
        base_url: String,
        model: String,
        cache: TextEmbeddingCache,
    ) -> Self {
        let enabled = !api_key.is_empty();
        Self {
            agents: vec![],
            api_key,
            base_url,
            model,
            enabled,
            text_cache: Some(cache),
            routed: None,
        }
    }

    /// Empty disabled store — used when agents list is empty or as a placeholder.
    pub fn disabled() -> Self {
        Self {
            agents: vec![],
            api_key: String::new(),
            base_url: String::new(),
            model: String::new(),
            enabled: false,
            text_cache: None,
            routed: None,
        }
    }

    /// Public alias used by tests and the Reranker.
    pub fn disabled_from_public(agents: Vec<AgentCard>) -> Self {
        Self::disabled_from(agents)
    }

    pub(crate) fn disabled_from(agents: Vec<AgentCard>) -> Self {
        Self {
            agents: agents
                .into_iter()
                .map(|a| EmbeddedAgent {
                    agent: a,
                    embedding: vec![],
                })
                .collect(),
            api_key: String::new(),
            base_url: String::new(),
            model: String::new(),
            enabled: false,
            text_cache: None,
            routed: None,
        }
    }

    /// Look up a text embedding in `text_cache`, if this store has one and the
    /// entry hasn't expired. Logs the outcome under `pacms_embedding_cache`
    /// (hit/miss + text hash) so external probes (e.g.
    /// `scripts/pacms_longmemeval_test.py`) can verify caching behavior from
    /// the server log without instrumenting the call sites themselves.
    fn cached_embedding(&self, text: &str) -> Option<Vec<f32>> {
        let cache = self.text_cache.as_ref()?;
        let key: i64 = self.text_cache_key(text);
        let hit = cache
            .get(&key)
            .filter(|entry| entry.cached_at.elapsed() < EMBEDDING_CACHE_TTL)
            .map(|entry| entry.embedding.clone());
        tracing::debug!(
            target: "pacms_embedding_cache",
            hit = hit.is_some(),
            text_hash = key,
            "PACMS embedding cache {}",
            if hit.is_some() { "hit" } else { "miss" }
        );
        hit
    }

    /// The space this store's vectors live in: the router's search space for its resolved
    /// provider/model, or the configured model on the direct OpenAI path.
    fn search_identity(&self) -> String {
        match &self.routed {
            Some(r) => r.backend.search_identity(&self.model),
            None => format!("direct/{}", self.model),
        }
    }

    /// The shortlist floor for a question made by the provider or (`local`) the local model: the
    /// backend's, calibrated for its search space, else [`DEFAULT_SCORE_FLOOR`].
    fn score_floor(&self, local: bool) -> f32 {
        self.routed
            .as_ref()
            .and_then(|r| r.backend.score_floor(&self.model, local))
            .unwrap_or(DEFAULT_SCORE_FLOOR)
    }

    /// Cache key for `text`: content plus the search space, so a provider, model or space switch
    /// (e.g. Vertex 768-dim -> Gemini 3072-dim) never returns a stale vector.
    fn text_cache_key(&self, text: &str) -> i64 {
        text_cache_key(&self.search_identity(), text)
    }

    fn store_embedding(&self, text: &str, embedding: &[f32]) {
        if let Some(cache) = &self.text_cache {
            cache.insert(
                self.text_cache_key(text),
                CachedTextEmbedding {
                    embedding: embedding.to_vec(),
                    cached_at: Instant::now(),
                },
            );
        }
    }

    /// Embed a question (a query, or history plus a query, as the Reranker sends) to search with.
    /// Consults `text_cache` first when this store has one. A vector the local model made while
    /// the provider was down isn't cached, so the provider's comes back once it answers.
    pub async fn embed(&self, text: &str) -> Result<Vec<f32>, RouterError> {
        self.embed_question(text)
            .await
            .map(|(embedding, _local)| embedding)
    }

    /// [`Self::embed`], and whether the local model made the vector (the provider was down). A
    /// cached vector is always the provider's.
    async fn embed_question(&self, text: &str) -> Result<(Vec<f32>, bool), RouterError> {
        if !self.enabled {
            return Err(RouterError::Embedding("vector store is disabled".into()));
        }
        if let Some(cached) = self.cached_embedding(text) {
            return Ok((cached, false));
        }
        let (embedding, local): (Vec<f32>, bool) = match &self.routed {
            Some(r) => {
                let found =
                    routed_search(r, &self.model, &[text.to_string()], EmbedRole::Query).await?;
                let embedding = found
                    .vectors
                    .into_iter()
                    .next()
                    .ok_or_else(|| RouterError::Embedding("empty embedding response".into()))?;
                (embedding, found.local)
            }
            None => {
                let client = Client::new();
                let embedding =
                    embed_text(&client, &self.api_key, &self.base_url, &self.model, text).await?;
                (embedding, false)
            }
        };
        if !local {
            self.store_embedding(text, &embedding);
        }
        Ok((embedding, local))
    }

    /// Embed multiple texts as items (history messages and turns, compared against a question),
    /// fetching only the ones missing from `text_cache` in a single request — lets callers that
    /// need one embedding per candidate (e.g. PACMS's coverage/diversity scoring) pay for at most
    /// one HTTP round-trip per call, and none at all once the pool is warm. Local vectors made
    /// while the provider was down aren't cached.
    pub async fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, RouterError> {
        if !self.enabled {
            return Err(RouterError::Embedding("vector store is disabled".into()));
        }
        if texts.is_empty() {
            return Ok(vec![]);
        }

        let mut result: Vec<Option<Vec<f32>>> = Vec::with_capacity(texts.len());
        let mut misses: Vec<(usize, String)> = Vec::new();
        for (i, text) in texts.iter().enumerate() {
            match self.cached_embedding(text) {
                Some(emb) => result.push(Some(emb)),
                None => {
                    result.push(None);
                    misses.push((i, text.clone()));
                }
            }
        }

        if !misses.is_empty() {
            let miss_texts: Vec<String> = misses.iter().map(|(_, t)| t.clone()).collect();
            let (fetched, local): (Vec<Vec<f32>>, bool) = match &self.routed {
                Some(r) => {
                    let found = routed_history_search(r, &self.model, &miss_texts).await?;
                    (found.vectors, found.local)
                }
                None => {
                    let client = Client::new();
                    let fetched = embed_texts(
                        &client,
                        &self.api_key,
                        &self.base_url,
                        &self.model,
                        &miss_texts,
                    )
                    .await?;
                    (fetched, false)
                }
            };
            for ((i, text), emb) in misses.into_iter().zip(fetched) {
                if !local {
                    self.store_embedding(&text, &emb);
                }
                result[i] = Some(emb);
            }
        }

        Ok(result
            .into_iter()
            .map(|e| e.expect("filled above"))
            .collect())
    }

    /// Score a pre-computed embedding against a subset of agents using stored embeddings.
    /// Used by Reranker so it doesn't need to re-embed the agents.
    /// Falls back to equal weight (1.0) when store is disabled.
    pub fn score_agents(&self, query_emb: &[f32], agents: &[AgentCard]) -> Vec<(f32, AgentCard)> {
        if !self.enabled {
            return agents.iter().map(|a| (1.0, a.clone())).collect();
        }

        let mut scored: Vec<(f32, AgentCard)> = agents
            .iter()
            .filter_map(|a| {
                self.agents
                    .iter()
                    .find(|ea| ea.agent.id == a.id)
                    .map(|ea| (cosine_similarity(query_emb, &ea.embedding), a.clone()))
            })
            .collect();

        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        scored
    }

    /// Return top-k agents by cosine similarity to query.
    ///
    /// Falls back to returning all agents when:
    ///   - Store is disabled (no API key or embeddings failed)
    ///   - Agent count < threshold (skip semantic search for small catalogs)
    ///   - Top similarity score under the floor (no meaningful match found): the backend's floor
    ///     for its search space, else [`DEFAULT_SCORE_FLOOR`]
    pub async fn shortlist(&self, query: &str, k: usize, threshold: usize) -> Vec<AgentCard> {
        let all: Vec<AgentCard> = self.agents.iter().map(|a| a.agent.clone()).collect();

        if !self.enabled || self.agents.len() < threshold {
            return all;
        }

        let (query_emb, local) = match self.embed_question(query).await {
            Ok(found) => found,
            Err(_) => return all,
        };
        let floor: f32 = self.score_floor(local);

        let mut scored: Vec<(f32, &AgentCard)> = self
            .agents
            .iter()
            .map(|a| (cosine_similarity(&query_emb, &a.embedding), &a.agent))
            .collect();

        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

        if scored.first().map(|(s, _)| *s).unwrap_or(0.0) < floor {
            tracing::debug!(
                floor,
                "top cosine score under the floor, returning all agents as fallback"
            );
            return all;
        }

        scored.into_iter().take(k).map(|(_, a)| a.clone()).collect()
    }
}

/// Which agent a stored vector belongs to, and what it was stored as: the key of its index vector.
struct IndexedAgent<'a> {
    agent_id: Uuid,
    content_hash: i64,
    identity: &'a str,
}

/// A stored vector as an index vector: through the router, in the backend's search space (`None`
/// if it can't be used there); on the direct path, unchanged.
///
/// Shrinking into a smaller space is CPU work (about 0.3 ms a vector), so it runs on a blocking
/// thread rather than an async worker, and with a `cache` it happens once per agent, content and
/// space instead of on every build. A vector searched as stored needs neither.
async fn index_vector(
    routed: &Option<RoutedEmbedder>,
    cache: Option<&IndexVectorCache>,
    model: &str,
    indexed: IndexedAgent<'_>,
    stored: Vec<f32>,
) -> Option<Vec<f32>> {
    let Some(r) = routed else {
        return Some(stored);
    };
    let space = r.backend.search_identity(model);
    if space == indexed.identity {
        return r.backend.to_search_space(indexed.identity, stored);
    }
    let key = (indexed.agent_id, indexed.content_hash, space);
    if let Some(vector) = cache.and_then(|cache| cache.get(&key).map(|hit| hit.clone())) {
        return Some(vector);
    }
    let backend = Arc::clone(&r.backend);
    let identity = indexed.identity.to_owned();
    let vector = tokio::task::spawn_blocking(move || backend.to_search_space(&identity, stored))
        .await
        .ok()
        .flatten()?;
    if let Some(cache) = cache {
        if cache.len() >= MAX_CACHED_INDEX_VECTORS {
            cache.clear();
        }
        cache.insert(key, vector.clone());
    }
    Some(vector)
}

pub(crate) fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let norm_a: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let norm_b: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm_a == 0.0 || norm_b == 0.0 {
        0.0
    } else {
        dot / (norm_a * norm_b)
    }
}

async fn embed_text(
    client: &Client,
    api_key: &str,
    base_url: &str,
    model: &str,
    text: &str,
) -> Result<Vec<f32>, RouterError> {
    // A `base_url` already ending in `/v1` (as `OPENAI_BASE_URL` is commonly
    // configured in the deployment's env) must not double up into
    // `.../v1/v1/embeddings`.
    let url = format!(
        "{}/v1/embeddings",
        nasiko_config::openai_base_url_without_v1(base_url)
    );
    let resp = client
        .post(&url)
        .bearer_auth(api_key)
        .json(&serde_json::json!({
            "model": model,
            "input": text,
        }))
        .send()
        .await
        .map_err(|e| RouterError::Embedding(format!("OpenAI embeddings request failed: {e}")))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(RouterError::Embedding(format!(
            "OpenAI embeddings returned {status}: {body}"
        )));
    }

    let parsed: OpenAiEmbeddingResponse = resp
        .json()
        .await
        .map_err(|e| RouterError::Embedding(format!("failed to parse embedding response: {e}")))?;

    parsed
        .data
        .into_iter()
        .next()
        .map(|d| d.embedding)
        .ok_or_else(|| RouterError::Embedding("empty embedding response".into()))
}

/// Batch variant of `embed_text` — sends all `texts` as a single `input` array
/// and returns their embeddings in the same order. The OpenAI embeddings API
/// preserves input order in `data` (each item carries an `index`, and results
/// are returned sorted by it), so a positional zip is safe here.
pub(crate) async fn embed_texts(
    client: &Client,
    api_key: &str,
    base_url: &str,
    model: &str,
    texts: &[String],
) -> Result<Vec<Vec<f32>>, RouterError> {
    embed_texts_sorted(client, api_key, base_url, model, texts)
        .await
        .map_err(|failure| RouterError::Embedding(failure.message))
}

/// [`embed_texts`], with a failure sorted by what it means: OpenAI's own status when it answered,
/// else an outage.
pub(crate) async fn embed_texts_sorted(
    client: &Client,
    api_key: &str,
    base_url: &str,
    model: &str,
    texts: &[String],
) -> Result<Vec<Vec<f32>>, EmbedFailure> {
    let url = format!(
        "{}/v1/embeddings",
        nasiko_config::openai_base_url_without_v1(base_url)
    );
    let resp = client
        .post(&url)
        .bearer_auth(api_key)
        .json(&serde_json::json!({
            "model": model,
            "input": texts,
        }))
        .send()
        .await
        .map_err(|e| EmbedFailure::unsorted(format!("OpenAI embeddings request failed: {e}")))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(EmbedFailure::new(
            EmbedFailureKind::from_status(status.as_u16()),
            format!("OpenAI embeddings returned {status}: {body}"),
        ));
    }

    let parsed: OpenAiEmbeddingResponse = resp
        .json()
        .await
        .map_err(|e| EmbedFailure::unsorted(format!("failed to parse embedding response: {e}")))?;

    if parsed.data.len() != texts.len() {
        return Err(EmbedFailure::unsorted(format!(
            "expected {} embeddings, got {}",
            texts.len(),
            parsed.data.len()
        )));
    }

    Ok(parsed.data.into_iter().map(|d| d.embedding).collect())
}

#[cfg(test)]
mod index_vector_cache_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;

    use super::*;
    use crate::llm_backend::{LlmBackend, LlmError};

    /// Stored vectors of 4 numbers, stored as `p/m`, searched in `space`; counts the shrinks.
    struct ShrinkingBackend {
        space: String,
        shrinks: AtomicUsize,
    }

    impl ShrinkingBackend {
        fn in_space(space: &str) -> Arc<Self> {
            Arc::new(Self {
                space: space.into(),
                shrinks: AtomicUsize::new(0),
            })
        }

        fn shrinks(&self) -> usize {
            self.shrinks.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl LlmBackend for ShrinkingBackend {
        async fn chat(
            &self,
            _call: &LlmCallContext,
            _body: serde_json::Value,
        ) -> Result<serde_json::Value, LlmError> {
            Err(LlmError::failed(None, "no chat"))
        }

        async fn embed(
            &self,
            _call: &LlmCallContext,
            _model: &str,
            _texts: &[String],
        ) -> Result<Vec<Vec<f32>>, String> {
            Err("every agent has a stored vector".into())
        }

        fn embedding_identity(&self, _model: &str) -> String {
            "p/m".into()
        }

        fn search_identity(&self, _model: &str) -> String {
            self.space.clone()
        }

        fn to_search_space(&self, identity: &str, stored: Vec<f32>) -> Option<Vec<f32>> {
            if identity == self.space {
                return Some(stored);
            }
            self.shrinks.fetch_add(1, Ordering::SeqCst);
            Some(stored[..2].to_vec())
        }

        fn provider(&self) -> String {
            "fake".into()
        }
    }

    fn card(name: &str, description: &str) -> AgentCard {
        let mut card = AgentCard {
            id: Uuid::new_v4(),
            name: name.into(),
            description: description.into(),
            skills: vec![],
            tags: vec![],
            url: None,
            embedding: Some(vec![1.0, 2.0, 3.0, 4.0]),
            embedding_content_hash: None,
        };
        card.embedding_content_hash = Some(agent_content_hash(&agent_prompt(&card), "p/m"));
        card
    }

    fn routed(backend: &Arc<ShrinkingBackend>) -> RoutedEmbedder {
        RoutedEmbedder {
            backend: Arc::clone(backend) as SharedLlmBackend,
            call: LlmCallContext {
                user_id: Uuid::nil(),
                component: "test".into(),
                session_id: None,
            },
        }
    }

    /// Never connects: every agent has a current stored vector, so nothing is embedded or saved.
    fn pool() -> PgPool {
        sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@localhost/unused")
            .expect("lazy pool")
    }

    async fn build(
        backend: &Arc<ShrinkingBackend>,
        agents: &[AgentCard],
        cache: &IndexVectorCache,
    ) -> VectorStore {
        VectorStore::build_routed_cached(
            agents.to_vec(),
            routed(backend),
            "m".into(),
            Arc::clone(cache),
            &pool(),
        )
        .await
    }

    #[tokio::test]
    async fn a_cached_build_shrinks_each_agent_once() {
        let backend = ShrinkingBackend::in_space("p/m+small");
        let cache: IndexVectorCache = Arc::new(DashMap::new());
        let agents = [card("weather", "forecasts"), card("books", "novels")];

        let first = build(&backend, &agents, &cache).await;
        assert_eq!(backend.shrinks(), 2);
        assert!(first.agents.iter().all(|a| a.embedding.len() == 2));

        let second = build(&backend, &agents, &cache).await;
        assert_eq!(backend.shrinks(), 2, "the second build reused both");
        assert!(second.agents.iter().all(|a| a.embedding.len() == 2));
    }

    #[tokio::test]
    async fn an_edited_agent_or_another_space_is_shrunk_again() {
        let backend = ShrinkingBackend::in_space("p/m+small");
        let cache: IndexVectorCache = Arc::new(DashMap::new());
        let mut agents = [card("weather", "forecasts"), card("books", "novels")];
        build(&backend, &agents, &cache).await;

        let edited = card("books", "novels and poems");
        agents[1] = AgentCard {
            id: agents[1].id,
            ..edited
        };
        build(&backend, &agents, &cache).await;
        assert_eq!(backend.shrinks(), 3, "only the edited agent");

        let other_space = ShrinkingBackend::in_space("p/m+other");
        build(&other_space, &agents, &cache).await;
        assert_eq!(
            other_space.shrinks(),
            2,
            "nothing from another space is reused"
        );
    }

    #[tokio::test]
    async fn a_vector_searched_as_stored_is_neither_shrunk_nor_cached() {
        let backend = ShrinkingBackend::in_space("p/m");
        let cache: IndexVectorCache = Arc::new(DashMap::new());
        let store = build(&backend, &[card("weather", "forecasts")], &cache).await;
        assert_eq!(backend.shrinks(), 0);
        assert!(cache.is_empty());
        assert_eq!(store.agents[0].embedding.len(), 4);
    }

    #[tokio::test]
    async fn an_uncached_build_shrinks_every_time() {
        let backend = ShrinkingBackend::in_space("p/m+small");
        let agents = [card("weather", "forecasts")];
        for _ in 0..2 {
            VectorStore::build_routed(agents.to_vec(), routed(&backend), "m".into(), &pool()).await;
        }
        assert_eq!(backend.shrinks(), 2);
    }

    /// Answers history batches only, and counts them.
    #[derive(Default)]
    struct HistoryBackend {
        batches: AtomicUsize,
    }

    #[async_trait]
    impl LlmBackend for HistoryBackend {
        async fn chat(
            &self,
            _call: &LlmCallContext,
            _body: serde_json::Value,
        ) -> Result<serde_json::Value, LlmError> {
            Err(LlmError::failed(None, "no chat"))
        }

        async fn embed(
            &self,
            _call: &LlmCallContext,
            _model: &str,
            _texts: &[String],
        ) -> Result<Vec<Vec<f32>>, String> {
            Err("earlier messages are embedded as a history batch".into())
        }

        async fn embed_history_for_search(
            &self,
            _call: &LlmCallContext,
            _model: &str,
            texts: &[String],
        ) -> Result<SearchEmbeddings, String> {
            self.batches.fetch_add(1, Ordering::SeqCst);
            Ok(SearchEmbeddings {
                vectors: texts.iter().map(|_| vec![1.0, 0.0]).collect(),
                local: false,
            })
        }

        fn provider(&self) -> String {
            "fake".into()
        }
    }

    #[tokio::test]
    async fn a_batch_of_earlier_messages_is_embedded_as_one_history_batch() {
        let backend = Arc::new(HistoryBackend::default());
        let store = VectorStore::build_routed(
            vec![],
            RoutedEmbedder {
                backend: Arc::clone(&backend) as SharedLlmBackend,
                call: LlmCallContext {
                    user_id: Uuid::nil(),
                    component: "test".into(),
                    session_id: None,
                },
            },
            "m".into(),
            &pool(),
        )
        .await;
        let texts = vec!["first".to_string(), "second".to_string()];
        let vectors = store.embed_batch(&texts).await.unwrap();
        assert_eq!(vectors, vec![vec![1.0, 0.0], vec![1.0, 0.0]]);
        assert_eq!(backend.batches.load(Ordering::SeqCst), 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_prompt_is_deterministic() {
        let h1 = hash_prompt("agent-1 does engineering things");
        let h2 = hash_prompt("agent-1 does engineering things");
        assert_eq!(h1, h2);
    }

    #[test]
    fn hash_prompt_differs_for_different_content() {
        let h1 = hash_prompt("agent-1 does engineering things");
        let h2 = hash_prompt("agent-1 does completely different things");
        assert_ne!(h1, h2);
    }

    #[test]
    fn text_cache_key_depends_on_resolved_route() {
        let text = "same message";
        assert_ne!(
            text_cache_key("vertex/text-embedding-005", text),
            text_cache_key("gemini/gemini-embedding-001", text)
        );
        assert_eq!(
            text_cache_key("gemini/gemini-embedding-001", text),
            text_cache_key("gemini/gemini-embedding-001", text)
        );
    }

    #[test]
    fn agent_content_hash_depends_on_model() {
        let a = agent_content_hash("agent-1 does things", "text-embedding-3-small");
        let b = agent_content_hash("agent-1 does things", "text-embedding-005");
        assert_ne!(a, b);
        assert_eq!(
            a,
            agent_content_hash("agent-1 does things", "text-embedding-3-small")
        );
    }
}
