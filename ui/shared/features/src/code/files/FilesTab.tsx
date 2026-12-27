/**
 * The Files tab: the workspace's tree and the open file, side by side where the panel is 720 px or wider, one at a time
 * below that. While the sandbox sleeps, starts or stops, or can't be reached, the tab says so instead (Wake for a
 * sleeping one, then it watches the session until the sandbox runs and reads the files again). The tree and the open
 * file are read again when a turn ends and as the agent changes files, so the panel follows the agent's work.
 */
import { useQueryClient, type UseQueryResult } from '@tanstack/react-query'
import {
  FilePlus,
  FolderOpen,
  History,
  Loader2,
  Moon,
  RotateCw,
  ServerOff,
  type LucideIcon,
} from 'lucide-react'
import { useEffect, useRef, useState } from 'react'
import type { TreeApi } from 'react-arborist'
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from '@nasiko/ui/primitives/alert-dialog'
import { Button } from '@nasiko/ui/primitives/button'
import { cn } from '@nasiko/ui/lib/utils'
import { announce } from '@nasiko/features/chat/announce'
import { useSessionChanges, type FileDiff } from '@nasiko/features/chat/coding/changes'
import { sessionLimitWords } from '@nasiko/features/chat/coding/session'
import { filesKeys, useDirectories, useFileContent, useSessionPoll, useWakeSession } from './api'
import { noteAsked } from './asked'
import { copy } from './copy'
import { preloadEditor } from './editorChunk'
import { pathIssue, wakeProblem, workspaceIssue, type WorkspaceIssue } from './errors'
import { FileTree } from './FileTree'
import { FileView } from './FileView'
import {
  ancestorsOf,
  baseName,
  buildTree,
  changeOf,
  parentOf,
  type DirRead,
  type TreeItem,
} from './logic'
import { NewFileForm } from './NewFileForm'
import { Centered, IconAction } from './parts'
import { useFiles, useFilesActions } from './store'
import type { Listing } from './types'

const readOf = (q: UseQueryResult<Listing> | undefined): DirRead =>
  !q
    ? { status: 'pending' }
    : q.data
      ? { status: 'success', listing: q.data }
      : q.isError
        ? { status: 'error', gone: ['notFound', 'notADirectory'].includes(pathIssue(q.error)) }
        : { status: 'pending' }

/** A fingerprint of the session's changed files: it moves when the agent changes a file. */
const changesKey = (files: readonly FileDiff[]) =>
  files.map((f) => `${f.op}:${f.path}:${f.added}:${f.removed}`).join('|')

