/**
 * The agent map's body (`AgentMap.tsx` opens it): the session's agents, those at work first, each with its title, type,
 * model, state and time, labelled by the turn that started it when several did; Stop all while a background phase runs.
 * A row opens the agent's details: its task, its tool calls, its report, Stop while it works, and Open transcript
 * (`SubagentTranscript`). Below them, the commands an agent left running in the background, each with its state, how
 * long it has run, and the command that started it; nothing to open, stop or read. Focus follows the view: its heading
 * when one opens, the row it came from on the way back.
 */
import { ChevronLeft, FileText, Pause, Square } from 'lucide-react'
import { useEffect, useRef, useState, type ReactNode, type RefObject } from 'react'
import { Button } from '@nasiko/ui/primitives/button'
import { cn } from '@nasiko/ui/lib/utils'
import { atWork, isAgent, severalTurns, turnLabel, type AgentEntry } from '../agentMap'
import { cardFacts } from '../codingLog'
import { useAskedToStop, useStopSubagent } from '../coding/api'
import { codingTools } from '../codingEvents'
import { announce } from '../announce'
import { copy } from '../copy'
import { useNow } from '../hooks'
import { tuning } from '../tuning'
import { agentCopy, stopSubagentFailure } from '../coding/agentCopy'
import type { AgentMapProps, MapNav, MapView } from './AgentMap'
import { Markdown } from './Markdown'
import { SubagentTranscript } from './SubagentTranscript'
import { PhaseIcon, Task } from './SubagentRow'
import { ToolRow } from './ToolCallList'

const HEADING = 'text-sm font-semibold outline-none'
const SECTION_TITLE = 'text-xs font-medium text-muted-foreground'

export function AgentMapPanel({
  sessionId,
  entries,
  transcripts,
  onStopAll,
  stoppingAll,
  ended,
  headingRef,
  closeButton,
  nav: given,
  roomy = false,
}: AgentMapProps) {
  const own = useOwnNav()
  const nav = given ?? own
  const { view, cameFrom } = nav
  const setView = nav.go
  // A background command has no detail view: only an agent's row opens one.
  const selected =
    view.kind === 'list' ? undefined : entries.filter(isAgent).find((e) => e.key === view.key)
  // An agent that left the map (its session was rewritten) takes its view with it.
  if (view.kind !== 'list' && !selected) setView({ kind: 'list' })
  const open = nav.open
  if (view.kind === 'transcript' && selected?.kind === 'subagent')
    return (
      <SubagentTranscript
        sessionId={sessionId}
        subagentId={selected.id}
        title={selected.card.title}
        onBack={() => setView({ kind: 'detail', key: selected.key })}
        closeButton={closeButton}
        roomy={roomy}
      />
    )
  if (view.kind === 'detail' && selected)
    return (
      <AgentDetail
        sessionId={sessionId}
        entry={selected}
        several={severalTurns(entries)}
        transcripts={transcripts}
        onBack={() => setView({ kind: 'list' })}
        onTranscript={() => setView({ kind: 'transcript', key: selected.key })}
        closeButton={closeButton}
        roomy={roomy}
      />
    )
  return (
    <AgentList
      entries={entries}
      focusKey={cameFrom}
      onOpen={open}
      onStopAll={onStopAll}
      stoppingAll={!!stoppingAll}
      ended={ended}
      headingRef={headingRef}
      closeButton={closeButton}
    />
  )
}

/** The map's view when nobody holds it for the panel (a test, a story): its own. */
function useOwnNav(): MapNav {
  const [view, setView] = useState<MapView>({ kind: 'list' })
  const [cameFrom, setCameFrom] = useState<string | null>(null)
  return {
    view,
    cameFrom,
    open: (key) => {
      setCameFrom(key)
      setView({ kind: 'detail', key })
    },
    go: setView,
  }
}

