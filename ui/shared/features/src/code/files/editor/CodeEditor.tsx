/**
 * The Files panel's editors, in the editor chunk (loaded lazily by `../editor.tsx`): `TextEditor`, one file's text with
 * ⌘S / Ctrl+S to save, and `DiffView`, two versions side by side (inline where the panel is narrow). File content is
 * only ever text in Monaco: never HTML, Markdown or an image.
 */
import { DiffEditor, Editor } from '@monaco-editor/react'
import { useEffect, useRef } from 'react'
import { followPageTheme, languageFor, monaco, monoFont, THEME } from './setup'

/**
 * What both editors share: the app's mono type, no minimap (the panel is narrow), no clickable links in file text, and
 * a textarea for input rather than Chrome's EditContext (a `div` the page's shortcuts can't tell is a text field: "/"
 * jumped to the chat box, J/K stepped to another session, "?" opened the tour while typing).
 */
const common = (): monaco.editor.IEditorOptions => ({
  editContext: false,
  automaticLayout: true,
  fontFamily: monoFont(),
  fontSize: 13,
  lineHeight: 20,
  minimap: { enabled: false },
  scrollBeyondLastLine: false,
  padding: { top: 8, bottom: 8 },
  links: false,
  fixedOverflowWidgets: true,
  renderLineHighlight: 'line',
})

export interface TextEditorProps {
  path: string
  value: string
  onChange(value: string): void
  /** ⌘S / Ctrl+S in the editor. */
  onSave(): void
  label: string
  readOnly?: boolean
}

export function TextEditor({ path, value, onChange, onSave, label, readOnly }: TextEditorProps) {
  // Monaco keeps the action it was given at mount: it calls the latest save through this.
  const save = useRef(onSave)
  useEffect(() => {
    save.current = onSave
  }, [onSave])
  return (
    <Editor
      // One model per open file: a new file starts its own undo history and is disposed with it.
      key={path}
      value={value}
      language={languageFor(path)}
      theme={THEME}
      beforeMount={() => followPageTheme()}
      onChange={(v) => onChange(v ?? '')}
      onMount={(editor, m) => {
        editor.addAction({
          id: 'nasiko.files.save',
          label: 'Save',
          keybindings: [m.KeyMod.CtrlCmd | m.KeyCode.KeyS],
          run: () => save.current(),
        })
        editor.focus()
      }}
      options={{ ...common(), ariaLabel: label, readOnly: !!readOnly }}
      loading={null}
    />
  )
}

export interface DiffViewProps {
  path: string
  original: string
  modified: string
  label: string
  /** The right side can be edited (a conflict's "yours"); every change reaches `onChange`. */
  onChange?(value: string): void
}

export function DiffView({ path, original, modified, label, onChange }: DiffViewProps) {
  const change = useRef(onChange)
  useEffect(() => {
    change.current = onChange
  }, [onChange])
  const language = languageFor(path)
  return (
    <DiffEditor
      original={original}
      modified={modified}
      language={language}
      theme={THEME}
      beforeMount={() => followPageTheme()}
      onMount={(editor) => {
        const right = editor.getModifiedEditor()
        right.onDidChangeModelContent(() => change.current?.(right.getValue()))
      }}
      options={{
        ...common(),
        ariaLabel: label,
        originalEditable: false,
        readOnly: !onChange,
        renderSideBySide: true,
        useInlineViewWhenSpaceIsLimited: true,
        renderSideBySideInlineBreakpoint: 640,
        hideUnchangedRegions: { enabled: true },
        renderOverviewRuler: false,
      }}
      loading={null}
    />
  )
}
