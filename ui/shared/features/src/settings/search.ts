import { z } from 'zod/mini'
import type { SettingsCapability } from '@nasiko/app-core/edition/edition'
import { opt } from '@nasiko/ui/lib/search'

/** The core's workspace sections, in nav order (legacy settings-page.js TABS); a layer adds its own keys. */
export const CORE_SECTIONS = ['general', 'limits', 'registry', 'mcp'] as const
export type CoreSection = (typeof CORE_SECTIONS)[number]

/**
 * Who may open each core section, as its API gates it: `PUT /api/settings` is `can_manage_users`
 * (oss/server/src/settings.rs), the MCP toolkits are superuser-only (composio_settings.rs, builtin_mcp.rs).
 */
export const CORE_REQUIRES: Record<CoreSection, SettingsCapability> = {
  general: 'manage_users',
  limits: 'manage_users',
  registry: 'manage_users',
  mcp: 'superuser',
}

/**
 * `/settings?section=`: a view of the page, replaced, not pushed. Any short string passes, since a layer's section
 * (EE `sso`) is a key the core doesn't know; the page falls back to General for one nobody serves.
 */
export const settingsSearchSchema = z.object({
  section: opt(z.string().check(z.maxLength(40))),
})
export type SettingsSearch = z.infer<typeof settingsSearchSchema>
