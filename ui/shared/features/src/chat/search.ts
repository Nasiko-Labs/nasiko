import { z } from 'zod/mini'
import { opt, text } from '@nasiko/ui/lib/search'
import { CHAT_PAGE_VARIANT_KEYS, CHAT_SCENARIO_KEYS } from './scenarioKeys'

/**
 * URL state for Chat (plan §5; v1b §5.1). The rail filter is local state, not a param.
 * - `agent` keeps its presence whatever its value: the router's JSON search parser turns
 *   `?agent=123` into a number and `?agent=true` into a boolean, and a blank, oversized or
 *   non-string value must show the banner, never fall back to another kind of chat (DX-1, G-16).
 * - `harness` (a harness's catalog id) is read only to send `/chat?harness=<id>` on to Code's launcher, where coding
 *   sessions start (the route redirects; `?agent=` decides first).
 * - `auto` arrives as the number 1 through that parser (`main.tsx`), or as '1'.
 * `mock` and `debug` are dev/mock aids; they survive the create and opt-in navigations (DX-A2).
 */
export const chatSearchSchema = z.object({
  agent: z.optional(z.unknown()),
  harness: z.optional(z.unknown()),
  auto: opt(z.union([z.literal(1), z.literal('1')])),
  // Kept raw so an unknown value can be named in the dev banner (DX-7); isChatScenario checks it.
  mock: opt(z.string().check(z.maxLength(200))),
  debug: opt(z.literal('turn')),
  /** `/chat/<id>?request=<hitl id>`: focus that approval's card, or say it was answered (v1c M4). */
  request: opt(text),
  /** `/chat/<id>?turn=<user message id>`: scroll to that turn and mark it (a reply's Copy link). */
  turn: opt(text),
})
export type ChatSearch = z.infer<typeof chatSearchSchema>
/** The dev aids every chat link carries (DX-A2). */
export type ChatCarry = Pick<ChatSearch, 'mock' | 'debug'>

declare module '@tanstack/react-router' {
  interface HistoryState {
    /** How a Previous/Next step opened this chat: a click focuses the composer, J/K leaves focus alone (keys go on). */
    chatFocus?: 'composer' | 'none'
  }
}

/** `/chat?auto=1`: the routed empty state (UC1). */
export const isAuto = (s: Pick<ChatSearch, 'auto'>) => s.auto === 1 || s.auto === '1'

/** The `agent` value as text for keys and the banner (a number or array shows as typed). */
export function agentParamText(v: unknown): string {
  if (v === undefined) return ''
  if (typeof v === 'string') return v
  // From the router's JSON search parser: plain values, so stringify can't throw.
  return typeof v === 'object' ? JSON.stringify(v) : String(v)
}

/** A `?mock=` value Chat knows (the mock handlers read the same list). */
const isChatScenario = (v: string | undefined) =>
  !!v && (CHAT_SCENARIO_KEYS as readonly string[]).includes(v)

/** `?mock=` is a comma list (v1c DX1): at most one stream scenario plus any page variants. */
export const mockEntries = (v: string | undefined): string[] =>
  (v ?? '')
    .split(',')
    .map((e) => e.trim())
    .filter(Boolean)

/** The entries Chat doesn't know, for the dev banner. */
export const unknownMockEntries = (v: string | undefined): string[] =>
  mockEntries(v).filter(
    (e) => !isChatScenario(e) && !(CHAT_PAGE_VARIANT_KEYS as readonly string[]).includes(e),
  )
