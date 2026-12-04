/**
 * The launcher's mode: what the new session runs in from its first turn (`POST /api/sessions` `mode`; the session-modes
 * section of oss/docs/HARNESS_SESSIONS.md). With the person's harness agent for the picked harness already there (the
 * agents directory or a listed session names it: `ownHarnessAgent`), it is Chat's `NewSessionModePicker`, which reads
 * the modes that agent offers (`GET /api/harness-agents/{id}/modes`). Before a first session there is no agent to ask,
 * so the four Nasiko modes are offered as a choice, Ask by default, with Auto held back: the agent a first session
 * creates has no cap set, so the most it allows is Auto-edit until an administrator raises it (sessions/modes.rs
 * `DEFAULT_PICK_CEILING`), and the server refuses Auto there every time. The server still checks the pick when the
 * session opens. Nothing is sent until the person picks (`picked` stays null).
 */
import { useId } from 'react'
import { AnnounceContext } from '@nasiko/ui/composites/announce'
import { Skeleton } from '@nasiko/ui/primitives/skeleton'
import { useAgentsDirectory } from '@nasiko/features/agents/api'
import { announce } from '@nasiko/features/chat/announce'
import { codingSessionRows, useCodingSessions } from '@nasiko/features/chat/coding/api'
import { NewSessionModePicker } from '@nasiko/features/session-modes/NewSessionModePicker'
import { MODE_COPY } from '@nasiko/features/session-modes/copy'
import { SESSION_MODES, type SessionMode } from '@nasiko/features/session-modes/types'
import { copy } from '../copy'
import { ownHarnessAgent } from '../logic'
import { Choice, ChoiceGroup, GROUP_LABEL as LABEL } from './Choice'

/** What a session that never picked runs in (sessions/modes.rs `DEFAULT_MODE`). */
const DEFAULT_MODE: SessionMode = 'ask'
/** Above what a new agent allows (sessions/modes.rs `DEFAULT_PICK_CEILING`, Auto-edit): never offered before one exists. */
const HELD_BACK: SessionMode = 'auto'

export function ModePick({
  harnessId,
  picked,
  onPick,
  disabled,
  problem,
}: {
  harnessId: string
  /** The person's pick for this harness; null until they pick. */
  picked: string | null
  onPick(mode: string): void
  /** A start is under way. */
  disabled: boolean
  /** The server refused the pick (`openSessionFailure`'s words, field `mode`). */
  problem: string | null
}) {
  const id = useId()
  const directory = useAgentsDirectory()
  const sessions = useCodingSessions()
  const agentId = ownHarnessAgent(harnessId, directory.data, codingSessionRows(sessions.data))
  const problemLine = problem ? (
    <p id={`${id}-problem`} className="text-xs text-destructive" data-testid="mode-problem">
      {problem}
    </p>
  ) : null

  if (agentId)
    return (
      <div className="flex flex-col gap-2" data-testid="launcher-mode">
        <span className={LABEL}>{copy.start.mode}</span>
        {/* The picker confirms a pick through the page's one live region, as it does in Chat. */}
        <AnnounceContext.Provider value={announce}>
          <NewSessionModePicker agentId={agentId} picked={picked} onPick={onPick} />
        </AnnounceContext.Provider>
        {problemLine}
      </div>
    )

  // The directory may still name an agent: wait for it rather than offer a choice that then changes.
  if (directory.isPending)
    return (
      <div className="flex flex-col gap-2" aria-busy>
        <span className={LABEL}>{copy.start.mode}</span>
        <span className="sr-only">{copy.start.modesLoading}</span>
        <Skeleton className="h-8 w-72 max-w-full rounded-md motion-reduce:animate-none" />
      </div>
    )

  const shown = (SESSION_MODES as readonly string[]).includes(picked ?? '')
    ? (picked as SessionMode)
    : DEFAULT_MODE
  const described = [problem ? `${id}-problem` : null, `${id}-summary`, `${id}-hint`]
    .filter(Boolean)
    .join(' ')
  return (
    <div className="flex flex-col gap-2" data-testid="launcher-mode">
      <span id={`${id}-label`} className={LABEL}>
        {copy.start.mode}
      </span>
      <ChoiceGroup
        aria-labelledby={`${id}-label`}
        aria-describedby={described}
        value={shown}
        // A pick of the mode already shown (Ask) changes nothing: the session opens in it either way.
        onValueChange={(v) => onPick(String(v))}
        disabled={disabled}
      >
        {SESSION_MODES.map((mode) => (
          <Choice key={mode} value={mode} disabled={mode === HELD_BACK}>
            {MODE_COPY[mode].name}
          </Choice>
        ))}
      </ChoiceGroup>
      <div className="flex flex-col gap-1">
        {problemLine}
        <p id={`${id}-summary`} className="text-xs text-muted-foreground">
          {MODE_COPY[shown].summary}
        </p>
        <p id={`${id}-hint`} className="text-xs text-muted-foreground">
          {copy.start.modeHint}
        </p>
      </div>
    </div>
  )
}
