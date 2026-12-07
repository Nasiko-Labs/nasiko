import { z } from 'zod/mini'
import { opt, text } from '@nasiko/ui/lib/search'

/**
 * Code's URL state. `harness` (a catalog id, `/code?harness=codex`) picks the launcher's harness: New chat's Coding
 * shortcuts and `/chat?harness=` land here with it; one the catalog doesn't list is ignored. `mock` and `debug` are the
 * dev aids Chat carries (`?mock=coding-session`, `?debug=turn`), kept across Code's links.
 */
export const codeSearchSchema = z.object({
  harness: opt(text),
  mock: opt(z.string().check(z.maxLength(200))),
  debug: opt(z.literal('turn')),
})
export type CodeSearch = z.infer<typeof codeSearchSchema>

/**
 * A session's workspace (`/code/$sessionId`): the dev aids, and `rail` (`/code`'s View all), which opens the sessions
 * rail where it is a sheet (phones), so the list View all promised is on screen.
 */
export const codeSessionSearchSchema = z.object({
  rail: opt(z.literal(true)),
  mock: opt(z.string().check(z.maxLength(200))),
  debug: opt(z.literal('turn')),
})
export type CodeSessionSearch = z.infer<typeof codeSessionSearchSchema>
