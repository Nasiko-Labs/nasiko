/**
 * A harness turn's calls in its work log (`codingLog.ts`): a row says what a call did, in words ("Ran npm test",
 * "Reading src/date.ts"), with a 16 px icon for its kind, in the destructive tone when it failed; opening it shows the
 * rest: the statuses it went through, the files it touches, what it will do, why it is risky, the MCP tool it goes to,
 * and who decided it could run and whether Nasiko could have stopped it. Every row starts closed (user, 2026-12-07).
 * Consecutive calls fold into one group row under a sentence ("Read 3 files, ran 2 commands"), opening onto each call
 * and what the agent thought between them. A call the stream said nothing more about (a saved one, after a reload) is
 * a plain row. Everything shown has been masked and cut by the server.
 */
import type { ReactNode } from 'react'
import {
  ArrowRightLeft,
  Brain,
  ChevronRight,
  Eye,
  Globe,
  Pencil,
  Search,
  ShieldQuestion,
  SquareTerminal,
  Trash2,
  Wrench,
  type LucideIcon,
} from 'lucide-react'
import { Badge } from '@nasiko/ui/primitives/badge'
import { Button } from '@nasiko/ui/primitives/button'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@nasiko/ui/primitives/collapsible'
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
    <div className="space-y-3 py-2 pr-2 pl-8 text-sm">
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

const ROW =
  'h-auto min-h-8 w-full justify-start gap-2 rounded-md px-2 py-1 text-left font-normal pointer-coarse:min-h-11'

/** The icon and words of a row, tinted when the call failed. */
function RowFace({ tool }: { tool: CodingTool }) {
  const phase = toolPhase(tool.status)
  const failed = phase === 'failed'
  const risk = tool.risk ? RISK_VARIANT[tool.risk.severity] : undefined
  return (
    <>
      {phase === 'asking' ? (
        <ShieldQuestion className="size-4 shrink-0 text-warning" aria-hidden />
      ) : (
        <KindIcon
          kind={toolKind(tool)}
          className={failed ? 'text-destructive' : 'text-muted-foreground'}
        />
      )}
      <span className={cn('min-w-0 flex-1 truncate', failed && 'text-destructive')}>
        {toolLabel(tool)}
      </span>
      {risk && tool.risk ? (
        <Badge variant={risk}>{word(copy.coding.risk, tool.risk.severity)}</Badge>
      ) : null}
    </>
  )
}

/** One call: its words, opening onto its details when it has any. */
export function ToolRow({ tool }: { tool: CodingTool }) {
  if (!hasDetails(tool))
    return (
      <div
        className="flex min-h-8 items-center gap-2 px-2 py-1 text-sm pointer-coarse:min-h-11"
        data-testid="tool-call"
        data-status={tool.status}
      >
        <RowFace tool={tool} />
      </div>
    )
  return (
    <Collapsible className="text-sm" data-testid="tool-call" data-status={tool.status}>
      <CollapsibleTrigger render={<Button variant="ghost" className={cn('group/row', ROW)} />}>
        <RowFace tool={tool} />
        <ChevronRight
          className="size-4 shrink-0 text-muted-foreground transition-transform group-data-panel-open/row:rotate-90 motion-reduce:transition-none"
          aria-hidden
        />
      </CollapsibleTrigger>
      <CollapsibleContent>
        <ToolDetails tool={tool} />
      </CollapsibleContent>
    </Collapsible>
  )
}

/** Two or more calls in a row: one line saying what they did, opening onto each and the thinking between them. */
export function ToolGroup({ steps }: { steps: readonly GroupStep[] }) {
  const tools = groupTools(steps)
  const failed = tools.filter((tool) => toolPhase(tool.status) === 'failed').length
  return (
    <Collapsible className="text-sm" data-testid="tool-group">
      <CollapsibleTrigger render={<Button variant="ghost" className={cn('group/row', ROW)} />}>
        <KindIcon
          kind={mainKind(tools)}
          className={failed ? 'text-destructive' : 'text-muted-foreground'}
        />
        <span className="min-w-0 flex-1 truncate">{groupSentence(tools)}</span>
        {failed ? (
          <span className="shrink-0 text-xs text-destructive tabular-nums">
            {copy.coding.groupFailed(failed)}
          </span>
        ) : null}
        <ChevronRight
          className="size-4 shrink-0 text-muted-foreground transition-transform group-data-panel-open/row:rotate-90 motion-reduce:transition-none"
          aria-hidden
        />
      </CollapsibleTrigger>
      <CollapsibleContent>
        <ul className="ml-4 border-l pl-2">
          {steps.map((step) => (
            <li key={step.key}>
              {step.kind === 'tool' ? <ToolRow tool={step.tool} /> : <Thoughts text={step.text} />}
            </li>
          ))}
        </ul>
      </CollapsibleContent>
    </Collapsible>
  )
}
