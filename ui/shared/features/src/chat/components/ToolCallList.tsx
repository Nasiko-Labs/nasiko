/**
 * Every tool call a harness session's agent makes, whether or not anyone was asked about it. A row
 * says at a glance what the call is (its title and kind), where it stands (its status, with the
 * statuses it has been through), and how risky it is; opening it shows the rest: the files it touches,
 * what it will do, why it is risky, the MCP tool it goes to, and who decided it could run and whether
 * Nasiko could have stopped it. A call that is still going starts open; a settled one starts closed,
 * and so does one waiting for an answer, because its approval card carries the same details. Everything
 * shown has been masked and cut by the server.
 */
import { useState, type ReactNode } from 'react'
import {
  ChevronDown,
  Circle,
  CircleAlert,
  CircleCheck,
  Loader2,
  ShieldQuestion,
} from 'lucide-react'
import { Badge } from '@nasiko/ui/primitives/badge'
import { Button } from '@nasiko/ui/primitives/button'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@nasiko/ui/primitives/collapsible'
import type { CodingTool } from '../codingEvents'
import { copy } from '../copy'
import { keyed } from '../keyed'
import { McpFacts } from './CodingAction'
import { RiskBanner } from './RiskBanner'
import { ToolArgs } from './ToolArgs'

const SETTLED = new Set(['completed', 'failed', 'rejected', 'expired', 'canceled'])

type Variant = 'success' | 'warning' | 'info' | 'muted' | 'destructive'
const STATUS_VARIANT: Record<string, Variant> = {
  pending: 'muted',
  awaiting_approval: 'warning',
  approved: 'info',
  in_progress: 'info',
  completed: 'success',
  failed: 'destructive',
  rejected: 'destructive',
  expired: 'muted',
  canceled: 'muted',
}
const RISK_VARIANT: Record<string, Variant> = {
  none: 'muted',
  low: 'muted',
  medium: 'warning',
  high: 'destructive',
}

function StatusIcon({ status }: { status?: string }) {
  if (status === 'completed') return <CircleCheck className="size-4 text-success" aria-hidden />
  if (status === 'in_progress' || status === 'approved')
    return <Loader2 className="size-4 animate-spin motion-reduce:animate-none" aria-hidden />
  if (status === 'awaiting_approval')
    return <ShieldQuestion className="size-4 text-warning" aria-hidden />
  if (status === 'failed' || status === 'rejected' || status === 'expired' || status === 'canceled')
    return <CircleAlert className="size-4 text-destructive" aria-hidden />
  return <Circle className="size-4 text-muted-foreground" aria-hidden />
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

function ToolCallRow({ tool }: { tool: CodingTool }) {
  const status = tool.status
  // Where it starts, read once: the row's status moves on as the call runs, and an uncontrolled Collapsible's
  // `defaultOpen` must not change after it mounts (Base UI warns).
  const [startsOpen] = useState(() => status !== 'awaiting_approval' && !SETTLED.has(status ?? ''))
  const title = tool.title ?? tool.name ?? copy.coding.unnamedTool
  const path = (tool.history ?? []).map((s) => word(copy.coding.status, s))
  const locations = keyed(tool.locations ?? [], 'l')
  const decision = tool.authorization
  return (
    <Collapsible
      defaultOpen={startsOpen}
      className="rounded-md border bg-muted/20 text-sm"
      data-testid="tool-call"
      data-status={status}
    >
      <CollapsibleTrigger
        render={
          <Button
            variant="ghost"
            className="h-auto min-h-11 w-full justify-start gap-2 rounded-md px-3 py-2 text-left"
          />
        }
      >
        <StatusIcon status={status} />
        <span className="min-w-0 flex-1 truncate font-medium">{title}</span>
        {tool.kind ? <Badge variant="muted">{word(copy.coding.kind, tool.kind)}</Badge> : null}
        {status ? (
          <Badge variant={STATUS_VARIANT[status] ?? 'muted'}>
            {word(copy.coding.status, status)}
          </Badge>
        ) : null}
        {tool.risk ? (
          <Badge variant={RISK_VARIANT[tool.risk.severity] ?? 'muted'}>
            {word(copy.coding.risk, tool.risk.severity)}
          </Badge>
        ) : null}
        <ChevronDown className="size-4 shrink-0 text-muted-foreground" aria-hidden />
      </CollapsibleTrigger>
      <CollapsibleContent>
        <div className="space-y-3 border-t px-3 py-3">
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
                    {location.path}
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
      </CollapsibleContent>
    </Collapsible>
  )
}

export function ToolCallList({ tools }: { tools: CodingTool[] }) {
  if (!tools.length) return null
  return (
    <section aria-label={copy.coding.toolCalls} className="space-y-2" data-testid="tool-calls">
      <h3 className="text-sm font-medium">
        {copy.coding.toolCalls}{' '}
        <span className="font-normal text-muted-foreground tabular-nums">{tools.length}</span>
      </h3>
      <ul className="space-y-2">
        {tools.map((tool) => (
          <li key={tool.id}>
            <ToolCallRow tool={tool} />
          </li>
        ))}
      </ul>
    </section>
  )
}
