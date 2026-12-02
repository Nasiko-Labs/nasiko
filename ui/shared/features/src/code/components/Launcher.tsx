/**
 * Code's launcher (`/code`): pick a harness, optionally a repository, write the first message, Start session. Starting
 * is Chat's one flow (`chat/coding/start.ts`: open the session, then send the message into it as a coding turn, never a
 * second session for one try); once it has started, the page moves to the session's workspace. The harness picked is
 * the URL's (`?harness=`) and remembered per viewer; the message is kept as a draft (`CODE_DRAFT_KEY`) until it is sent.
 */
import { useNavigate, useRouter } from '@tanstack/react-router'
import { CodeXml, RotateCw } from 'lucide-react'
import { useEffect, useId, useRef, useState, type ReactNode } from 'react'
import { Button } from '@nasiko/ui/primitives/button'
import { Input } from '@nasiko/ui/primitives/input'
import { Label } from '@nasiko/ui/primitives/label'
import { RadioGroup, RadioGroupItem } from '@nasiko/ui/primitives/radio-group'
import { Skeleton } from '@nasiko/ui/primitives/skeleton'
import { Textarea } from '@nasiko/ui/primitives/textarea'
import { cn } from '@nasiko/ui/lib/utils'
import { announce } from '@nasiko/features/chat/announce'
import type { Harness } from '@nasiko/features/chat/coding/api'
import {
  repoWords,
  useStartCodingSession,
  type OpenSessionFailure,
} from '@nasiko/features/chat/coding/start'
import { CODE_DRAFT_KEY, readDraft, writeDraft } from '@nasiko/features/chat/drafts'
import { copy } from '../copy'
import { pickHarness } from '../logic'
import { readRememberedHarness, rememberHarness } from '../remember'
import type { CodeSearch } from '../search'

/** One harness's choice: a pill whose whole face is the radio's label; the checked one is filled. */
const PILL =
  'h-9 cursor-pointer gap-2 rounded-full border border-border bg-background px-3.5 text-sm font-medium text-foreground transition-colors hover:bg-muted has-[[data-checked]]:border-primary has-[[data-checked]]:bg-primary has-[[data-checked]]:text-primary-foreground has-focus-visible:ring-2 has-focus-visible:ring-ring has-focus-visible:ring-offset-2 has-focus-visible:ring-offset-card has-disabled:cursor-not-allowed has-disabled:opacity-60 motion-reduce:transition-none pointer-coarse:min-h-11'

