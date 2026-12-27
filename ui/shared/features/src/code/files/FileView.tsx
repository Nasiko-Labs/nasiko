/**
 * The open file: its header (name, unsaved mark, View changes, Download, Save, Close) and its body, which is the text
 * in Monaco, the turn's changes to it, a conflict's two versions, or, for a file with no text to show (not UTF-8, over
 * 1 MiB), its size and a Download. A save is made against the version the text was read at; when the file changed
 * since (`409 file_changed`), the person picks: reload theirs, overwrite with theirs's version, or compare first.
 */
import { useQueryClient } from '@tanstack/react-query'
import {
  ArrowLeft,
  Download,
  FileQuestion,
  FileWarning,
  GitCompareArrows,
  Info,
  Loader2,
  X,
} from 'lucide-react'
import { useEffect, useState, type ReactNode, type RefObject } from 'react'
import { Button, asButton } from '@nasiko/ui/primitives/button'
import { announce } from '@nasiko/features/chat/announce'
import type { FileDiff } from '@nasiko/features/chat/coding/changes'
import { noteAsked, typingDue } from './asked'
import { downloadHref, filesKeys, readFileNow, useFileContent, useSaveFile } from './api'
import { copy } from './copy'
import { DiffView, TextEditor } from './editor'
import { pathIssue, saveProblem, workspaceIssue } from './errors'
import { baseName, diffSides, parentOf } from './logic'
import { Centered, IconAction, Note } from './parts'
import { isDirty, useFiles, useFilesActions } from './store'
import { tuning } from './tuning'

function DownloadLink({
  sessionId,
  path,
  children,
}: {
  sessionId: string
  path: string
  children?: ReactNode
}) {
  const name = baseName(path)
  return (
    <a
      href={downloadHref(sessionId, path)}
      // An attachment, never shown in the page: the server sends `Content-Disposition: attachment` and `nosniff` too.
      download={name}
      aria-label={children ? undefined : copy.file.downloadName(name)}
      title={children ? undefined : copy.file.download}
      {...asButton({
        variant: children ? 'outline' : 'ghost',
        size: children ? 'sm' : 'icon-sm',
        className: children ? 'pointer-coarse:min-h-11' : 'pointer-coarse:size-11',
      })}
    >
      <Download aria-hidden />
      {children}
    </a>
  )
}

