/**
 * Code's launcher (`/code`): Chat's query box (`Composer`), where the person describes the task, with three chips under
 * it: the coding agent (a harness: Claude Code, Codex, OpenCode), the session's mode (`ModePick`) and, optionally, the
 * repository to work on. Send starts the session. Starting is Chat's one flow (`chat/coding/start.ts`: open the
 * session, then send the message into it as a coding turn, never a second session for one try); once it has started,
 * the page moves to the session's workspace. The harness picked is the URL's (`?harness=`) and remembered per viewer;
 * the message is kept as a draft (`CODE_DRAFT_KEY`) until it is sent; a mode is sent only once picked.
 */
import { useNavigate, useRouter } from '@tanstack/react-router'
import { ChevronDown, CodeXml, FolderGit2, RotateCw } from 'lucide-react'
import { useEffect, useId, useRef, useState, type ReactNode } from 'react'
import { Button } from '@nasiko/ui/primitives/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuGroup,
  DropdownMenuLabel,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuTrigger,
} from '@nasiko/ui/primitives/dropdown-menu'
import { Input } from '@nasiko/ui/primitives/input'
import { Popover, PopoverContent, PopoverTrigger } from '@nasiko/ui/primitives/popover'
import { Skeleton } from '@nasiko/ui/primitives/skeleton'
import { announce } from '@nasiko/features/chat/announce'
import type { Harness } from '@nasiko/features/chat/coding/api'
import {
  repoWords,
  useStartCodingSession,
  type OpenSessionFailure,
} from '@nasiko/features/chat/coding/start'
import {
  Composer,
  type ComposerHandle,
  type ComposerMode,
} from '@nasiko/features/chat/components/Composer'
import { CODE_DRAFT_KEY, readDraft, writeDraft } from '@nasiko/features/chat/drafts'
import { copy } from '../copy'
import { pickHarness, shortRepo } from '../logic'
import { readRememberedHarness, rememberHarness } from '../remember'
import type { CodeSearch } from '../search'
import { FormField } from './FormField'
import { ModePick } from './ModePick'

/** Failures that can't pass as things are: Send holds, and says why. */
const holds = (f: OpenSessionFailure | null) =>
  !!f && (f.key === 'sessionsDisabled' || f.key === 'notReady' || f.key === 'unknownHarness')

/** A chip in the query box, as Chat's target and mode chips are. */
const CHIP =
  'h-8 max-w-full min-w-0 gap-1.5 rounded-full px-2.5 font-normal pointer-coarse:min-h-11'

const noop = () => {}