/** Failures that can't pass as things are: Start holds, and says why. */
const holds = (f: OpenSessionFailure | null) =>
  !!f && (f.key === 'sessionsDisabled' || f.key === 'notReady' || f.key === 'unknownHarness')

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
  const { start, starting } = useStartCodingSession(userId)
  const repoInput = useRef<HTMLInputElement>(null)
  const messageInput = useRef<HTMLTextAreaElement>(null)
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
    if (!text) {
      setMessageProblem(copy.start.needMessage)
      announce(copy.start.needMessage)
      messageInput.current?.focus()
      return
    }
    setFailure(null)
    setMessageProblem(null)
    // The URL this start came from: only move to the session if the person is still here.
    const sentFrom = router.state.location.href
    const outcome = await start({
      harness: { id: harness.id, name: harness.name },
      text,
      repo,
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
        messageInput.current?.focus()
        return
      case 'repo':
        setRepoChecked(true)
        repoInput.current?.focus()
        return
      case 'failed':
        // A 401 takes the app's sign-in path.
        if (outcome.failure.status === 401) return
        setFailure(outcome.failure)
        announce(outcome.failure.text)
        if (outcome.failure.field === 'repo') repoInput.current?.focus()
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
  const formFailure = failure && failure.field !== 'repo' ? failure : null
  const name = harness?.name ?? ''

  let choice: ReactNode
  if (harnesses.isPending)
    choice = (
      <div className="flex flex-wrap gap-2" aria-busy>
        <span className="sr-only">{copy.start.harnessesLoading}</span>
        {[0, 1, 2].map((i) => (
          <Skeleton key={i} className="h-9 w-28 rounded-full motion-reduce:animate-none" />
        ))}
      </div>
    )
  else if (harnesses.isError && !catalog.length)
    choice = (
      <p className="flex flex-wrap items-center gap-2 text-sm text-destructive">
        {copy.start.harnessesFailed}
        <Button
          size="xs"
          variant="outline"
          className="pointer-coarse:min-h-11"
          onClick={harnesses.refetch}
        >
          <RotateCw aria-hidden /> {copy.retry}
        </Button>
      </p>
    )
  else if (!catalog.length)
    choice = (
      <div className="space-y-1 text-sm" data-testid="sessions-unavailable">
        <p className="font-medium">{copy.start.unavailable}</p>
        <p className="text-muted-foreground">{copy.start.unavailableHint}</p>
      </div>
    )
  else
    choice = (
      <RadioGroup
        aria-label={copy.start.harness}
        value={harness?.id ?? ''}
        onValueChange={(v) => pick(String(v))}
        disabled={starting}
        className="flex flex-wrap gap-2"
      >
        {catalog.map((h) => (
          <Label key={h.id} className={PILL}>
            <RadioGroupItem value={h.id} className="sr-only" />
            <CodeXml aria-hidden className="size-4" />
            {h.name}
          </Label>
        ))}
      </RadioGroup>
    )

  return (
    <section
      aria-label={copy.start.region}
      className="flex flex-col gap-4 rounded-xl border border-border bg-card p-4 shadow-xs sm:p-5"
      data-tour="code-launcher"
    >
      {choice}
      {harness ? (
        <form
          className="flex flex-col gap-4"
          // The repository is checked as the server checks it (`repoWords`), never by the browser's own URL rule, which
          // would refuse `git@host:org/repo` without offering its ssh form.
          noValidate
          onSubmit={(e) => {
            e.preventDefault()
            void submit()
          }}
        >
          <div className="flex flex-col gap-1.5">
            <Label htmlFor={`${id}-repo`}>
              {copy.start.repo}{' '}
              <span className="font-normal text-muted-foreground">{copy.start.optional}</span>
            </Label>
            <Input
              id={`${id}-repo`}
              ref={repoInput}
              type="url"
              inputMode="url"
              autoComplete="off"
              spellCheck={false}
              value={repo}
              placeholder={copy.start.repoPlaceholder}
              disabled={starting}
              aria-invalid={repoProblem ? true : undefined}
              aria-describedby={
                repoProblem ? `${id}-repo-problem ${id}-repo-hint` : `${id}-repo-hint`
              }
              className="h-9 font-mono text-xs pointer-coarse:h-11"
              onChange={(e) => {
                setRepo(e.target.value)
                if (failure?.field === 'repo') setFailure(null)
              }}
            />
            {repoProblem ? (
              <p
                id={`${id}-repo-problem`}
                className="text-xs text-destructive"
                data-testid="repo-problem"
              >
                {repoProblem}
                {repoCheck?.fix ? (
                  <>
                    {' '}
                    <Button
                      type="button"
                      variant="link"
                      size="xs"
                      className="h-auto p-0 align-baseline text-xs break-all whitespace-normal pointer-coarse:min-h-11"
                      onClick={() => {
                        setRepo(repoCheck.fix ?? '')
                        repoInput.current?.focus()
                      }}
                    >
                      {repoCheck.fixLabel}
                    </Button>
                  </>
                ) : null}
              </p>
            ) : null}
            <p id={`${id}-repo-hint`} className="text-xs text-muted-foreground">
              {copy.start.repoHint}
            </p>
          </div>
          <div className="flex flex-col gap-1.5">
            <Label htmlFor={`${id}-message`}>{copy.start.message}</Label>
            <Textarea
              id={`${id}-message`}
              ref={messageInput}
              rows={3}
              value={message}
              placeholder={copy.start.messagePlaceholder(name)}
              disabled={starting}
              aria-invalid={messageProblem ? true : undefined}
              aria-describedby={messageProblem ? `${id}-message-problem` : undefined}
              className="min-h-20 resize-y"
              onChange={(e) => {
                setMessage(e.target.value)
                if (messageProblem) setMessageProblem(null)
              }}
              onKeyDown={(e) => {
                // ⌘/Ctrl+Enter starts the session; Enter alone is a new line.
                if (e.key === 'Enter' && (e.metaKey || e.ctrlKey) && !e.nativeEvent.isComposing) {
                  e.preventDefault()
                  void submit()
                }
              }}
            />
            {messageProblem ? (
              <p
                id={`${id}-message-problem`}
                className="text-xs text-destructive"
                data-testid="message-problem"
              >
                {messageProblem}
              </p>
            ) : null}
          </div>
          <div className="flex flex-wrap items-center justify-end gap-3">
            {formFailure ? (
              <p
                className="mr-auto flex flex-wrap items-center gap-2 text-sm text-destructive"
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
            <Button
              type="submit"
              // Focusable while it holds, so a press can say why (aria-disabled, never disabled).
              aria-disabled={starting || holds(failure) ? true : undefined}
              className={cn(
                'pointer-coarse:min-h-11',
                (starting || holds(failure)) && 'cursor-not-allowed opacity-60',
              )}
            >
              {starting ? copy.start.starting(name) : copy.start.submit}
            </Button>
          </div>
        </form>
      ) : null}
    </section>
  )
}
