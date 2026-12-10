/**
 * Whether the side panel is open and how wide, per viewer: in localStorage under the drafts prefix (as Code's
 * remembered harness, `../remember.ts`), so a sign-out that clears drafts clears it too. A per-viewer convenience:
 * blocked or corrupt storage means the defaults.
 */
import { DRAFT_PREFIX } from '@nasiko/app-core/draftKeys'
import { tuning } from './tuning'

export interface PanelPrefs {
  open: boolean
  /** px */
  width: number
}

const key = (sub: string) => `${DRAFT_PREFIX}${sub}:meta:files-panel`

export const DEFAULT_PREFS: PanelPrefs = { open: true, width: tuning.PANEL_DEFAULT_PX }

export function readPanelPrefs(sub: string): PanelPrefs {
  try {
    const raw = globalThis.localStorage?.getItem(key(sub))
    if (!raw) return DEFAULT_PREFS
    const v = JSON.parse(raw) as Partial<PanelPrefs> | null
    return {
      open: typeof v?.open === 'boolean' ? v.open : DEFAULT_PREFS.open,
      width:
        typeof v?.width === 'number' && Number.isFinite(v.width)
          ? Math.max(tuning.PANEL_MIN_PX, Math.round(v.width))
          : DEFAULT_PREFS.width,
    }
  } catch {
    return DEFAULT_PREFS
  }
}

export function writePanelPrefs(sub: string, prefs: PanelPrefs) {
  try {
    globalThis.localStorage?.setItem(key(sub), JSON.stringify(prefs))
  } catch {
    // Blocked storage: nothing is remembered.
  }
}