export function Launcher({
  userId,
  search,
  harnesses,
}: {
  userId: string
  search: CodeSearch
  /** The harness catalog (`useHarnesses`). */
  harnesses: { data?: Harness[]; isPending: boolean; isError: boolean; refetch(): void }
}) {
  const router = useRouter()
  const navigate = useNavigate()
  const id = useId()
  const carry = { mock: search.mock, debug: search.debug }
  const catalog = harnesses.data ?? []
  const [remembered, setRemembered] = useState(() => readRememberedHarness(userId))
  const harness = pickHarness(catalog, search.harness, remembered)
  const [message, setMessageState] = useState(() => readDraft(userId, CODE_DRAFT_KEY))
  const setMessage = (v: string) => {
    setMessageState(v)
    writeDraft(userId, CODE_DRAFT_KEY, v)
  }
  const [repo, setRepo] = useState('')
  const [repoOpen, setRepoOpen] = useState(false)
  // The check's verdict shows once a start was tried, then follows each edit.
  const [repoChecked, setRepoChecked] = useState(false)
  // The last open's refusal, for the harness it was about: picking another forgets it.
  const [failed, setFailed] = useState<{ harnessId: string; failure: OpenSessionFailure } | null>(
    null,
  )
  const failure = failed && failed.harnessId === harness?.id ? failed.failure : null
  const setFailure = (f: OpenSessionFailure | null) =>
    setFailed(f && harness ? { harnessId: harness.id, failure: f } : null)
  const [messageProblem, setMessageProblem] = useState<string | null>(null)
  // The mode picked for a harness: picking another harness forgets it, as its refusal is forgotten.
  const [modePick, setModePick] = useState<{ harnessId: string; mode: string } | null>(null)
  const mode = modePick && modePick.harnessId === harness?.id ? modePick.mode : null
  const { start, starting } = useStartCodingSession(userId)
  const composer = useRef<ComposerHandle>(null)
  const mounted = useRef(true)
  useEffect(() => {
    mounted.current = true
    return () => {
      mounted.current = false
    }
  }, [])

  const pick = (harnessId: string) => {
    rememberHarness(userId, harnessId)
    setRemembered(harnessId)
    void navigate({
      to: '/code',
      search: (s) => ({ ...s, harness: harnessId }),
      replace: true,
      resetScroll: false,
    })
  }

  const submit = async () => {
    if (!harness || starting) return
    if (holds(failure)) {
      announce(failure?.text ?? '')
      return
    }
    const text = message.trim()
    if (!text) return
    setFailure(null)
    setMessageProblem(null)
    // The URL this start came from: only move to the session if the person is still here.
    const sentFrom = router.state.location.href
    const outcome = await start({
      harness: { id: harness.id, name: harness.name },
      text,
      repo,
      ...(mode ? { mode } : {}),
      preload: (sessionId) =>
        router.preloadRoute({ to: '/code/$sessionId', params: { sessionId }, search: carry }),
    })
    switch (outcome.kind) {
      case 'busy':
      case 'empty':
        return
      case 'tooLong':
        setMessageProblem(outcome.text)
        announce(outcome.text)
        composer.current?.focus()
        return
      case 'repo':
        setRepoChecked(true)
        setRepoOpen(true)
        return
      case 'failed':
        // A 401 takes the app's sign-in path.
        if (outcome.failure.status === 401) return
        setFailure(outcome.failure)
        announce(outcome.failure.text)
        if (outcome.failure.field === 'repo') setRepoOpen(true)
        return
      case 'started': {
        rememberHarness(userId, harness.id)
        // The message went to the session: the launcher starts empty next time.
        writeDraft(userId, CODE_DRAFT_KEY, '')
        if (mounted.current) setMessageState('')
        await outcome.ready
        if (mounted.current && router.state.location.href === sentFrom)
          void navigate({
            to: '/code/$sessionId',
            params: { sessionId: outcome.sessionId },
            search: carry,
          })
      }
    }
  }

  // The repository's words: the check's, else the server's `invalid_repo`.
  const repoCheck = repoChecked ? repoWords(repo) : null
  const repoProblem = repoCheck?.text ?? (failure?.field === 'repo' ? failure.text : null)
  const modeProblem = failure?.field === 'mode' ? failure.text : null
  const formFailure = failure && failure.field === null ? failure : null
  const name = harness?.name ?? ''

  if (harnesses.isPending)
    return (
      <div aria-busy data-tour="code-launcher">
        <span className="sr-only">{copy.start.harnessesLoading}</span>
        <Skeleton className="h-24 rounded-xl motion-reduce:animate-none" />
      </div>
    )
  if (harnesses.isError && !catalog.length)
    return (
      <p className="flex flex-wrap items-center gap-2 text-sm text-destructive">
        {copy.start.harnessesFailed}
        <Button
          size="sm"
          variant="outline"
          className="pointer-coarse:min-h-11"
          onClick={harnesses.refetch}
        >
          <RotateCw aria-hidden /> {copy.retry}
        </Button>
      </p>
    )
  if (!harness)
    return (
      <div
        className="flex flex-col gap-1 rounded-xl border border-dashed p-4 text-center text-sm"
        data-testid="sessions-unavailable"
      >
        <p className="font-medium">{copy.start.unavailable}</p>
        <p className="text-muted-foreground">{copy.start.unavailableHint}</p>
      </div>
    )

  const composerMode: ComposerMode = starting
    ? { kind: 'locked', reason: copy.start.starting(name) }
    : holds(failure)
      ? { kind: 'locked', reason: failure?.text, blocked: () => announce(failure?.text ?? '') }
      : { kind: 'ready' }

  const problems: { key: string; testId: string; body: ReactNode }[] = []
  if (messageProblem)
    problems.push({ key: 'message', testId: 'message-problem', body: messageProblem })
  if (modeProblem) problems.push({ key: 'mode', testId: 'mode-problem', body: modeProblem })
  if (repoProblem)
    problems.push({
      key: 'repo',
      testId: 'repo-problem',
      body: (
        <>
          {repoProblem}
          {repoCheck?.fix ? (
            <>
              {' '}
              <Button
                type="button"
                variant="link"
                className="h-auto p-0 align-baseline text-xs break-all whitespace-normal pointer-coarse:min-h-11"
                onClick={() => {
                  setRepo(repoCheck.fix ?? '')
                  setRepoOpen(true)
                }}
              >
                {repoCheck.fixLabel}
              </Button>
            </>
          ) : null}
        </>
      ),
    })

  return (
    <section
      aria-label={copy.start.region}
      data-tour="code-launcher"
      className="flex flex-col gap-1.5"
    >
      <Composer
        ref={composer}
        inline
        label={copy.start.message(name)}
        placeholder={copy.start.messagePlaceholder(name)}
        value={message}
        onChange={(v) => {
          setMessage(v)
          if (messageProblem) setMessageProblem(null)
        }}
        onSend={() => void submit()}
        onStop={noop}
        onGoToRequest={noop}
        onNewChat={noop}
        mode={composerMode}
        targetSlot={
          <div className="flex min-w-0 flex-wrap items-center gap-1.5 md:shrink-0">
            <HarnessChip catalog={catalog} current={harness} disabled={starting} onPick={pick} />
            <ModePick
              harnessId={harness.id}
              picked={mode}
              onPick={(m) => {
                setModePick({ harnessId: harness.id, mode: m })
                if (failure?.field === 'mode') setFailure(null)
              }}
            />
            <RepoChip
              id={`${id}-repo`}
              value={repo}
              open={repoOpen}
              onOpenChange={setRepoOpen}
              invalid={!!repoProblem}
              describedBy={repoProblem ? `${id}-problem-repo` : undefined}
              disabled={starting}
              onChange={(v) => {
                setRepo(v)
                if (failure?.field === 'repo') setFailure(null)
              }}
            />
          </div>
        }
      />
      {problems.map((p) => (
        <p
          key={p.key}
          id={`${id}-problem-${p.key}`}
          className="px-1 text-xs text-destructive"
          data-testid={p.testId}
        >
          {p.body}
        </p>
      ))}
      {formFailure ? (
        <p
          className="flex flex-wrap items-center gap-2 px-1 text-xs text-destructive"
          data-testid="open-session-error"
        >
          <span>{formFailure.text}</span>
          {formFailure.retryable ? (
            <Button
              type="button"
              size="xs"
              variant="outline"
              className="pointer-coarse:min-h-11"
              onClick={() => void submit()}
            >
              <RotateCw aria-hidden /> {copy.retry}
            </Button>
          ) : null}
        </p>
      ) : null}
    </section>
  )
}

