/**
 * Monaco, bundled with the app and loaded only when the Files panel opens a file (this module is the editor chunk's
 * entry, imported lazily by `../editor.tsx`). Never from a CDN: `@monaco-editor/react` is handed this copy
 * (`loader.config({ monaco })`), so its loader injects no script, and the workers are this build's own files (the CSP
 * allows scripts and workers from 'self' only).
 *
 * What is in it: the editor core, its standard features (find, folding, multi-cursor, …), every language's Monarch
 * highlighting (each loaded when a file of that language opens) and JSON's language service. Not the TypeScript, CSS or
 * HTML services: they weigh megabytes and the panel is for reading and small edits, not an IDE.
 *
 * Its colors come from the app's tokens (DESIGN.md), read off the page and redefined whenever the mode or theme
 * changes, so the editor follows Light, Dark and every theme without a palette of its own.
 */
import { loader } from '@monaco-editor/react'
import * as monaco from 'monaco-editor/editor'
// Every editor feature: measured, a hand-picked subset weighs the same (the core and JSON's service pull the rest in).
import 'monaco-editor/features/register.all'
import 'monaco-editor/languages/definitions/register.all'
import 'monaco-editor/languages/features/json/register'
import EditorWorker from 'monaco-editor/editor/editor.worker?worker'
import JsonWorker from 'monaco-editor/languages/features/json/json.worker?worker'

globalThis.MonacoEnvironment = {
  getWorker: (_moduleId: string, label: string) =>
    label === 'json' ? new JsonWorker() : new EditorWorker(),
}

// The wrapper's typings name the whole `monaco-editor` namespace; this is its editor API, which is all it calls.
loader.config({ monaco: monaco as unknown as Parameters<typeof loader.config>[0]['monaco'] })

export { monaco }

export const THEME = 'nasiko'

/** A 1×1 canvas that turns any CSS color (the tokens are oklch) into sRGB bytes. */
let probe: CanvasRenderingContext2D | null | undefined
function rgba(color: string, fallback: string): [number, number, number, number] {
  probe ??= document.createElement('canvas').getContext('2d', { willReadFrequently: true })
  if (!probe) return [0, 0, 0, 255]
  probe.clearRect(0, 0, 1, 1)
  probe.fillStyle = fallback
  probe.fillStyle = color
  probe.fillRect(0, 0, 1, 1)
  const [r = 0, g = 0, b = 0, a = 255] = probe.getImageData(0, 0, 1, 1).data
  return [r, g, b, a]
}

const hex = (n: number) => n.toString(16).padStart(2, '0')

/** A token as Monaco takes a color, `#rrggbbaa`, with `alpha` (0–1) over the token's own. */
function token(name: string, fallback: string, alpha = 1): string {
  const value = getComputedStyle(document.documentElement).getPropertyValue(name).trim()
  const [r, g, b, a] = rgba(value || fallback, fallback)
  return `#${hex(r)}${hex(g)}${hex(b)}${hex(Math.round(a * alpha))}`
}

const isDark = () => document.documentElement.classList.contains('dark')

/** The editor's colors from the page's tokens now (`--background`, `--foreground`, `--muted`, `--accent`, …). */
function defineTheme() {
  const dark = isDark()
  const bg = token('--background', dark ? '#111' : '#fff')
  const fg = token('--foreground', dark ? '#eee' : '#111')
  const muted = token('--muted', dark ? '#222' : '#f5f5f5')
  const mutedFg = token('--muted-foreground', '#777')
  const border = token('--border', dark ? '#333' : '#e5e5e5')
  monaco.editor.defineTheme(THEME, {
    base: dark ? 'vs-dark' : 'vs',
    inherit: true,
    rules: [],
    colors: {
      'editor.background': bg,
      'editor.foreground': fg,
      'editorGutter.background': bg,
      'editorLineNumber.foreground': mutedFg,
      'editorLineNumber.activeForeground': fg,
      'editor.lineHighlightBackground': muted,
      'editor.lineHighlightBorder': '#00000000',
      'editor.selectionBackground': token('--accent', '#ddd'),
      'editor.inactiveSelectionBackground': muted,
      'editorCursor.foreground': token('--primary', fg),
      'editorIndentGuide.background1': border,
      'editorIndentGuide.activeBackground1': mutedFg,
      'editorWhitespace.foreground': border,
      'editorWidget.background': token('--popover', bg),
      'editorWidget.foreground': token('--popover-foreground', fg),
      'editorWidget.border': border,
      'editorHoverWidget.background': token('--popover', bg),
      'editorHoverWidget.border': border,
      'editorSuggestWidget.background': token('--popover', bg),
      'editorSuggestWidget.border': border,
      'editorSuggestWidget.selectedBackground': token('--accent', '#ddd'),
      'list.hoverBackground': muted,
      'list.activeSelectionBackground': token('--accent', '#ddd'),
      'list.activeSelectionForeground': token('--accent-foreground', fg),
      'input.background': bg,
      'input.foreground': fg,
      'input.border': token('--input', border),
      focusBorder: token('--ring', mutedFg),
      'scrollbarSlider.background': token('--muted-foreground', '#777', 0.25),
      'scrollbarSlider.hoverBackground': token('--muted-foreground', '#777', 0.4),
      'scrollbarSlider.activeBackground': token('--muted-foreground', '#777', 0.5),
      'editorOverviewRuler.border': '#00000000',
      'diffEditor.insertedTextBackground': token('--success', '#080', 0.22),
      'diffEditor.removedTextBackground': token('--destructive', '#c00', 0.22),
      'diffEditor.insertedLineBackground': token('--success', '#080', 0.1),
      'diffEditor.removedLineBackground': token('--destructive', '#c00', 0.1),
      'diffEditor.border': border,
      'diffEditor.unchangedRegionBackground': muted,
      'diffEditor.unchangedRegionForeground': mutedFg,
    },
  })
}

let watching = false
/** Define the theme from the page, and again on every mode or theme change (`.dark`, `data-theme` on `<html>`). */
export function followPageTheme() {
  defineTheme()
  monaco.editor.setTheme(THEME)
  if (watching) return
  watching = true
  new MutationObserver(() => {
    defineTheme()
    monaco.editor.setTheme(THEME)
  }).observe(document.documentElement, {
    attributes: true,
    attributeFilter: ['class', 'data-theme'],
  })
  // The mono font may arrive after the first editor measured its fallback.
  void document.fonts?.ready.then(() => monaco.editor.remeasureFonts())
}

/** The app's mono font stack (`--font-mono`, JetBrains Mono), resolved: Monaco measures it outside CSS. */
export const monoFont = () =>
  getComputedStyle(document.documentElement).getPropertyValue('--font-mono').trim() ||
  'ui-monospace, monospace'

/**
 * The language to highlight a file as, from its name: a language's exact file names first (`Dockerfile`), then its
 * longest matching extension (`.d.ts` before `.ts`), else plain text.
 */
export function languageFor(path: string): string {
  const name = path.slice(path.lastIndexOf('/') + 1).toLowerCase()
  let best: { id: string; length: number } | null = null
  for (const lang of monaco.languages.getLanguages()) {
    if (lang.filenames?.some((f) => f.toLowerCase() === name)) return lang.id
    for (const ext of lang.extensions ?? []) {
      const e = ext.toLowerCase()
      if (name.endsWith(e) && (!best || e.length > best.length))
        best = { id: lang.id, length: e.length }
    }
  }
  return best?.id ?? 'plaintext'
}
