use std::collections::HashSet;

use nasiko_compress::Policy;

use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::context_selection::ContextSelectionStrategy;
use crate::pacms_selector::PacmsSelector;
use crate::vector_store::{VectorStore, cosine_similarity};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

/// One user query paired with the assistant's reply that followed it, in a
/// session's chronological message stream. This is the candidate unit for
/// the `topk` context-selection strategy (`SessionHistory::fetch_topk`).
#[derive(Debug, Clone)]
pub struct MessagePair {
    pub query: String,
    pub answer: String,
}

/// The `chat_messages.metadata` key marking a row as an orchestrator refusal,
/// which keeps it out of the next turn's reasoning context.
///
/// Exported because the **writer lives in another crate** (`nasiko_server`'s
/// `usage_meta::insert_assistant_message`) while the only reader is the SQL in
/// [`SessionHistory::fetch`]. The two were independent string literals, so a
/// typo or a rename on either side would have silently stopped the filter
/// matching — and the symptom is not an error, it is the live bug this tag
/// exists to prevent quietly coming back: refusals re-enter the prompt and the
/// session teaches itself to keep refusing. `the_filter_reads_the_key_the_writer_writes`
/// pins the SQL against this constant.
pub const REFUSAL_METADATA_KEY: &str = "orchestrator_refusal";

/// A turn that ended as failed. Kept in the transcript so a reload still shows
/// the failure, but never read back as something the assistant said. Written by
/// `nasiko_server` (`chat::models::turn_error_metadata`), filtered here.
pub const TURN_ERROR_METADATA_KEY: &str = "turn_error";

/// The history query. A `const` rather than an inline literal so the test below
/// can assert it actually mentions [`REFUSAL_METADATA_KEY`].
const FETCH_HISTORY_SQL: &str = "SELECT role, content FROM chat_messages \
     WHERE session_id = $1 \
       AND NOT COALESCE((metadata->>'orchestrator_refusal')::boolean, false) \
       AND (metadata->'turn_error') IS NULL \
     ORDER BY timestamp DESC LIMIT $2";

/// One tiered message as the cold-history hook returns it: `(role, content, metadata JSON)`.
pub struct ColdHistoryRow {
    pub role: String,
    pub content: String,
    pub metadata: Option<String>,
}

/// Future returned by a [`ColdHistoryLoader`]: whole conversation, oldest first.
pub type ColdHistoryFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Option<Vec<ColdHistoryRow>>> + Send>>;

/// Loads a tiered session (`chat_sessions.cold_since` set) merged hot+cold.
///
/// This crate cannot build an `EventStore` (it only receives a `PgPool`, not the Lance
/// location/tiering config), so the server registers one via [`set_cold_history_loader`]
/// backed by `EventStore::load_session`. Unset → hot rows only (old behaviour).
pub type ColdHistoryLoader = std::sync::Arc<dyn Fn(String) -> ColdHistoryFuture + Send + Sync>;

static COLD_HISTORY: std::sync::OnceLock<ColdHistoryLoader> = std::sync::OnceLock::new();

/// Register the cold-history loader once at startup. Later calls are ignored.
pub fn set_cold_history_loader(loader: ColdHistoryLoader) {
    let _ = COLD_HISTORY.set(loader);
}

/// Which rows a history read keeps; each variant's SQL and its cold-row filter must agree.
#[derive(Clone, Copy)]
enum HistoryFilter {
    /// [`FETCH_HISTORY_SQL`]: drops refusals and failed turns.
    Context,
    /// [`FETCH_PAIRS_SQL`]: drops failed turns only.
    Pairs,
}

impl HistoryFilter {
    fn sql(self) -> &'static str {
        match self {
            HistoryFilter::Context => FETCH_HISTORY_SQL,
            HistoryFilter::Pairs => FETCH_PAIRS_SQL,
        }
    }
}

/// Apply `filter`'s SQL conditions to an oldest-first merged conversation and return the
/// newest `limit` as `(role, content)`, newest first — the same shape the SQL path yields.
fn select_cold_history(
    rows: Vec<ColdHistoryRow>,
    limit: usize,
    filter: HistoryFilter,
) -> Vec<(String, String)> {
    let kept: Vec<(String, String)> = rows
        .into_iter()
        .filter(|r| {
            let meta: serde_json::Value = r
                .metadata
                .as_deref()
                .and_then(|m| serde_json::from_str(m).ok())
                .unwrap_or(serde_json::Value::Null);
            let refusal = matches!(filter, HistoryFilter::Context)
                && match &meta[REFUSAL_METADATA_KEY] {
                    serde_json::Value::Bool(b) => *b,
                    serde_json::Value::String(s) => s == "true",
                    _ => false,
                };
            !refusal
                && meta
                    .get(TURN_ERROR_METADATA_KEY)
                    .is_none_or(|v| v.is_null())
        })
        .map(|r| (r.role, r.content))
        .collect();
    kept.into_iter().rev().take(limit).collect()
}

