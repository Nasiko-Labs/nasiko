/**
 * Wire types for Settings (plans/feat-settings.md §2). `/api/settings` is not in the
 * OpenAPI spec (ST-6), so it is a zod schema here. Secrets reuse the router's `SecretEntry` (in the spec).
 * Server: nasiko-cloud-rs `43833316`, `oss/server/src/settings.rs` `Settings` / `SettingsUpdate`.
 */
import { z } from 'zod'

const text = z.string().nullable().optional()
const int = z.number().int().nullable().optional()

/**
 * `SettingsResponse`: a bare JSON object (no envelope), the singleton row plus what the server runs. The models, the
 * default provider and the flow limits come from its environment (`OPENAI_MODEL`, `ROUTER_MODEL`, `DEFAULT_PROVIDER`,
 * `NASIKO_FLOW_*`) and are read-only. An older server answers the provider and limits from stored columns nothing
 * read, and sends no `orchestrator_model`.
 */
export const settingsSchema = z.looseObject({
  orchestrator_model: text,
  router_model: text,
  default_provider: text,
  max_flow_depth: int,
  max_flow_fan_out: int,
  max_flow_tokens: int,
  flow_timeout_secs: int,
  registry_url: text,
  catalog_tabs: text,
  // Not form fields: read so a save sends them back unchanged (logic.ts `settingsBody`).
  default_embedding_provider: text,
  default_embedding_model: text,
})
export type Settings = z.infer<typeof settingsSchema>

/**
 * `SettingsUpdate`'s fields. The PUT binds every one of them (`INSERT … ON CONFLICT DO UPDATE SET` all columns), so a
 * field left out is written as NULL (ST-2): the body always carries all of them. What the server runs is not among
 * them.
 */
export const SETTINGS_FIELDS = [
  'registry_url',
  'catalog_tabs',
] as const satisfies readonly (keyof Settings)[]

export type SettingsField = (typeof SETTINGS_FIELDS)[number]

/** What the server runs, from its environment: shown, never sent. */
export type RunningField =
  | 'orchestrator_model'
  | 'router_model'
  | 'default_provider'
  | 'max_flow_depth'
  | 'max_flow_fan_out'
  | 'max_flow_tokens'
  | 'flow_timeout_secs'

/**
 * `GET/PUT /api/settings/composio` (`oss/server/src/composio_settings.rs`): not in the OpenAPI spec. The key itself is
 * never returned, only whether one is in effect and where it comes from.
 */
export const composioSchema = z.looseObject({
  api_key_configured: z.boolean(),
  key_source: z.enum(['ui', 'env', 'none']),
  /** A key was saved here but no longer decrypts, so the server is ignoring it. */
  stored_key_unreadable: z.boolean(),
  toolkits: z.array(
    z.looseObject({
      toolkit: z.string(),
      display_name: z.string(),
      description: text,
      logo_url: text,
      enabled: z.boolean(),
    }),
  ),
  /** Ticked toolkits Composio refused to register. */
  failed: z.array(z.looseObject({ toolkit: z.string(), error: z.string() })),
})
export type ComposioSettings = z.infer<typeof composioSchema>
export type ComposioToolkit = ComposioSettings['toolkits'][number]

/** `ComposioSettingsUpdate`: every field optional; leaving one out keeps what is stored. */
export interface ComposioUpdate {
  api_key?: string
  clear_api_key?: boolean
  toolkits?: string[]
}

/**
 * `GET /api/settings/mcp-catalog` and `PUT …/{slug}` (`oss/server/src/builtin_mcp.rs`): not in the OpenAPI spec. The
 * built-in remote MCP servers; `enabled` means registered and shared with everyone, `agents_using` the agents that
 * lose it when it is switched off.
 */
export const builtinMcpSchema = z.looseObject({
  slug: z.string(),
  display_name: z.string(),
  description: z.string(),
  logo_url: z.string(),
  auth_type: z.string(),
  enabled: z.boolean(),
  registered: z.boolean(),
  tool_count: z.number(),
  agents_using: z.number(),
})
export const builtinMcpListSchema = z.array(builtinMcpSchema)
export type BuiltinMcp = z.infer<typeof builtinMcpSchema>
