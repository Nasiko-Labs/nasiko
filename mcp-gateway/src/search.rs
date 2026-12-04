//! Flat tool search — the query-aware discovery layer for `tools/list`.
//!
//! Two implementations behind a shared [`ToolSearchIndex`] trait:
//! - [`SemanticSearchIndex`]: embedding cosine similarity via the in-process LLM router
//!   (default; model from `EMBEDDING_MODEL`)
//! - [`Bm25SearchIndex`]: keyword BM25 scoring (fallback, zero external deps)
//!
//! Both search the full `mcp_connector_tools` table in a single pass (flat search).
//! Benchmark (`docs/MCP_TOOL_SEARCH_BENCHMARK.md`) showed flat beats two-level on every
//! metric because two-level approaches are capped by connector recall.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::RwLock;

use async_trait::async_trait;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use nasiko_orchestrator::llm_backend::{EmbedRole, LlmCallContext, SharedLlmBackend};

use crate::error::Result;
use crate::permissions::EffectiveAccess;

// ── Public types ───────────────────────────────────────────────────────────────

/// A tool matched by search, with full schema for injection into `tools/list`.
pub struct ToolMatch {
    pub connector_id: Uuid,
    pub tool_name: String,
    pub description: Option<String>,
    pub input_schema: Option<Value>,
    pub score: f32,
}

/// Trait for the flat tool search index.
#[async_trait]
pub trait ToolSearchIndex: Send + Sync {
    /// Search all tools matching `query`, filtered by accessible connectors and
    /// agent permissions and the user's entitlement. Returns up to `limit` results ordered by relevance.
    async fn search_tools(
        &self,
        query: &str,
        accessible_connector_ids: &[Uuid],
        access: &EffectiveAccess<'_>,
        limit: usize,
    ) -> Vec<ToolMatch>;

    /// Every indexed tool of `connector_ids` the agent's permissions and the user's entitlement
    /// do not deny, unranked
    /// (`score` 0): what a listing without search is built from, measured against the search
    /// result by the savings ledger. Required, so an index cannot silently report no baseline.
    fn granted_tools(&self, connector_ids: &[Uuid], access: &EffectiveAccess<'_>)
    -> Vec<ToolMatch>;

    /// Rebuild the in-memory index from current DB state.
    async fn rebuild(&self, db: &PgPool) -> Result<()>;
}

// ── Shared internals ───────────────────────────────────────────────────────────

#[derive(Clone)]
struct ToolEntry {
    connector_id: Uuid,
    tool_name: String,
    description: Option<String>,
    input_schema: Option<Value>,
}

/// Load all tools from the DB for index building.
async fn load_all_tools(db: &PgPool) -> Result<Vec<ToolEntry>> {
    let rows = sqlx::query_as::<_, (Uuid, String, Option<String>, Option<Value>)>(
        "SELECT connector_id, tool_name, description, input_schema FROM mcp_connector_tools",
    )
    .fetch_all(db)
    .await?;

    Ok(rows
        .into_iter()
        .map(|(cid, name, desc, schema)| ToolEntry {
            connector_id: cid,
            tool_name: name,
            description: desc.map(|d| crate::connectors::cap_tool_description(&d).to_string()),
            input_schema: schema,
        })
        .collect())
}

/// [`ToolSearchIndex::granted_tools`] over one index's tool list, with the same connector and
/// permission filter `search_tools` applies.
fn granted(
    tools: &[ToolEntry],
    connector_ids: &[Uuid],
    access: &EffectiveAccess<'_>,
) -> Vec<ToolMatch> {
    tools
        .iter()
        .filter(|t| connector_ids.contains(&t.connector_id))
        .filter(|t| {
            access.decide(t.connector_id, &t.tool_name) != crate::permissions::ToolAccess::Denied
        })
        .map(|t| ToolMatch {
            connector_id: t.connector_id,
            tool_name: t.tool_name.clone(),
            description: t.description.clone(),
            input_schema: t.input_schema.clone(),
            score: 0.0,
        })
        .collect()
}

fn tool_search_text(name: &str, description: Option<&str>) -> String {
    format!("{} {}", name.replace('_', " "), description.unwrap_or(""))
}

// ── BM25 ───────────────────────────────────────────────────────────────────────

fn tokenize(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty() && s.len() > 1)
        .map(|s| s.to_string())
        .collect()
}

struct Bm25Inner {
    tools: Vec<ToolEntry>,
    tokens: Vec<Vec<String>>,
    df: HashMap<String, usize>,
    avgdl: f64,
}

/// Flat BM25 keyword search over all `mcp_connector_tools`.
pub struct Bm25SearchIndex {
    inner: RwLock<Bm25Inner>,
    rebuild_lock: tokio::sync::Mutex<()>,
}

impl Default for Bm25SearchIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl Bm25SearchIndex {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(Bm25Inner {
                tools: Vec::new(),
                tokens: Vec::new(),
                df: HashMap::new(),
                avgdl: 1.0,
            }),
            rebuild_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Replace the index contents with `tools`, so a caller that already holds
    /// the tool list (the semantic index's fallback) needs no second DB read.
    fn index(&self, tools: Vec<ToolEntry>) {
        let tokens: Vec<Vec<String>> = tools
            .iter()
            .map(|t| tokenize(&tool_search_text(&t.tool_name, t.description.as_deref())))
            .collect();

        let mut df: HashMap<String, usize> = HashMap::new();
        for doc_tokens in &tokens {
            let unique: HashSet<&str> = doc_tokens.iter().map(|s| s.as_str()).collect();
            for t in unique {
                *df.entry(t.to_string()).or_default() += 1;
            }
        }

        let total_len: usize = tokens.iter().map(|t| t.len()).sum();
        let avgdl = if tools.is_empty() {
            1.0
        } else {
            total_len as f64 / tools.len() as f64
        };

        let mut inner = self.inner.write().unwrap();
        inner.tools = tools;
        inner.tokens = tokens;
        inner.df = df;
        inner.avgdl = avgdl;
    }

    fn score_query(
        qtokens: &[String],
        doc_tokens: &[String],
        df: &HashMap<String, usize>,
        n: f64,
        avgdl: f64,
    ) -> f64 {
        let k1 = 1.5;
        let b = 0.75;
        let dl = doc_tokens.len() as f64;
        let mut score = 0.0f64;
        for qt in qtokens {
            let tf = doc_tokens.iter().filter(|t| t == &qt).count() as f64;
            let df_val = df.get(qt.as_str()).copied().unwrap_or(0) as f64;
            if df_val == 0.0 {
                continue;
            }
            let idf = ((n - df_val + 0.5) / (df_val + 0.5) + 1.0).ln();
            let tf_norm = (tf * (k1 + 1.0)) / (tf + k1 * (1.0 - b + b * dl / avgdl));
            score += idf * tf_norm;
        }
        score
    }
}

