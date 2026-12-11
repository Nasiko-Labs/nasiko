/**
 * A harness turn in the order it happened, one layout for every mode, folded under the turn's timer row (`TurnTimer`):
 * the mode it runs in, then the turn (`codingLog.ts` `turnLog`): the agent's messages between its calls, each call as a
 * row, consecutive calls grouped under one sentence with the thinking between them, thinking between other things as
 * its own folded row, the plan card where the first plan came, each mode notice where it happened, each subagent it
 * started where it was first seen (`SubagentRow`, opening onto its own work drawn by these same entries, its subagents
 * nested in it), and a pending approval in its call's place, a subagent's inside that subagent's row; then the files
 * the turn changed. The text the turn ends on is its answer, which TurnView shows below the fold, not here.
 */
import type { ReactNode } from 'react'
import { changedFiles, subagentOf, type CodingState } from '../codingEvents'
import {
  delegationCard,
  subagentAsks,
  subagentCard,
  subagentLog,
  turnLog,
  type LogEntry,
} from '../codingLog'
import { copy } from '../copy'
import { ChangedFiles } from './ChangedFiles'
import { Markdown } from './Markdown'
import { ModeLine, ModeNotice } from './ModeNotes'
import { PlanChecklist } from './PlanChecklist'
import { SubagentRow } from './SubagentRow'
import { Thoughts } from './Thoughts'
import { ToolGroup, ToolRow } from './ToolCallList'

interface LogContext {
  /** The turn's own state: it holds every subagent, whichever log names one. */
  turn: CodingState
  running: boolean
  /** Its subagents may still work: the turn runs, or its background phase does. */
  subagentsLive: boolean
  approvals: ReadonlyMap<string, ReactNode>
  asking: ReadonlySet<string>
}

/** A subagent's row, opening onto its own work. */
function SubagentEntry({ id, ctx }: { id: string; ctx: LogContext }) {
  const sub = subagentOf(ctx.turn, id)
  if (!sub) return null
  const entries = subagentLog(sub, ctx.asking)
  return (
    <SubagentRow
      card={subagentCard(sub, ctx.subagentsLive)}
      asking={subagentAsks(ctx.turn, id, ctx.asking)}
    >
      {entries.length ? <Entries entries={entries} coding={sub.coding} ctx={ctx} /> : null}
    </SubagentRow>
  )
}

function Entry({
  entry,
  coding,
  ctx,
}: {
  entry: LogEntry
  /** The log's own state (the turn's, or a subagent's): its plan. */
  coding: CodingState
  ctx: LogContext
}) {
  switch (entry.kind) {
    case 'text':
      return (
        <div className="py-1 text-foreground">
          <Markdown text={entry.text} />
        </div>
      )
    case 'thought':
      return <Thoughts text={entry.text} />
    case 'plan':
      return (
        <div className="py-1">
          <PlanChecklist entries={coding.plan ?? []} />
        </div>
      )
    case 'notice':
      return <ModeNotice notice={entry.notice} />
    case 'approval':
      return <div className="py-1">{ctx.approvals.get(entry.tool.id)}</div>
    case 'tool':
      return <ToolRow tool={entry.tool} />
    case 'group':
      return <ToolGroup steps={entry.steps} />
    case 'subagent':
      return <SubagentEntry id={entry.id} ctx={ctx} />
    case 'delegation':
      return <SubagentRow card={delegationCard(entry.tool, ctx.subagentsLive)} />
  }
}

function Entries({
  entries,
  coding,
  ctx,
}: {
  entries: LogEntry[]
  coding: CodingState
  ctx: LogContext
}) {
  return (
    <ul>
      {entries.map((entry) => (
        <li key={entry.key} data-entry={entry.kind}>
          <Entry entry={entry} coding={coding} ctx={ctx} />
        </li>
      ))}
    </ul>
  )
}

export function CodingActivity({
  coding,
  running,
  subagentsLive = running,
  approvals = new Map(),
}: {
  coding: CodingState
  /** The turn is still going: what it thinks now is the live activity row's to show, not a row here. */
  running: boolean
  /**
   * Its subagents may still work (by default while the turn runs): a background phase keeps them going after the turn's
   * answer, so a subagent it says runs is shown running, not as having ended with the turn.
   */
  subagentsLive?: boolean
  /** A pending approval to draw in its call's place, by the call's id (`RequestCard` with `inLog`). */
  approvals?: ReadonlyMap<string, ReactNode>
}) {
  const asking = new Set(approvals.keys())
  const all = turnLog(coding, asking).entries
  // A running turn's thinking at the end is what it does now: the live activity row says it, with its last lines.
  const entries = running && all.at(-1)?.kind === 'thought' ? all.slice(0, -1) : all
  const ctx: LogContext = { turn: coding, running, subagentsLive, approvals, asking }
  return (
    <section
      aria-label={copy.coding.workLog}
      className="space-y-0.5"
      data-testid="coding-activity"
      data-mode={coding.mode?.canonical}
    >
      <ModeLine mode={coding.mode} />
      {entries.length ? <Entries entries={entries} coding={coding} ctx={ctx} /> : null}
      <ChangedFiles files={changedFiles(coding)} />
    </section>
  )
}
