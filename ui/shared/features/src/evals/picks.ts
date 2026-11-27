/** The Models panel's picks and what a run sends (ModelsPanel.tsx). */
import type { ModelOption, ModelsList } from './types'

export interface ModelPicks {
  /** Picked model ids, the baseline not among them. */
  models: ReadonlySet<string>
  /** Re-run the baseline, or (its provider not connected) compare against the original sessions. */
  baseline: 'rerun' | 'original'
  attempts: 1 | 3
}

export const DEFAULT_PICKS: ModelPicks = {
  models: new Set(['glm-5.3', 'glm-5.3-flash']),
  baseline: 'rerun',
  attempts: 1,
}

/** The models a run sends, by name: the baseline first when it is re-run. */
export function runModels(list: ModelsList, picks: ModelPicks): ModelOption[] {
  const rerun = list.baseline_connected && picks.baseline === 'rerun'
  return [...(rerun ? [list.baseline] : []), ...list.models.filter((m) => picks.models.has(m.id))]
}
