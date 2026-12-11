/**
 * A subagent of a harness turn in its work log (`codingLog.ts` `subagentCard`), where it was first seen: a row with its
 * status (a spinner while it runs), its title, its type, the model it runs, how long it ran and how many calls it made,
 * opening onto the task it was given (folded when long), its own work laid out as the turn's is (`children`, nested and
 * indented as a group's calls are; its own subagents nest in it the same way), and the report it sent back. A call
 * that delegates to another agent (OpenCode's `task`) is the same row, without the work. Starts closed like every row,
 * and is held open while one of its calls waits for a person's approval, which is drawn inside it (and stays open after
 * the answer).
 *
 * AI Elements' Subagent on the shared `Trace`, like the work log's group row (`ToolCallList.tsx` `ToolGroup`): its title
 * shimmers while it runs.
 */
import { useState, type ReactNode } from 'react'
import {
  Bot,
  CircleCheck,
  CircleSlash,
  CircleX,
  Loader2,
  ShieldQuestion,
  type LucideIcon,
} from 'lucide-react'
import { Badge } from '@nasiko/ui/primitives/badge'
import { Button } from '@nasiko/ui/primitives/button'
import {
  TraceCollapsible,
  TraceCollapsibleContent,
  TraceCollapsibleTrigger,
  TraceDescription,
  TraceLine,
  TraceTitle,
} from '@nasiko/ui/primitives/trace'
import { cn } from '@nasiko/ui/lib/utils'
import { cardFacts, type SubagentCard, type SubagentPhase } from '../codingLog'
import { copy } from '../copy'
import { tuning } from '../tuning'
import { Markdown } from './Markdown'

const PHASE_ICON: Record<SubagentPhase, { icon: LucideIcon; className: string }> = {
  running: {
    icon: Loader2,
    className: 'animate-spin text-muted-foreground motion-reduce:animate-none',
  },
  asking: { icon: ShieldQuestion, className: 'text-warning' },
  done: { icon: CircleCheck, className: 'text-success' },
  failed: { icon: CircleX, className: 'text-destructive' },
  stopped: { icon: CircleSlash, className: 'text-muted-foreground' },
  unknown: { icon: Bot, className: 'text-muted-foreground' },
}

/** Its status as an icon, said in words for a screen reader (never by colour alone). The agent map's rows use it too. */
export function PhaseIcon({ phase }: { phase: SubagentPhase }) {
  const { icon: Icon, className } = PHASE_ICON[phase]
  return (
    <>
      <Icon className={cn('size-4 shrink-0', className)} aria-hidden />
      <span className="sr-only">{copy.coding.subagentStatus[phase]}</span>
    </>
  )
}

const isLong = (text: string) =>
  text.length > tuning.SUBAGENT_PROMPT_FOLD_CHARS ||
  text.split('\n').length > tuning.SUBAGENT_PROMPT_FOLD_LINES

/** The task it was given, as written; a long one folded to its first lines until Show all. */
export function Task({ text, roomy = false }: { text: string; roomy?: boolean }) {
  const [all, setAll] = useState(false)
  const long = isLong(text)
  return (
    <div className="space-y-1" data-testid="subagent-prompt">
      <p className="text-xs font-medium text-muted-foreground">{copy.coding.subagentTask}</p>
      <p
        className={cn(
          'break-words whitespace-pre-wrap',
          roomy ? 'text-sm' : 'text-xs',
          long && !all && (roomy ? 'line-clamp-6' : 'line-clamp-4'),
        )}
      >
        {text}
      </p>
      {long ? (
        <Button
          variant="link"
          size="xs"
          className="h-auto px-0 text-xs pointer-coarse:min-h-11"
          aria-expanded={all}
          onClick={() => setAll(!all)}
        >
          {all ? copy.coding.showLess : copy.coding.showAll}
        </Button>
      ) : null}
    </div>
  )
}

export function SubagentRow({
  card,
  asking = false,
  children,
}: {
  card: SubagentCard
  /** One of its calls (or its subagents') waits for a person's answer, drawn inside it: it stays open. */
  asking?: boolean
  /** Its own work, as the turn's log draws it. */
  children?: ReactNode
}) {
  const [open, setOpen] = useState(asking)
  // Held open for an approval, it stays open once answered, so the call it allowed is seen to run.
  if (asking && !open) setOpen(true)
  const facts = cardFacts(card)
  return (
    <TraceCollapsible
      open={asking || open}
      onOpenChange={setOpen}
      data-testid="subagent"
      data-phase={card.phase}
    >
      <TraceCollapsibleTrigger>
        <TraceLine
          status={
            card.phase === 'running' ? 'running' : card.phase === 'failed' ? 'error' : undefined
          }
        >
          {/* Not in a TraceIcon: that is hidden from a screen reader, and the icon says its status in words. */}
          <PhaseIcon phase={card.phase} />
          <TraceTitle data-testid="subagent-title">{card.title}</TraceTitle>
          {card.role ? (
            <Badge variant="muted" className="max-w-32 truncate max-sm:hidden">
              {card.role}
            </Badge>
          ) : null}
          {facts ? <TraceDescription className="max-sm:hidden">{facts}</TraceDescription> : null}
        </TraceLine>
      </TraceCollapsibleTrigger>
      <TraceCollapsibleContent>
        <div
          role="group"
          aria-label={copy.coding.subagentWork(card.title)}
          className="space-y-2 py-1"
        >
          {card.role || facts ? (
            // The type and facts the row drops on a phone.
            <p className="text-xs text-muted-foreground sm:hidden">
              {[card.role, facts].filter(Boolean).join(' · ')}
            </p>
          ) : null}
          {card.prompt ? <Task text={card.prompt} /> : null}
          {children}
          {card.error ? (
            <p className="text-xs text-destructive" data-testid="subagent-error">
              {copy.coding.subagentFailed(card.error)}
            </p>
          ) : null}
          {card.report ? (
            <div className="space-y-1" data-testid="subagent-report">
              <p className="text-xs font-medium text-muted-foreground">
                {copy.coding.subagentReport}
              </p>
              <Markdown text={card.report} />
            </div>
          ) : null}
        </div>
      </TraceCollapsibleContent>
    </TraceCollapsible>
  )
}