/** Focus `el` when focus is in the map or nowhere: a view that opens never takes it from the page. */
function focusInMap(el: HTMLElement | null | undefined) {
  if (!el) return
  const active = document.activeElement
  const map = el.closest('[data-testid="agent-map"]')
  if (!active || active === document.body || (map && map.contains(active))) el.focus()
}

/**
 * Focus `ref`'s element once it mounts, and again a frame later if the popup itself took focus meanwhile (it does when
 * it opened before this view's chunk arrived).
 */
function useFocusOnMount(ref: RefObject<HTMLElement | null> | null) {
  useEffect(() => {
    if (!ref) return
    focusInMap(ref.current)
    const frame = requestAnimationFrame(() => {
      const map = ref.current?.closest('[data-testid="agent-map"]')
      if (map && document.activeElement === map) ref.current?.focus()
    })
    return () => cancelAnimationFrame(frame)
  }, [ref])
}

function AgentList({
  entries,
  focusKey,
  onOpen,
  onStopAll,
  stoppingAll,
  ended,
  headingRef: givenRef,
  closeButton,
}: {
  entries: readonly AgentEntry[]
  focusKey: string | null
  onOpen(key: string): void
  onStopAll?: () => Promise<string>
  /** Asked already: the phase has not said the agents stopped yet. */
  stoppingAll: boolean
  ended?: string | null
  /** The map's own ref for its heading, which it focuses as it opens. */
  headingRef?: RefObject<HTMLHeadingElement | null>
  closeButton?: ReactNode
}) {
  const several = severalTurns(entries)
  const agents = entries.filter(isAgent)
  const commands = entries.filter((e) => e.kind === 'task')
  const listRef = useRef<HTMLUListElement>(null)
  const ownRef = useRef<HTMLHeadingElement>(null)
  const headingRef = givenRef ?? ownRef
  // Back from an agent: its row. First open: the heading (the map's `initialFocus`), so the list reads from the top.
  useEffect(() => {
    const row = focusKey
      ? [...(listRef.current?.querySelectorAll<HTMLElement>('[data-agent-key]') ?? [])].find(
          (el) => el.dataset.agentKey === focusKey,
        )
      : undefined
    if (row) focusInMap(row)
  }, [focusKey])
  useFocusOnMount(focusKey ? null : headingRef)
  const [asking, setAsking] = useState(false)
  // Pressed while asked, and after, until the phase's own news says the agents stopped: never asked twice.
  const stopping = asking || stoppingAll
  // Stop all stops the agents; a background command is the agent's to stop, so one at work doesn't offer it.
  const stoppable = !!onStopAll && agents.some(atWork)
  const stopAll = async () => {
    if (!onStopAll || stopping) return
    setAsking(true)
    try {
      // Said even when the map has closed meanwhile.
      announce(await onStopAll())
    } finally {
      setAsking(false)
    }
  }
  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="flex items-start gap-2 border-b border-border px-3 py-2.5">
        <div className="min-w-0 flex-1">
          <h2 ref={headingRef} tabIndex={-1} id="agent-map-title" className={HEADING}>
            {agentCopy.agentMap.title}
          </h2>
          <p className="text-xs text-muted-foreground">{agentCopy.agentMap.description}</p>
        </div>
        {/* One title line tall, items centred: buttons of different heights all centre on the heading's line. */}
        <div className="flex h-5 shrink-0 items-center gap-1">
          {stoppable ? (
            <Button
              type="button"
              size="xs"
              variant="outline"
              className="shrink-0 pointer-coarse:min-h-11"
              disabled={stopping}
              onClick={() => void stopAll()}
              data-testid="agent-map-stop-all"
            >
              <Square aria-hidden />
              {stopping ? agentCopy.agentMap.stopping : agentCopy.agentMap.stopAll}
            </Button>
          ) : null}
          {closeButton}
        </div>
      </div>
      <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain">
        {agents.length ? (
          <ul
            ref={listRef}
            aria-labelledby="agent-map-title"
            className="space-y-0.5 p-1.5"
            data-testid="agent-map-list"
          >
            {agents.map((entry) => (
              <li key={entry.key}>
                <AgentRow entry={entry} several={several} onOpen={() => onOpen(entry.key)} />
              </li>
            ))}
          </ul>
        ) : null}
        {commands.length ? (
          <section
            aria-labelledby="agent-map-commands"
            className={cn('p-1.5', agents.length && 'border-t border-border')}
            data-testid="agent-map-commands"
          >
            <h3 id="agent-map-commands" className={cn(SECTION_TITLE, 'px-2 pt-1 pb-0.5')}>
              {agentCopy.agentMap.commandsTitle}
            </h3>
            <ul className="space-y-0.5">
              {commands.map((entry) => (
                <li key={entry.key}>
                  <CommandRow entry={entry} several={several} />
                </li>
              ))}
            </ul>
          </section>
        ) : null}
      </div>
      {ended ? (
        <p
          role="note"
          className="border-t border-border px-3 py-2 text-xs text-muted-foreground"
          data-testid="agent-map-ended"
        >
          {ended}
        </p>
      ) : null}
    </div>
  )
}

