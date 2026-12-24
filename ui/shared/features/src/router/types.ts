/**
 * Wire types for the LLM router page, checked against nasiko-server @ cb3aaf0c.
 * - Configs: `server/src/llm_configs.rs` `CONFIG_JSON` (the OpenAPI response is an untyped McpEnvelope).
 * - Agent routing: `server/src/agents/llm_config.rs` `LlmConfigResponse` / `AttachLlmConfigRequest`.
 * - Custom providers: `server/src/llm_router/custom_providers.rs` `ProviderView`, `CreateRequest`, `UpdateRequest`,
 *   `TestRequest` (not in OpenAPI, so typed by hand); `kind`/`api_version` from @ 4d57453c (`llm-router` `dialect.rs`
 *   `KIND_*`). Older servers send no `kind`: read it as `openai`.
 * - Model registry: `server/src/llm_router/model_registry.rs` `ModelMapping`.
 * - Secrets: `server/src/secrets/routes.rs` `SecretEntry` (names only, never values).
 */
import type { components } from '@nasiko/data-access/schema.gen'

type S = components['schemas']

/** One `llm_configs` row as `CONFIG_JSON` builds it. */
export interface LlmConfig {
  id: string
  name: string
  provider: string
  model: string | null
  fallback_models: string[]
  temperature: number | null
  max_tokens: number | null
  api_key_secret_name: string | null
  pinned: boolean
  pinned_model: string | null
  tier1_model: string | null
  tier2_model: string | null
  tier3_model: string | null
  is_default: boolean
  created_at: string
  updated_at: string
}

export type RoutingSource = 'attached' | 'owner-default' | 'none'

/** A config as the agent routing response nests it (without its timestamps). */
export type RoutingConfig = Omit<LlmConfig, 'created_at' | 'updated_at'>

/** GET /api/agents/{id}/llm-config `data`. `llm_config` is the resolved config (attached, else the owner's default). */
export interface AgentRouting {
  agent_id: string
  llm_config_id: string | null
  /** The server's CONFIG_JSON subset (agents/llm_config.rs, ea233d20): no created_at/updated_at. */
  llm_config: RoutingConfig | null
  source: RoutingSource
  inbound_format: string
  pinned_model: string | null
  /** The key grant that covers the agent, when one does: it runs instead of any config, so `llm_config` is null. */
  granted?: { provider: string; model: string } | null
}

/** GET and PUT /api/agents/{id}/my-llm-config `data`; both config fields are null with no choice (or a deleted one). */
export interface MyLlmConfig {
  agent_id: string
  llm_config_id: string | null
  llm_config: RoutingConfig | null
}

export type CreateConfigBody = S['CreateLlmConfigRequest']
export type UpdateConfigBody = S['UpdateLlmConfigRequest']
/** Double-option fields: absent leaves the value, null clears (detach / remove override), a value sets it. */
export type AttachBody = S['AttachLlmConfigRequest']
export type ProviderCatalog = S['ProviderCatalog']

export interface ModelMapping {
  provider: string
  tier: number
  model: string
}

export interface SecretEntry {
  id: string
  name: string
  created_at: string
  updated_at: string
}

/** The wire dialect a custom provider speaks (`dialect.rs` `KIND_*`). Immutable once registered. */
export type ProviderKind = 'openai' | 'azure-openai' | 'bedrock-converse'

export interface CustomProvider {
  id: string
  label: string
  display_name: string
  base_url: string
  kind?: ProviderKind
  /** Azure `api-version`; null for every other kind. */
  api_version?: string | null
  default_model: string | null
  catalog_sync_enabled: boolean
  api_key_set: boolean
  last_sync_at: string | null
  last_sync_status: string | null
  last_sync_error: string | null
  /** The latest price update, `ok` or `failed`; all absent on servers that don't record it, null until one has run. */
  last_pricing_sync_at?: string | null
  last_pricing_sync_status?: string | null
  last_pricing_sync_error?: string | null
  /** The last price update that worked and how many models it priced; a later failure doesn't clear them. */
  last_pricing_success_at?: string | null
  last_pricing_success_models?: number | null
  created_at: string
  /** Who registered it; absent on servers where only superusers could change one. */
  created_by?: string
  /** May rename, sync and delete it (its creator, a superuser, or a workspace admin on a member's). Absent on an older server. */
  can_manage?: boolean
  /** The creator's username; sent with `scope=managed` only. */
  owner_name?: string | null
}

export interface CreateCustomProviderBody {
  display_name: string
  base_url: string
  kind: ProviderKind
  /** Required for `azure-openai`, ignored otherwise. */
  api_version?: string
  api_key: string
  default_model?: string | null
  catalog_sync_enabled: boolean
}

/** `kind` can't change on a PATCH (the server ignores it). */
export type UpdateCustomProviderBody = Partial<
  Omit<CreateCustomProviderBody, 'catalog_sync_enabled' | 'kind'>
> & { catalog_sync_enabled?: boolean }

export interface TestCustomProviderBody {
  base_url: string
  api_key: string
  kind: ProviderKind
  api_version?: string
  model?: string | null
}

export interface TestCustomProviderResult {
  chat_ok: boolean
  chat_error?: string
  models: string[]
}

export type AgentUsage = S['AgentUsage']
