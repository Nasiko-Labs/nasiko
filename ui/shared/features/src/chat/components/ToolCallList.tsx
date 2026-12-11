/**
 * A harness turn's calls in its work log (`codingLog.ts`): a row says what a call did, in words ("Ran npm test",
 * "Reading src/date.ts"), with a 16 px icon for its kind, in the destructive tone when it failed; opening it shows the
 * rest: the statuses it went through, the files it touches, what it will do, why it is risky, the MCP tool it goes to,
 * and who decided it could run and whether Nasiko could have stopped it. Every row starts closed (user, 2026-12-07).
 * Consecutive calls fold into one group row under a sentence ("Read 3 files, ran 2 commands"), opening onto each call
 * and what the agent thought between them. A call the stream said nothing more about (a saved one, after a reload) is
 * a plain row. Everything shown has been masked and cut by the server. AI Elements' Tool, on the shared `Trace`.
 */
import type { ReactNode } from 'react'
import {
  ArrowRightLeft,
  Brain,
  Eye,
  Globe,
  Pencil,
  Search,
  ShieldQuestion,
  Sparkles,
  SquareTerminal,
  Trash2,
  Wrench,
  type LucideIcon,
} from 'lucide-react'
import { Badge } from '@nasiko/ui/primitives/badge'
import {
  Trace,
  TraceCollapsible,
  TraceCollapsibleContent,
  TraceCollapsibleTrigger,
  TraceDescription,
  TraceIcon,
  TraceLine,
  TraceTitle,
} from '@nasiko/ui/primitives/trace'
import { cn } from '@nasiko/ui/lib/utils'
import type { CodingTool } from '../codingEvents'
import {
  groupSentence,
  groupTools,
  inWorkspace,
  mainKind,
  toolKind,
  toolLabel,
  toolPhase,
  type GroupStep,
  type ToolKind,
} from '../codingLog'
import { copy } from '../copy'
import { keyed } from '../keyed'
import { McpFacts } from './CodingAction'
import { RiskBanner } from './RiskBanner'
import { Thoughts } from './Thoughts'
import { ToolArgs } from './ToolArgs'

const KIND_ICON: Record<ToolKind, LucideIcon> = {
  read: Eye,
  edit: Pencil,
  delete: Trash2,
  move: ArrowRightLeft,
  execute: SquareTerminal,
  search: Search,
  fetch: Globe,
  think: Brain,
  skill: Sparkles,
  other: Wrench,
}

/** A call's kind as a 16 px icon; decorative, the row's words say the same. */
export function KindIcon({ kind, className }: { kind: ToolKind; className?: string }) {
  const Icon = KIND_ICON[kind]
  return <Icon className={cn('size-4 shrink-0', className)} aria-hidden />
}

const RISK_VARIANT: Record<string, 'warning' | 'destructive'> = {
  medium: 'warning',
  high: 'destructive',
}

const word = (words: Record<string, string>, key: string) => words[key] ?? key

/** "Allowed in ask mode by the mode gate." */
function decisionSentence(decision: NonNullable<CodingTool['authorization']>): string {
  const by = copy.coding.decidedBy[decision.decided_by]
  const said = copy.coding.decisionText(decision.decision === 'allow', decision.mode)
  return `${said}${by ? ` ${by}` : ''}.`
}

function Fact({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="space-y-1">
      <p className="text-xs font-medium text-muted-foreground">{label}</p>
      {children}
    </div>
  )
}

/** Whether a row has anything to open onto. */
const hasDetails = (tool: CodingTool) =>
  !!(
    (tool.history?.length ?? 0) > 1 ||
    tool.locations?.length ||
    tool.args ||
    (tool.risk && tool.risk.severity !== 'none') ||
    tool.mcp ||
    tool.authorization
  )