/** Where an entry came from, when it says something: the subagent that started it, or the turn when there are several. */
function origin(entry: AgentEntry, several: boolean): string | null {
  if ((entry.kind === 'subagent' || entry.kind === 'task') && entry.parentTitle)
    return agentCopy.agentMap.startedBy(entry.parentTitle)
  return several && entry.turnText ? agentCopy.agentMap.fromTurn(turnLabel(entry.turnText)) : null
}

type CommandEntry = Extract<AgentEntry, { kind: 'task' }>

/** How long a running command has run, ticking; nothing when its start is unknown. */
function RunningFor({ since }: { since: number }) {
  const now = useNow(tuning.TURN_CLOCK_MS)
  return <span className="tabular-nums">{copy.coding.clock(Math.max(0, now - since))}</span>
}

/**
 * A command an agent left running: its state, how long it has run (or ran), the command that started it, and where it
 * came from. Not a button: there is nothing to open, stop or read.
 */
function CommandRow({ entry, several }: { entry: CommandEntry; several: boolean }) {
  const { card, command } = entry
  const from = origin(entry, several)
  // Paused: its own icon and word, from the entry's phase (its card reads neither running nor ended).
  const paused = entry.phase === 'paused'
  const status = paused ? agentCopy.agentMap.paused : copy.coding.subagentStatus[card.phase]
  const time =
    card.phase === 'running' && entry.startedAt !== null ? (
      <RunningFor since={entry.startedAt} />
    ) : card.ms !== undefined ? (
      <span className="tabular-nums">{copy.coding.clock(card.ms)}</span>
    ) : null
  return (
    <div
      className="flex min-h-8 w-full items-start gap-2 rounded-md px-2 py-1.5 text-sm pointer-coarse:min-h-11"
      data-agent-key={entry.key}
      data-phase={entry.phase}
      data-testid="agent-map-command"
    >
      <span className="mt-0.5 flex shrink-0">
        {paused ? (
          <>
            <Pause className="size-4 shrink-0 text-muted-foreground" aria-hidden />
            <span className="sr-only">{status}</span>
          </>
        ) : (
          <PhaseIcon phase={card.phase} />
        )}
      </span>
      <span className="flex min-w-0 flex-1 flex-col gap-0.5">
        <span className="flex min-w-0 items-baseline gap-2">
          <span className="min-w-0 flex-1 truncate font-medium">{card.title}</span>
          <span aria-hidden className="shrink-0 text-xs text-muted-foreground">
            {status}
          </span>
        </span>
        {time || command ? (
          <span className="flex min-w-0 gap-1.5 text-xs text-muted-foreground">
            {time}
            {time && command ? <span aria-hidden>·</span> : null}
            {command ? (
              <code className="min-w-0 truncate font-mono" title={command}>
                {command}
              </code>
            ) : null}
          </span>
        ) : null}
        {from ? <span className="truncate text-xs text-muted-foreground">{from}</span> : null}
      </span>
    </div>
  )
}

