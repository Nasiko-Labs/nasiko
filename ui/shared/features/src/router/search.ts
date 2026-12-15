import { z } from 'zod/mini'
import { opt } from '@nasiko/ui/lib/search'

/**
 * URL state for the router page (plan §4.1): the agents table's filter (a routing source of the viewer's own agents, or
 * `shared` for the agents others shared with them), and a provider and model to start a new
 * config on (Model providers' "Use in a config"; the page opens the editor and drops both). A junk value falls back
 * to the default instead of throwing, so a stale link still opens the page.
 */
const ROUTER_SOURCES = ['attached', 'default', 'none', 'shared'] as const
export type SourceFilter = (typeof ROUTER_SOURCES)[number]

export const routerSearchSchema = z.object({
  source: opt(z.enum(ROUTER_SOURCES)),
  provider: opt(z.string()),
  model: opt(z.string()),
})
export type RouterSearch = z.infer<typeof routerSearchSchema>

/**
 * URL state for Model providers: the custom-provider sheet, `?custom=new` to add one or `?custom=<id>` to edit one the
 * viewer may manage (anyone else's link opens the page with the sheet closed).
 */
export const providersSearchSchema = z.object({
  custom: opt(z.string().check(z.trim(), z.minLength(1), z.maxLength(200))),
})
export type ProvidersSearch = z.infer<typeof providersSearchSchema>