export function FilesTab({
  sessionId,
  userId,
  repoName,
}: {
  sessionId: string
  userId: string
  /** The repository's `org/repo`, as the tree's title; the workspace otherwise. */
  repoName: string | null
}) {
  const client = useQueryClient()
  const actions = useFilesActions()
  const expanded = useFiles((s) => s.expanded)
  const openPath = useFiles((s) => s.openPath)
  const pending = useFiles((s) => s.pending)
  const { files: changes, working } = useSessionChanges(userId, sessionId)
  const paths = ['', ...expanded]
  const dirs = useDirectories(sessionId, paths)
  const content = useFileContent(sessionId, openPath)
  const treeRef = useRef<TreeApi<TreeItem> | null>(null)
  const saveRef = useRef<() => void>(() => {})
  const [creating, setCreating] = useState(false)
  const root = dirs[0]

  // The page's own read of the session: once it says the sandbox stopped running (the person's Suspend, or it went
  // idle), ask for the files again, so the refusal shows (asleep, with Wake) without waiting for a click.
  const runtimeState = useSessionPoll(sessionId, false).data?.runtime_state
  useEffect(() => {
    if (runtimeState === 'parked' || runtimeState === 'stopping')
      void client.invalidateQueries({ queryKey: filesKeys.all(sessionId) })
  }, [client, sessionId, runtimeState])

  // What keeps the whole workspace from being read, if anything: any read's refusal can say (asleep, gone, …).
  const refused = [...dirs.map((d) => d.error), content.error]
    .map(workspaceIssue)
    .find((i): i is WorkspaceIssue => i !== null)
  // Reading a refused workspace again clears its error until the answer comes (a query that never had data goes back to
  // pending), so the refusal shown stays up while it is asked again. Otherwise the tab would swap it for the tree's
  // loading and back on every read, and the state view would mount anew each time.
  const checking = dirs.some((d) => d.isFetching) || content.isFetching
  const [held, setHeld] = useState<WorkspaceIssue | undefined>(undefined)
  const issue = refused ?? (checking ? held : undefined)
  if (issue !== held) setHeld(issue)

  const refreshAll = () => client.invalidateQueries({ queryKey: filesKeys.all(sessionId) })
  // The person's own reads (`asked.ts`): noted before the click that causes them takes effect.
  const askDir = (dir: string) => noteAsked(filesKeys.dir(sessionId, dir))
  const askFile = (path: string) => noteAsked(filesKeys.content(sessionId, path))
  const refreshAsked = () => {
    paths.forEach(askDir)
    if (openPath) askFile(openPath)
    void refreshAll()
  }

  // The tree and the open file follow the agent: again as it changes files, and once its turn ends.
  const changed = changesKey(changes)
  const seenChanges = useRef(changed)
  const wasWorking = useRef(working)
  useEffect(() => {
    const turnEnded = wasWorking.current && !working
    wasWorking.current = working
    if (seenChanges.current === changed && !turnEnded) return
    seenChanges.current = changed
    void client.invalidateQueries({ queryKey: filesKeys.all(sessionId) })
  }, [client, sessionId, changed, working])

  const reads = new Map(paths.map((p, i) => [p, readOf(dirs[i])]))
  const items = buildTree(reads, copy.notes)
  // Once there are files to open, the editor's chunk loads while the browser is idle, so the first open is quick.
  const hasFiles = items.length > 0
  useEffect(() => {
    if (!hasFiles || typeof requestIdleCallback !== 'function') return
    const id = requestIdleCallback(preloadEditor, { timeout: 5_000 })
    return () => cancelIdleCallback(id)
  }, [hasFiles])
  const marks = new Map(changes.map((c) => [c.path, c.op]))

  const openFile = (path: string) => {
    setCreating(false)
    askFile(path)
    actions.open(path)
  }
  /** Show `path` in the tree: open its folders (each open folder is then read). */
  const reveal = (path: string) => {
    for (const dir of ancestorsOf(path)) {
      actions.setExpanded(dir, true)
      treeRef.current?.open(dir)
    }
  }

  return (
    // eslint-disable-next-line jsx-a11y/no-static-element-interactions -- ⌘S / Ctrl+S bubbling up from the panel's controls, a shortcut and not an interaction of its own
    <div
      className="@container/files flex h-full min-h-0 flex-col"
      onKeyDown={(e) => {
        // ⌘S / Ctrl+S anywhere in the panel saves the open file (the editor handles its own), never the page.
        if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 's' && !e.defaultPrevented) {
          e.preventDefault()
          saveRef.current()
        }
      }}
    >
      {issue ? (
        <WorkspaceState
          sessionId={sessionId}
          issue={issue}
          checking={checking}
          onRunning={() => void refreshAll()}
          onTryAgain={refreshAsked}
        />
      ) : (
        <div className="flex min-h-0 flex-1">
          <div
            className={cn(
              'min-h-0 flex-col',
              openPath
                ? 'hidden w-64 shrink-0 border-r border-border @min-[720px]/files:flex'
                : 'flex flex-1',
            )}
          >
            <div className="flex h-11 shrink-0 items-center gap-1 border-b border-border pr-1 pl-3">
              <span className="min-w-0 flex-1 truncate text-xs font-medium text-muted-foreground">
                {repoName ?? copy.workspace.root}
              </span>
              <IconAction
                label={copy.workspace.newFile}
                icon={FilePlus}
                pressed={creating}
                onClick={() => setCreating((c) => !c)}
              />
              <IconAction
                label={copy.workspace.refresh}
                icon={RotateCw}
                spin={dirs.some((d) => d.isFetching)}
                onClick={refreshAsked}
              />
            </div>
            {creating ? (
              <NewFileForm
                sessionId={sessionId}
                folder={openPath ? parentOf(openPath) : ''}
                onCancel={() => setCreating(false)}
                onOpen={(path) => {
                  reveal(path)
                  openFile(path)
                }}
                onCreated={(path) => {
                  void client.invalidateQueries({ queryKey: [...filesKeys.all(sessionId), 'dir'] })
                  reveal(path)
                  openFile(path)
                }}
              />
            ) : null}
            {!root || root.isPending ? (
              <div
                role="status"
                className="flex flex-1 items-center justify-center gap-2 text-sm text-muted-foreground"
              >
                <Loader2 aria-hidden className="size-4 animate-spin motion-reduce:animate-none" />
                {copy.workspace.loading}
              </div>
            ) : root.isError && !root.data ? (
              <Centered icon={ServerOff} title={copy.workspace.unreachable}>
                <Button
                  size="sm"
                  variant="outline"
                  onClick={() => {
                    askDir('')
                    void root.refetch()
                  }}
                >
                  {copy.workspace.tryAgain}
                </Button>
              </Centered>
            ) : !items.length ? (
              <Centered
                icon={FolderOpen}
                title={copy.workspace.empty}
                body={copy.workspace.emptyBody}
              >
                {creating ? null : (
                  <Button size="sm" variant="outline" onClick={() => setCreating(true)}>
                    <FilePlus aria-hidden />
                    {copy.workspace.newFile}
                  </Button>
                )}
              </Centered>
            ) : (
              <FileTree
                items={items}
                expanded={expanded}
                selected={openPath}
                changes={marks}
                treeRef={treeRef}
                onToggle={(dir, open) => {
                  if (open) askDir(dir)
                  actions.setExpanded(dir, open)
                }}
                onOpen={(item) => openFile(item.path)}
                onRetry={(dir) => {
                  askDir(dir)
                  void client.refetchQueries({
                    queryKey: filesKeys.dir(sessionId, dir),
                    exact: true,
                  })
                }}
              />
            )}
          </div>
          {openPath ? (
            <div className="min-w-0 flex-1">
              <FileView
                // A file of its own: its save and reads start fresh.
                key={openPath}
                sessionId={sessionId}
                path={openPath}
                working={working}
                change={changeOf(changes, openPath)}
                saveRef={saveRef}
                onBack={() => actions.close()}
              />
            </div>
          ) : null}
        </div>
      )}
      <AlertDialog open={!!pending} onOpenChange={(open) => !open && actions.answerPending(false)}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>{copy.discard.title}</AlertDialogTitle>
            <AlertDialogDescription>
              {copy.discard.body(openPath ? baseName(openPath) : '')}
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel onClick={() => actions.answerPending(false)}>
              {copy.discard.keep}
            </AlertDialogCancel>
            <AlertDialogAction
              variant="destructive"
              onClick={() => {
                if (pending?.kind === 'open') askFile(pending.path)
                actions.answerPending(true)
              }}
            >
              {copy.discard.discard}
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </div>
  )
}