/// Hot rows, or the merged conversation when the session is tiered and a loader is set.
async fn history_rows(
    session_id: &str,
    pool: &PgPool,
    limit: usize,
    filter: HistoryFilter,
) -> Vec<(String, String)> {
    if let Some(loader) = COLD_HISTORY.get() {
        let cold: bool = sqlx::query_scalar::<_, bool>(
            "SELECT cold_since IS NOT NULL FROM chat_sessions WHERE session_id = $1",
        )
        .bind(session_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or(false);
        if cold && let Some(rows) = loader(session_id.to_string()).await {
            return select_cold_history(rows, limit, filter);
        }
    }
    sqlx::query_as::<_, (String, String)>(filter.sql())
        .bind(session_id)
        .bind(limit as i64)
        .fetch_all(pool)
        .await
        .unwrap_or_default()
}

/// The pair pool's query, with the same failed-turn filter.
const FETCH_PAIRS_SQL: &str = "SELECT role, content FROM chat_messages \
     WHERE session_id = $1 AND (metadata->'turn_error') IS NULL \
     ORDER BY timestamp DESC LIMIT $2";

/// Chars per token when no provider usage is available to calibrate against. The same divisor the
/// llm-router falls back to (`nasiko_llm_router::savings::DEFAULT_CHARS_PER_TOKEN`) and the one
/// `PacmsSelector` budgets with, so the pool measured here and the budget it was selected against
/// are counted in the same unit.
const CHARS_PER_TOKEN: usize = 4;

pub(crate) fn est_tokens(bytes: usize) -> usize {
    bytes / CHARS_PER_TOKEN
}

/// What selection chose from, and what it kept, for one request.
///
/// The counterfactual the Optimization page is built on. Both halves exist only for the few
/// milliseconds between the pool read and the selected slice being handed to the caller, so they
/// are captured here and travel out on [`SessionHistory`] — nothing downstream can reconstruct
/// them.
///
/// Counts only, never message content: this is written to a span, where an agent's own exporter
/// can read it.
#[derive(Debug, Clone, Default)]
pub struct ContextReport {
    /// Messages selection chose from, before selection. The "without optimization" baseline.
    pub pool_messages: usize,
    /// Estimated tokens of the pool, uncompressed — what would have been sent with no optimization.
    pub pool_tokens: usize,
    pub kept_messages: usize,
    pub kept_tokens: usize,
    /// Bytes removed by history compression (IP-4). Zero when it did not run.
    pub compressed_bytes_saved: usize,
    /// `pacms` | `topk` | `lastk`, set by [`crate::context_selection::fetch_for_user`].
    pub strategy: Option<&'static str>,
    /// `low` | `medium` | `high`, same.
    pub level: Option<&'static str>,
    /// The token budget applied (PACMS only).
    pub budget: Option<usize>,
    /// Selection fell back — embeddings unavailable, or no complete pairs.
    pub fallback: bool,
}

impl ContextReport {
    fn kept_from(messages: &[ChatMessage]) -> (usize, usize) {
        let bytes: usize = messages.iter().map(|m| m.content.len()).sum();
        (messages.len(), est_tokens(bytes))
    }

    fn set_kept(&mut self, messages: &[ChatMessage]) {
        let (count, tokens) = Self::kept_from(messages);
        self.kept_messages = count;
        self.kept_tokens = tokens;
    }
}

/// Byte and message counts for one pool read, so the saving can be split between what compression
/// removed and what selection dropped without the two double-counting.
#[derive(Debug, Clone, Copy, Default)]
struct PoolCounts {
    messages: usize,
    /// Before compression — the honest baseline.
    bytes_in: usize,
    /// After compression — what selection actually scored over.
    bytes_out: usize,
}

#[derive(Debug, Clone, Default)]
pub struct SessionHistory {
    pub messages: Vec<ChatMessage>,
    pub report: ContextReport,
}

/// Per-call tuning knobs for [`SessionHistory::fetch_context`], bundled so
/// the dispatcher's argument count stays reasonable. Built for callers by
/// `ContextTiers::resolve` — nothing outside this crate constructs one, so
/// the operator-configured tier table is the only way in.
pub(crate) struct ContextFetchConfig {
    /// Candidate window both embedding-backed strategies draw from: the pool
    /// `fetch_pacms` selects a budget-fitting subset of, and the pool
    /// `fetch_topk` pairs up and ranks. Ignored by `LastK`, which is sized by
    /// `lastk_limit` alone.
    pub pool_size: usize,
    /// `fetch_pacms`'s token budget, already resolved from the user's
    /// `PacmsBudgetLevel` tier (ignored by `TopK`/`LastK`).
    pub token_budget: usize,
    /// `fetch_pacms`'s mandatory-recent window (ignored by `TopK`/`LastK`).
    pub mandatory_recent: usize,
    /// Number of most-relevant pairs `fetch_topk` keeps — resolved from the
    /// same `PacmsBudgetLevel` tier as `token_budget` above, via
    /// `PacmsBudgetLevel::k` (ignored by `Pacms`).
    pub topk_count: usize,
    /// Recency window for the standalone `LastK` strategy, and for `TopK`'s
    /// fallback when embeddings are unavailable or the session has no
    /// pairs — same tier-derived value as `topk_count` (ignored by `Pacms`).
    pub lastk_limit: usize,
    /// Structural compression applied to each message as it is read, before
    /// any strategy scores, embeds or truncates it (IP-4). Disabled by
    /// default, so an unconfigured deployment selects over exactly the text it
    /// selected over before.
    pub compress: Policy<'static>,
}

impl SessionHistory {
    /// History assembled from messages directly, with no selection report.
    ///
    /// For callers that did not run selection — tests, and any path that hands over a slice it
    /// already holds. A default report reads as "nothing was pooled", which is what keeps such a
    /// caller out of the Optimization page's counts.
    pub fn from_messages(messages: Vec<ChatMessage>) -> Self {
        Self {
            messages,
            report: ContextReport::default(),
        }
    }

    /// Take the LATEST `limit` messages, then restore chronological order —
    /// `ORDER BY timestamp ASC LIMIT n` would pin the window to the oldest
    /// messages and never advance in long sessions.
    /// `compress` runs here, at the read, and nowhere later. That ordering is the whole of
    /// IP-4's correctness: every strategy downstream — PACMS's token budget, TopK's embeddings,
    /// LastK's window — measures the text it is handed. Compress after selection and the
    /// selector fills a tier's budget with full-size text that then halves, so a user silently
    /// receives half the context tier they chose. Compress before it, and the same budget holds
    /// more turns, which is the saving.
    async fn fetch_raw(
        session_id: &str,
        pool: &PgPool,
        limit: usize,
        compress: &Policy<'_>,
    ) -> (Vec<ChatMessage>, PoolCounts) {
        // Rows tagged `orchestrator_refusal` are excluded from reasoning context
        // on purpose. A refusal is persisted so the human still sees it in the
        // transcript, but feeding it back as prior assistant output teaches the
        // model that refusing is what this conversation does — observed live as a
        // session that refused once and then refused every following turn,
        // including ones a deployed agent plainly covered. The row stays in
        // `chat_messages`; it just never becomes part of the next turn's prompt.
        // Nothing here writes that tag: it is set by whatever policy produced the
        // refusal, and with no policy configured no row ever carries it.
        let (mut bytes_in, mut bytes_out, mut touched) = (0usize, 0usize, 0usize);
        let mut messages: Vec<ChatMessage> =
            history_rows(session_id, pool, limit, HistoryFilter::Context)
                .await
                .into_iter()
                .map(|(role, content)| {
                    let before = content.len();
                    let content = nasiko_compress::compress(&content, compress).into_text();
                    bytes_in += before;
                    bytes_out += content.len();
                    if content.len() < before {
                        touched += 1;
                    }
                    ChatMessage { role, content }
                })
                .collect();

        // IP-4 had no per-request record of any kind, so a run could not be told apart from one
        // where it did nothing — the difference only showed up as a token delta two layers away.
        // Emitted at INFO and keyed by session so a single run can be audited from the logs.
        if touched > 0 {
            tracing::info!(
                target: "nasiko::orchestrator::history_compress",
                session_id,
                bytes_in,
                bytes_out,
                messages_touched = touched,
                saved_pct = (100.0 * (bytes_in - bytes_out) as f64 / bytes_in.max(1) as f64),
                "history compressed before selection"
            );
        }
        messages.reverse();
        let counts = PoolCounts {
            messages: messages.len(),
            bytes_in,
            bytes_out,
        };
        (messages, counts)
    }

    /// Messages and uncompressed bytes the pool *would* have held, without reading the text.
    ///
    /// `LastK` and `TopK` never materialize the pool — they read their own narrower window — so the
    /// baseline the Optimization page divides by does not exist in memory for them. This counts it
    /// in the database instead of pulling 150 message bodies into the process to measure them.
    ///
    /// Mirrors [`FETCH_HISTORY_SQL`]'s refusal filter exactly: a baseline that counted rows the
    /// read would have skipped would overstate every saving. `octet_length`, not `length`, because
    /// the compared figure is Rust's `str::len`.
    async fn baseline_pool_counts(session_id: &str, pool: &PgPool, pool_size: usize) -> PoolCounts {
        let row: (i64, Option<i64>) = sqlx::query_as(
            "SELECT COUNT(*), SUM(octet_length(content)) FROM ( \
                 SELECT content FROM chat_messages \
                  WHERE session_id = $1 \
                    AND NOT COALESCE((metadata->>'orchestrator_refusal')::boolean, false) \
                  ORDER BY timestamp DESC LIMIT $2) t",
        )
        .bind(session_id)
        .bind(pool_size as i64)
        .fetch_one(pool)
        .await
        .unwrap_or((0, None));

        let bytes = row.1.unwrap_or(0).max(0) as usize;
        PoolCounts {
            messages: row.0.max(0) as usize,
            bytes_in: bytes,
            bytes_out: bytes,
        }
    }

    /// The pool, as read, with no selection applied (CX-5's "context optimization off").
    ///
    /// Distinct from [`Self::fetch`], which is the fixed-window HITL read: this one is sized by the
    /// deployment's pool, carries the compression policy, and reports `pool == kept`, so a user who
    /// switches selection off shows as saving nothing rather than dropping off the page.
    pub async fn fetch_pool_unselected(
        session_id: &str,
        pool: &PgPool,
        pool_size: usize,
        compress: &Policy<'_>,
    ) -> Self {
        let (messages, counts) = Self::fetch_raw(session_id, pool, pool_size, compress).await;
        let mut report = ContextReport {
            pool_messages: counts.messages,
            pool_tokens: est_tokens(counts.bytes_in),
            compressed_bytes_saved: counts.bytes_in.saturating_sub(counts.bytes_out),
            ..Default::default()
        };
        report.set_kept(&messages);
        Self { messages, report }
    }

    /// Plain recency read, uncompressed.
    ///
    /// This is the fixed-window path (HITL resume, and anything else reading history directly
    /// rather than through a resolved tier), not a budgeted selection. It is deliberately left
    /// verbatim: the resume prompt is the one turn where the model is told *not* to call anyone
    /// again, so eliding the history it is reasoning over has no second chance to recover.
    /// Compression reaches history through [`Self::fetch_context`], which carries a policy.
    pub async fn fetch(session_id: &str, pool: &PgPool, limit: usize) -> Self {
        let (messages, counts) = Self::fetch_raw(session_id, pool, limit, &Policy::default()).await;
        let mut report = ContextReport {
            pool_messages: counts.messages,
            pool_tokens: est_tokens(counts.bytes_in),
            ..Default::default()
        };
        report.set_kept(&messages);
        Self { messages, report }
    }

    /// Replace this read's narrow window with the pool a budgeted strategy would have chosen from.
    ///
    /// `LastK` reads `lastk_limit` messages and keeps all of them, so measured against its own read
    /// it saves nothing — yet it is saving the rest of the pool, which it never fetched. Without
    /// this the page would report a real strategy as doing nothing.
    async fn widen_baseline(&mut self, session_id: &str, pool: &PgPool, pool_size: usize) {
        if pool_size <= self.report.pool_messages {
            return;
        }
        let counts = Self::baseline_pool_counts(session_id, pool, pool_size).await;
        self.report.pool_messages = counts.messages;
        self.report.pool_tokens = est_tokens(counts.bytes_in);
    }

    /// PACMS-selected context: pulls a wider `pool_size` window of recent
    /// messages, then uses `PacmsSelector` to pick a `token_budget`-fitting,
    /// query-relevant, coverage-diversified subset instead of plain
    /// recency truncation — the most recent `mandatory_recent` messages in
    /// the pool are always kept, so the immediate thread is never dropped.
    ///
    /// Falls back to `select_lastk` (no embeddings) if selection fails (e.g.
    /// the embeddings API is down) so a transient failure degrades to the
    /// old recency behavior instead of breaking the request.
    // Eight, because the knobs are passed individually: `ContextFetchConfig` bundles exactly
    // these for the dispatcher, but it is `pub(crate)` and this entry point is public.
    #[allow(clippy::too_many_arguments)]
    pub async fn fetch_pacms(
        session_id: &str,
        pool: &PgPool,
        vector_store: &VectorStore,
        query: &str,
        pool_size: usize,
        token_budget: usize,
        mandatory_recent: usize,
        compress: &Policy<'_>,
    ) -> Self {
        let (messages, counts) = Self::fetch_raw(session_id, pool, pool_size, compress).await;
        let mut report = ContextReport {
            pool_messages: counts.messages,
            pool_tokens: est_tokens(counts.bytes_in),
            compressed_bytes_saved: counts.bytes_in.saturating_sub(counts.bytes_out),
            ..Default::default()
        };
        if messages.is_empty() {
            return Self { messages, report };
        }

        let candidates: Vec<String> = messages
            .iter()
            .map(|m| format!("{}: {}", m.role, m.content))
            .collect();

        let n = candidates.len();
        let mandatory: HashSet<usize> = (n.saturating_sub(mandatory_recent)..n).collect();

        let selector = PacmsSelector::new(vector_store);
        let selected = match selector
            .select_pacms(&candidates, query, token_budget, Some(&mandatory))
            .await
        {
            Ok(idx) => idx,
            Err(e) => {
                tracing::warn!(%e, "PACMS context selection failed — falling back to recency selection");
                report.fallback = true;
                selector.select_lastk(&candidates, token_budget, Some(&mandatory))
            }
        };

        let mut selected = selected;
        selected.sort_unstable();
        let selected_set: HashSet<usize> = selected.iter().copied().collect();

        // Counts, indexes and flags only. These lines used to carry the user's query and every
        // pooled message's body, which put whole conversations into the log sink of anyone running
        // this target at debug — a far wider audience than the chat itself has.
        tracing::debug!(
            target: "pacms_context",
            session_id,
            selected_count = selected.len(),
            pool_size = n,
            "PACMS context selection — kept {}/{} pooled messages",
            selected.len(),
            n
        );
        for (i, m) in messages.iter().enumerate() {
            let kept = selected_set.contains(&i);
            tracing::debug!(
                target: "pacms_context",
                pool_index = i,
                kept,
                mandatory = mandatory.contains(&i),
                role = %m.role,
                chars = m.content.len(),
                "{} [{i}] {}",
                if kept { "KEPT" } else { "DROP" },
                m.role
            );
        }

        let messages: Vec<ChatMessage> = selected
            .into_iter()
            .filter_map(|i| messages.get(i).cloned())
            .collect();

        report.set_kept(&messages);
        Self { messages, report }
    }

    /// Dispatch to the user's selected context-selection strategy.
    ///
    /// `TopK` falls back to plain recency (`fetch`, sized by
    /// `cfg.lastk_limit`) if embeddings are unavailable or the session has
    /// no complete pairs yet — the same "a transient failure degrades to
    /// recency instead of breaking the request" contract `fetch_pacms`
    /// already has via its own internal `select_lastk` fallback.
    pub(crate) async fn fetch_context(
        strategy: ContextSelectionStrategy,
        session_id: &str,
        pool: &PgPool,
        vector_store: &VectorStore,
        query: &str,
        cfg: &ContextFetchConfig,
    ) -> Self {
        match strategy {
            ContextSelectionStrategy::Pacms => {
                let mut history = Self::fetch_pacms(
                    session_id,
                    pool,
                    vector_store,
                    query,
                    cfg.pool_size,
                    cfg.token_budget,
                    cfg.mandatory_recent,
                    &cfg.compress,
                )
                .await;
                history.report.budget = Some(cfg.token_budget);
                history
            }
            ContextSelectionStrategy::TopK => {
                let history = Self::fetch_topk(
                    session_id,
                    pool,
                    query,
                    vector_store,
                    cfg.topk_count,
                    cfg.pool_size,
                    &cfg.compress,
                )
                .await;
                if history.is_empty() {
                    let mut fallback = Self::fetch(session_id, pool, cfg.lastk_limit).await;
                    fallback
                        .widen_baseline(session_id, pool, cfg.pool_size)
                        .await;
                    fallback.report.fallback = true;
                    fallback
                } else {
                    history
                }
            }
            ContextSelectionStrategy::LastK => {
                let mut history = Self::fetch(session_id, pool, cfg.lastk_limit).await;
                history
                    .widen_baseline(session_id, pool, cfg.pool_size)
                    .await;
                history
            }
        }
    }

    /// Fetch the `top_k` message pairs most relevant to `query`, ranked by
    /// cosine similarity of their (query + answer) embedding to the query's
    /// embedding — most relevant first. Unlike `fetch`/`fetch_pacms`, the
    /// result is *not* restored to chronological order, and there is no
    /// token budget or mandatory-recent floor: this is a faithful port of
    /// the plain top-k-by-relevance baseline.
    ///
    /// Returns an empty history if the session has no complete pairs, or if
    /// embedding fails for any reason (disabled vector store, API error,
    /// mismatched response) — `fetch_context` falls back to `fetch` for the
    /// `TopK` strategy when this happens.
    pub async fn fetch_topk(
        session_id: &str,
        pool: &PgPool,
        query: &str,
        vector_store: &VectorStore,
        top_k: usize,
        pool_size: usize,
        compress: &Policy<'_>,
    ) -> Self {
        let (pairs, counts) = Self::fetch_pairs(session_id, pool, pool_size, compress).await;
        let mut report = ContextReport {
            pool_messages: counts.messages,
            pool_tokens: est_tokens(counts.bytes_in),
            compressed_bytes_saved: counts.bytes_in.saturating_sub(counts.bytes_out),
            ..Default::default()
        };
        if pairs.is_empty() {
            return Self::default();
        }

        // Embed query+answer concatenated per pair, so a pair scores as
        // relevant if either half matches the current query.
        let pair_texts: Vec<String> = pairs
            .iter()
            .map(|p| format!("{} {}", p.query, p.answer))
            .collect();

        // One call for the query, one batched call for every pair.
        let query_embedding = vector_store.embed(query).await;
        let pair_embeddings = vector_store.embed_batch(&pair_texts).await;

        let (query_embedding, pair_embeddings) = match (query_embedding, pair_embeddings) {
            (Ok(q), Ok(p)) => (q, p),
            (Err(e), _) | (_, Err(e)) => {
                tracing::warn!(%e, "top-k context selection failed — embeddings unavailable");
                return Self::default();
            }
        };

        let messages = rank_pairs(&pairs, &pair_embeddings, &query_embedding, top_k);
        report.set_kept(&messages);
        Self { messages, report }
    }

    /// Pair up each `user` message with the `assistant` message that
    /// immediately follows it, over the latest `pool_size` messages.
    /// Unmatched trailing/leading messages (e.g. a query the assistant hasn't
    /// answered yet, or non user/assistant roles) are skipped.
    ///
    /// Bounded by the same `pool_size` window `fetch_pacms` draws from: this
    /// used to select the session's entire history with no `LIMIT` and embed
    /// every pair of it, so a long-running session grew both the query and
    /// the per-request embedding cost without limit.
    /// Compresses at the read for the same reason `fetch_raw` does: the pair text below is what
    /// gets embedded and ranked, so it has to be the text that will actually be sent.
    async fn fetch_pairs(
        session_id: &str,
        pool: &PgPool,
        pool_size: usize,
        compress: &Policy<'_>,
    ) -> (Vec<MessagePair>, PoolCounts) {
        // Latest `pool_size` (DESC + LIMIT), then reversed back into
        // chronological order so the pairing below sees user→assistant
        // adjacency — `ORDER BY timestamp ASC LIMIT n` would pin the window to
        // the oldest messages and never advance, the same trap `fetch_raw`
        // documents.
        // Same hot+cold source as `fetch_raw`: a resumed tiered session must not lose its
        // archived turns the moment it gains one new hot pair.
        let mut messages: Vec<(String, String)> =
            history_rows(session_id, pool, pool_size, HistoryFilter::Pairs).await;
        messages.reverse();

        // The baseline is the whole window read, not only the rows that paired up: an unpaired
        // trailing query is history this strategy chose not to send, which is a saving, not an
        // absence.
        let bytes_in: usize = messages.iter().map(|(_, c)| c.len()).sum();
        let mut saved = 0usize;

        let mut pairs = Vec::new();
        let mut i = 0;
        while i + 1 < messages.len() {
            let (role_a, content_a) = &messages[i];
            let (role_b, content_b) = &messages[i + 1];
            if role_a == "user" && role_b == "assistant" {
                let query = nasiko_compress::compress(content_a, compress).into_text();
                let answer = nasiko_compress::compress(content_b, compress).into_text();
                saved +=
                    (content_a.len() + content_b.len()).saturating_sub(query.len() + answer.len());
                pairs.push(MessagePair { query, answer });
                i += 2; // consume both messages of the pair
            } else {
                i += 1; // not a user→assistant pair here — slide the window by one
            }
        }

        let counts = PoolCounts {
            messages: messages.len(),
            bytes_in,
            bytes_out: bytes_in.saturating_sub(saved),
        };
        (pairs, counts)
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Prior user turns in the fetched window — a coarse, capped count (see
    /// `fetch`'s `limit`), used as a session-shape signal for the
    /// minimal-code ladder rather than an exact lifetime turn count.
    pub fn user_turn_count(&self) -> usize {
        self.messages.iter().filter(|m| m.role == "user").count()
    }

    /// Map to LLM-format messages (role + content pairs).
    pub fn to_llm_messages(&self) -> Vec<LlmMessage> {
        self.messages
            .iter()
            .map(|m| LlmMessage {
                role: m.role.clone(),
                content: m.content.clone(),
            })
            .collect()
    }

    /// Flat text of all messages — used as Stage 2 embedding input for re-ranking.
    pub fn summary_text(&self) -> String {
        self.messages
            .iter()
            .map(|m| format!("{}: {}", m.role, m.content))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The history ahead of `query`, without a trailing user turn that *is* `query`.
    ///
    /// `agent_proxy` persists the incoming message from a `tokio::spawn`, so whether it has
    /// landed by the time history is read is a race: when the insert wins, the message comes back
    /// as history and is then sent again as the current message, so the whole payload goes twice.
    /// On an 80 KB log that doubled the turn's input tokens. Deduplicating on content makes the
    /// result identical either way, rather than depending on which task won.
    fn before(&self, query: &str) -> &[ChatMessage] {
        match self.messages.split_last() {
            Some((last, rest)) if last.role == "user" && last.content == query => rest,
            _ => &self.messages,
        }
    }

    /// The history ahead of `query` as separate messages, deduplicated as
    /// [`Self::with_current_query`] does. For a model that is sent the history as its own
    /// messages and `query` alone as the current request, rather than one text where many models
    /// act on the first `user:` line (NAS-1855).
    pub fn messages_before(&self, query: &str) -> Vec<LlmMessage> {
        self.before(query)
            .iter()
            .map(|m| LlmMessage {
                role: m.role.clone(),
                content: m.content.clone(),
            })
            .collect()
    }

    /// Build the full query string: history context + current message.
    pub fn with_current_query(&self, query: &str) -> String {
        let deduped = self.before(query);

        if deduped.is_empty() {
            query.to_string()
        } else {
            let history = deduped
                .iter()
                .map(|m| format!("{}: {}", m.role, m.content))
                .collect::<Vec<_>>()
                .join("\n");
            format!("{history}\n\nCurrent message: {query}")
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmMessage {
    pub role: String,
    pub content: String,
}

#[cfg(test)]
mod refusal_tag_tests {
    use super::*;

    /// The writer of this tag is in another crate. Nothing but this assertion
    /// ties the two spellings together, and a mismatch fails silently — the
    /// filter simply stops matching and refusals flow back into the prompt.
    #[test]
    fn the_filter_reads_the_key_the_writer_writes() {
        assert!(
            FETCH_HISTORY_SQL.contains(REFUSAL_METADATA_KEY),
            "the history query must filter on `{REFUSAL_METADATA_KEY}`: {FETCH_HISTORY_SQL}"
        );
        // A failed turn is never something the assistant said, to either reader.
        for sql in [FETCH_HISTORY_SQL, FETCH_PAIRS_SQL] {
            assert!(sql.contains(TURN_ERROR_METADATA_KEY), "{sql}");
        }
    }
}

/// The pure selection core of `fetch_topk`: no I/O, so it can be exercised
/// with fabricated embeddings instead of a live embeddings endpoint. Scores
/// every pair by cosine similarity to `query_embedding`, sorts descending,
/// and flattens the top `top_k` pairs into `[user, assistant]` messages —
/// in similarity-rank order, not chronological order.
fn rank_pairs(
    pairs: &[MessagePair],
    pair_embeddings: &[Vec<f32>],
    query_embedding: &[f32],
    top_k: usize,
) -> Vec<ChatMessage> {
    let mut scored: Vec<(f32, &MessagePair)> = pairs
        .iter()
        .zip(pair_embeddings.iter())
        .map(|(pair, emb)| (cosine_similarity(query_embedding, emb), pair))
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

    scored
        .into_iter()
        .take(top_k)
        .flat_map(|(_, pair)| {
            [
                ChatMessage {
                    role: "user".to_string(),
                    content: pair.query.clone(),
                },
                ChatMessage {
                    role: "assistant".to_string(),
                    content: pair.answer.clone(),
                },
            ]
        })
        .collect()
}

#[cfg(test)]
mod rank_pairs_tests {
    use super::*;

    fn pair(query: &str, answer: &str) -> MessagePair {
        MessagePair {
            query: query.to_string(),
            answer: answer.to_string(),
        }
    }

    #[test]
    fn ranks_by_similarity_not_recency() {
        // Oldest pair first in the input, but its embedding is closest to
        // the query — it must come out first, not last.
        let pairs = vec![
            pair("refund status", "processed yesterday"),
            pair("shipping estimate", "3-5 business days"),
            pair("login help", "reset your password"),
        ];
        let embeddings = vec![
            vec![1.0, 0.0], // "refund" — closest to the query below
            vec![0.0, 1.0], // "shipping" — orthogonal
            vec![0.5, 0.5], // "login" — partial overlap
        ];
        let query_embedding = vec![1.0, 0.0];

        let messages = rank_pairs(&pairs, &embeddings, &query_embedding, 2);

        assert_eq!(messages.len(), 4); // top_k=2 pairs * 2 messages each
        assert_eq!(messages[0].content, "refund status");
        assert_eq!(messages[1].content, "processed yesterday");
        // Second-ranked by cosine similarity is "login" (0.5,0.5), not the
        // chronologically-second "shipping" (0.0,1.0).
        assert_eq!(messages[2].content, "login help");
        assert_eq!(messages[3].content, "reset your password");
    }

    #[test]
    fn top_k_larger_than_pool_returns_everything() {
        let pairs = vec![pair("a", "b")];
        let embeddings = vec![vec![1.0, 0.0]];
        let messages = rank_pairs(&pairs, &embeddings, &[1.0, 0.0], 10);
        assert_eq!(messages.len(), 2);
    }

    #[test]
    fn empty_pool_returns_empty() {
        let messages = rank_pairs(&[], &[], &[1.0, 0.0], 5);
        assert!(messages.is_empty());
    }
}

#[cfg(test)]
mod ip4_tests {
    use super::*;
    use crate::pacms_selector::PacmsSelector;
    use crate::vector_store::VectorStore;

    /// 300 lines of timestamped log, the shape a pasted terminal dump takes in a chat turn.
    fn noisy_turn() -> String {
        (0..300)
            .map(|i| format!("2026-01-01T00:00:00Z INFO handled request {i}\n"))
            .collect()
    }

    fn on() -> Policy<'static> {
        Policy {
            enabled: true,
            min_bytes: 0,
            ..Policy::default()
        }
    }

    #[test]
    fn disabled_by_default_so_selection_sees_exactly_what_it_saw_before() {
        let turn = noisy_turn();
        let out = nasiko_compress::compress(&turn, &Policy::default()).into_text();
        assert_eq!(out, turn);
    }

    /// The reason IP-4 compresses at the read rather than after selection (PRD §9).
    ///
    /// Compressing first means the tier's budget is spent on compressed turns, so *more* of them
    /// fit. Compressing afterwards would fill the budget with full-size text and then halve it,
    /// silently giving the user less context than the tier they chose.
    #[test]
    fn compressing_before_selection_fits_more_turns_in_the_same_budget() {
        let vs = VectorStore::disabled();
        let selector = PacmsSelector::new(&vs);
        const BUDGET: usize = 2_000;

        let raw: Vec<String> = (0..8).map(|_| noisy_turn()).collect();
        let compressed: Vec<String> = raw
            .iter()
            .map(|t| nasiko_compress::compress(t, &on()).into_text())
            .collect();

        let kept_raw = selector.select_lastk(&raw, BUDGET, None).len();
        let kept_compressed = selector.select_lastk(&compressed, BUDGET, None).len();

        assert!(
            kept_compressed > kept_raw,
            "same {BUDGET}-token budget kept {kept_compressed} compressed vs {kept_raw} raw turns"
        );
    }

    /// History flows on into the router seam, which compresses again. Without idempotence the
    /// second pass would elide an already-elided transcript.
    #[test]
    fn history_survives_a_second_pass_at_the_router_seam() {
        let once = nasiko_compress::compress(&noisy_turn(), &on()).into_text();
        let twice = nasiko_compress::compress(&once, &on()).into_text();
        assert_eq!(once, twice);
    }

    /// `fetch` is the HITL resume read. Its prompt tells the model not to delegate again, so an
    /// elision there has no second chance to be recovered — it stays verbatim by construction.
    #[test]
    fn the_fixed_window_read_carries_no_policy() {
        let src = include_str!("session_history.rs");
        let marker = "Self::fetch_raw(session_id, pool, limit, &Policy::default()).await";
        assert!(
            src.contains(marker),
            "`fetch` must keep reading history uncompressed"
        );
    }
}

#[cfg(test)]
mod current_query_dedupe_tests {
    use super::*;

    fn msg(role: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: role.into(),
            content: content.into(),
        }
    }

    fn history(messages: Vec<ChatMessage>) -> SessionHistory {
        SessionHistory {
            messages,
            report: ContextReport::default(),
        }
    }

    #[test]
    fn a_trailing_copy_of_the_current_query_is_not_sent_twice() {
        // The race `agent_proxy`'s spawned insert creates: the incoming message has already
        // landed in `chat_messages` by the time history is read.
        let h = history(vec![
            msg("user", "first question"),
            msg("assistant", "first answer"),
            msg("user", "ANALYSE THIS HUGE LOG"),
        ]);

        let out = h.with_current_query("ANALYSE THIS HUGE LOG");

        assert_eq!(
            out.matches("ANALYSE THIS HUGE LOG").count(),
            1,
            "sent twice: {out}"
        );
        assert!(out.contains("first question"), "real history must survive");
        assert!(out.ends_with("Current message: ANALYSE THIS HUGE LOG"));
    }

    #[test]
    fn the_same_turn_costs_the_same_whether_or_not_the_insert_landed() {
        // The point of the fix: the outgoing text must not depend on who won the race.
        let base = vec![msg("user", "q1"), msg("assistant", "a1")];
        let mut raced = base.clone();
        raced.push(msg("user", "current"));

        assert_eq!(
            history(base).with_current_query("current"),
            history(raced).with_current_query("current")
        );
    }

    #[test]
    fn an_earlier_identical_question_is_still_kept() {
        // Only the *trailing* copy is the race artifact. A genuine repeat earlier in the
        // conversation is real history and must not be silently dropped.
        let h = history(vec![msg("user", "same"), msg("assistant", "answer")]);

        let out = h.with_current_query("same");

        assert_eq!(
            out.matches("same").count(),
            2,
            "earlier turn was eaten: {out}"
        );
    }

    #[test]
    fn a_trailing_assistant_message_is_never_dropped() {
        let h = history(vec![msg("user", "q"), msg("assistant", "echo")]);

        let out = h.with_current_query("echo");

        assert!(
            out.contains("assistant: echo"),
            "assistant turn dropped: {out}"
        );
    }

    #[test]
    fn empty_history_still_returns_the_bare_query() {
        assert_eq!(history(vec![]).with_current_query("hello"), "hello");
    }

    #[test]
    fn history_of_only_the_duplicate_returns_the_bare_query() {
        let h = history(vec![msg("user", "hello")]);
        assert_eq!(h.with_current_query("hello"), "hello");
    }

    fn pairs(messages: Vec<LlmMessage>) -> Vec<(String, String)> {
        messages.into_iter().map(|m| (m.role, m.content)).collect()
    }

    #[test]
    fn messages_before_drops_the_raced_copy_of_the_current_message() {
        let base = vec![msg("user", "q1"), msg("assistant", "a1")];
        let mut raced = base.clone();
        raced.push(msg("user", "current"));

        let expected = vec![
            ("user".to_string(), "q1".to_string()),
            ("assistant".to_string(), "a1".to_string()),
        ];
        assert_eq!(pairs(history(base).messages_before("current")), expected);
        assert_eq!(pairs(history(raced).messages_before("current")), expected);
    }

    #[test]
    fn messages_before_keeps_an_earlier_identical_question() {
        let h = history(vec![msg("user", "status?"), msg("assistant", "green")]);
        assert_eq!(h.messages_before("status?").len(), 2);
    }
}

#[cfg(test)]
mod cold_history_tests {
    use super::*;

    fn row(role: &str, content: &str, meta: Option<&str>) -> ColdHistoryRow {
        ColdHistoryRow {
            role: role.into(),
            content: content.into(),
            metadata: meta.map(str::to_string),
        }
    }

    #[test]
    fn filters_refusals_and_turn_errors_newest_first() {
        let rows: Vec<ColdHistoryRow> = vec![
            row("user", "a", None),
            row("assistant", "no", Some(r#"{"orchestrator_refusal":true}"#)),
            row("assistant", "err", Some(r#"{"turn_error":{"x":1}}"#)),
            row("assistant", "b", Some("{}")),
            row("user", "c", None),
        ];
        let got: Vec<(String, String)> = select_cold_history(rows, 2, HistoryFilter::Context);
        assert_eq!(
            got,
            vec![
                ("user".into(), "c".into()),
                ("assistant".into(), "b".into())
            ]
        );
    }

    #[test]
    fn pairs_keep_refusals_but_drop_turn_errors() {
        let rows: Vec<ColdHistoryRow> = vec![
            row("user", "a", None),
            row("assistant", "no", Some(r#"{"orchestrator_refusal":true}"#)),
            row("user", "b", None),
            row("assistant", "err", Some(r#"{"turn_error":{"x":1}}"#)),
        ];
        let got: Vec<(String, String)> = select_cold_history(rows, 10, HistoryFilter::Pairs);
        assert_eq!(
            got,
            vec![
                ("user".into(), "b".into()),
                ("assistant".into(), "no".into()),
                ("user".into(), "a".into()),
            ]
        );
    }
}
