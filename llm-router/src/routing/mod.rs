//! Model routing — decides *which model* to call, within the destination provider the
//! resolver already fixed.
//!
//! The resolver ([`crate::resolver`]) still owns provider, credentials, and params; this
//! layer only overrides the **model**, and only at conversation/agent boundaries where
//! switching is safe. Everywhere else the model stays sticky (so tool-call state can't
//! drift). The decision follows a fixed five-level precedence — see [`route_model`].
//!
//! ```text
//! query + provider ──► classify() ──► Tier ──► registry::model_for(provider, Tier) ──► model
//! ```
//!
//! The [classifier](classifier::classify) buckets the query into a request type and
//! Thompson-samples a [`Tier`] over the provider's learned quality [cells](cells); feedback
//! from the user's next turn ([`classifier::signal`]) is folded back into those cells, so the
//! router learns which tier suffices for which kind of query. See [`route_model`].

pub mod attribution;
pub mod boundary;
pub mod cache;
pub mod catalog;
pub mod cells;
pub mod classifier;
pub mod classifier_hosted;
// Prices read from a provider's own model list; used only by `pricing_sync`.
mod listing_prices;
// The salience classifier itself — feature engine, weight loading, scoring, banding.
// Private to `routing`: only `salience.rs` (a sibling module) uses it directly, via
// `ClassifierSalienceGate`.
mod patterns;
// Which models a gated provider offers and serves: only those with a trusted price.
pub mod price_gate;
// Prices a person checked against the provider's page; applied by `pricing_sync`.
mod price_corrections;
// Where a stored price came from, read back from its `notes`; shared by `pricing_sync` and
// `price_gate`.
mod price_provenance;
pub mod pricing_sync;
// Router picks a provider refused; kept out of rotation for a while.
pub mod refusals;
pub mod registry;
pub mod salience;
mod salience_classifier;

pub use boundary::{BoundarySignals, Mode, Phase};
pub use cache::{CachedDecision, DecisionCache, NoopCache, RedisCache};
pub use cells::{CellStore, InMemoryCellStore, PgCellStore};
pub use classifier::{
    Classification, ClassifyError, ClassifyInput, GuardedClassifier, RegexClassifier,
    RequestClassifier, RequestType, Tier, classify, classify_request_type, signal,
};
pub use registry::{PgTierRegistry, TierRegistry};
pub use salience::{AllowAllGate, ClassifierSalienceGate, SalienceGate};

/// Which precedence level produced a routing decision — emitted as a structured tag so we
/// can see, per request, how the model was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteSource {
    /// Level 1 — agent config is pinned; the classifier never ran.
    Pinned,
    /// Level 2 — served from the decision cache (a continuation turn).
    CacheHit,
    /// Level 2.5 — the salience gate judged the turn non-substantive (small talk); a cheap
    /// model was served WITHOUT classifying or pinning (the decision cache is not written).
    SmallTalk,
    /// Level 3 — the classifier ran at a safe boundary.
    Classified,
    /// Level 4 — the agent's configured (`llm_config`) model.
    Config,
    /// Level 5 — no `llm_config`: the resolver's passthrough model (the request's own
    /// provider/model, per the inbound SDK surface), or the platform default as the
    /// last-resort safety net when the request supplied none.
    Default,
}

/// Inputs the precedence chain needs, assembled by the caller from the resolved config,
/// the boundary signals, and the request.
pub struct RouteInputs<'a> {
    /// The agent's id (half of the cache key).
    pub agent_id: &'a str,
    /// The **destination** provider the resolver chose (fixes which registry we look up).
    pub provider: &'a str,
    /// The model to use when no boundary/cache/pin applies — the resolver's configured or
    /// default model (Levels 4/5).
    pub fallback_model: &'a str,
    /// Whether `fallback_model` came from explicit `llm_config` (Level 4) rather than the
    /// platform default (Level 5) — used only to tag the decision.
    pub has_llm_config: bool,
    /// The pinned model, if the agent's config is compliance-locked (Level 1). `None`
    /// until S4 wires the real field.
    pub pinned_model: Option<&'a str>,
    /// Per-config tier→model overrides from the user's `llm_configs` row. When set, the
    /// router checks these before the global `model_registry` at Level 3.
    pub tier1_model: Option<&'a str>,
    pub tier2_model: Option<&'a str>,
    pub tier3_model: Option<&'a str>,
    /// Per-request boundary tags (phase/mode/conv_id).
    pub signals: &'a BoundarySignals,
    /// The query to classify (latest user message text). `None` disables classification.
    pub query: Option<&'a str>,
    /// Seed for Thompson tier sampling; `None` samples from entropy (see
    /// `GatewayConfig::router_tier_seed`).
    pub tier_seed: Option<u64>,
    /// The request carries tool definitions. A model the registry derives for it must not
    /// be one the provider lists as unable to call tools: Novita answers such a request
    /// with a 400, so a cheap small-talk pick would fail a tool-using agent's every greeting.
    pub needs_tools: bool,
}

impl RouteInputs<'_> {
    /// Whether the agent's config opts into per-request tier routing: it is configured and
    /// names at least one tier model. A config with only a `model` is a single-model config
    /// and runs that model; drawing a tier for it would fill the tier from the global registry
    /// with a model the user never picked (NAS-1222).
    fn routes_by_tier(&self) -> bool {
        self.has_llm_config
            && (self.tier1_model.is_some()
                || self.tier2_model.is_some()
                || self.tier3_model.is_some())
    }

    /// The model this config names for `tier`, if any (else the global registry decides).
    fn config_model_for(&self, tier: Tier) -> Option<&str> {
        match tier {
            Tier::Tier1 => self.tier1_model,
            Tier::Tier2 => self.tier2_model,
            Tier::Tier3 => self.tier3_model,
        }
    }
}

impl RouteSource {
    /// Stable string form — the `metadata.routing` counter key for this level (NAS-1263).
    pub fn as_label(self) -> &'static str {
        match self {
            RouteSource::Pinned => "pinned",
            RouteSource::CacheHit => "cache_hit",
            RouteSource::SmallTalk => "small_talk",
            RouteSource::Classified => "classified",
            RouteSource::Config => "config",
            RouteSource::Default => "default",
        }
    }

    /// Every level, in precedence order, so a routing block always carries the same keys and a
    /// reader can tell "this level served no call" from "this deployment never wrote the block".
    pub const ALL: [RouteSource; 6] = [
        RouteSource::Pinned,
        RouteSource::CacheHit,
        RouteSource::SmallTalk,
        RouteSource::Classified,
        RouteSource::Config,
        RouteSource::Default,
    ];
}

/// The key a conversation's sticky decision is kept under in the [`DecisionCache`]. A decision
/// names a model of one provider, so switching the agent to a config on another provider
/// mid-conversation must not send that provider the old one's model: decisions are kept per
/// destination provider. Whoever forgets a decision must use the same key.
pub fn sticky_key(conversation: &str, provider: &str) -> String {
    format!("{conversation}@{provider}")
}

/// The outcome of routing: the model to call and how it was chosen.
#[derive(Debug, Clone)]
pub struct RouteDecision {
    pub model: String,
    pub tier: Option<Tier>,
    pub source: RouteSource,
}

