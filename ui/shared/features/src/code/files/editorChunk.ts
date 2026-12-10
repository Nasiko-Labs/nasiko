/** The editor's chunk (Monaco, `editor/CodeEditor.tsx`), loaded once; a failed load is forgotten, so a retry loads it afresh. */
type EditorModule = typeof import('./editor/CodeEditor')

let loading: Promise<EditorModule> | null = null

export const loadEditor = () =>
  (loading ??= import('./editor/CodeEditor').catch((error: unknown) => {
    loading = null
    throw error
  }))

/** Start loading the chunk before the first file opens (a failure is left for that open to show). */
export function preloadEditor() {
  loadEditor().catch(() => undefined)
}
