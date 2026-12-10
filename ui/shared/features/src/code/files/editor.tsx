/**
 * The editors, as the panel renders them: Monaco's chunk (`editor/CodeEditor.tsx`, several MB unzipped) loads the first
 * time a text file opens, never with the page. While it loads the panel says so; when it fails to load (offline, or a
 * newer build replaced it) the panel says that and offers Try again, instead of taking the page down.
 */
import { Component, Suspense, use, useState, type ReactNode } from 'react'
import { Button } from '@nasiko/ui/primitives/button'
import { Spinner } from '@nasiko/ui/primitives/spinner'
import type { DiffViewProps, TextEditorProps } from './editor/CodeEditor'
import { copy } from './copy'
import { loadEditor } from './editorChunk'

function LoadedText(props: TextEditorProps) {
  const { TextEditor } = use(loadEditor())
  return <TextEditor {...props} />
}

function LoadedDiff(props: DiffViewProps) {
  const { DiffView } = use(loadEditor())
  return <DiffView {...props} />
}

class EditorBoundary extends Component<
  { children: ReactNode; onRetry(): void },
  { failed: boolean }
> {
  state = { failed: false }
  static getDerivedStateFromError() {
    return { failed: true }
  }
  render() {
    if (!this.state.failed) return this.props.children
    return (
      <div role="alert" className="flex flex-col items-center gap-3 p-6 text-center text-sm">
        <p>{copy.file.editorFailed}</p>
        <Button size="sm" variant="outline" onClick={this.props.onRetry}>
          {copy.workspace.tryAgain}
        </Button>
      </div>
    )
  }
}

function EditorLoading() {
  return (
    <div
      role="status"
      className="flex h-full items-center justify-center gap-2 text-sm text-muted-foreground"
    >
      <Spinner aria-hidden />
      {copy.file.editorLoading}
    </div>
  )
}

/** The chunk around an editor: loading, then the editor, or a failure with Try again (a fresh boundary and load). */
function Lazy({ children }: { children: ReactNode }) {
  const [attempt, setAttempt] = useState(0)
  return (
    <EditorBoundary key={attempt} onRetry={() => setAttempt((n) => n + 1)}>
      <Suspense fallback={<EditorLoading />}>{children}</Suspense>
    </EditorBoundary>
  )
}

export const TextEditor = (props: TextEditorProps) => (
  <Lazy>
    <LoadedText {...props} />
  </Lazy>
)

export const DiffView = (props: DiffViewProps) => (
  <Lazy>
    <LoadedDiff {...props} />
  </Lazy>
)