impl RouteDecision {
    /// What this call contributes to its usage row's `metadata.routing` block (NAS-1263): one
    /// `calls`, one for the level that served it, one for its tier if it drew one, and one for
    /// whether that overrode the resolver's model.
    ///
    /// Flat integers rather than labels, because a `trace_usage` row is a whole trace's calls
    /// merged key by key (`usage::write_trace_usage`): a label would be left holding the *last*
    /// call's level, so a turn that classifies once and then serves three cache hits would report
    /// itself as a cache hit and the classification would vanish. Counters add up instead, which
    /// is also the question the ticket asks — how many calls each level and tier served.
    pub fn to_metadata(&self, model_overridden: bool) -> serde_json::Value {
        let mut block = serde_json::Map::new();
        block.insert("calls".to_string(), serde_json::json!(1));
        for source in RouteSource::ALL {
            let served = i64::from(source == self.source);
            block.insert(source.as_label().to_string(), serde_json::json!(served));
        }
        let level = self.tier.map(Tier::as_level);
        for tier in 1..=3i16 {
            let drawn = i64::from(level == Some(tier));
            block.insert(format!("tier{tier}"), serde_json::json!(drawn));
        }
        block.insert(
            "model_overridden".to_string(),
            serde_json::json!(i64::from(model_overridden)),
        );
        serde_json::Value::Object(block)
    }
}

/// Apply the five-level precedence and return the model to call.
///
/// This always returns something — router failure is never a user-visible outage:
///
/// 1. **Pinned** (`pinned_model` set) → return it directly. No classify, no cache write.
///    Compliance-locked agents.
/// 2. **Cache hit** on `(conv_id, agent_id)` → the sticky decision for this conversation.
///    Before returning it, the current turn's message is checked for a feedback
///    [`signal`](classifier::signal); if present it is credited to the cached decision's
///    `(tier, request_type)` via [`CellStore::observe`] — this is the learning write.
///    - **Salience gate (Level 2.5)** — at a fireable boundary with a cache miss, an
///      in-process classifier ([`SalienceGate`]) judges whether the turn is substantive. Small talk
///      short-circuits here: a cheap/default model is served with source
///      [`RouteSource::SmallTalk`] and the cache is **not** written, so a greeting can never
///      pin the session. Only substantive turns fall through to Level 3.
/// 3. **Classify** — only at a fireable boundary (`switch`/`cold_start` + `free_flowing`)
///    with a query present and a registry entry for `(provider, tier)`. Loads the provider's
///    learned cells, Thompson-samples a tier, and writes the decision (incl. request type)
///    through to the cache so the next turn short-circuits at Level 2.
///
///    Levels 2–3 run only for a **tiered** config (one naming at least one tier model). A
///    tier the config leaves unset is filled from the global registry.
/// 4. **Config** — the agent's configured model (`has_llm_config`); always the answer for a
///    single-model config.
/// 5. **Default** — no `llm_config`: the resolver's `fallback_model`, which is the request's
///    own provider/model (passthrough) or the platform default as the last-resort safety net.
///
/// Learning happens *across* conversations, not within one: a conversation stays sticky to
/// its first-turn tier (Level 2), while the reward it generates updates the shared
/// provider-scoped cells that shape *future* conversations' cold-start picks.
pub async fn route_model(
    cache: &dyn DecisionCache,
    registry: &dyn TierRegistry,
    cell_store: &dyn CellStore,
    gate: &dyn SalienceGate,
    inputs: &RouteInputs<'_>,
) -> RouteDecision {
    route_model_with(&RegexClassifier, cache, registry, cell_store, gate, inputs).await
}

