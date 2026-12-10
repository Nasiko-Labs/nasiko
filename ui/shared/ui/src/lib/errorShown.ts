/**
 * Where the shared error cards say they were shown (`PanelError`, an error `StateCard`). This layer can't import
 * the app's analytics, so the app registers a listener (`app-core/src/analytics.ts`) and the cards only report the
 * kind of card and the HTTP status: never the message, which can carry ids or server text.
 */
export type ErrorCard = 'panel' | 'state'
type Listener = (card: ErrorCard, code: string) => void

let listener: Listener | null = null

/** Registers the one listener; returns the function that removes it. */
export function onErrorShown(fn: Listener): () => void {
  listener = fn
  return () => {
    if (listener === fn) listener = null
  }
}

/** Reports a shown error card; never throws. */
export function errorShown(card: ErrorCard, code: string) {
  try {
    listener?.(card, code)
  } catch {
    // Reporting never breaks a page.
  }
}