function AgentRow({
  entry,
  several,
  onOpen,
}: {
  entry: AgentEntry
  several: boolean
  onOpen(): void
}) {
  const { card } = entry
  const facts = [card.role, cardFacts(card)].filter(Boolean).join(' · ')
  const from = origin(entry, several)
  return (
    <Button
      type="button"
      variant="ghost"
      className="h-auto min-h-8 w-full items-start justify-start gap-2 rounded-md px-2 py-1.5 text-left font-normal whitespace-normal pointer-coarse:min-h-11"
      onClick={onOpen}
      data-agent-key={entry.key}
      data-phase={card.phase}
      data-testid="agent-map-row"
    >
      <span className="mt-0.5 flex shrink-0">
        <PhaseIcon phase={card.phase} />
      </span>
      <span className="flex min-w-0 flex-1 flex-col gap-0.5">
        <span className="flex min-w-0 items-baseline gap-2">
          <span className="min-w-0 flex-1 truncate font-medium">{card.title}</span>
          <span aria-hidden className="shrink-0 text-xs text-muted-foreground">
            {copy.coding.subagentStatus[card.phase]}
          </span>
        </span>
        {facts ? (
          <span className="truncate text-xs text-muted-foreground tabular-nums">{facts}</span>
        ) : null}
        {from ? <span className="truncate text-xs text-muted-foreground">{from}</span> : null}
      </span>
    </Button>
  )
}

function AgentDetail({
  sessionId,
  entry,
  several,
  transcripts,
  onBack,
  onTranscript,
  closeButton,
  roomy = false,
}: {
  sessionId: string
  entry: AgentEntry
  several: boolean
  transcripts: boolean
  onBack(): void
  onTranscript(): void
  closeButton?: ReactNode
  /** In the overlay: larger type and more room. */
  roomy?: boolean
}) {
  const headingRef = useRef<HTMLHeadingElement>(null)
  useFocusOnMount(headingRef)
  const { card } = entry
  const facts = [card.role, cardFacts(card)].filter(Boolean).join(' · ')
  const from = origin(entry, several)
  const calls = entry.kind === 'subagent' ? codingTools(entry.sub.coding) : []
  const total = entry.kind === 'subagent' ? (entry.sub.toolCalls ?? calls.length) : 0
  return (
    <div
      className="flex min-h-0 flex-1 flex-col"
      data-testid="agent-map-detail"
      data-phase={card.phase}
    >
      <div className="flex items-center justify-between gap-2 border-b border-border px-1.5 py-1.5">
        <Button
          type="button"
          size="sm"
          variant="ghost"
          className="pointer-coarse:min-h-11"
          onClick={onBack}
        >
          <ChevronLeft aria-hidden />
          {agentCopy.agentMap.back}
        </Button>
        {closeButton}
      </div>
      <div
        className={cn(
          'min-h-0 flex-1 overflow-y-auto overscroll-contain',
          roomy ? 'space-y-5 px-6 py-5 text-sm' : 'space-y-3 px-3 py-2.5',
        )}
        data-slot="agent-map-body"
      >
        <div className="space-y-1">
          <h2
            ref={headingRef}
            tabIndex={-1}
            className={cn(HEADING, 'break-words', roomy && 'text-lg')}
          >
            {card.title}
          </h2>
          <p className="flex flex-wrap items-center gap-x-1.5 gap-y-0.5 text-xs text-muted-foreground">
            <PhaseIcon phase={card.phase} />
            <span aria-hidden className="font-medium text-foreground">
              {copy.coding.subagentStatus[card.phase]}
            </span>
            {facts ? <span className="tabular-nums">· {facts}</span> : null}
          </p>
          {from ? <p className="text-xs text-muted-foreground">{from}</p> : null}
        </div>
        <DetailActions
          sessionId={sessionId}
          entry={entry}
          transcripts={transcripts}
          onTranscript={onTranscript}
        />
        {card.prompt ? <Task text={card.prompt} roomy={roomy} /> : null}
        {entry.kind === 'subagent' ? (
          <section className="space-y-1">
            <h3 className={SECTION_TITLE}>{agentCopy.agentMap.calls}</h3>
            {calls.length ? (
              <ul data-testid="agent-map-calls">
                {calls.map((tool) => (
                  <li key={tool.id}>
                    <ToolRow tool={tool} />
                  </li>
                ))}
              </ul>
            ) : (
              <p className="text-xs text-muted-foreground">{agentCopy.agentMap.noCalls}</p>
            )}
            {total > calls.length && calls.length ? (
              <p className="text-xs text-muted-foreground">
                {agentCopy.agentMap.someCalls(calls.length, total)}
              </p>
            ) : null}
          </section>
        ) : null}
        {card.error ? (
          <p className="text-xs text-destructive">{copy.coding.subagentFailed(card.error)}</p>
        ) : null}
        {card.report ? (
          <section className="space-y-1" data-testid="agent-map-report">
            <h3 className={SECTION_TITLE}>{agentCopy.agentMap.report}</h3>
            <Markdown text={card.report} />
          </section>
        ) : null}
      </div>
    </div>
  )
}

