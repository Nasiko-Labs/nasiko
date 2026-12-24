import { z } from 'zod/mini'
import { opt } from '@nasiko/ui/lib/search'

// Here, not in logic.ts: the route's search schema loads with the shell, and logic.ts would come with it.
/**
 * `?view=`: the legacy module nav's scopes. Ownership scopes are custom servers only; `external` is the platform's
 * built-in vendor servers (Linear, Notion, …), which are nobody's "yours" and nobody's "shared". `managed` is every
 * custom server a workspace manager manages (`?scope=managed`), offered only to them.
 */
export const VIEWS = ['yours', 'shared', 'external', 'toolkits', 'managed'] as const
export type View = (typeof VIEWS)[number]
export const TABS = ['all', 'available', 'connected'] as const
export type Tab = (typeof TABS)[number]

/** URL state for the MCP pages (plans/feat-mcp.md §2, §5). Junk values fall back, so a stale link still opens. */
export const catalogSearchSchema = z.object({
  /** Untrimmed while typing; matching trims. */
  q: opt(z.string().check(z.maxLength(200))),
  view: opt(z.enum(VIEWS)),
  tab: opt(z.enum(TABS)),
  /** The open dialog: `?add=register` (Add a server) or `?add=upload` (Upload a server), so a link can open it. */
  add: opt(z.enum(['register', 'upload'])),
})
export type CatalogSearch = z.infer<typeof catalogSearchSchema>

/** `/mcp/builds`'s `?status=`: `building` covers both `pending` and `building` upload_status. */
export const MCP_BUILDS_FILTERS = ['all', 'building', 'failed', 'success'] as const
export type McpBuildsFilter = (typeof MCP_BUILDS_FILTERS)[number]
export const mcpBuildsSearchSchema = z.object({
  q: opt(z.string().check(z.maxLength(200))),
  status: opt(z.enum(MCP_BUILDS_FILTERS)),
})
export type McpBuildsSearch = z.infer<typeof mcpBuildsSearchSchema>

export type DetailTab = 'overview' | 'agents' | 'access' | 'logs' | 'settings'
/** Unknown tabs stay strings so the page can fall back to Overview with replace (as Agents does). */
export const detailSearchSchema = z.object({
  tab: opt(z.string().check(z.trim(), z.maxLength(40))),
  /** The agent whose access the Agents tab shows. */
  agent: opt(z.uuid()),
})
export type DetailSearch = z.infer<typeof detailSearchSchema>