/** The coding agent chip: the catalog's harnesses as radio rows, as Chat's target chip lists agents. */
function HarnessChip({
  catalog,
  current,
  disabled,
  onPick,
}: {
  catalog: readonly Harness[]
  current: Harness
  disabled: boolean
  onPick(id: string): void
}) {
  return (
    <DropdownMenu>
      <DropdownMenuTrigger
        render={
          <Button
            type="button"
            size="sm"
            variant="outline"
            disabled={disabled}
            aria-label={copy.start.harnessChip(current.name)}
            data-testid="harness-chip"
            className={CHIP}
          />
        }
      >
        <CodeXml aria-hidden className="size-3.5 shrink-0 text-primary-text" />
        <span className="truncate">{current.name}</span>
        <ChevronDown aria-hidden className="size-3.5 shrink-0 text-muted-foreground" />
      </DropdownMenuTrigger>
      <DropdownMenuContent align="start" className="w-56">
        <DropdownMenuGroup>
          <DropdownMenuLabel>{copy.start.harness}</DropdownMenuLabel>
          <DropdownMenuRadioGroup value={current.id}>
            {catalog.map((h) => (
              <DropdownMenuRadioItem
                key={h.id}
                value={h.id}
                closeOnClick
                onClick={() => onPick(h.id)}
                className="pointer-coarse:min-h-11"
              >
                {h.name}
              </DropdownMenuRadioItem>
            ))}
          </DropdownMenuRadioGroup>
        </DropdownMenuGroup>
      </DropdownMenuContent>
    </DropdownMenu>
  )
}

