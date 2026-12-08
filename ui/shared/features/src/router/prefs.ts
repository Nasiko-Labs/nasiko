/**
 * Per-viewer disclosure choices on the router page ("How routing works", the agents on your default). Storage can be
 * blocked or empty (private windows, previews): a read then says "no choice yet" and the page uses its default.
 */
export const PREF_HOW = 'openruntime.router.howItWorks'

export function readOpen(key: string): boolean | null {
  try {
    const v = globalThis.localStorage?.getItem(key)
    return v === null || v === undefined ? null : v === 'open'
  } catch {
    return null
  }
}

export function writeOpen(key: string, open: boolean) {
  try {
    globalThis.localStorage?.setItem(key, open ? 'open' : 'closed')
  } catch {
    /* storage blocked: the choice lasts for this visit */
  }
}

/** Providers whose "not used by any config yet" note the viewer dismissed. */
const PREF_DISMISSED = 'openruntime.router.dismissedProviders'

export function readDismissed(): Set<string> {
  try {
    const v: unknown = JSON.parse(globalThis.localStorage?.getItem(PREF_DISMISSED) ?? '[]')
    return new Set(Array.isArray(v) ? v.filter((x): x is string => typeof x === 'string') : [])
  } catch {
    return new Set()
  }
}

export function writeDismissed(ids: ReadonlySet<string>) {
  try {
    globalThis.localStorage?.setItem(PREF_DISMISSED, JSON.stringify([...ids]))
  } catch {
    /* storage blocked: the choice lasts for this visit */
  }
}
