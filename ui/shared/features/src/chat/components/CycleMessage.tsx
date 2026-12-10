/**
 * A message the agent wrote on its own while its subagents worked (a background phase's cycle: Claude Code's after a
 * subagent ends), live as the phase streams it or as the server saved it (`metadata.coding_agent.background`). It reads
 * as a turn's answer does, without the person's message: a line saying the agent acted on its own and why, its work
 * folded under a timer row as a turn's is, then the text it ended on.
 */
import { Bot } from 'lucide-react'
import { useState } from 'react'
import type { CodingState } from '../codingEvents'
import { savedCoding, turnLog } from '../codingLog'
import { agentCopy } from '../coding/agentCopy'
import type { ChatMessage } from '../types'
import { CodingActivity } from './CodingActivity'
import { Markdown } from './Markdown'
import { CopyReply } from './turnParts'
import { TurnTimer } from './TurnTimer'

export function CycleMessage({
  coding,
  text,
  running,
  harness,
  origin,
  ms,
}: {
  /** What it did: the live cycle's state, or what its saved message keeps (`codingLog.ts` `savedCoding`). */
  coding: CodingState | null
  /** Its saved text, or the live cycle's so far. */
  text: string
  /** Still being written (its phase streams it). */
  running: boolean
  harness: string
  /** What started it (`task-notification`, `backlog`, …). */
  origin: string
  /** How long it took, once saved. */
  ms?: number
}) {
  const [open, setOpen] = useState<boolean | null>(null)
  const log = coding ? turnLog(coding) : null
  // The text it ended on is its answer; the rest of its text sits between its calls in the log.
  const answer = log?.placed ? (log.answer ?? '') : null
  const shown = answer ?? text
  const why = Object.hasOwn(agentCopy.cycle.origin, origin) ? agentCopy.cycle.origin[origin] : null
  return (
    <div className="space-y-2" data-testid="cycle-message" data-live={running || undefined}>
      <p className="flex items-center gap-1.5 text-xs text-muted-foreground">
        <Bot aria-hidden className="size-3.5 shrink-0" />
        {why ? `${agentCopy.cycle.byItself(harness)}, ${why}` : agentCopy.cycle.byItself(harness)}
      </p>
      {coding && log?.entries.length ? (
        <TurnTimer
          time={running ? 'running' : 'done'}
          ms={ms}
          open={open ?? running}
          onOpenChange={setOpen}
        >
          <CodingActivity coding={coding} running={running} />
        </TurnTimer>
      ) : null}
      {shown ? <Markdown text={shown} live={running} /> : null}
      {!running && text ? <CopyReply text={text} /> : null}
    </div>
  )
}

/** A cycle as the server saved it: its message, its calls placed in its text as a reply's are. */
export function SavedCycleMessage({
  message,
  origin,
  harness,
}: {
  message: ChatMessage
  origin: string
  harness: string
}) {
  return (
    <CycleMessage
      coding={savedCoding([message])}
      text={message.content}
      running={false}
      harness={harness}
      origin={origin}
      ms={message.duration_ms ?? undefined}
    />
  )
}