#[async_trait]
impl ToolSearchIndex for Bm25SearchIndex {
    async fn search_tools(
        &self,
        query: &str,
        accessible_connector_ids: &[Uuid],
        access: &EffectiveAccess<'_>,
        limit: usize,
    ) -> Vec<ToolMatch> {
        let qtokens = tokenize(query);
        if qtokens.is_empty() {
            return Vec::new();
        }

        let accessible: HashSet<Uuid> = accessible_connector_ids.iter().copied().collect();
        let inner = self.inner.read().unwrap();
        let n = inner.tools.len() as f64;

        let mut scored: Vec<(usize, f64)> = inner
            .tools
            .iter()
            .zip(inner.tokens.iter())
            .enumerate()
            .filter(|(_, (tool, _))| accessible.contains(&tool.connector_id))
            .filter(|(_, (tool, _))| {
                access.decide(tool.connector_id, &tool.tool_name)
                    != crate::permissions::ToolAccess::Denied
            })
            .map(|(i, (_, doc_tokens))| {
                let score = Self::score_query(&qtokens, doc_tokens, &inner.df, n, inner.avgdl);
                (i, score)
            })
            .filter(|(_, s)| *s > 0.0)
            .collect();

        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(limit);

        scored
            .into_iter()
            .map(|(i, score)| {
                let tool = &inner.tools[i];
                ToolMatch {
                    connector_id: tool.connector_id,
                    tool_name: tool.tool_name.clone(),
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                    score: score as f32,
                }
            })
            .collect()
    }

    fn granted_tools(
        &self,
        connector_ids: &[Uuid],
        access: &EffectiveAccess<'_>,
    ) -> Vec<ToolMatch> {
        granted(&self.inner.read().unwrap().tools, connector_ids, access)
    }

    async fn rebuild(&self, db: &PgPool) -> Result<()> {
        let _serialized = self.rebuild_lock.lock().await;
        let tools = load_all_tools(db).await?;
        let tool_count = tools.len();
        self.index(tools);

        tracing::info!(tools = tool_count, "BM25 search index rebuilt");
        Ok(())
    }
}

// ── Semantic ───────────────────────────────────────────────────────────────────

fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    // Vectors from different embedding models are not comparable.
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na * nb)
}

/// Persisted vectors whose recorded identity is one of `identities`, the ones still current.
fn reusable_vectors(
    existing: HashMap<(Uuid, String), Vec<f32>>,
    models: &HashMap<(Uuid, String), String>,
    identities: &[String],
) -> HashMap<(Uuid, String), Vec<f32>> {
    existing
        .into_iter()
        .filter(|(key, _)| models.get(key).is_some_and(|m| identities.contains(m)))
        .collect()
}

/// Whether any tool has a usable (non-empty) semantic vector.
fn has_semantic_vectors(embeddings: &[Vec<f32>]) -> bool {
    embeddings.iter().any(|e| !e.is_empty())
}

