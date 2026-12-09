//! Shared state for the MCP gateway.
//!
//! Constructed once from the server's `AppState` primitives (see
//! `oss/server/src/mcp/`) and threaded through the pure gateway logic. It holds
//! only cheaply-cloneable handles — the same `PgPool`, `SharedRedis`, and
//! pooled `reqwest::Client` the rest of the server already shares — so there is
//! no duplicated infrastructure.

use std::sync::Arc;

use nasiko_config::Config;
use sqlx::PgPool;

use nasiko_orchestrator::llm_backend::{LlmCallContext, SharedLlmBackend};
use nasiko_orchestrator::providers::LLMProvider;

use crate::authorizer::{ConnectorAuthorizer, OssConnectorAuthorizer};
use crate::config::{McpConfig, ToolSearchMode};
use crate::egress::EgressPolicy;
use crate::endpoint_refresh::{EndpointRefresher, NoopEndpointRefresher};
use crate::entitlements::{OssToolEntitlements, ToolEntitlements};
use crate::net::OutboundClient;
use crate::provider::{ComposioBackend, ComposioProvider, Providers};
use crate::search::ToolSearchIndex;

/// `trace_usage.agent_name` for description-backfill chat calls.
pub const DESCRIPTION_COMPONENT: &str = "mcp_tool_description";

#[derive(Clone)]
pub struct McpState {
    pub db: PgPool,
    pub redis: nasiko_redis::SharedRedis,
    pub http_client: reqwest::Client,
    /// SSRF/DNS-rebinding-guarded client for outbound calls to user-controlled
    /// URLs (OAuth discovery/exchange/refresh against dynamically-discovered
    /// endpoints). Distinct from `http_client`, which may reach internal hosts.
    pub guarded_http_client: reqwest::Client,
    /// Which addresses an MCP server may be at: public ones, plus the private ranges opened by
    /// `MCP_PRIVATE_NETWORKS`. `Default` is public-only.
    pub egress: Arc<EgressPolicy>,
    pub config: McpConfig,
    /// Tool backends: the Composio Tool Router client (when configured) + the
    /// shared generic MCP transport.
    pub providers: Providers,
    /// Layer-1 connector reachability. Default = owner ∪ user/public grant; an
    /// edition can swap a richer impl at startup.
    pub authorizer: Arc<dyn ConnectorAuthorizer>,
    /// Per-user tool entitlements. Default = unrestricted; an edition can swap
    /// a restricting impl at startup, same pattern as `authorizer`.
    pub entitlements: Arc<dyn ToolEntitlements>,
    /// Self-heal for `uploaded_build` connectors whose live container address
    /// drifted (restart/redeploy/reboot) — see `endpoint_refresh`'s module
    /// doc. Default is a no-op; `oss/server` swaps in a real,
    /// `ContainerRuntime`-backed impl at `AppState` construction, same swap
    /// pattern as `authorizer` above.
    pub endpoint_refresher: Arc<dyn EndpointRefresher>,
    /// Best-effort LLM fallback for connector/tool descriptions the native
    /// source didn't provide — see `description_backfill`. Never used when a
    /// native description is already present.
    pub llm: LLMProvider,
    /// Flat tool search index — semantic (default) or BM25 (fallback).
    pub search_index: Arc<dyn ToolSearchIndex>,
}

impl McpState {
    /// Point the Composio backend at `api_key`, or switch it off with `None`. Every clone
    /// of this state shares the one slot, so the change is live at once.
    pub fn set_composio_key(&self, api_key: Option<String>) {
        let backend = api_key.map(|key| ComposioBackend {
            provider: Arc::new(ComposioProvider::new(
                self.http_client.clone(),
                key.clone(),
                self.config.composio_base_url.clone(),
            )),
            api_key: Some(key),
        });
        self.providers.composio.replace(backend);
    }