/** The repository chip: "Add a repository", or the repository's `org/repo`; its popover holds the field. */
function RepoChip({
  id,
  value,
  open,
  onOpenChange,
  invalid,
  describedBy,
  disabled,
  onChange,
}: {
  id: string
  value: string
  open: boolean
  onOpenChange(open: boolean): void
  invalid: boolean
  /** The problem line under the query box, when there is one. */
  describedBy?: string
  disabled: boolean
  onChange(v: string): void
}) {
  const label = value.trim() ? (shortRepo(value.trim()) ?? value.trim()) : null
  return (
    <Popover open={open} onOpenChange={onOpenChange}>
      <PopoverTrigger
        render={
          <Button
            type="button"
            size="sm"
            variant="outline"
            disabled={disabled}
            aria-label={label ? copy.start.repoChip(label) : copy.start.repoAdd}
            data-testid="repo-chip"
            className={`${CHIP} ${invalid ? 'border-destructive' : ''}`}
          />
        }
      >
        <FolderGit2 aria-hidden className="size-3.5 shrink-0 text-muted-foreground" />
        <span className={label ? 'truncate font-mono text-xs' : 'truncate'}>
          {label ?? copy.start.repoAdd}
        </span>
      </PopoverTrigger>
      <PopoverContent align="start" className="w-96 max-w-[calc(100vw-2rem)]">
        <form
          // The repository is checked as the server checks it (`repoWords`), never by the browser's own URL rule, which
          // would refuse `git@host:org/repo` without offering its ssh form.
          noValidate
          className="flex flex-col gap-3"
          onSubmit={(e) => {
            e.preventDefault()
            // The popover is portalled, but React still bubbles its submit to the query box's form, which would start
            // the session.
            e.stopPropagation()
            onOpenChange(false)
          }}
        >
          <FormField id={id} label={copy.start.repoLabel} help={copy.start.repoHint}>
            {(aria) => (
              <Input
                id={id}
                {...aria}
                aria-invalid={invalid || undefined}
                aria-describedby={[describedBy, aria['aria-describedby']].filter(Boolean).join(' ')}
                type="url"
                inputMode="url"
                autoComplete="off"
                spellCheck={false}
                value={value}
                placeholder={copy.start.repoPlaceholder}
                className="font-mono pointer-coarse:min-h-11"
                onChange={(e) => onChange(e.target.value)}
              />
            )}
          </FormField>
          <div className="flex justify-end gap-2">
            {value ? (
              <Button
                type="button"
                size="sm"
                variant="ghost"
                className="pointer-coarse:min-h-11"
                onClick={() => onChange('')}
              >
                {copy.start.repoClear}
              </Button>
            ) : null}
            <Button type="submit" size="sm" className="pointer-coarse:min-h-11">
              {copy.start.repoDone}
            </Button>
          </div>
        </form>
      </PopoverContent>
    </Popover>
  )
}