/** What a call's row opens onto. */
function ToolDetails({ tool }: { tool: CodingTool }) {
  const path = (tool.history ?? []).map((s) => word(copy.coding.status, s))
  const locations = keyed(tool.locations ?? [], 'l')
  const decision = tool.authorization
  return (
    <div className="space-y-3 py-2 text-foreground">
      {path.length ? (
        <Fact label={copy.coding.statusPath}>
          <p className="text-xs">{path.join(' → ')}</p>
        </Fact>
      ) : null}
      {locations.length ? (
        <Fact label={copy.coding.where}>
          <ul className="space-y-0.5 font-mono text-xs">
            {locations.map((location) => (
              <li key={location.key} className="break-all">
                {inWorkspace(location.path)}
                {location.line != null ? `:${location.line}` : ''}
              </li>
            ))}
          </ul>
        </Fact>
      ) : null}
      {tool.args ? (
        <Fact label={copy.coding.willDo}>
          <ToolArgs args={tool.args} />
        </Fact>
      ) : null}
      {tool.risk ? <RiskBanner risk={tool.risk} /> : null}
      {tool.mcp ? <McpFacts mcp={tool.mcp} /> : null}
      {decision ? (
        <Fact label={copy.coding.decision}>
          <p className="text-xs" data-testid="tool-decision">
            {decisionSentence(decision)}{' '}
            {decision.enforced ? copy.coding.enforced : copy.coding.notEnforced}
          </p>
        </Fact>
      ) : null}
    </div>
  )
}

/**
 * A call's line: its kind's icon (a shield while it waits for a person) and its words, in the destructive tone when it
 * failed. A skill load reads as Claude Code's own panel shows one: the skill's name and a `skill` tag.
 */
function ToolLine({ tool }: { tool: CodingTool }) {
  const phase = toolPhase(tool.status)
  const kind = toolKind(tool)
  const risk = tool.risk ? RISK_VARIANT[tool.risk.severity] : undefined
  return (
    <TraceLine status={phase === 'failed' ? 'error' : undefined}>
      <TraceIcon>
        {phase === 'asking' ? (
          <ShieldQuestion className="text-warning" />
        ) : (
          <KindIcon kind={kind} />
        )}
      </TraceIcon>
      {kind === 'skill' ? (
        <>
          <TraceTitle className="font-mono">
            {tool.title?.trim() || tool.name?.trim() || copy.coding.someTarget.skill}
          </TraceTitle>
          <Badge variant="muted" data-testid="skill-tag">
            {copy.coding.skillTag}
          </Badge>
        </>
      ) : (
        <TraceTitle>{toolLabel(tool)}</TraceTitle>
      )}
      {risk && tool.risk ? (
        <Badge variant={risk}>{word(copy.coding.risk, tool.risk.severity)}</Badge>
      ) : null}
    </TraceLine>
  )
}

/** One call: its line, opening onto its details when it has any. A skill load's line is all there is to it. */
export function ToolRow({ tool }: { tool: CodingTool }) {
  if (toolKind(tool) === 'skill' || !hasDetails(tool))
    return (
      <div data-testid="tool-call" data-status={tool.status}>
        <ToolLine tool={tool} />
      </div>
    )
  return (
    <TraceCollapsible data-testid="tool-call" data-status={tool.status}>
      <TraceCollapsibleTrigger>
        <ToolLine tool={tool} />
      </TraceCollapsibleTrigger>
      <TraceCollapsibleContent>
        <ToolDetails tool={tool} />
      </TraceCollapsibleContent>
    </TraceCollapsible>
  )
}

/** Two or more calls in a row: one line saying what they did, opening onto each and the thinking between them. */
export function ToolGroup({ steps }: { steps: readonly GroupStep[] }) {
  const tools = groupTools(steps)
  const failed = tools.filter((tool) => toolPhase(tool.status) === 'failed').length
  return (
    <TraceCollapsible data-testid="tool-group">
      <TraceCollapsibleTrigger>
        <TraceLine>
          <TraceIcon>
            <KindIcon kind={mainKind(tools)} className={cn(failed && 'text-destructive')} />
          </TraceIcon>
          <TraceTitle>{groupSentence(tools)}</TraceTitle>
          {failed ? (
            <TraceDescription className="text-destructive">
              {copy.coding.groupFailed(failed)}
            </TraceDescription>
          ) : null}
        </TraceLine>
      </TraceCollapsibleTrigger>
      <TraceCollapsibleContent>
        <Trace>
          {steps.map((step) =>
            step.kind === 'tool' ? (
              <ToolRow key={step.key} tool={step.tool} />
            ) : (
              <Thoughts key={step.key} text={step.text} />
            ),
          )}
        </Trace>
      </TraceCollapsibleContent>
    </TraceCollapsible>
  )
}