/// [`route_model`] with an explicit [`RequestClassifier`] for the request-type decision at
/// Level 3. The classifier runs only where Level 3 already ran (a fireable `cold_start` /
/// `switch` boundary with a cache miss); `continue` tool-loop steps and cache hits never call
/// it, so the selected tier stays sticky exactly as before.
pub async fn route_model_with(
    classifier: &dyn RequestClassifier,
    cache: &dyn DecisionCache,
    registry: &dyn TierRegistry,
    cell_store: &dyn CellStore,
    gate: &dyn SalienceGate,
    inputs: &RouteInputs<'_>,
) -> RouteDecision {
    tracing::info!(
        target: "nasiko::llm_router::routing",
        agent_id = %inputs.agent_id,
        provider = %inputs.provider,
        fallback_model = %inputs.fallback_model,
        has_llm_config = inputs.has_llm_config,
        pinned_model = ?inputs.pinned_model,
        conv_id = ?inputs.signals.conv_id,
        phase = ?inputs.signals.phase,
        mode = ?inputs.signals.mode,
        is_fireable_boundary = inputs.signals.is_fireable_boundary(),
        has_query = inputs.query.is_some(),
        "route_model: begin 5-level precedence resolution"
    );

    // Level 1 — pinned. Return directly; never cache, never re-route (that would defeat
    // the compliance lock — an unavailable pinned model surfaces downstream, not here).
    if let Some(model) = inputs.pinned_model {
        tracing::info!(
            target: "nasiko::llm_router::routing",
            agent_id = %inputs.agent_id,
            level = 1,
            source = ?RouteSource::Pinned,
            model = %model,
            "route_model: LEVEL 1 (Pinned) — agent is compliance-locked; using pinned model, classifier skipped, cache bypassed"
        );
        return RouteDecision {
            model: model.to_string(),
            tier: None,
            source: RouteSource::Pinned,
        };
    }
    tracing::debug!(
        target: "nasiko::llm_router::routing",
        "route_model: LEVEL 1 (Pinned) skipped — agent not pinned"
    );

    // Levels 2 & 3 apply only within a conversation and only when the agent's llm_config
    // names tier models (the opt-in to routing). No `conv_id`, no llm_config or a
    // single-model config ⇒ the router never fires — straight to the configured/default
    // model. Skipping Level 2 too means a conversation cached before the config lost its
    // tiers stops using that tier model at once.
    if inputs.routes_by_tier()
        && let Some(conversation) = inputs.signals.conv_id.as_deref()
    {
        let conv_key = sticky_key(conversation, inputs.provider);
        let conv_id = conv_key.as_str();
        // Level 2 — cache hit: the sticky decision for this conversation+agent.
        tracing::debug!(
            target: "nasiko::llm_router::routing",
            agent_id = %inputs.agent_id, %conv_id,
            "route_model: LEVEL 2 (CacheHit) — looking up sticky decision for (conv_id, agent_id)"
        );
        // A decision cached before the config named a different model for its tier is stale:
        // the cache key holds no config, so reusing it would keep the old model (Q3-5).
        let hit = cache.get(conv_id, inputs.agent_id).await.filter(|hit| {
            let configured = hit.tier.and_then(|tier| inputs.config_model_for(tier));
            let stale = configured.is_some_and(|model| model != hit.model);
            if stale {
                tracing::info!(
                    target: "nasiko::llm_router::routing",
                    agent_id = %inputs.agent_id, %conv_id,
                    cached_model = %hit.model,
                    tier = ?hit.tier,
                    "route_model: LEVEL 2 (CacheHit) ignored — the config now names a different model for the cached tier"
                );
            }
            !stale
        });
        if let Some(hit) = hit {
            // Learning write: this turn's user message is the verdict on the previous turn's
            // answer, which the cached decision identifies. Credit it to that (tier,
            // request_type). `signal` is conservative, so a genuine new question scores None
            // and earns no false credit.
            maybe_learn(cell_store, inputs, hit.tier, hit.request_type).await;
            tracing::info!(
                target: "nasiko::llm_router::routing",
                agent_id = %inputs.agent_id, %conv_id,
                level = 2,
                source = ?RouteSource::CacheHit,
                model = %hit.model,
                tier = ?hit.tier,
                "route_model: LEVEL 2 (CacheHit) — reusing conversation-sticky model from decision cache"
            );
            return RouteDecision {
                model: hit.model,
                tier: hit.tier,
                source: RouteSource::CacheHit,
            };
        }
        tracing::debug!(
            target: "nasiko::llm_router::routing",
            agent_id = %inputs.agent_id, %conv_id,
            "route_model: LEVEL 2 (CacheHit) miss — no sticky decision cached yet"
        );

        // Levels 2.5 & 3 — classify, but only at a boundary where re-selecting is safe.
        // (A tiered llm_config is already guarded by the outer block.)
        if inputs.signals.is_fireable_boundary()
            && let Some(query) = inputs.query
        {
            // Level 2.5 — salience gate. An in-process classifier decides whether this
            // turn is substantive enough to classify + pin. Small talk is served cheaply
            // and NEVER pins (no cache write), so a greeting can't fix the session's
            // model. Only substantive turns fall through to Level 3.
            tracing::info!(
                target: "nasiko::llm_router::routing",
                agent_id = %inputs.agent_id, %conv_id, provider = %inputs.provider,
                query_chars = query.chars().count(),
                "route_model: LEVEL 2.5 (SalienceGate) — cache miss at a fireable boundary; asking the gate whether to classify this turn"
            );
            if !gate.is_substantive(query).await {
                let model = small_talk_model(registry, inputs).await;
                tracing::info!(
                    target: "nasiko::llm_router::routing",
                    agent_id = %inputs.agent_id, %conv_id,
                    source = ?RouteSource::SmallTalk,
                    model = %model,
                    has_llm_config = inputs.has_llm_config,
                    "route_model: LEVEL 2.5 (SmallTalk) — gate judged this turn NON-substantive; serving a cheap model WITHOUT classifying or pinning (cache NOT written, so the next turn is re-evaluated)"
                );
                return RouteDecision {
                    model,
                    tier: None,
                    source: RouteSource::SmallTalk,
                };
            }
            tracing::info!(
                target: "nasiko::llm_router::routing",
                agent_id = %inputs.agent_id, %conv_id,
                "route_model: LEVEL 2.5 (SalienceGate) — gate judged this turn SUBSTANTIVE; proceeding to classify + pin (Level 3)"
            );

            tracing::info!(
                target: "nasiko::llm_router::routing",
                agent_id = %inputs.agent_id, %conv_id, provider = %inputs.provider,
                "route_model: LEVEL 3 (Classified) — at fireable boundary with a query; invoking classifier"
            );
            // Load the provider's learned quality, then Thompson-sample a tier. Production
            // uses an entropy RNG (exploration drives learning); tests seed it. The RNG
            // (`ThreadRng`) is `!Send`, so it is scoped to drop before the next `.await` — the
            // handler future must stay `Send`.
            let learned = cell_store.load(inputs.provider).await;
            // The request type comes from the configured classifier (regex by default; a
            // failing backend already degraded to regex inside `GuardedClassifier`). Only the
            // tier is then Thompson-sampled, so provider-specific cost-aware mapping is intact.
            let request_type = match classifier
                .classify(&ClassifyInput {
                    query,
                    context: None,
                })
                .await
            {
                Ok(c) => c.request_type,
                Err(_) => classifier::classify_request_type(query),
            };
            let tier = match inputs.tier_seed {
                Some(seed) => {
                    let mut rng = seeded_tier_rng(seed, inputs.provider, query, request_type);
                    classifier::classify_typed(request_type, &learned, &mut rng)
                }
                None => {
                    let mut rng = rand::rng();
                    classifier::classify_typed(request_type, &learned, &mut rng)
                }
            };
            // Per-config tier override takes priority over the global registry.
            let config_override = inputs.config_model_for(tier).map(str::to_string);
            let tier_model = match config_override {
                Some(ref m) => {
                    tracing::info!(
                        target: "nasiko::llm_router::routing",
                        agent_id = %inputs.agent_id,
                        provider = %inputs.provider,
                        tier = ?tier,
                        model = %m,
                        "route_model: LEVEL 3 — using per-config tier override"
                    );
                    Some(m.clone())
                }
                None => {
                    registry
                        .model_for(inputs.provider, tier, inputs.needs_tools)
                        .await
                }
            };
            match tier_model {
                Some(model) => {
                    let decision = CachedDecision {
                        model,
                        tier: Some(tier),
                        request_type: Some(request_type),
                    };
                    // Write-through so continuation turns read the cache (Level 2).
                    cache.put(conv_id, inputs.agent_id, &decision).await;
                    tracing::info!(
                        target: "nasiko::llm_router::routing",
                        agent_id = %inputs.agent_id, %conv_id,
                        level = 3,
                        source = ?RouteSource::Classified,
                        provider = %inputs.provider,
                        tier = ?tier,
                        request_type = %request_type.as_str(),
                        model = %decision.model,
                        "route_model: LEVEL 3 (Classified) — registry resolved (provider, tier) → model; wrote decision to cache for continuation turns"
                    );
                    return RouteDecision {
                        model: decision.model,
                        tier: Some(tier),
                        source: RouteSource::Classified,
                    };
                }
                None => {
                    // Registry miss for this provider ⇒ fall through to configured/default model.
                    tracing::warn!(
                        target: "nasiko::llm_router::routing",
                        agent_id = %inputs.agent_id, %conv_id,
                        provider = %inputs.provider, tier = ?tier,
                        "route_model: LEVEL 3 (Classified) — registry has no model for (provider, tier); falling through to configured/default model"
                    );
                }
            }
        } else {
            tracing::debug!(
                target: "nasiko::llm_router::routing",
                agent_id = %inputs.agent_id, %conv_id,
                is_fireable_boundary = inputs.signals.is_fireable_boundary(),
                has_query = inputs.query.is_some(),
                "route_model: LEVEL 3 (Classified) skipped — not a fireable boundary or no query (model stays sticky)"
            );
        }
    } else {
        tracing::debug!(
            target: "nasiko::llm_router::routing",
            agent_id = %inputs.agent_id,
            routes_by_tier = inputs.routes_by_tier(),
            "route_model: LEVELS 2 & 3 skipped — no conv_id (not an orchestrated conversation) or a config without tier models; behaviour identical to pre-router"
        );
    }

    // Levels 4/5 — configured model, else platform default.
    let source = if inputs.has_llm_config {
        RouteSource::Config
    } else {
        RouteSource::Default
    };
    tracing::info!(
        target: "nasiko::llm_router::routing",
        agent_id = %inputs.agent_id,
        level = if inputs.has_llm_config { 4 } else { 5 },
        source = ?source,
        model = %inputs.fallback_model,
        "route_model: LEVEL {} ({}) — using {} model",
        if inputs.has_llm_config { 4 } else { 5 },
        if inputs.has_llm_config { "Config" } else { "Default" },
        if inputs.has_llm_config { "agent-configured (llm_config)" } else { "request-passthrough or platform-default" }
    );
    RouteDecision {
        model: inputs.fallback_model.to_string(),
        tier: None,
        source,
    }
}

/// The RNG behind a seeded (`ROUTER_TIER_SEED`) Thompson tier draw, derived from `(seed,
/// provider, query, request_type)` so identical inputs and learned state always pick the same
/// tier. `DefaultHasher::new()` uses fixed keys, so the derivation is stable across processes
/// running the same binary (the same reasoning as `boundary::coding_agent_conv_id`).
fn seeded_tier_rng(
    seed: u64,
    provider: &str,
    query: &str,
    request_type: RequestType,
) -> rand::rngs::StdRng {
    use rand::SeedableRng;
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    seed.hash(&mut hasher);
    provider.hash(&mut hasher);
    query.hash(&mut hasher);
    request_type.as_str().hash(&mut hasher);
    rand::rngs::StdRng::seed_from_u64(hasher.finish())
}