fn f32_vec_to_bytes(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

fn bytes_to_f32_vec(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect()
}

/// `trace_usage.agent_name` for gateway embedding calls.
pub const EMBEDDING_COMPONENT: &str = "mcp_tool_embedding";

/// Texts per router call; keeps request bodies bounded for every provider.
const EMBED_CHUNK: usize = 256;

/// Embeds through the in-process LLM router, so whichever provider serves
/// `EMBEDDING_MODEL` (OpenAI, Gemini, Vertex, …) is used and usage is billed
/// to the platform (`Uuid::nil()`), labelled [`EMBEDDING_COMPONENT`].
struct EmbeddingClient {
    backend: SharedLlmBackend,
    model: String,
}

impl EmbeddingClient {
    fn call() -> LlmCallContext {
        LlmCallContext {
            user_id: Uuid::nil(),
            component: EMBEDDING_COMPONENT.to_string(),
            session_id: None,
        }
    }

    /// Tool texts as vectors to store, each with the identity it's stored under: the provider's,
    /// or, for a chunk embedded while it was down, the lifted one.
    async fn embed_for_storage(
        &self,
        texts: &[String],
    ) -> std::result::Result<Vec<(String, Vec<f32>)>, String> {
        let call: LlmCallContext = Self::call();
        let mut all: Vec<(String, Vec<f32>)> = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(EMBED_CHUNK) {
            let stored = self
                .backend
                .embed_for_storage(&call, &self.model, chunk)
                .await?;
            check_count(stored.vectors.len(), chunk.len())?;
            let identity = stored.identity;
            all.extend(
                stored
                    .vectors
                    .into_iter()
                    .map(|vector| (identity.clone(), vector)),
            );
        }
        Ok(all)
    }

    /// A query as a vector to search with, and whether a local model made it.
    async fn embed_question(&self, text: &str) -> std::result::Result<(Vec<f32>, bool), String> {
        let found = self
            .backend
            .embed_for_search(
                &Self::call(),
                &self.model,
                &[text.to_string()],
                EmbedRole::Query,
            )
            .await?;
        check_count(found.vectors.len(), 1)?;
        let vector = found
            .vectors
            .into_iter()
            .next()
            .ok_or_else(|| "embedding backend returned empty result".to_string())?;
        Ok((vector, found.local))
    }
}

fn check_count(returned: usize, sent: usize) -> std::result::Result<(), String> {
    if returned == sent {
        Ok(())
    } else {
        Err(format!(
            "embedding backend returned {returned} vectors for {sent} inputs"
        ))
    }
}

struct SemanticInner {
    tools: Vec<ToolEntry>,
    embeddings: Vec<Vec<f32>>,
    /// Where each vector in `embeddings` came from, when a stored row was turned into it.
    origins: Vec<Option<VectorOrigin>>,
    /// The search space `embeddings` are in.
    space: String,
}

/// The stored row an index vector was made from: the identity it was stored under and a hash of
/// its stored numbers. A rebuild in the same search space reuses the vector while both match.
#[derive(Clone, PartialEq, Eq)]
struct VectorOrigin {
    identity: String,
    stored_hash: u64,
}

type ToolKey = (Uuid, String);

/// Everything a rebuild reads from the database: the tools, and each stored vector with the
/// identity it was stored under.
struct StoredCatalog {
    tools: Vec<ToolEntry>,
    models: HashMap<ToolKey, String>,
    embeddings: HashMap<ToolKey, Vec<f32>>,
}

impl StoredCatalog {
    async fn load(db: &PgPool) -> Result<Self> {
        Ok(Self {
            tools: load_all_tools(db).await?,
            models: load_embedding_models(db).await?,
            embeddings: load_embeddings(db).await?,
        })
    }
}

/// An index vector, keyed by its tool, with the stored row it was made from.
type IndexVectors = HashMap<ToolKey, (VectorOrigin, Vec<f32>)>;

/// A hash of a stored vector's numbers, so a rebuild can tell an unchanged stored row from one
/// that was re-embedded.
fn hash_values(values: &[f32]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for value in values {
        value.to_bits().hash(&mut hasher);
    }
    hasher.finish()
}

/// Stored rows (`key`, identity, stored numbers) as index vectors in `space`.
///
/// A row stored in `space` is used as it is. Otherwise a vector the previous build made from the
/// same row (same identity and numbers) is reused, and the rest are shrunk on a blocking thread:
/// that's CPU work (about 0.3 ms a vector), which on an async worker would hold up other requests.
async fn index_vectors(
    backend: &SharedLlmBackend,
    space: &str,
    previous: &IndexVectors,
    rows: Vec<(ToolKey, String, Vec<f32>)>,
) -> IndexVectors {
    let mut vectors: IndexVectors = HashMap::with_capacity(rows.len());
    let mut to_shrink: Vec<(ToolKey, VectorOrigin, Vec<f32>)> = Vec::new();
    for (key, identity, stored) in rows {
        let origin = VectorOrigin {
            stored_hash: hash_values(&stored),
            identity,
        };
        if origin.identity == space {
            if let Some(vector) = backend.to_search_space(&origin.identity, stored) {
                vectors.insert(key, (origin, vector));
            }
        } else if let Some((_, vector)) = previous
            .get(&key)
            .filter(|(previous_origin, _)| *previous_origin == origin)
        {
            let vector = vector.clone();
            vectors.insert(key, (origin, vector));
        } else {
            to_shrink.push((key, origin, stored));
        }
    }
    if !to_shrink.is_empty() {
        let backend = std::sync::Arc::clone(backend);
        let shrunk = tokio::task::spawn_blocking(move || {
            to_shrink
                .into_iter()
                .filter_map(|(key, origin, stored)| {
                    let vector = backend.to_search_space(&origin.identity, stored)?;
                    Some((key, (origin, vector)))
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        vectors.extend(shrunk);
    }
    vectors
}

/// Flat semantic search using embedding cosine similarity. Falls back to BM25
/// over the same tools when the query cannot be embedded.
pub struct SemanticSearchIndex {
    inner: RwLock<SemanticInner>,
    rebuild_lock: tokio::sync::Mutex<()>,
    bm25: Bm25SearchIndex,
    client: EmbeddingClient,
    redis: nasiko_redis::SharedRedis,
}

impl SemanticSearchIndex {
    /// `backend` embeds both tool texts and queries with `model`.
    pub fn new(redis: nasiko_redis::SharedRedis, backend: SharedLlmBackend, model: String) -> Self {
        Self {
            inner: RwLock::new(SemanticInner {
                tools: Vec::new(),
                embeddings: Vec::new(),
                origins: Vec::new(),
                space: String::new(),
            }),
            rebuild_lock: tokio::sync::Mutex::new(()),
            bm25: Bm25SearchIndex::new(),
            client: EmbeddingClient { backend, model },
            redis,
        }
    }

    /// Whether the index is in the space questions are embedded in, converting it from memory
    /// first when it isn't. `false` when there is nothing to search by meaning afterwards, or while
    /// a rebuild or another conversion holds the index: the caller uses keyword search meanwhile.
    async fn index_in_question_space(&self) -> bool {
        let space = self.client.backend.search_identity(&self.client.model);
        if self.inner.read().unwrap().space == space {
            return true;
        }
        let Ok(_serialized) = self.rebuild_lock.try_lock() else {
            return false;
        };
        let index_space = self.inner.read().unwrap().space.clone();
        if index_space != space {
            let converted = self.convert_in_memory(&space).await;
            tracing::warn!(
                index = %index_space, questions = %space, converted,
                "tool search index was in another space than questions; converted it in memory"
            );
        }
        has_semantic_vectors(&self.inner.read().unwrap().embeddings)
    }

    /// Brings the index's vectors into `space` from memory, with no database. A vector that is
    /// still its stored vector (built in the space it was stored in) is turned into `space`; any
    /// other is left out of meaning search (keyword search still finds its tool) rather than
    /// guessed at. Returns how many were converted. The caller holds the rebuild lock.
    async fn convert_in_memory(&self, space: &str) -> usize {
        let rows: Vec<(ToolKey, String, Vec<f32>)> = {
            let inner = self.inner.read().unwrap();
            if inner.space == space {
                return 0;
            }
            inner
                .tools
                .iter()
                .zip(&inner.embeddings)
                .zip(&inner.origins)
                .filter_map(|((tool, vector), origin)| {
                    let origin = origin
                        .as_ref()
                        .filter(|origin| origin.identity == inner.space)?;
                    let key = (tool.connector_id, tool.tool_name.clone());
                    Some((key, origin.identity.clone(), vector.clone()))
                })
                .collect()
        };
        let mut converted = index_vectors(&self.client.backend, space, &HashMap::new(), rows).await;
        let count = converted.len();
        let mut inner = self.inner.write().unwrap();
        let (embeddings, origins): (Vec<Vec<f32>>, Vec<Option<VectorOrigin>>) = inner
            .tools
            .iter()
            .map(
                |tool| match converted.remove(&(tool.connector_id, tool.tool_name.clone())) {
                    Some((origin, vector)) => (vector, Some(origin)),
                    None => (Vec::new(), None),
                },
            )
            .unzip();
        inner.embeddings = embeddings;
        inner.origins = origins;
        inner.space = space.to_owned();
        count
    }

    /// The current index's vectors that were shrunk from stored rows, by tool, if they're in
    /// `space`: a rebuild reuses each while its stored row is unchanged. Vectors used as stored
    /// aren't kept, since the stored row is at hand anyway.
    fn previous_index_vectors(&self, space: &str) -> IndexVectors {
        let inner = self.inner.read().unwrap();
        if inner.space != space {
            return HashMap::new();
        }
        inner
            .tools
            .iter()
            .zip(&inner.embeddings)
            .zip(&inner.origins)
            .filter_map(|((tool, vector), origin)| {
                let origin = origin.as_ref().filter(|origin| origin.identity != space)?;
                let key = (tool.connector_id, tool.tool_name.clone());
                Some((key, (origin.clone(), vector.clone())))
            })
            .collect()
    }

    /// Embed a query, using Redis cache to avoid redundant API calls during
    /// multi-turn ReAct loops.
    async fn embed_query(&self, query: &str) -> std::result::Result<Vec<f32>, String> {
        use sha2::{Digest, Sha256};

        let hash = format!(
            "{:x}",
            Sha256::new().chain_update(query.as_bytes()).finalize()
        );
        // Key by the space the vector is searched in, so a provider or space switch never
        // reuses vectors from another embedding space.
        let identity: String = self.client.backend.search_identity(&self.client.model);
        let cache_key = format!("mcp:qemb:{}:{}", identity, &hash[..16]);

        // Check Redis cache.
        if let Ok(mut conn) = self.redis.connection().await
            && let Ok(bytes) = redis::AsyncCommands::get::<_, Vec<u8>>(&mut conn, &cache_key).await
            && !bytes.is_empty()
        {
            return Ok(bytes_to_f32_vec(&bytes));
        }

        let (embedding, local) = self.client.embed_question(query).await?;

        // Cache for 10 minutes (covers a full multi-turn conversation). A vector the local model
        // made while the provider was down isn't cached, so the provider's comes back with it.
        if !local && let Ok(mut conn) = self.redis.connection().await {
            let _: std::result::Result<(), _> = redis::AsyncCommands::set_ex(
                &mut conn,
                &cache_key,
                f32_vec_to_bytes(&embedding),
                600,
            )
            .await;
        }

        Ok(embedding)
    }
}

#[async_trait]
impl ToolSearchIndex for SemanticSearchIndex {
    async fn search_tools(
        &self,
        query: &str,
        accessible_connector_ids: &[Uuid],
        access: &EffectiveAccess<'_>,
        limit: usize,
    ) -> Vec<ToolMatch> {
        // No vectors for the current embedding identity: semantic ranking is meaningless.
        let has_vectors: bool = has_semantic_vectors(&self.inner.read().unwrap().embeddings);
        if !has_vectors {
            return self
                .bm25
                .search_tools(query, accessible_connector_ids, access, limit)
                .await;
        }
        if !self.index_in_question_space().await {
            return self
                .bm25
                .search_tools(query, accessible_connector_ids, access, limit)
                .await;
        }
        let query_emb = match self.embed_query(query).await {
            Ok(emb) => emb,
            Err(e) => {
                tracing::warn!(error = %e, "semantic search: query embedding failed, falling back to BM25");
                return self
                    .bm25
                    .search_tools(query, accessible_connector_ids, access, limit)
                    .await;
            }
        };

        let accessible: HashSet<Uuid> = accessible_connector_ids.iter().copied().collect();
        let inner = self.inner.read().unwrap();

        let mut scored: Vec<(usize, f64)> = inner
            .tools
            .iter()
            .zip(inner.embeddings.iter())
            .enumerate()
            .filter(|(_, (tool, _))| accessible.contains(&tool.connector_id))
            .filter(|(_, (tool, _))| {
                access.decide(tool.connector_id, &tool.tool_name)
                    != crate::permissions::ToolAccess::Denied
            })
            .map(|(i, (_, emb))| (i, cosine_similarity(&query_emb, emb) as f64))
            .collect();

        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(limit);

        scored
            .into_iter()
            .map(|(i, score)| {
                let tool = &inner.tools[i];
                ToolMatch {
                    connector_id: tool.connector_id,
                    tool_name: tool.tool_name.clone(),
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                    score: score as f32,
                }
            })
            .collect()
    }

    fn granted_tools(
        &self,
        connector_ids: &[Uuid],
        access: &EffectiveAccess<'_>,
    ) -> Vec<ToolMatch> {
        granted(&self.inner.read().unwrap().tools, connector_ids, access)
    }

    async fn rebuild(&self, db: &PgPool) -> Result<()> {
        // Every catalog write now rebuilds, so rebuilds can overlap. Unserialized,
        // one that read the table before another's write could finish last and
        // install the older tool set, dropping the newer connector's tools.
        let _serialized = self.rebuild_lock.lock().await;
        // Stored rows record the identity they were stored under; one that's no longer current
        // (a provider switch) re-embeds. A vector made while the provider was down stays current.
        let backend = &self.client.backend;
        let identities: Vec<String> = backend.stored_identities(&self.client.model);
        let space = backend.search_identity(&self.client.model);
        let StoredCatalog {
            tools,
            models: existing_model,
            embeddings: stored_embeddings,
        } = match StoredCatalog::load(db).await {
            Ok(stored) => stored,
            Err(e) => {
                // Without the database the index can still be brought into the space questions
                // are in, from the stored vectors it holds: a failed rebuild must not leave it in
                // another one, where every query scores 0 against every tool.
                let converted = self.convert_in_memory(&space).await;
                if converted > 0 {
                    tracing::warn!(
                        converted, %space,
                        "tool search index: the database couldn't be read; converted the index in memory"
                    );
                }
                return Err(e);
            }
        };
        self.bm25.index(tools.clone());
        if tools.is_empty() {
            let mut inner = self.inner.write().unwrap();
            inner.tools = Vec::new();
            inner.embeddings = Vec::new();
            inner.origins = Vec::new();
            inner.space = space;
            tracing::info!("semantic search index rebuilt (empty)");
            return Ok(());
        }
        let previous = self.previous_index_vectors(&space);

        // Load existing embeddings from DB, keeping only current ones, as index vectors, so a
        // failed re-embed never ranks new-model queries against old-model vectors.
        let stored_rows: Vec<(ToolKey, String, Vec<f32>)> =
            reusable_vectors(stored_embeddings, &existing_model, &identities)
                .into_iter()
                .filter_map(|(key, stored)| {
                    let identity = existing_model.get(&key)?.clone();
                    Some((key, identity, stored))
                })
                .collect();
        let mut vectors: IndexVectors =
            index_vectors(backend, &space, &previous, stored_rows).await;
        let mut texts_to_embed: Vec<(usize, String)> = Vec::new();
        for (i, tool) in tools.iter().enumerate() {
            let key = (tool.connector_id, tool.tool_name.clone());
            if !vectors.contains_key(&key) {
                texts_to_embed.push((
                    i,
                    tool_search_text(&tool.tool_name, tool.description.as_deref()),
                ));
            }
        }

        // Embed missing tools.
        if !texts_to_embed.is_empty() {
            tracing::info!(count = texts_to_embed.len(), "embedding new/changed tools");
            let texts: Vec<String> = texts_to_embed.iter().map(|(_, t)| t.clone()).collect();
            match self.client.embed_for_storage(&texts).await {
                Ok(embeddings) => {
                    let mut db_rows: Vec<(Uuid, String, Vec<u8>, String)> = Vec::new();
                    let mut new_rows: Vec<(ToolKey, String, Vec<f32>)> = Vec::new();
                    for ((idx, _), (identity, emb)) in texts_to_embed.iter().zip(embeddings) {
                        let tool = &tools[*idx];
                        db_rows.push((
                            tool.connector_id,
                            tool.tool_name.clone(),
                            f32_vec_to_bytes(&emb),
                            identity.clone(),
                        ));
                        new_rows.push(((tool.connector_id, tool.tool_name.clone()), identity, emb));
                    }
                    if let Err(e) = upsert_embeddings(db, &db_rows).await {
                        tracing::warn!(error = %e, "failed to persist tool embeddings");
                    }
                    vectors.extend(index_vectors(backend, &space, &HashMap::new(), new_rows).await);
                }
                Err(e) => {
                    tracing::error!(error = %e, "embedding API call failed during index rebuild");
                    // Continue with whatever embeddings we have from DB.
                }
            }
        }

        // Build the parallel embeddings and origins.
        let (embeddings, origins): (Vec<Vec<f32>>, Vec<Option<VectorOrigin>>) = tools
            .iter()
            .map(|tool| {
                let key = (tool.connector_id, tool.tool_name.clone());
                match vectors.remove(&key) {
                    Some((origin, vector)) => (vector, Some(origin)),
                    None => (Vec::new(), None),
                }
            })
            .unzip();

        let tool_count = tools.len();
        let embedded_count = embeddings.iter().filter(|e| !e.is_empty()).count();

        let mut inner = self.inner.write().unwrap();
        inner.tools = tools;
        inner.embeddings = embeddings;
        inner.origins = origins;
        inner.space = space;

        tracing::info!(
            tools = tool_count,
            embedded = embedded_count,
            "semantic search index rebuilt"
        );
        Ok(())
    }
}

// ── Noop (rollback) ────────────────────────────────────────────────────────────

/// No-op search index for `MCP_TOOL_SEARCH_MODE=none` — signals the caller
/// to use the existing eager fan-out path.
pub struct NoopSearchIndex;

#[async_trait]
impl ToolSearchIndex for NoopSearchIndex {
    async fn search_tools(
        &self,
        _query: &str,
        _accessible_connector_ids: &[Uuid],
        _access: &EffectiveAccess<'_>,
        _limit: usize,
    ) -> Vec<ToolMatch> {
        Vec::new()
    }

    /// Search is off, so no listing is measured against a baseline.
    fn granted_tools(
        &self,
        _connector_ids: &[Uuid],
        _access: &EffectiveAccess<'_>,
    ) -> Vec<ToolMatch> {
        Vec::new()
    }

    async fn rebuild(&self, _db: &PgPool) -> Result<()> {
        Ok(())
    }
}

// ── DB helpers ─────────────────────────────────────────────────────────────────

async fn load_embeddings(db: &PgPool) -> Result<HashMap<(Uuid, String), Vec<f32>>> {
    let rows = sqlx::query_as::<_, (Uuid, String, Vec<u8>)>(
        "SELECT connector_id, tool_name, embedding FROM mcp_tool_embeddings",
    )
    .fetch_all(db)
    .await?;

    Ok(rows
        .into_iter()
        .map(|(cid, name, bytes)| ((cid, name), bytes_to_f32_vec(&bytes)))
        .collect())
}

async fn load_embedding_models(db: &PgPool) -> Result<HashMap<(Uuid, String), String>> {
    let rows = sqlx::query_as::<_, (Uuid, String, String)>(
        "SELECT connector_id, tool_name, model FROM mcp_tool_embeddings",
    )
    .fetch_all(db)
    .await?;

    Ok(rows
        .into_iter()
        .map(|(cid, name, model)| ((cid, name), model))
        .collect())
}

async fn upsert_embeddings(db: &PgPool, rows: &[(Uuid, String, Vec<u8>, String)]) -> Result<()> {
    let mut tx = db.begin().await?;
    for (cid, name, embedding, model) in rows {
        sqlx::query(
            r#"INSERT INTO mcp_tool_embeddings (connector_id, tool_name, embedding, model)
               VALUES ($1, $2, $3, $4)
               ON CONFLICT (connector_id, tool_name) DO UPDATE SET
                 embedding = EXCLUDED.embedding,
                 model = EXCLUDED.model,
                 created_at = now()"#,
        )
        .bind(cid)
        .bind(name)
        .bind(embedding)
        .bind(model)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::PermissionContext;
    use std::collections::HashSet;

    #[test]
    fn cosine_similarity_is_zero_for_mismatched_or_empty_vectors() {
        // 3072-dim Gemini vs 1536-dim OpenAI vectors must not be compared.
        assert_eq!(cosine_similarity(&[1.0, 0.0, 0.0], &[1.0, 0.0]), 0.0);
        assert_eq!(cosine_similarity(&[], &[]), 0.0);
        assert!((cosine_similarity(&[1.0, 2.0], &[1.0, 2.0]) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn reusable_vectors_drops_other_identity_and_falls_back_when_none_left() {
        let a: (Uuid, String) = (connector_id("a"), "t1".to_string());
        let b: (Uuid, String) = (connector_id("b"), "t2".to_string());
        let existing: HashMap<(Uuid, String), Vec<f32>> =
            HashMap::from([(a.clone(), vec![1.0]), (b.clone(), vec![2.0])]);
        let models: HashMap<(Uuid, String), String> = HashMap::from([
            (a.clone(), "openai/text-embedding-3-small".to_string()),
            (b.clone(), "gemini/gemini-embedding-001".to_string()),
        ]);
        let kept: HashMap<(Uuid, String), Vec<f32>> = reusable_vectors(
            existing.clone(),
            &models,
            &["gemini/gemini-embedding-001".to_string()],
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(kept.get(&b), Some(&vec![2.0]));

        let both: HashMap<(Uuid, String), Vec<f32>> = reusable_vectors(
            existing.clone(),
            &models,
            &[
                "openai/text-embedding-3-small".to_string(),
                "gemini/gemini-embedding-001".to_string(),
            ],
        );
        assert_eq!(both.len(), 2);

        let none: HashMap<(Uuid, String), Vec<f32>> = reusable_vectors(
            existing,
            &models,
            &["vertex/text-embedding-005".to_string()],
        );
        assert!(none.is_empty());
        let rebuilt: Vec<Vec<f32>> = vec![Vec::new(), Vec::new()];
        assert!(!has_semantic_vectors(&rebuilt));
        assert!(has_semantic_vectors(&[Vec::new(), vec![1.0]]));
    }

    fn tool(connector: &str, name: &str, desc: &str) -> ToolEntry {
        ToolEntry {
            connector_id: Uuid::new_v5(&Uuid::NAMESPACE_DNS, connector.as_bytes()),
            tool_name: name.to_string(),
            description: Some(desc.to_string()),
            input_schema: None,
        }
    }

    fn connector_id(name: &str) -> Uuid {
        Uuid::new_v5(&Uuid::NAMESPACE_DNS, name.as_bytes())
    }

    fn all_connector_ids() -> Vec<Uuid> {
        vec![
            connector_id("gmail"),
            connector_id("slack"),
            connector_id("github"),
        ]
    }

    fn permissive_perms() -> PermissionContext {
        PermissionContext {
            agent_id: Uuid::nil(),
            enabled_connectors: all_connector_ids().into_iter().collect(),
            rules: vec![],
            hash: "test".to_string(),
        }
    }

    fn sample_tools() -> Vec<ToolEntry> {
        vec![
            tool(
                "gmail",
                "GMAIL_SEND_EMAIL",
                "Creates and sends an email from a gmail account",
            ),
            tool(
                "gmail",
                "GMAIL_FETCH_EMAILS",
                "Fetches emails from a gmail account inbox",
            ),
            tool(
                "gmail",
                "GMAIL_CREATE_EMAIL_DRAFT",
                "Creates a draft email in gmail",
            ),
            tool(
                "slack",
                "SLACK_CHAT_POST_MESSAGE",
                "Sends a message to a slack channel or DM",
            ),
            tool(
                "slack",
                "SLACK_LIST_CHANNELS",
                "Lists all channels in a slack workspace",
            ),
            tool(
                "github",
                "GITHUB_CREATE_ISSUE",
                "Creates a new issue in a github repository",
            ),
            tool(
                "github",
                "GITHUB_LIST_REPOS",
                "Lists repositories for the authenticated user",
            ),
        ]
    }

    // ─── BM25 tests ────────────────────────────────────────────────────────

    #[test]
    fn bm25_tokenize_splits_on_nonalpha_and_lowercases() {
        let tokens = tokenize("GMAIL_SEND_EMAIL is great");
        assert_eq!(tokens, vec!["gmail", "send", "email", "is", "great"]);
    }

    #[test]
    fn bm25_tokenize_filters_single_char() {
        let tokens = tokenize("a b cc dd");
        assert_eq!(tokens, vec!["cc", "dd"]);
    }

    #[tokio::test]
    async fn bm25_exact_keyword_match() {
        let index = Bm25SearchIndex::new();
        {
            let tools = sample_tools();
            let tokens: Vec<Vec<String>> = tools
                .iter()
                .map(|t| tokenize(&tool_search_text(&t.tool_name, t.description.as_deref())))
                .collect();
            let mut df: HashMap<String, usize> = HashMap::new();
            for doc_tokens in &tokens {
                let unique: HashSet<&str> = doc_tokens.iter().map(|s| s.as_str()).collect();
                for t in unique {
                    *df.entry(t.to_string()).or_default() += 1;
                }
            }
            let total_len: usize = tokens.iter().map(|t| t.len()).sum();
            let avgdl = total_len as f64 / tools.len() as f64;
            let mut inner = index.inner.write().unwrap();
            inner.tools = tools;
            inner.tokens = tokens;
            inner.df = df;
            inner.avgdl = avgdl;
        }

        let results = index
            .search_tools(
                "send an email",
                &all_connector_ids(),
                &EffectiveAccess::unrestricted(&permissive_perms()),
                5,
            )
            .await;

        assert!(
            !results.is_empty(),
            "should return results for 'send an email'"
        );
        assert_eq!(
            results[0].tool_name, "GMAIL_SEND_EMAIL",
            "top result should be GMAIL_SEND_EMAIL"
        );
    }

    #[tokio::test]
    async fn bm25_filters_by_accessible_connectors() {
        let index = Bm25SearchIndex::new();
        {
            let tools = sample_tools();
            let tokens: Vec<Vec<String>> = tools
                .iter()
                .map(|t| tokenize(&tool_search_text(&t.tool_name, t.description.as_deref())))
                .collect();
            let mut df: HashMap<String, usize> = HashMap::new();
            for doc_tokens in &tokens {
                let unique: HashSet<&str> = doc_tokens.iter().map(|s| s.as_str()).collect();
                for t in unique {
                    *df.entry(t.to_string()).or_default() += 1;
                }
            }
            let total_len: usize = tokens.iter().map(|t| t.len()).sum();
            let avgdl = total_len as f64 / tools.len() as f64;
            let mut inner = index.inner.write().unwrap();
            inner.tools = tools;
            inner.tokens = tokens;
            inner.df = df;
            inner.avgdl = avgdl;
        }

        // Only allow slack — gmail and github tools should be excluded.
        let results = index
            .search_tools(
                "send an email",
                &[connector_id("slack")],
                &EffectiveAccess::unrestricted(&permissive_perms()),
                5,
            )
            .await;

        for r in &results {
            assert_eq!(
                r.connector_id,
                connector_id("slack"),
                "all results should be from slack, got {} ({})",
                r.tool_name,
                r.connector_id
            );
        }
    }

    #[tokio::test]
    async fn bm25_filters_by_agent_permissions() {
        let index = Bm25SearchIndex::new();
        {
            let tools = sample_tools();
            let tokens: Vec<Vec<String>> = tools
                .iter()
                .map(|t| tokenize(&tool_search_text(&t.tool_name, t.description.as_deref())))
                .collect();
            let mut df: HashMap<String, usize> = HashMap::new();
            for doc_tokens in &tokens {
                let unique: HashSet<&str> = doc_tokens.iter().map(|s| s.as_str()).collect();
                for t in unique {
                    *df.entry(t.to_string()).or_default() += 1;
                }
            }
            let total_len: usize = tokens.iter().map(|t| t.len()).sum();
            let avgdl = total_len as f64 / tools.len() as f64;
            let mut inner = index.inner.write().unwrap();
            inner.tools = tools;
            inner.tokens = tokens;
            inner.df = df;
            inner.avgdl = avgdl;
        }

        // Gmail connector NOT enabled for agent → all gmail tools denied.
        let perms = PermissionContext {
            agent_id: Uuid::nil(),
            enabled_connectors: vec![connector_id("slack"), connector_id("github")]
                .into_iter()
                .collect(),
            rules: vec![],
            hash: "test".to_string(),
        };

        let results = index
            .search_tools(
                "send an email",
                &all_connector_ids(),
                &EffectiveAccess::unrestricted(&perms),
                5,
            )
            .await;

        for r in &results {
            assert_ne!(
                r.connector_id,
                connector_id("gmail"),
                "gmail tools should be filtered by agent perms"
            );
        }
    }

    #[tokio::test]
    async fn bm25_hides_tools_outside_the_user_entitlement() {
        use crate::entitlements::{ToolSet, UserEntitlement};
        let index = Bm25SearchIndex::new();
        {
            let tools = sample_tools();
            let tokens: Vec<Vec<String>> = tools
                .iter()
                .map(|t| tokenize(&tool_search_text(&t.tool_name, t.description.as_deref())))
                .collect();
            let mut df: HashMap<String, usize> = HashMap::new();
            for doc_tokens in &tokens {
                let unique: HashSet<&str> = doc_tokens.iter().map(|s| s.as_str()).collect();
                for t in unique {
                    *df.entry(t.to_string()).or_default() += 1;
                }
            }
            let total_len: usize = tokens.iter().map(|t| t.len()).sum();
            let avgdl = total_len as f64 / tools.len() as f64;
            let mut inner = index.inner.write().unwrap();
            inner.tools = tools;
            inner.tokens = tokens;
            inner.df = df;
            inner.avgdl = avgdl;
        }
        let perms = permissive_perms();
        // Entitled to nothing on gmail (no entry) and to Slack tools only.
        let ent =
            UserEntitlement::Restricted(HashMap::from([(connector_id("slack"), ToolSet::All)]));
        let results = index
            .search_tools(
                "send an email message",
                &all_connector_ids(),
                &EffectiveAccess::new(&perms, &ent),
                10,
            )
            .await;
        assert!(!results.is_empty());
        assert!(
            results
                .iter()
                .all(|r| r.connector_id == connector_id("slack")),
            "only entitled connectors may surface"
        );
    }

    #[tokio::test]
    async fn bm25_respects_limit() {
        let index = Bm25SearchIndex::new();
        {
            let tools = sample_tools();
            let tokens: Vec<Vec<String>> = tools
                .iter()
                .map(|t| tokenize(&tool_search_text(&t.tool_name, t.description.as_deref())))
                .collect();
            let mut df: HashMap<String, usize> = HashMap::new();
            for doc_tokens in &tokens {
                let unique: HashSet<&str> = doc_tokens.iter().map(|s| s.as_str()).collect();
                for t in unique {
                    *df.entry(t.to_string()).or_default() += 1;
                }
            }
            let total_len: usize = tokens.iter().map(|t| t.len()).sum();
            let avgdl = total_len as f64 / tools.len() as f64;
            let mut inner = index.inner.write().unwrap();
            inner.tools = tools;
            inner.tokens = tokens;
            inner.df = df;
            inner.avgdl = avgdl;
        }

        let results = index
            .search_tools(
                "email",
                &all_connector_ids(),
                &EffectiveAccess::unrestricted(&permissive_perms()),
                2,
            )
            .await;

        assert!(results.len() <= 2, "should respect limit of 2");
    }

    #[tokio::test]
    async fn bm25_empty_query_returns_empty() {
        let index = Bm25SearchIndex::new();
        let results = index
            .search_tools(
                "",
                &all_connector_ids(),
                &EffectiveAccess::unrestricted(&permissive_perms()),
                5,
            )
            .await;
        assert!(results.is_empty(), "empty query should return empty");
    }

    /// The savings baseline: every tool of the asked-for connectors the agent may see, whatever
    /// the query, and nothing from a connector it was not asked about or may not use.
    #[test]
    fn granted_tools_lists_the_asked_connectors_permitted_tools_unranked() {
        let index = Bm25SearchIndex::new();
        index.index(sample_tools());
        let perms = PermissionContext {
            enabled_connectors: [connector_id("slack"), connector_id("github")]
                .into_iter()
                .collect(),
            ..permissive_perms()
        };

        let granted = index.granted_tools(
            &[connector_id("gmail"), connector_id("slack")],
            &EffectiveAccess::unrestricted(&perms),
        );

        let names: HashSet<&str> = granted.iter().map(|m| m.tool_name.as_str()).collect();
        // gmail is asked for but not enabled; github is enabled but not asked for.
        assert_eq!(
            names,
            HashSet::from(["SLACK_CHAT_POST_MESSAGE", "SLACK_LIST_CHANNELS"])
        );
        assert!(granted.iter().all(|m| m.score == 0.0));
        assert!(
            NoopSearchIndex
                .granted_tools(
                    &all_connector_ids(),
                    &EffectiveAccess::unrestricted(&permissive_perms()),
                )
                .is_empty()
        );
    }

    #[tokio::test]
    async fn noop_always_returns_empty() {
        let index = NoopSearchIndex;
        let results = index
            .search_tools(
                "anything",
                &all_connector_ids(),
                &EffectiveAccess::unrestricted(&permissive_perms()),
                10,
            )
            .await;
        assert!(results.is_empty());
    }

    // ─── Semantic fallback tests ───────────────────────────────────────────

    /// Router stand-in whose every call fails.
    struct FailingBackend;

    #[async_trait]
    impl nasiko_orchestrator::llm_backend::LlmBackend for FailingBackend {
        async fn chat(
            &self,
            _call: &LlmCallContext,
            _body: serde_json::Value,
        ) -> std::result::Result<serde_json::Value, nasiko_orchestrator::llm_backend::LlmError>
        {
            Err(nasiko_orchestrator::llm_backend::LlmError::failed(
                None,
                "unavailable",
            ))
        }
        async fn embed(
            &self,
            _call: &LlmCallContext,
            _model: &str,
            _texts: &[String],
        ) -> std::result::Result<Vec<Vec<f32>>, String> {
            Err("unavailable".into())
        }
        fn provider(&self) -> String {
            "test".into()
        }
    }

    #[tokio::test]
    async fn embed_batch_rejects_vector_count_mismatch() {
        struct ShortBackend;
        #[async_trait]
        impl nasiko_orchestrator::llm_backend::LlmBackend for ShortBackend {
            async fn chat(
                &self,
                _call: &LlmCallContext,
                _body: serde_json::Value,
            ) -> std::result::Result<serde_json::Value, nasiko_orchestrator::llm_backend::LlmError>
            {
                Err(nasiko_orchestrator::llm_backend::LlmError::failed(
                    None, "unused",
                ))
            }
            async fn embed(
                &self,
                call: &LlmCallContext,
                _model: &str,
                _texts: &[String],
            ) -> std::result::Result<Vec<Vec<f32>>, String> {
                assert_eq!(call.component, EMBEDDING_COMPONENT);
                assert_eq!(call.user_id, Uuid::nil());
                Ok(vec![vec![1.0]])
            }
            fn provider(&self) -> String {
                "test".into()
            }
        }
        let client = EmbeddingClient {
            backend: std::sync::Arc::new(ShortBackend),
            model: "m".into(),
        };
        let err: String = client
            .embed_for_storage(&["a".to_string(), "b".to_string()])
            .await
            .unwrap_err();
        assert!(err.contains("1 vectors for 2 inputs"), "{err}");
    }

    #[tokio::test]
    async fn semantic_falls_back_to_bm25_when_query_embedding_fails() {
        // Nothing listens on port 1, so the Redis cache and the embedding call
        // both fail at once without leaving the machine.
        let index = SemanticSearchIndex::new(
            nasiko_redis::SharedRedis::new(redis::Client::open("redis://127.0.0.1:1").unwrap()),
            std::sync::Arc::new(FailingBackend),
            "test-model".to_string(),
        );
        index.bm25.index(sample_tools());

        let results = index
            .search_tools(
                "send an email",
                &all_connector_ids(),
                &EffectiveAccess::unrestricted(&permissive_perms()),
                5,
            )
            .await;

        assert!(
            !results.is_empty(),
            "should fall back to BM25 instead of returning empty"
        );
        assert_eq!(
            results[0].tool_name, "GMAIL_SEND_EMAIL",
            "top result should match the BM25 ranking"
        );
    }

    // ─── Cosine similarity tests ───────────────────────────────────────────

    #[test]
    fn cosine_identical_vectors() {
        let a = vec![1.0, 2.0, 3.0];
        assert!((cosine_similarity(&a, &a) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn cosine_orthogonal_vectors() {
        let a = vec![1.0, 0.0];
        let b = vec![0.0, 1.0];
        assert!(cosine_similarity(&a, &b).abs() < 1e-6);
    }

    #[test]
    fn cosine_zero_vector_returns_zero() {
        let a = vec![1.0, 2.0];
        let b = vec![0.0, 0.0];
        assert_eq!(cosine_similarity(&a, &b), 0.0);
    }

    // ─── Serialization round-trip tests ────────────────────────────────────

    #[test]
    fn f32_bytes_roundtrip() {
        let original = vec![1.5f32, -2.3, 0.0, f32::MAX, f32::MIN];
        let bytes = f32_vec_to_bytes(&original);
        let recovered = bytes_to_f32_vec(&bytes);
        assert_eq!(original, recovered);
    }

    /// Stored vectors of 4 numbers stored as `p/m`; questions of 2 numbers in `small`. Counts the
    /// stored vectors it turns into index vectors.
    struct TwoSpaceBackend {
        shrinks: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl nasiko_orchestrator::llm_backend::LlmBackend for TwoSpaceBackend {
        async fn chat(
            &self,
            _call: &LlmCallContext,
            _body: serde_json::Value,
        ) -> std::result::Result<serde_json::Value, nasiko_orchestrator::llm_backend::LlmError>
        {
            Err(nasiko_orchestrator::llm_backend::LlmError::failed(
                None, "unused",
            ))
        }
        async fn embed(
            &self,
            _call: &LlmCallContext,
            _model: &str,
            texts: &[String],
        ) -> std::result::Result<Vec<Vec<f32>>, String> {
            Ok(texts.iter().map(|_| vec![1.0, 2.0]).collect())
        }
        fn embedding_identity(&self, _model: &str) -> String {
            "p/m".into()
        }
        fn search_identity(&self, _model: &str) -> String {
            "small".into()
        }
        fn to_search_space(&self, identity: &str, stored: Vec<f32>) -> Option<Vec<f32>> {
            if identity == "small" {
                return Some(stored);
            }
            self.shrinks
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some(stored[..2].to_vec())
        }
        fn provider(&self) -> String {
            "test".into()
        }
    }

    /// An index left in `p/m` with its stored vectors, as a server builds it before any fallback:
    /// `alpha` holds its stored vector; `beta` a vector it doesn't recognise as stored.
    fn index_left_in_the_stored_space() -> (SemanticSearchIndex, std::sync::Arc<TwoSpaceBackend>) {
        let backend = std::sync::Arc::new(TwoSpaceBackend {
            shrinks: std::sync::atomic::AtomicUsize::new(0),
        });
        let index = SemanticSearchIndex::new(
            nasiko_redis::SharedRedis::new(redis::Client::open("redis://127.0.0.1:1").unwrap()),
            std::sync::Arc::clone(&backend) as SharedLlmBackend,
            "m".into(),
        );
        let tools = vec![
            tool("slack", "alpha_tool", "alpha things"),
            tool("slack", "beta_tool", "beta things"),
        ];
        index.bm25.index(tools.clone());
        let alpha = vec![1.0, 2.0, 3.0, 4.0];
        {
            let mut inner = index.inner.write().unwrap();
            inner.origins = vec![
                Some(VectorOrigin {
                    identity: "p/m".into(),
                    stored_hash: hash_values(&alpha),
                }),
                Some(VectorOrigin {
                    identity: "p/m+lift".into(),
                    stored_hash: 0,
                }),
            ];
            inner.embeddings = vec![alpha, vec![9.0, 9.0]];
            inner.tools = tools;
            inner.space = "p/m".into();
        }
        (index, backend)
    }

    #[tokio::test]
    async fn the_index_is_converted_from_memory_and_only_stored_vectors_are_used() {
        let (index, backend) = index_left_in_the_stored_space();
        let converted = index.convert_in_memory("small").await;
        assert_eq!(converted, 1);
        let inner = index.inner.read().unwrap();
        assert_eq!(inner.space, "small");
        assert_eq!(inner.embeddings[0], vec![1.0, 2.0], "alpha, shrunk");
        assert!(
            inner.embeddings[1].is_empty(),
            "beta, left to keyword search"
        );
        assert_eq!(backend.shrinks.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_search_that_finds_the_index_in_another_space_converts_it_once() {
        let (index, backend) = index_left_in_the_stored_space();
        let perms = permissive_perms();
        for _ in 0..2 {
            let found = index
                .search_tools(
                    "anything",
                    &all_connector_ids(),
                    &EffectiveAccess::unrestricted(&perms),
                    1,
                )
                .await;
            assert_eq!(found[0].tool_name, "alpha_tool");
            assert!(found[0].score > 0.99, "a real score, not 0");
        }
        assert_eq!(
            backend.shrinks.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "converted once"
        );
        assert_eq!(index.inner.read().unwrap().space, "small");
    }

    #[tokio::test]
    async fn a_search_while_the_index_is_held_uses_keywords() {
        let (index, backend) = index_left_in_the_stored_space();
        let perms = permissive_perms();
        let _held = index.rebuild_lock.lock().await;
        let found = index
            .search_tools(
                "beta",
                &all_connector_ids(),
                &EffectiveAccess::unrestricted(&perms),
                1,
            )
            .await;
        assert_eq!(found[0].tool_name, "beta_tool", "found by its words");
        assert_eq!(backend.shrinks.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            index.inner.read().unwrap().space,
            "p/m",
            "left for the holder"
        );
    }

    #[tokio::test]
    async fn a_rebuild_that_cannot_read_the_database_converts_the_index_in_memory() {
        let (index, _) = index_left_in_the_stored_space();
        // Nothing listens on port 1: every read fails at once.
        let unreachable = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(2))
            .connect_lazy("postgres://u:p@127.0.0.1:1/none")
            .expect("lazy pool");
        assert!(index.rebuild(&unreachable).await.is_err());
        let inner = index.inner.read().unwrap();
        assert_eq!(inner.space, "small", "converted before any search");
        assert_eq!(inner.embeddings[0], vec![1.0, 2.0]);
        assert_eq!(inner.tools.len(), 2, "the tools it held are kept");
    }
}
