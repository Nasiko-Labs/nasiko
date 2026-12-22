// Pure helpers of the chat model control, kept out of the component file so that file exports only components.
import { copy } from './copy'
import type { ChatModelView, ModelChange } from './api'

/** The view as it will read once `change` is saved. */
export function withChange(view: ChatModelView, change: ModelChange): ChatModelView {
  return {
    ...view,
    pick: {
      model: change.model === undefined ? view.pick.model : change.model,
      effort: change.effort === undefined ? view.pick.effort : change.effort,
      model_available: change.model === undefined ? view.pick.model_available : true,
    },
  }
}

export const effortName = (effort: string) => copy.effort[effort] ?? effort

/** What a screen reader hears after a pick: the trigger's text changes too, but nothing says it was saved. */
export function savedText(view: ChatModelView, change: ModelChange): string {
  if (change.model !== undefined)
    return copy.modelSaved(change.model ?? view.default?.model ?? copy.useDefault)
  return copy.effortSaved(change.effort ? effortName(change.effort) : copy.effortDefault)
}