/// Credit the current turn's feedback to a prior decision, if there is any to credit.
///
/// The current user message (`inputs.query`) is the verdict on the answer the cached
/// `(tier, request_type)` produced last turn. A message with a clear
/// [`signal`](classifier::signal) folds a reward into that provider-scoped cell; anything
/// ambiguous (the usual case) is a no-op. Best-effort — a store failure is swallowed.
async fn maybe_learn(
    cell_store: &dyn CellStore,
    inputs: &RouteInputs<'_>,
    tier: Option<Tier>,
    request_type: Option<RequestType>,
) {
    let (Some(query), Some(tier), Some(rt)) = (inputs.query, tier, request_type) else {
        return;
    };
    let Some(observation) = signal(query) else {
        return;
    };
    tracing::info!(
        target: "nasiko::llm_router::routing",
        agent_id = %inputs.agent_id,
        provider = %inputs.provider,
        ?tier,
        request_type = %rt.as_str(),
        observation,
        "route_model: feedback signal detected in this turn — crediting the prior sticky decision's learned cell"
    );
    cell_store
        .observe(inputs.provider, tier, rt, observation)
        .await;
}

/// The model to answer a non-substantive turn with (Level 2.5). Level 2.5 is only reached
/// for a tiered config, so the agent is always configured here: it gets its
/// cheapest available model — the per-config `tier3_model` override, else the global
/// registry's Tier3 for the provider, else the configured model as a last resort. Never
/// pins: the caller does not write the cache for this decision.
async fn small_talk_model(registry: &dyn TierRegistry, inputs: &RouteInputs<'_>) -> String {
    if let Some(m) = inputs.tier3_model {
        return m.to_string();
    }
    if let Some(m) = registry
        .model_for(inputs.provider, Tier::Tier3, inputs.needs_tools)
        .await
    {
        return m;
    }
    inputs.fallback_model.to_string()
}

/// Best-effort plain text of the latest `user` message — the classifier's `query` input.
/// Walks messages in reverse so the most recent user turn wins; `None` if there is none.
///
/// The A2A dispatch path (`a2a_dispatch.rs`) glues conversation history into a single
/// string via `SessionHistory::with_current_query`, producing messages shaped like:
///
/// ```text
/// user: hello
/// assistant: Hello! How can I help?
///
/// Current message: refactor this function
/// ```
///
/// When the agent forwards that blob as a single `user` message to the LLM router,
/// the salience gate and classifier would see the entire transcript instead of just the
/// current turn. Detect the `\n\nCurrent message: ` marker and extract only the tail.
///
/// Coding harnesses wrap the user's words too: Claude Code puts `<system-reminder>` blocks
/// (its instructions, attribution rules) in front of every prompt and wraps its title side call
/// in `<session>`. Judging those would classify the harness's boilerplate instead of the
/// request, so [`strip_harness_wrappers`] removes them first.
pub fn latest_user_query(messages: &[crate::ir::Message]) -> Option<String> {
    let text = messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .and_then(|m| m.text())?;
    let text = strip_harness_wrappers(&text)?;

    // Strip history prefix injected by `SessionHistory::with_current_query`.
    if let Some(pos) = text.find("\n\nCurrent message: ") {
        let current = &text[pos + "\n\nCurrent message: ".len()..];
        if !current.is_empty() {
            return Some(current.to_string());
        }
    }
    Some(text)
}

/// `text` without coding-harness wrappers: every `<system-reminder>…</system-reminder>` span
/// removed, and only the inside of a `<session>…</session>` span kept. `None` when nothing but
/// whitespace is left, so the caller falls back as it does for a turn with no text.
pub(crate) fn strip_harness_wrappers(text: &str) -> Option<String> {
    const REMINDER_OPEN: &str = "<system-reminder>";
    const REMINDER_CLOSE: &str = "</system-reminder>";
    const SESSION_OPEN: &str = "<session>";
    const SESSION_CLOSE: &str = "</session>";

    let mut rest = text;
    let mut kept = String::with_capacity(text.len());
    while let Some(start) = rest.find(REMINDER_OPEN) {
        kept.push_str(&rest[..start]);
        rest = match rest[start..].find(REMINDER_CLOSE) {
            Some(end) => &rest[start + end + REMINDER_CLOSE.len()..],
            // An unclosed reminder runs to the end of the text.
            None => "",
        };
    }
    kept.push_str(rest);

    let kept = match (kept.find(SESSION_OPEN), kept.find(SESSION_CLOSE)) {
        (Some(open), Some(close)) if open < close => {
            kept[open + SESSION_OPEN.len()..close].to_string()
        }
        _ => kept,
    };
    let kept = kept.trim();
    (!kept.is_empty()).then(|| kept.to_string())
}

/// Number of top-level user turns so far (count of `role == "user"` messages). Tool results
/// normalize to `role == "tool"` (see `inbound::anthropic`'s doc comment on `tool_result` →
/// `{role:"tool"}`), so this counts only genuine new prompts, not tool-loop continuations.
/// Combined with [`latest_user_query`], this anchors a coding-agent's `conv_id`
/// ([`BoundarySignals::for_coding_agent`]) to *this* prompt — stable across the tool loop it
/// starts, but distinct from the prompt before and after it.
pub fn user_turn_ordinal(messages: &[crate::ir::Message]) -> usize {
    messages.iter().filter(|m| m.role == "user").count()
}

