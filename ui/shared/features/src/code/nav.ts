/**
 * Code shows only while the harness catalog lists a harness (`GET /api/harnesses`, empty while coding sessions are off
 * or not set up): its sidebar item, and every way into it from elsewhere (Home's "Run a coding agent" card, Coding
 * harnesses' header button, the starting guide's link). Hidden while the catalog loads or can't be read, so nothing
 * shows and then goes. The shell's `_app` layout runs the nav rule beside the other hidden-item rules, from its own lazy
 * chunk, so the shell's entry loads no query code.
 */
import { useHarnesses, type Harness } from '@nasiko/features/chat/coding/api'

const HIDE = ['/code'] as const
const NONE = [] as const

/** The harnesses a session can be started on, or null while Code is hidden (none listed, loading or failed). */
export function useCodeHarnesses(): readonly Harness[] | null {
  const harnesses = useHarnesses()
  return harnesses.data?.length ? harnesses.data : null
}

export function useCodeNavHidden(): readonly string[] {
  return useCodeHarnesses() ? NONE : HIDE
}