/** What a stop came to, said aloud. */
const STOP_SAID = {
  asked: (title: string) => announce(agentCopy.agentMap.stopAsked(title)),
  failed: (error: Error) => announce(stopSubagentFailure(error)),
}

/** Stop while it works (`…/subagents/{id}/stop`), and Open transcript where its harness keeps one. */
function DetailActions({
  sessionId,
  entry,
  transcripts,
  onTranscript,
}: {
  sessionId: string
  entry: AgentEntry
  transcripts: boolean
  onTranscript(): void
}) {
  // What came of it is said on the hook: said even when the map closed before the answer.
  const stop = useStopSubagent(sessionId, STOP_SAID)
  /** Asked to stop (in this view or an earlier one): it reads "Stopping…" until its own news says it stopped. */
  const asked = useAskedToStop(sessionId)
  const [note, setNote] = useState<string | null>(null)
  const working = atWork(entry)
  if (entry.kind !== 'subagent') return null
  const { id, card } = entry
  const onStop = () => {
    setNote(null)
    stop.mutate({ id, title: card.title }, { onError: (err) => setNote(stopSubagentFailure(err)) })
  }
  const stopping = stop.isPending || asked.includes(id)
  if (!working && !transcripts) return null
  return (
    <div className="space-y-1.5">
      <div className="flex flex-wrap gap-2">
        {working ? (
          <Button
            type="button"
            size="sm"
            variant="outline"
            className="pointer-coarse:min-h-11"
            disabled={stopping}
            onClick={onStop}
            data-testid="agent-map-stop"
          >
            <Square aria-hidden />
            {stopping ? agentCopy.agentMap.stopping : agentCopy.agentMap.stop}{' '}
            {/* Its name is what it shows, and whose it is: "Stop Map the API routes", "Stopping… Map the API routes". */}
            <span className="sr-only">{card.title}</span>
          </Button>
        ) : null}
        {transcripts ? (
          <Button
            type="button"
            size="sm"
            variant="outline"
            className="pointer-coarse:min-h-11"
            onClick={onTranscript}
            data-testid="agent-map-open-transcript"
          >
            <FileText aria-hidden />
            {agentCopy.agentMap.openTranscript}
          </Button>
        ) : null}
      </div>
      {note ? <p className="text-xs text-muted-foreground">{note}</p> : null}
    </div>
  )
}
