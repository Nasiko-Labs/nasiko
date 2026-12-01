/** The Models panel's picks and what a run sends (ModelsPanel.tsx). */
import type { ModelOption, ModelsList } from './types'

export interface ModelPicks {
  /** Picked model ids. The sessions' own model is never re-run: every model is compared with the sessions. */
  models: ReadonlySet<string>
  attempts: 1 | 3
}

/** What a first run picks: the models the server suggests (the cheapest priced ones). */
export function defaultPicks(list: ModelsList | undefined): ModelPicks {
  return {
    models: new Set(list?.models.filter((m) => m.suggested).map((m) => m.id) ?? []),
    attempts: 1,
  }
}

/** The models a run sends. */
export function runModels(list: ModelsList, picks: ModelPicks): ModelOption[] {
  return list.models.filter((m) => picks.models.has(m.id))
}