const ISSUE_ICON: Record<WorkspaceIssue, LucideIcon> = {
  asleep: Moon,
  starting: Loader2,
  stopping: Moon,
  gone: ServerOff,
  unreachable: ServerOff,
  outdated: History,
}

/**
 * The workspace can't be read: say why and what to do. Wake starts a sleeping sandbox; while one starts or stops, the
 * session is read every `WAKE_POLL_MS` until it runs (the files are read again) or sleeps (Wake is offered). An
 * unreachable sandbox is read again only when the person asks (Try again), and one too old for the panel never is.
 */
function WorkspaceState({
  sessionId,
  issue,
  checking,
  onRunning,
  onTryAgain,
}: {
  sessionId: string
  issue: WorkspaceIssue
  /** The workspace is being read again. */
  checking: boolean
  /** The sandbox runs (or has settled asleep): read the workspace again. */
  onRunning(): void
  /** The person's Try again on an unreachable sandbox: the same read, as theirs. */
  onTryAgain(): void
}) {
  const wake = useWakeSession(sessionId)
  /** When the person's Wake was answered `starting`: the session is watched from then. */
  const [wokeAt, setWokeAt] = useState<number | null>(null)
  const [problem, setProblem] = useState<string | null>(null)
  const session = useSessionPoll(sessionId, false)
  // The session as read after the Wake (an older read says nothing about it).
  const fresh = wokeAt !== null && session.dataUpdatedAt > wokeAt ? session.data : undefined
  // A start that says why it failed (whatever state it left), or went back to sleep, failed; a start that runs is the
  // workspace's to show.
  const startFailed = !!fresh && (!!fresh.last_start_error || fresh.runtime_state === 'parked')
  const waking = wokeAt !== null && !startFailed
  // A failed start can leave the row `starting`: offer Wake again instead of waiting on it.
  const shownIssue = startFailed && issue === 'starting' ? 'asleep' : issue
  const polling = waking || shownIssue === 'starting' || shownIssue === 'stopping'
  useSessionPoll(sessionId, polling)
  const state = session.data?.runtime_state
  // A read of the session made since this view was shown: running (after a Wake, a start elsewhere, or a message to the
  // agent) reads the files again; a stop that has finished reads them too, so the tab offers Wake. A read from before
  // says nothing new: the files were refused since. Unreachable and too-old sandboxes aren't waited on: their session
  // reads `running` while the files keep failing, so each read would ask again.
  const waitsForState = issue === 'asleep' || issue === 'starting' || issue === 'stopping'
  const settled =
    waitsForState &&
    session.isFetchedAfterMount &&
    (state === 'running' || (issue === 'stopping' && state === 'parked'))
  const latest = useRef(onRunning)
  useEffect(() => {
    latest.current = onRunning
  })
  useEffect(() => {
    if (settled) latest.current()
  }, [settled, session.dataUpdatedAt])

  const onWake = () => {
    setProblem(null)
    setWokeAt(null)
    wake.mutate(undefined, {
      onSuccess: (woken) => {
        if (woken.runtime_state === 'running') {
          announce(copy.workspace.awake)
          onRunning()
        } else setWokeAt(Date.now())
      },
      onError: (error) => {
        const p = wakeProblem(error)
        if (p === 'starting') {
          setWokeAt(Date.now())
          return
        }
        setProblem(copy.wakeProblem[p])
        announce(copy.wakeProblem[p])
      },
    })
  }

  const starting = shownIssue === 'starting' || (waking && shownIssue === 'asleep')
  const Icon = starting ? Loader2 : ISSUE_ICON[shownIssue]
  const title = starting
    ? copy.workspace.starting
    : shownIssue === 'asleep'
      ? copy.workspace.asleep
      : shownIssue === 'stopping'
        ? copy.workspace.stopping
        : shownIssue === 'gone'
          ? copy.workspace.gone
          : shownIssue === 'outdated'
            ? copy.workspace.outdated
            : copy.workspace.unreachable
  const body = starting
    ? copy.workspace.startingBody
    : shownIssue === 'asleep'
      ? copy.workspace.asleepBody
      : shownIssue === 'stopping'
        ? copy.workspace.stoppingBody
        : shownIssue === 'unreachable'
          ? copy.workspace.unreachableBody
          : shownIssue === 'outdated'
            ? copy.workspace.outdatedBody
            : undefined
  const startFailure =
    session.data?.last_start_error === 'session_limit' ? sessionLimitWords : copy.wakeProblem.failed
  const shown = problem ?? (startFailed ? startFailure : null)
  return (
    <div
      className="flex min-h-0 flex-1 flex-col"
      data-testid="files-workspace-state"
      data-issue={starting ? 'starting' : shownIssue}
    >
      <Centered icon={Icon} spin={starting} title={title} body={body}>
        {starting ? null : shownIssue === 'asleep' ? (
          <Button size="sm" disabled={wake.isPending} onClick={onWake}>
            {wake.isPending ? copy.workspace.waking : copy.workspace.wake}
          </Button>
        ) : shownIssue === 'unreachable' ? (
          <Button size="sm" variant="outline" disabled={checking} onClick={onTryAgain}>
            {checking ? copy.workspace.checking : copy.workspace.tryAgain}
          </Button>
        ) : null}
        {shown ? (
          <p className="text-xs text-destructive" data-testid="files-wake-problem">
            {shown}
          </p>
        ) : null}
      </Centered>
    </div>
  )
}
