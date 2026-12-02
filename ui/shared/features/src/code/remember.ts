/**
 * The launcher's last harness per viewer, as Chat remembers a new chat's target (`chat/rememberTarget.ts`): in
 * localStorage under the drafts prefix, so every sign-out that clears drafts clears it too. A per-viewer convenience:
 * blocked storage means nothing is remembered.
 */
import { DRAFT_PREFIX } from '@nasiko/app-core/draftKeys'

const key = (sub: string) => `${DRAFT_PREFIX}${sub}:meta:harness`
const MAX_ID = 200

export function readRememberedHarness(sub: string): string | null {
  try {
    const v = globalThis.localStorage?.getItem(key(sub))?.trim()
    return v && v.length <= MAX_ID ? v : null
  } catch {
    return null
  }
}

/** Written when the person picks a harness, and after a session starts. */
export function rememberHarness(sub: string, harness: string) {
  try {
    globalThis.localStorage?.setItem(key(sub), harness)
  } catch {
    // Blocked storage: nothing is remembered.
  }
}