/// Whether the transcript's last turn is a tool result — a coding-agent CLI mid tool-loop,
/// which [`BoundarySignals::for_coding_agent`] must keep sticky (`Phase::Continue`). Trailing
/// `system` messages are skipped: Claude Code appends a reminder after the tool result (Q5-3).
pub fn is_tool_continuation(messages: &[crate::ir::Message]) -> bool {
    messages
        .iter()
        .rev()
        .find(|m| m.role != "system")
        .is_some_and(|m| m.role == "tool")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::Message;
    use crate::routing::registry::test_support;
    use async_trait::async_trait;
    use serde_json::{Map, Value};
    use std::sync::Mutex;

    /// A cache seeded with one hit and recording every `put`, to prove read/write levels.
    struct FakeCache {
        hit: Option<CachedDecision>,
        puts: Mutex<Vec<(String, String, String)>>,
    }
    impl FakeCache {
        fn empty() -> Self {
            Self {
                hit: None,
                puts: Mutex::new(vec![]),
            }
        }
        /// A hit at tier 2, which [`inputs`]' config leaves to the registry, so Level 2
        /// reuses it as is.
        fn with_hit(model: &str) -> Self {
            Self::with_tier_hit(model, Tier::Tier2)
        }
        fn with_tier_hit(model: &str, tier: Tier) -> Self {
            Self {
                hit: Some(CachedDecision {
                    model: model.into(),
                    tier: Some(tier),
                    request_type: Some(RequestType::CodeGeneration),
                }),
                puts: Mutex::new(vec![]),
            }
        }
    }
    #[async_trait]
    impl DecisionCache for FakeCache {
        async fn get(&self, _conv_id: &str, _agent_id: &str) -> Option<CachedDecision> {
            self.hit.clone()
        }
        async fn put(&self, conv_id: &str, agent_id: &str, decision: &CachedDecision) {
            self.puts.lock().unwrap().push((
                conv_id.to_string(),
                agent_id.to_string(),
                decision.model.clone(),
            ));
        }
        async fn forget(&self, _conv_id: &str, _agent_id: &str) {}
    }

    /// A cache that answers by key, like the Redis one.
    #[derive(Default)]
    struct KeyedCache(Mutex<std::collections::HashMap<(String, String), CachedDecision>>);
    #[async_trait]
    impl DecisionCache for KeyedCache {
        async fn get(&self, conv_id: &str, agent_id: &str) -> Option<CachedDecision> {
            let key = (conv_id.to_string(), agent_id.to_string());
            self.0.lock().unwrap().get(&key).cloned()
        }
        async fn put(&self, conv_id: &str, agent_id: &str, decision: &CachedDecision) {
            let key = (conv_id.to_string(), agent_id.to_string());
            self.0.lock().unwrap().insert(key, decision.clone());
        }
        async fn forget(&self, conv_id: &str, agent_id: &str) {
            let key = (conv_id.to_string(), agent_id.to_string());
            self.0.lock().unwrap().remove(&key);
        }
    }

    #[tokio::test]
    async fn a_sticky_decision_never_follows_the_agent_to_another_provider() {
        // A conversation's pick is cached on one provider; the agent then moves to a config on
        // another. A tool-loop turn (not a boundary) reads the cache only: it must not hand the
        // new provider the old one's model, and must find it again back on the old provider.
        let cache = KeyedCache::default();
        let boundary = signals(Some("c1"), Phase::Switch, Mode::FreeFlowing);
        let first = route_model(
            &cache,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &AllowAllGate,
            &inputs("anthropic", &boundary, None),
        )
        .await;
        assert_eq!(first.source, RouteSource::Classified);

        let continuing = signals(Some("c1"), Phase::Continue, Mode::FreeFlowing);
        let moved = route_model(
            &cache,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &AllowAllGate,
            &inputs("openai", &continuing, None),
        )
        .await;
        assert_ne!(moved.source, RouteSource::CacheHit);
        assert_ne!(moved.model, first.model);

        let back = route_model(
            &cache,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &AllowAllGate,
            &inputs("anthropic", &continuing, None),
        )
        .await;
        assert_eq!(back.source, RouteSource::CacheHit);
        assert_eq!(back.model, first.model);
    }

    /// A gate that always judges the turn small talk — exercises the Level 2.5 branch.
    struct DenyGate;
    #[async_trait]
    impl SalienceGate for DenyGate {
        async fn is_substantive(&self, _query: &str) -> bool {
            false
        }
    }

    fn signals(conv_id: Option<&str>, phase: Phase, mode: Mode) -> BoundarySignals {
        BoundarySignals {
            conv_id: conv_id.map(str::to_string),
            phase,
            mode,
        }
    }

    /// The tier-1 model of the tiered config [`inputs`] builds. Tiers 2 and 3 are left unset
    /// so the registry still fills them.
    const CFG_TIER1: &str = "cfg-tier1";

    /// A tiered config (only tier 1 set) — the opt-in to Levels 2–3.
    fn inputs<'a>(
        provider: &'a str,
        signals: &'a BoundarySignals,
        pinned: Option<&'a str>,
    ) -> RouteInputs<'a> {
        RouteInputs {
            agent_id: "agent-1",
            provider,
            fallback_model: "cfg-model",
            has_llm_config: true,
            pinned_model: pinned,
            tier1_model: Some(CFG_TIER1),
            tier2_model: None,
            tier3_model: None,
            signals,
            query: Some("hello"),
            tier_seed: None,
            needs_tools: false,
        }
    }

    #[tokio::test]
    async fn level1_pinned_bypasses_everything() {
        // Even at a fireable boundary with a cache hit available, pinning wins and never
        // writes the cache.
        let cache = FakeCache::with_hit("cached");
        let s = signals(Some("c1"), Phase::Switch, Mode::FreeFlowing);
        let d = route_model(
            &cache,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &AllowAllGate,
            &inputs("anthropic", &s, Some("pinned-model")),
        )
        .await;
        assert_eq!(d.source, RouteSource::Pinned);
        assert_eq!(d.model, "pinned-model");
        assert!(cache.puts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn level2_cache_hit_short_circuits_before_classify() {
        let cache = FakeCache::with_hit("cached-model");
        let s = signals(Some("c1"), Phase::Switch, Mode::FreeFlowing);
        let d = route_model(
            &cache,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &AllowAllGate,
            &inputs("anthropic", &s, None),
        )
        .await;
        assert_eq!(d.source, RouteSource::CacheHit);
        assert_eq!(d.model, "cached-model");
    }

    #[tokio::test]
    async fn cache_hit_is_ignored_when_the_config_names_another_model_for_its_tier() {
        // Q3-5: the conversation was pinned to tier 2 = model A; the config now says tier 2 = B.
        // Not a fireable boundary, so the stale hit must fall through rather than reclassify.
        let cache = FakeCache::with_tier_hit("model-a", Tier::Tier2);
        let s = signals(Some("c1"), Phase::Continue, Mode::FreeFlowing);
        let mut i = inputs("anthropic", &s, None);
        i.tier2_model = Some("model-b");
        let d = route_model(
            &cache,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &AllowAllGate,
            &i,
        )
        .await;
        assert_ne!(d.source, RouteSource::CacheHit);
        assert_ne!(d.model, "model-a");

        // The same hit is still reused while the config agrees with it.
        i.tier2_model = Some("model-a");
        let d = route_model(
            &cache,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &AllowAllGate,
            &i,
        )
        .await;
        assert_eq!(
            (d.source, d.model.as_str()),
            (RouteSource::CacheHit, "model-a")
        );
    }

    #[tokio::test]
    async fn level3_classifies_at_boundary_and_writes_cache() {
        // The classifier now Thompson-samples a tier, so the exact tier is stochastic — but
        // it must resolve to one of anthropic's seeded models and write that decision through
        // to the cache exactly once.
        let cache = FakeCache::empty();
        let s = signals(Some("c1"), Phase::Switch, Mode::FreeFlowing);
        let d = route_model(
            &cache,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &AllowAllGate,
            &inputs("anthropic", &s, None),
        )
        .await;
        assert_eq!(d.source, RouteSource::Classified);
        assert!(d.tier.is_some());
        let expected_models = [CFG_TIER1, "claude-sonnet-4-6", "claude-haiku-4-5"];
        assert!(
            expected_models.contains(&d.model.as_str()),
            "unexpected model: {}",
            d.model
        );
        let puts = cache.puts.lock().unwrap();
        assert_eq!(puts.len(), 1);
        assert_eq!(puts[0].0, "c1@anthropic", "kept per destination provider");
        assert_eq!(puts[0].1, "agent-1");
        assert_eq!(puts[0].2, d.model);
    }

    // -- request classifier seam (`route_model_with`) -------------------------------------

    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Counts calls and answers a fixed type, or errors — to prove *when* the router asks.
    struct CountingClassifier {
        calls: AtomicUsize,
        answer: Result<RequestType, ()>,
    }
    #[async_trait]
    impl RequestClassifier for CountingClassifier {
        fn name(&self) -> &str {
            "counting"
        }
        async fn classify(&self, _: &ClassifyInput<'_>) -> Result<Classification, ClassifyError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.answer {
                Ok(request_type) => Ok(Classification {
                    request_type,
                    complexity: 2,
                    confidence: 0.9,
                }),
                Err(()) => Err(ClassifyError::Backend("down".into())),
            }
        }
    }
    fn counting(answer: Result<RequestType, ()>) -> CountingClassifier {
        CountingClassifier {
            calls: AtomicUsize::new(0),
            answer,
        }
    }

    #[tokio::test]
    async fn classifier_runs_once_at_cold_start_and_never_on_continue_or_cache_hit() {
        let clf = counting(Ok(RequestType::Writing));
        let cache = FakeCache::empty();
        let cold = signals(Some("c1"), Phase::ColdStart, Mode::FreeFlowing);
        let first = route_model_with(
            &clf,
            &cache,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &AllowAllGate,
            &inputs("anthropic", &cold, None),
        )
        .await;
        assert_eq!(first.source, RouteSource::Classified);
        assert_eq!(clf.calls.load(Ordering::SeqCst), 1);

        // Tool-loop step: phase Continue is not a fireable boundary. With the decision cached
        // from cold start the tier is sticky; with nothing cached it still must not classify.
        let cont = signals(Some("c1"), Phase::Continue, Mode::FreeFlowing);
        let cache_hit = FakeCache::with_hit(&first.model);
        let sticky = route_model_with(
            &clf,
            &cache_hit,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &AllowAllGate,
            &inputs("anthropic", &cont, None),
        )
        .await;
        assert_eq!(
            (sticky.source, sticky.model.as_str()),
            (RouteSource::CacheHit, first.model.as_str())
        );
        let uncached = route_model_with(
            &clf,
            &FakeCache::empty(),
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &AllowAllGate,
            &inputs("anthropic", &cont, None),
        )
        .await;
        assert_ne!(uncached.source, RouteSource::Classified);
        assert_eq!(
            clf.calls.load(Ordering::SeqCst),
            1,
            "continue must never classify"
        );

        // Even at a fireable boundary, a cache hit short-circuits before the classifier.
        let again = route_model_with(
            &clf,
            &cache_hit,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &AllowAllGate,
            &inputs("anthropic", &cold, None),
        )
        .await;
        assert_eq!(
            clf.calls.load(Ordering::SeqCst),
            1,
            "cache hit must not classify"
        );
        assert_eq!(again.source, RouteSource::CacheHit);
    }

    #[tokio::test]
    async fn failing_classifier_degrades_to_regex_and_still_routes() {
        let clf = counting(Err(()));
        let cache = FakeCache::empty();
        let s = signals(Some("c2"), Phase::Switch, Mode::FreeFlowing);
        let d = route_model_with(
            &clf,
            &cache,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &AllowAllGate,
            &inputs("anthropic", &s, None),
        )
        .await;
        assert_eq!(
            d.source,
            RouteSource::Classified,
            "an Err must not become an outage"
        );
        assert_eq!(clf.calls.load(Ordering::SeqCst), 1);
        assert_eq!(cache.puts.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn pinned_flow_never_calls_the_classifier() {
        let clf = counting(Ok(RequestType::General));
        let s = signals(Some("c3"), Phase::Switch, Mode::FreeFlowing);
        let d = route_model_with(
            &clf,
            &FakeCache::empty(),
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &AllowAllGate,
            &inputs("anthropic", &s, Some("pinned-model")),
        )
        .await;
        assert_eq!(d.model, "pinned-model");
        assert_eq!(clf.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn level2_5_small_talk_serves_cheapest_config_model_and_does_not_cache() {
        // Gate says non-substantive: a tiered agent with no tier-3 model gets its cheapest
        // model (registry Tier3 for anthropic = claude-haiku-4-5), tagged SmallTalk, and the cache is never
        // written — so the session is not pinned on small talk.
        let cache = FakeCache::empty();
        let s = signals(Some("c1"), Phase::Switch, Mode::FreeFlowing);
        let d = route_model(
            &cache,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &DenyGate,
            &inputs("anthropic", &s, None),
        )
        .await;
        assert_eq!(d.source, RouteSource::SmallTalk);
        assert_eq!(d.tier, None);
        assert_eq!(d.model, "claude-haiku-4-5");
        assert!(
            cache.puts.lock().unwrap().is_empty(),
            "small talk must not pin"
        );
    }

    /// A registry whose cheapest tier model cannot call tools, as on Novita, where the
    /// cheapest priced chat model is `meta-llama/llama-3.1-8b-instruct`.
    struct ToolAwareRegistry;

    #[async_trait]
    impl TierRegistry for ToolAwareRegistry {
        async fn model_for(
            &self,
            _provider: &str,
            _tier: Tier,
            needs_tools: bool,
        ) -> Option<String> {
            Some(
                if needs_tools {
                    "tool-model"
                } else {
                    "toolless-model"
                }
                .to_string(),
            )
        }
    }

    #[tokio::test]
    async fn small_talk_with_tools_never_draws_a_toolless_model() {
        // A greeting from an agent that sends tools: the cheap pick must still accept them,
        // or the provider rejects the turn ("model features function calling not support").
        let s = signals(Some("c1"), Phase::Switch, Mode::FreeFlowing);
        let mut i = inputs("novita-demo", &s, None);
        i.needs_tools = true;
        let d = route_model(
            &FakeCache::empty(),
            &ToolAwareRegistry,
            &InMemoryCellStore::new(),
            &DenyGate,
            &i,
        )
        .await;
        assert_eq!(d.source, RouteSource::SmallTalk);
        assert_eq!(d.model, "tool-model");

        i.needs_tools = false;
        let d = route_model(
            &FakeCache::empty(),
            &ToolAwareRegistry,
            &InMemoryCellStore::new(),
            &DenyGate,
            &i,
        )
        .await;
        assert_eq!(d.model, "toolless-model");
    }

    #[tokio::test]
    async fn no_llm_config_bypasses_the_gate_entirely() {
        // An agent without llm_config never enters the routing block (has_llm_config guards
        // Levels 2–3), so the salience gate never runs even when it would deny: the resolver's
        // passthrough/default model is served (Level 5) and nothing is pinned.
        let cache = FakeCache::empty();
        let s = signals(Some("c1"), Phase::Switch, Mode::FreeFlowing);
        let mut i = inputs("anthropic", &s, None);
        i.has_llm_config = false;
        let d = route_model(
            &cache,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &DenyGate,
            &i,
        )
        .await;
        assert_eq!(d.source, RouteSource::Default);
        assert_eq!(d.model, "cfg-model");
        assert!(cache.puts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn level2_5_small_talk_prefers_config_tier3_override() {
        // A per-config tier3 override is the cheapest model and wins over the registry.
        let cache = FakeCache::empty();
        let s = signals(Some("c1"), Phase::Switch, Mode::FreeFlowing);
        let mut i = inputs("anthropic", &s, None);
        i.tier3_model = Some("claude-cheapo");
        let d = route_model(
            &cache,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &DenyGate,
            &i,
        )
        .await;
        assert_eq!(d.source, RouteSource::SmallTalk);
        assert_eq!(d.model, "claude-cheapo");
        assert!(cache.puts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn deny_gate_still_serves_cache_hit_before_reaching_gate() {
        // Level 2 short-circuits before Level 2.5: a cache hit is returned even when the
        // gate would deny — a pinned session is never re-gated.
        let cache = FakeCache::with_hit("cached-model");
        let s = signals(Some("c1"), Phase::Switch, Mode::FreeFlowing);
        let d = route_model(
            &cache,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &DenyGate,
            &inputs("anthropic", &s, None),
        )
        .await;
        assert_eq!(d.source, RouteSource::CacheHit);
        assert_eq!(d.model, "cached-model");
    }

    #[tokio::test]
    async fn cache_hit_with_positive_feedback_learns_and_stays_sticky() {
        // A continuation turn whose message approves the prior answer: the router returns the
        // sticky cached model (Level 2) AND folds a positive reward into the cached decision's
        // (tier, request_type) cell for this provider.
        let cache = FakeCache::with_hit("claude-opus-4-8"); // hit tier=Tier2, rt=CodeGeneration
        let cells = InMemoryCellStore::new();
        let s = signals(Some("c1"), Phase::Continue, Mode::FreeFlowing);
        let mut i = inputs("anthropic", &s, None);
        i.query = Some("perfect, that worked. thanks!");
        let d = route_model(
            &cache,
            &test_support::StubRegistry,
            &cells,
            &AllowAllGate,
            &i,
        )
        .await;
        assert_eq!(d.source, RouteSource::CacheHit);
        assert_eq!(d.model, "claude-opus-4-8");
        let learned = cells.load("anthropic").await;
        let cell = learned
            .get(&(Tier::Tier2, RequestType::CodeGeneration))
            .expect("positive feedback should have created a learned cell");
        assert_eq!(cell.quality_mean, 1.0);
        assert_eq!(cell.samples, 1);
    }

    #[tokio::test]
    async fn cache_hit_without_signal_does_not_learn() {
        // A neutral continuation turn (a plain follow-up question) carries no verdict ⇒ no
        // cell is written, but the sticky model is still served.
        let cache = FakeCache::with_hit("claude-opus-4-8");
        let cells = InMemoryCellStore::new();
        let s = signals(Some("c1"), Phase::Continue, Mode::FreeFlowing);
        let mut i = inputs("anthropic", &s, None);
        i.query = Some("now also handle the empty-input case");
        let d = route_model(
            &cache,
            &test_support::StubRegistry,
            &cells,
            &AllowAllGate,
            &i,
        )
        .await;
        assert_eq!(d.source, RouteSource::CacheHit);
        assert!(cells.load("anthropic").await.is_empty());
    }

    #[tokio::test]
    async fn level3_registry_miss_falls_through_to_config() {
        // gemini has no seeded tiers ⇒ a draw of a tier the config leaves unset can't resolve
        // a model ⇒ Level 4, nothing cached. A draw of tier 1 uses the config's own model.
        let s = signals(Some("c1"), Phase::Switch, Mode::FreeFlowing);
        let mut saw_miss = false;
        for seed in 0..64 {
            let cache = FakeCache::empty();
            let mut i = inputs("gemini", &s, None);
            i.tier_seed = Some(seed);
            let d = route_model(
                &cache,
                &test_support::StubRegistry,
                &InMemoryCellStore::new(),
                &AllowAllGate,
                &i,
            )
            .await;
            let puts = cache.puts.lock().unwrap().len();
            match d.tier {
                Some(Tier::Tier1) => {
                    assert_eq!(
                        (d.source, d.model.as_str(), puts),
                        (RouteSource::Classified, CFG_TIER1, 1)
                    );
                }
                _ => assert_eq!(
                    (d.source, d.model.as_str(), puts),
                    (RouteSource::Config, "cfg-model", 0)
                ),
            }
            saw_miss |= d.source == RouteSource::Config;
        }
        assert!(saw_miss, "no draw missed the registry");
    }

    #[tokio::test]
    async fn single_model_config_serves_its_model_and_never_routes_by_tier() {
        // NAS-1222: a config with a model and no tier models runs that model. Even at a
        // fireable boundary, with a stale cached tier decision and a registry that knows the
        // provider, the router must not draw a tier and swap in a registry model.
        let s = signals(Some("c1"), Phase::Switch, Mode::FreeFlowing);
        for gate in [&AllowAllGate as &dyn SalienceGate, &DenyGate] {
            for cache in [FakeCache::empty(), FakeCache::with_hit("stale-tier-model")] {
                let mut i = inputs("openai", &s, None);
                i.tier1_model = None;
                let d = route_model(
                    &cache,
                    &test_support::StubRegistry,
                    &InMemoryCellStore::new(),
                    gate,
                    &i,
                )
                .await;
                assert_eq!(d.source, RouteSource::Config);
                assert_eq!(d.model, "cfg-model");
                assert_eq!(d.tier, None);
                assert!(cache.puts.lock().unwrap().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn fully_tiered_config_only_serves_its_own_tier_models() {
        // Every tier set ⇒ every draw resolves to one of the config's three models, never a
        // registry model.
        let s = signals(Some("c1"), Phase::Switch, Mode::FreeFlowing);
        for seed in 0..64 {
            let mut i = inputs("openai", &s, None);
            i.tier2_model = Some("cfg-tier2");
            i.tier3_model = Some("cfg-tier3");
            i.tier_seed = Some(seed);
            let d = route_model(
                &FakeCache::empty(),
                &test_support::StubRegistry,
                &InMemoryCellStore::new(),
                &AllowAllGate,
                &i,
            )
            .await;
            let expected = match d.tier {
                Some(Tier::Tier1) => CFG_TIER1,
                Some(Tier::Tier2) => "cfg-tier2",
                Some(Tier::Tier3) => "cfg-tier3",
                None => panic!("a tiered config at a boundary must classify"),
            };
            assert_eq!(
                (d.source, d.model.as_str()),
                (RouteSource::Classified, expected)
            );
        }
    }

    #[tokio::test]
    async fn continue_turn_does_not_classify_and_uses_config() {
        // A tool-loop turn (phase=continue) with a cache miss falls to config, never classifies.
        let cache = FakeCache::empty();
        let s = signals(Some("c1"), Phase::Continue, Mode::FreeFlowing);
        let d = route_model(
            &cache,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &AllowAllGate,
            &inputs("anthropic", &s, None),
        )
        .await;
        assert_eq!(d.source, RouteSource::Config);
        assert_eq!(d.model, "cfg-model");
    }

    #[tokio::test]
    async fn pinned_flow_at_switch_does_not_classify() {
        let cache = FakeCache::empty();
        let s = signals(Some("c1"), Phase::Switch, Mode::PinnedFlow);
        let d = route_model(
            &cache,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &AllowAllGate,
            &inputs("anthropic", &s, None),
        )
        .await;
        assert_eq!(d.source, RouteSource::Config);
    }

    #[tokio::test]
    async fn no_conv_id_skips_cache_and_classify_landing_on_config() {
        // No conversation ⇒ Levels 2 & 3 are skipped entirely (the backward-compat
        // guarantee), even at a fireable "switch" boundary. Serve the configured model
        // and never read or write the cache.
        let cache = FakeCache::with_hit("should-not-be-read");
        let s = signals(None, Phase::Switch, Mode::FreeFlowing);
        let d = route_model(
            &cache,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &AllowAllGate,
            &inputs("anthropic", &s, None),
        )
        .await;
        assert_eq!(d.source, RouteSource::Config);
        assert_eq!(d.model, "cfg-model");
        assert!(cache.puts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn falls_to_default_when_no_llm_config() {
        let cache = FakeCache::empty();
        let s = signals(None, Phase::Continue, Mode::FreeFlowing);
        let mut i = inputs("anthropic", &s, None);
        i.has_llm_config = false;
        let d = route_model(
            &cache,
            &test_support::StubRegistry,
            &InMemoryCellStore::new(),
            &AllowAllGate,
            &i,
        )
        .await;
        assert_eq!(d.source, RouteSource::Default);
        assert_eq!(d.model, "cfg-model");
    }

    #[tokio::test]
    async fn seeded_tier_selection_is_deterministic() {
        let s = signals(Some("c1"), Phase::Switch, Mode::FreeFlowing);
        let mut picks = std::collections::HashSet::new();
        for _ in 0..20 {
            let mut i = inputs("anthropic", &s, None);
            i.tier_seed = Some(42);
            let d = route_model(
                &FakeCache::empty(),
                &test_support::StubRegistry,
                &InMemoryCellStore::new(),
                &AllowAllGate,
                &i,
            )
            .await;
            assert_eq!(d.source, RouteSource::Classified);
            picks.insert(d.model);
        }
        assert_eq!(
            picks.len(),
            1,
            "same seed + inputs must pick one model: {picks:?}"
        );
    }

    /// BUG-24: Claude Code's own turn shapes, as recorded on 4 Nov (TO-15).
    #[test]
    fn latest_user_query_ignores_claude_code_reminders() {
        let blocks = |texts: &[&str]| Message {
            role: "user".into(),
            content: Some(Value::Array(
                texts
                    .iter()
                    .map(|t| serde_json::json!({"type": "text", "text": t}))
                    .collect(),
            )),
            name: None,
            tool_calls: None,
            tool_call_id: None,
            extra: Map::new(),
        };
        let prompt = "Add a mul(a, b) function to ops.py and a test for it.";
        let turn = blocks(&[
            "<system-reminder>\nCodebase and user instructions are shown below.\n</system-reminder>\n",
            "<system-reminder>\nAttribution for git commits.\n</system-reminder>\n",
            prompt,
        ]);
        assert_eq!(latest_user_query(&[turn]).as_deref(), Some(prompt));

        let title_call = blocks(&[&format!(
            "<session>\n{prompt}\n</session>\n\nWrite the title in the predominant language of the session."
        )]);
        assert_eq!(latest_user_query(&[title_call]).as_deref(), Some(prompt));

        let only_reminder = blocks(&["<system-reminder>\nnothing else\n</system-reminder>"]);
        assert_eq!(latest_user_query(&[only_reminder]), None);

        let unclosed = blocks(&["fix the build <system-reminder>\ntrailing"]);
        assert_eq!(
            latest_user_query(&[unclosed]).as_deref(),
            Some("fix the build")
        );
    }

    #[test]
    fn latest_user_query_picks_last_user_message() {
        let msg = |role: &str, content: &str| Message {
            role: role.into(),
            content: Some(Value::String(content.into())),
            name: None,
            tool_calls: None,
            tool_call_id: None,
            extra: Map::new(),
        };
        let messages = vec![
            msg("system", "sys"),
            msg("user", "first"),
            msg("assistant", "reply"),
            msg("user", "second"),
        ];
        assert_eq!(latest_user_query(&messages).as_deref(), Some("second"));
        assert_eq!(latest_user_query(&[msg("system", "only")]), None);
    }

    #[test]
    fn latest_user_query_strips_packed_history() {
        let msg = |role: &str, content: &str| Message {
            role: role.into(),
            content: Some(Value::String(content.into())),
            name: None,
            tool_calls: None,
            tool_call_id: None,
            extra: Map::new(),
        };
        // The A2A dispatch packs history via `SessionHistory::with_current_query`:
        //   "user: hello\nassistant: Hi!\n\nCurrent message: refactor this"
        let packed = "user: hello\nassistant: Hi there!\n\nCurrent message: refactor this function";
        let messages = vec![msg("user", packed)];
        assert_eq!(
            latest_user_query(&messages).as_deref(),
            Some("refactor this function")
        );
    }

    #[test]
    fn latest_user_query_returns_full_text_without_marker() {
        let msg = |role: &str, content: &str| Message {
            role: role.into(),
            content: Some(Value::String(content.into())),
            name: None,
            tool_calls: None,
            tool_call_id: None,
            extra: Map::new(),
        };
        // A normal message without history packing is returned as-is.
        let messages = vec![msg("user", "just a plain query")];
        assert_eq!(
            latest_user_query(&messages).as_deref(),
            Some("just a plain query")
        );
    }

    #[test]
    fn user_turn_ordinal_counts_user_messages_not_tool_results() {
        let msg = |role: &str| Message {
            role: role.into(),
            content: None,
            name: None,
            tool_calls: None,
            tool_call_id: None,
            extra: Map::new(),
        };
        assert_eq!(user_turn_ordinal(&[msg("system"), msg("user")]), 1);
        // A tool loop after the first prompt doesn't add to the count — it's still turn 1.
        assert_eq!(
            user_turn_ordinal(&[msg("user"), msg("assistant"), msg("tool")]),
            1
        );
        // A second genuine prompt bumps the ordinal.
        assert_eq!(
            user_turn_ordinal(&[msg("user"), msg("assistant"), msg("tool"), msg("user")]),
            2
        );
    }

    #[test]
    fn is_tool_continuation_detects_a_trailing_tool_result() {
        let msg = |role: &str| Message {
            role: role.into(),
            content: None,
            name: None,
            tool_calls: None,
            tool_call_id: None,
            extra: Map::new(),
        };
        assert!(is_tool_continuation(&[
            msg("user"),
            msg("assistant"),
            msg("tool")
        ]));
        assert!(!is_tool_continuation(&[msg("user"), msg("assistant")]));
        assert!(!is_tool_continuation(&[]));
        // Q5-3: Claude Code appends a system reminder after the tool result.
        assert!(is_tool_continuation(&[
            msg("user"),
            msg("assistant"),
            msg("tool"),
            msg("system")
        ]));
        assert!(!is_tool_continuation(&[msg("user"), msg("system")]));
        assert!(!is_tool_continuation(&[msg("system")]));
    }

    /// NAS-1263: the block a routed call contributes — one `calls`, one for its level, one for its
    /// tier, and the override flag. Every key is present, so a zero reads as "this level served no
    /// call" rather than "this deployment does not record it".
    #[test]
    fn to_metadata_counts_the_level_and_tier_that_served_the_call() {
        let decision = RouteDecision {
            model: "gpt-4o-mini".into(),
            tier: Some(Tier::Tier3),
            source: RouteSource::SmallTalk,
        };
        assert_eq!(
            decision.to_metadata(true),
            serde_json::json!({
                "calls": 1,
                "pinned": 0,
                "cache_hit": 0,
                "small_talk": 1,
                "classified": 0,
                "config": 0,
                "default": 0,
                "tier1": 0,
                "tier2": 0,
                "tier3": 1,
                "model_overridden": 1,
            })
        );
    }

    /// A level that draws no tier (pinned, config, default) still carries all three tier keys at
    /// zero — the counters are added up across a trace, and a missing key would make one call's
    /// block a different shape from another's.
    #[test]
    fn to_metadata_of_an_untiered_level_counts_no_tier() {
        let decision = RouteDecision {
            model: "gpt-4o".into(),
            tier: None,
            source: RouteSource::Pinned,
        };
        let block = decision.to_metadata(false);
        assert_eq!(block["pinned"], 1);
        assert_eq!(block["model_overridden"], 0);
        for tier in ["tier1", "tier2", "tier3"] {
            assert_eq!(block[tier], 0, "{tier}");
        }
    }

    /// Each level has its own label, and no two share one: the labels are the counter keys, so a
    /// collision would silently add two levels together.
    #[test]
    fn every_route_source_has_its_own_label() {
        let labels: Vec<&str> = RouteSource::ALL.iter().map(|s| s.as_label()).collect();
        let mut unique = labels.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(labels.len(), unique.len());
        assert_eq!(RouteSource::SmallTalk.as_label(), "small_talk");
    }
}