    /// Build gateway state from the server's shared handles and platform config.
    ///
    /// `llm_backend` is the in-process LLM router. When present, tool embeddings and
    /// description backfill go through it (any configured provider, usage in
    /// `trace_usage`); when absent, semantic search degrades to keyword search and
    /// descriptions use the env OpenAI key.
    pub fn new(
        db: PgPool,
        redis: nasiko_redis::SharedRedis,
        http_client: reqwest::Client,
        config: &Config,
        llm_backend: Option<SharedLlmBackend>,
    ) -> Self {
        let mcp_config = McpConfig::from_config(config);
        let egress = Arc::new(EgressPolicy::for_platform(config));
        let extra_roots = match config.mcp_extra_ca_bundle.as_deref() {
            Some(path) => crate::net::load_extra_roots(path)
                .unwrap_or_else(|why| panic!("MCP_EXTRA_CA_BUNDLE: {why}")),
            None => Vec::new(),
        };
        let private_client = crate::net::private_http_client(Arc::clone(&egress), &extra_roots);
        let providers = Providers::new(http_client.clone(), &mcp_config, private_client);
        let mut llm = LLMProvider::from_env(http_client.clone());
        if let Some(backend) = &llm_backend {
            llm = llm.with_backend(
                Arc::clone(backend),
                LlmCallContext {
                    user_id: uuid::Uuid::nil(),
                    component: DESCRIPTION_COMPONENT.to_string(),
                    session_id: None,
                },
            );
        }
        let search_index: Arc<dyn ToolSearchIndex> = match mcp_config.tool_search_mode {
            ToolSearchMode::Semantic => match &llm_backend {
                Some(backend) => Arc::new(crate::search::SemanticSearchIndex::new(
                    redis.clone(),
                    Arc::clone(backend),
                    mcp_config.embedding_model.clone(),
                )),
                None => {
                    tracing::warn!(
                        "MCP_TOOL_SEARCH_MODE=semantic but no LLM router backend, \
                         falling back to keyword"
                    );
                    Arc::new(crate::search::Bm25SearchIndex::new())
                }
            },
            ToolSearchMode::Keyword => Arc::new(crate::search::Bm25SearchIndex::new()),
            ToolSearchMode::None => Arc::new(crate::search::NoopSearchIndex),
        };
        if crate::net::private_urls_allowed() {
            tracing::warn!(
                "MCP_ALLOW_PRIVATE_URLS is on: the MCP gateway reaches any private or internal \
                 address, MCP_PRIVATE_NETWORKS or not. For development and tests only"
            );
        }
        Self {
            db,
            redis,
            http_client,
            guarded_http_client: crate::net::guarded_http_client(),
            egress,
            config: mcp_config,
            providers,
            authorizer: Arc::new(OssConnectorAuthorizer),
            entitlements: Arc::new(OssToolEntitlements),
            endpoint_refresher: Arc::new(NoopEndpointRefresher),
            llm,
            search_index,
        }
    }

    /// The client, and the rules its URLs are held to, for a connector's own traffic outside a
    /// tool call (probing, OAuth): the private client for a private-network connector, the
    /// public-only one otherwise.
    pub fn outbound(&self, private_network: bool) -> OutboundClient {
        if private_network {
            OutboundClient::private(
                self.providers.mcp.private_client().clone(),
                Arc::clone(&self.egress),
            )
        } else {
            OutboundClient::public(self.guarded_http_client.clone())
        }
    }

    /// This state with `policy` in force, its private client rebuilt over it. For integration
    /// tests, whose "private" MCP servers run on loopback
    /// ([`EgressPolicy::opening_loopback_for_tests`]).
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_egress(mut self, policy: EgressPolicy) -> Self {
        self.egress = Arc::new(policy);
        let private_client = crate::net::private_http_client(Arc::clone(&self.egress), &[]);
        self.providers.mcp = self
            .providers
            .mcp
            .clone()
            .with_private_client(private_client);
        self
    }
}
