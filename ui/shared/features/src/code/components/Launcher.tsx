/**
 * Code's launcher (`/code`): pick a harness and, optionally, the session's mode and a repository, write the first
 * message, Start session. Starting is Chat's one flow (`chat/coding/start.ts`: open the session, then send the message
 * into it as a coding turn, never a second session for one try); once it has started, the page moves to the session's
 * workspace. The harness picked is the URL's (`?harness=`) and remembered per viewer; the message is kept as a draft
 * (`CODE_DRAFT_KEY`) until it is sent; a mode is sent only once picked (`ModePick`). Drawn with the Nasiko UI Design
 * System (`@nasiko/ui/nasiko`).
 */
import { useNavigate, useRouter } from '@tanstack/react-router'
import { CodeXml, RotateCw } from 'lucide-react'
import { useEffect, useId, useRef, useState, type ReactNode } from 'react'
import { NdsButton } from '@nasiko/ui/nasiko/button'
import { NdsCard } from '@nasiko/ui/nasiko/card'
import { NdsChoice, NdsChoiceGroup } from '@nasiko/ui/nasiko/choice'
import { NdsInput, NdsTextarea } from '@nasiko/ui/nasiko/field'
import { Skeleton } from '@nasiko/ui/primitives/skeleton'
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
import { ModePick } from './ModePick'

/** A group's visible name, as a field's label reads (the design system's: Inter 16 bold). */
const GROUP_LABEL = 'font-nds-body text-nds-body-secondary font-bold text-nds-primary'
/** A line of the launcher's own: Inter 12 (the design system's help and error size). */
const LINE = 'font-nds-body text-nds-body-tertiary'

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
  // The mode picked for a harness: picking another harness forgets it, as its refusal is forgotten.
  const [modePick, setModePick] = useState<{ harnessId: string; mode: string } | null>(null)
  const mode = modePick && modePick.harnessId === harness?.id ? modePick.mode : null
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
  const modeProblem = failure?.field === 'mode' ? failure.text : null
  const formFailure = failure && failure.field === null ? failure : null
  const name = harness?.name ?? ''

  let choice: ReactNode
  if (harnesses.isPending)
    choice = (
      <div className="flex flex-wrap gap-2" aria-busy>
        <span className="sr-only">{copy.start.harnessesLoading}</span>
        {[0, 1, 2].map((i) => (
          <Skeleton key={i} className="h-9 w-28 rounded-nds-8 motion-reduce:animate-none" />
        ))}
      </div>
    )
  else if (harnesses.isError && !catalog.length)
    choice = (
      <p className={`${LINE} flex flex-wrap items-center gap-2 text-nds-error`}>
        {copy.start.harnessesFailed}
        <NdsButton
          size="sm"
          variant="tertiary"
          className="pointer-coarse:min-h-11"
          onClick={harnesses.refetch}
        >
          <RotateCw aria-hidden /> {copy.retry}
        </NdsButton>
      </p>
    )
  else if (!catalog.length)
    choice = (
      <div className="flex flex-col gap-1 font-nds-body" data-testid="sessions-unavailable">
        <p className="text-nds-body-secondary font-bold text-nds-primary">
          {copy.start.unavailable}
        </p>
        <p className="text-nds-body-secondary text-nds-secondary">{copy.start.unavailableHint}</p>
      </div>
    )
  else
    choice = (
      <div className="flex flex-col gap-3">
        <span id={`${id}-harness`} className={GROUP_LABEL}>
          {copy.start.harness}
        </span>
        <NdsChoiceGroup
          aria-labelledby={`${id}-harness`}
          value={harness?.id ?? ''}
          onValueChange={(v) => pick(String(v))}
          disabled={starting}
        >
          {catalog.map((h) => (
            <NdsChoice key={h.id} value={h.id} className="pointer-coarse:min-h-11">
              <CodeXml aria-hidden />
              {h.name}
            </NdsChoice>
          ))}
        </NdsChoiceGroup>
      </div>
    )

  return (
    <NdsCard
      render={<section aria-label={copy.start.region} data-tour="code-launcher" />}
      className="gap-5 p-4 sm:p-5"
    >
      {choice}
      {harness ? (
        <form
          className="flex flex-col gap-5"
          // The repository is checked as the server checks it (`repoWords`), never by the browser's own URL rule, which
          // would refuse `git@host:org/repo` without offering its ssh form.
          noValidate
          onSubmit={(e) => {
            e.preventDefault()
            void submit()
          }}
        >
          <ModePick
            harnessId={harness.id}
            picked={mode}
            onPick={(m) => {
              setModePick({ harnessId: harness.id, mode: m })
              if (failure?.field === 'mode') setFailure(null)
            }}
            disabled={starting}
            problem={modeProblem}
          />
          <NdsInput
            id={`${id}-repo`}
            ref={repoInput}
            label={
              <>
                {copy.start.repo}{' '}
                <span className="font-normal text-nds-secondary">{copy.start.optional}</span>
              </>
            }
            type="url"
            inputMode="url"
            autoComplete="off"
            spellCheck={false}
            value={repo}
            placeholder={copy.start.repoPlaceholder}
            disabled={starting}
            help={copy.start.repoHint}
            error={
              repoProblem ? (
                <>
                  {repoProblem}
                  {repoCheck?.fix ? (
                    <>
                      {' '}
                      <NdsButton
                        type="button"
                        variant="link"
                        className="h-auto p-0 align-baseline text-nds-body-tertiary break-all whitespace-normal pointer-coarse:min-h-11"
                        onClick={() => {
                          setRepo(repoCheck.fix ?? '')
                          repoInput.current?.focus()
                        }}
                      >
                        {repoCheck.fixLabel}
                      </NdsButton>
                    </>
                  ) : null}
                </>
              ) : null
            }
            errorProps={{ 'data-testid': 'repo-problem' }}
            controlClassName="font-nds-mono pointer-coarse:min-h-11"
            onChange={(e) => {
              setRepo(e.target.value)
              if (failure?.field === 'repo') setFailure(null)
            }}
          />
          <NdsTextarea
            id={`${id}-message`}
            ref={messageInput}
            label={copy.start.message}
            required
            rows={3}
            value={message}
            placeholder={copy.start.messagePlaceholder(name)}
            disabled={starting}
            error={messageProblem}
            errorProps={{ 'data-testid': 'message-problem' }}
            controlClassName="resize-y"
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
          <div className="flex flex-wrap items-center justify-end gap-4">
            {formFailure ? (
              <p
                className={`${LINE} mr-auto flex flex-wrap items-center gap-2 text-nds-error`}
                data-testid="open-session-error"
              >
                <span>{formFailure.text}</span>
                {formFailure.retryable ? (
                  <NdsButton
                    type="button"
                    size="sm"
                    variant="tertiary"
                    className="pointer-coarse:min-h-11"
                    onClick={() => void submit()}
                  >
                    <RotateCw aria-hidden /> {copy.retry}
                  </NdsButton>
                ) : null}
              </p>
            ) : null}
            <NdsButton
              type="submit"
              // Focusable while it holds, so a press can say why (aria-disabled, never disabled).
              aria-disabled={starting || holds(failure) ? true : undefined}
              className="pointer-coarse:min-h-11"
            >
              {starting ? copy.start.starting(name) : copy.start.submit}
            </NdsButton>
          </div>
        </form>
      ) : null}
    </NdsCard>
  )
}