export function FileView({
  sessionId,
  path,
  working,
  change,
  saveRef,
  onBack,
}: {
  sessionId: string
  path: string
  /** A turn runs on the session now: a save may meet the agent's edits. */
  working: boolean
  /** The turn's diff of this file, when a turn this tab saw changed it. */
  change: FileDiff | undefined
  /** The panel's ⌘S / Ctrl+S outside the editor calls this. */
  saveRef: RefObject<() => void>
  /** Back to the tree: shown only where the panel is too narrow for both (under 720 px of it). */
  onBack(): void
}) {
  const client = useQueryClient()
  const actions = useFilesActions()
  const buffer = useFiles((s) => (s.buffer?.path === path ? s.buffer : null))
  const mode = useFiles((s) => s.mode)
  const conflict = useFiles((s) => s.conflict)
  const dirty = useFiles(isDirty)
  const content = useFileContent(sessionId, path)
  const save = useSaveFile(sessionId)
  const [problem, setProblem] = useState<string | null>(null)
  const [reading, setReading] = useState<'compare' | 'reload' | null>(null)
  const name = baseName(path)
  const folder = parentOf(path)
  const data = content.data

  // The read reaches the editor; a newer one replaces the text only while nothing is edited.
  useEffect(() => {
    if (data?.kind === 'text') actions.loaded(path, data.content, data.version)
  }, [actions, path, data])

  /**
   * A keystroke. Typing is use, and nothing else tells the server until Save: now and then the top listing is read
   * again as the person's. Never the open file, whose version must not move under the edit.
   */
  const edit = (draft: string) => {
    // The diff editor also reports text the panel put there itself: no change to the draft, nothing typed.
    if (draft === buffer?.draft) return
    actions.edit(draft)
    if (!typingDue(sessionId)) return
    const queryKey = filesKeys.dir(sessionId, '')
    noteAsked(queryKey)
    void client.refetchQueries({ queryKey, exact: true })
  }

  const write = (version: string) => {
    if (!buffer || save.isPending) return
    const sent = buffer.draft
    if (new TextEncoder().encode(sent).length > tuning.MAX_SAVE_BYTES) {
      setProblem(copy.saveProblem.tooLarge)
      announce(copy.saveProblem.tooLarge)
      return
    }
    setProblem(null)
    save.mutate(
      { path, content: sent, version },
      {
        onSuccess: ({ version: saved }) => {
          actions.saved(path, sent, saved)
          client.setQueryData(filesKeys.content(sessionId, path), {
            kind: 'text' as const,
            content: sent,
            version: saved,
          })
          void client.invalidateQueries({ queryKey: [...filesKeys.all(sessionId), 'dir'] })
          announce(copy.file.saved(name))
        },
        onError: (error) => {
          const p = saveProblem(error)
          if (p.kind === 'conflict') {
            actions.setConflict({ currentVersion: p.currentVersion, theirs: null })
            announce(
              p.currentVersion === ''
                ? copy.conflict.goneTitle
                : p.currentVersion === null
                  ? copy.conflict.folderTitle
                  : copy.conflict.title,
            )
            return
          }
          const text =
            p.kind === 'tooLarge'
              ? copy.saveProblem.tooLarge
              : p.kind === 'forbidden'
                ? copy.saveProblem.forbidden
                : p.kind === 'workspace' && p.issue === 'outdated'
                  ? copy.workspace.outdated
                  : p.kind === 'workspace' && p.issue !== 'unreachable'
                    ? p.issue === 'gone'
                      ? copy.workspace.gone
                      : copy.saveProblem.asleep
                    : copy.saveProblem.failed
          setProblem(text)
          announce(text)
          // The workspace itself refused: read the tree again, so the panel shows why (asleep, with Wake).
          if (p.kind === 'workspace')
            void client.invalidateQueries({ queryKey: [...filesKeys.all(sessionId), 'dir'] })
        },
      },
    )
  }
  const onSave = () => {
    // A conflict is answered from its bar; an unchanged file has nothing to write.
    if (!buffer || conflict || !dirty) return
    write(buffer.version)
  }
  useEffect(() => {
    saveRef.current = onSave
    // A closed file's save must not outlive it (⌘S in the tree would write a discarded edit).
    return () => {
      saveRef.current = () => {}
    }
  })

  /** Their text now, for Compare and Reload; a file gone since is a conflict of its own. */
  const readTheirs = async (why: 'compare' | 'reload') => {
    setReading(why)
    setProblem(null)
    try {
      const theirs = await readFileNow(client, sessionId, path)
      if (theirs.kind !== 'text') {
        setProblem(copy.file.binary)
        return null
      }
      return theirs
    } catch (error) {
      if (pathIssue(error) === 'notFound') actions.setConflict({ currentVersion: '', theirs: null })
      else setProblem(copy.file.failed)
      return null
    } finally {
      setReading(null)
    }
  }
  const compare = async () => {
    const theirs = await readTheirs('compare')
    if (theirs) actions.compareWith({ content: theirs.content, version: theirs.version })
  }
  const reload = async () => {
    const theirs = await readTheirs('reload')
    if (!theirs) return
    actions.loaded(path, theirs.content, theirs.version, true)
    announce(copy.conflict.reloaded(name))
  }
  const overwrite = () => {
    const version = conflict?.theirs?.version ?? conflict?.currentVersion
    if (version) write(version)
  }

  const text = data?.kind === 'text'
  const sides = mode === 'changes' && change && buffer ? diffSides(buffer.base, change) : null

  const header = (
    <div className="flex h-11 shrink-0 items-center gap-1 border-b border-border px-2">
      <IconAction
        label={copy.file.back}
        icon={ArrowLeft}
        onClick={onBack}
        className="@min-[720px]/files:hidden"
      />
      <div className="flex min-w-0 flex-1 items-baseline gap-2 px-1">
        <span className="truncate font-mono text-code font-medium" title={path}>
          {name}
        </span>
        {folder ? (
          <span className="hidden min-w-0 truncate text-xs text-muted-foreground @min-[360px]/files:inline">
            {folder}
          </span>
        ) : null}
        {dirty ? (
          <span className="flex shrink-0 items-center gap-1 text-xs text-muted-foreground">
            <span aria-hidden className="size-2 rounded-full bg-foreground" />
            <span data-testid="file-unsaved">{copy.file.unsaved}</span>
          </span>
        ) : null}
      </div>
      {change && text && buffer ? (
        <IconAction
          label={mode === 'changes' ? copy.file.hideChanges : copy.file.viewChanges}
          icon={GitCompareArrows}
          pressed={mode === 'changes'}
          disabled={mode === 'compare'}
          onClick={() => actions.setMode(mode === 'changes' ? 'edit' : 'changes')}
        />
      ) : null}
      <DownloadLink sessionId={sessionId} path={path} />
      {text ? (
        <Button
          size="sm"
          variant={dirty ? 'default' : 'ghost'}
          className="pointer-coarse:min-h-11"
          disabled={!dirty || save.isPending || !!conflict}
          title={copy.file.saveShortcut}
          aria-keyshortcuts="Meta+S Control+S"
          onClick={onSave}
        >
          {save.isPending ? copy.file.saving : copy.file.save}
        </Button>
      ) : null}
      <IconAction label={copy.file.closeFile} icon={X} onClick={() => actions.close()} />
    </div>
  )

  let body: ReactNode
  if (content.isPending)
    body = (
      <div
        role="status"
        className="flex flex-1 items-center justify-center gap-2 text-sm text-muted-foreground"
      >
        <Loader2 aria-hidden className="size-4 animate-spin motion-reduce:animate-none" />
        {copy.file.opening(name)}
      </div>
    )
  else if (content.isError && !data) {
    // A workspace refusal (asleep, unreachable) is the panel's to show; here only this file's own.
    const issue = workspaceIssue(content.error) ? 'failed' : pathIssue(content.error)
    body = (
      <Centered
        icon={FileQuestion}
        title={
          issue === 'notFound'
            ? copy.file.notFound
            : issue === 'notAFile' || issue === 'notADirectory'
              ? copy.file.notAFile
              : issue === 'forbidden'
                ? copy.file.forbidden
                : copy.file.failed
        }
      >
        {issue === 'failed' ? (
          <Button
            size="sm"
            variant="outline"
            onClick={() => {
              noteAsked(filesKeys.content(sessionId, path))
              void content.refetch()
            }}
          >
            {copy.workspace.tryAgain}
          </Button>
        ) : (
          <Button size="sm" variant="outline" onClick={() => actions.closeNow()}>
            {copy.file.closeFile}
          </Button>
        )}
      </Centered>
    )
  } else if (data && data.kind !== 'text')
    body = (
      <Centered
        icon={FileWarning}
        title={data.kind === 'binary' ? copy.file.binary : copy.file.tooLarge}
        body={
          data.kind === 'binary'
            ? copy.file.binaryBody(data.size)
            : copy.file.tooLargeBody(data.size)
        }
      >
        <DownloadLink sessionId={sessionId} path={path}>
          {copy.file.download}
        </DownloadLink>
      </Centered>
    )
  else if (!buffer) body = null
  else if (mode === 'compare' && conflict?.theirs)
    body = (
      <div className="min-h-0 flex-1" data-testid="file-compare">
        <DiffView
          path={path}
          original={conflict.theirs.content}
          modified={buffer.draft}
          label={copy.conflict.compareLabel(name)}
          onChange={edit}
        />
      </div>
    )
  else if (sides)
    body = (
      <div className="flex min-h-0 flex-1 flex-col" data-testid="file-changes">
        {sides.kind === 'excerpt' ? (
          <Note icon={Info}>
            {change?.truncated ? copy.file.changesTruncated : copy.file.changesExcerpt}
          </Note>
        ) : null}
        <div className="min-h-0 flex-1">
          <DiffView
            path={path}
            original={sides.original}
            modified={sides.kind === 'whole' ? buffer.draft : sides.modified}
            label={copy.file.changesLabel(name)}
          />
        </div>
      </div>
    )
  else
    body = (
      <div className="min-h-0 flex-1">
        <TextEditor
          path={path}
          value={buffer.draft}
          onChange={edit}
          onSave={onSave}
          label={copy.file.editorLabel(name)}
        />
      </div>
    )

  const stale = text && !!buffer && dirty && data.version !== buffer.version && !conflict
  return (
    <div className="flex h-full min-h-0 flex-col" data-testid="file-view">
      {header}
      {working && text ? <Note icon={Info}>{copy.file.working}</Note> : null}
      {stale ? <Note icon={Info}>{copy.file.stale}</Note> : null}
      {conflict ? (
        <ConflictBar
          conflictVersion={conflict.currentVersion}
          comparing={mode === 'compare'}
          busy={save.isPending || reading !== null}
          reading={reading}
          onCompare={() => void compare()}
          onReload={() => void reload()}
          onOverwrite={overwrite}
          onRecreate={() => write('')}
          onDiscard={() => actions.closeNow()}
          onBack={() => actions.setMode('edit')}
        />
      ) : null}
      {problem ? (
        <p
          className="border-b border-border px-3 py-2 text-xs text-destructive"
          data-testid="file-problem"
        >
          {problem}
        </p>
      ) : null}
      {body}
    </div>
  )
}

/** The choice after a save met a newer file: what happened, then what to keep. */
function ConflictBar({
  conflictVersion,
  comparing,
  busy,
  reading,
  onCompare,
  onReload,
  onOverwrite,
  onRecreate,
  onDiscard,
  onBack,
}: {
  conflictVersion: string | null
  comparing: boolean
  busy: boolean
  reading: 'compare' | 'reload' | null
  onCompare(): void
  onReload(): void
  onOverwrite(): void
  onRecreate(): void
  onDiscard(): void
  onBack(): void
}) {
  const gone = conflictVersion === ''
  const folder = conflictVersion === null
  return (
    <section
      aria-label={copy.conflict.title}
      data-testid="file-conflict"
      className="flex flex-col gap-2 border-b border-border bg-muted/40 px-3 py-2.5"
    >
      <div className="flex items-start gap-2 text-sm">
        <FileWarning aria-hidden className="mt-0.5 size-4 shrink-0 text-warning" />
        <div className="min-w-0">
          <p className="font-medium">
            {gone
              ? copy.conflict.goneTitle
              : folder
                ? copy.conflict.folderTitle
                : copy.conflict.title}
          </p>
          <p className="text-xs text-muted-foreground">
            {comparing
              ? copy.conflict.comparing
              : gone
                ? copy.conflict.goneBody
                : folder
                  ? copy.conflict.folderBody
                  : copy.conflict.body}
          </p>
        </div>
      </div>
      <div className="flex flex-wrap gap-2">
        {gone ? (
          <>
            <Button size="sm" disabled={busy} onClick={onRecreate}>
              {copy.conflict.recreate}
            </Button>
            <Button size="sm" variant="outline" disabled={busy} onClick={onDiscard}>
              {copy.conflict.discard}
            </Button>
          </>
        ) : folder ? (
          <Button size="sm" variant="outline" onClick={onDiscard}>
            {copy.conflict.discard}
          </Button>
        ) : comparing ? (
          <>
            <Button size="sm" disabled={busy} onClick={onOverwrite}>
              {copy.conflict.saveMine}
            </Button>
            <Button size="sm" variant="outline" disabled={busy} onClick={onReload}>
              {copy.conflict.keepTheirs}
            </Button>
            <Button size="sm" variant="ghost" disabled={busy} onClick={onBack}>
              {copy.conflict.backToEditing}
            </Button>
          </>
        ) : (
          <>
            <Button size="sm" variant="outline" disabled={busy} onClick={onCompare}>
              {reading === 'compare' ? (
                <Loader2 aria-hidden className="animate-spin motion-reduce:animate-none" />
              ) : null}
              {copy.conflict.compare}
            </Button>
            <Button size="sm" variant="outline" disabled={busy} onClick={onReload}>
              {copy.conflict.reload}
            </Button>
            <Button size="sm" variant="destructive" disabled={busy} onClick={onOverwrite}>
              {copy.conflict.overwrite}
            </Button>
          </>
        )}
      </div>
    </section>
  )
}
