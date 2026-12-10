/**
 * What a person is shown about a harness session's tool call before answering it, in the order the
 * design asks for: the MCP tool's facts, the risk, what changed since the preview, then what the call
 * will do. The call and the approval about it are joined by the reducer (`codingApprovalFor`); either
 * part may be missing, and a part that is draws nothing.
 */
import { TriangleAlert } from 'lucide-react'
import { Badge } from '@nasiko/ui/primitives/badge'
import type { CodingApprovalView, McpInfo } from '../codingEvents'
import { copy } from '../copy'
import { keyed } from '../keyed'
import { RiskBanner } from './RiskBanner'
import { ToolArgs } from './ToolArgs'

const CLASS_VARIANT = { read: 'info', write: 'warning', destructive: 'destructive' } as const

/** The MCP tool a call goes to: its server, what it can do, where it reaches, and whether it is trusted. */
export function McpFacts({ mcp }: { mcp: McpInfo }) {
  return (
    <div className="flex flex-wrap items-center gap-1.5" data-testid="mcp-facts">
      <Badge variant="muted">
        {copy.coding.mcpFrom(mcp.server)} · {mcp.tool}
      </Badge>
      <Badge variant={CLASS_VARIANT[mcp.class]}>{copy.coding.mcpClass[mcp.class]}</Badge>
      {mcp.external ? <Badge variant="warning">{copy.coding.mcpExternal}</Badge> : null}
      {mcp.trusted ? null : <Badge variant="muted">{copy.coding.mcpUntrusted}</Badge>}
    </div>
  )
}

/** Whether there is anything to draw. */
function hasCodingAction({ tool, approval }: CodingApprovalView): boolean {
  return !!(tool?.args || tool?.risk || tool?.mcp || approval.warnings?.length)
}

export function CodingAction({ view }: { view: CodingApprovalView }) {
  if (!hasCodingAction(view)) return null
  const { tool, approval } = view
  const warnings = approval.warnings ?? []
  return (
    <div className="space-y-2" data-testid="coding-action">
      {tool?.mcp ? <McpFacts mcp={tool.mcp} /> : null}
      {tool?.risk ? <RiskBanner risk={tool.risk} /> : null}
      {warnings.length ? (
        <ul className="space-y-1 text-xs" data-testid="approval-warnings">
          {keyed(warnings, 'w').map((warning) => (
            <li key={warning.key} className="flex items-start gap-2 text-warning">
              <TriangleAlert className="mt-0.5 size-3.5 shrink-0" aria-hidden />
              <span>{warning.message}</span>
            </li>
          ))}
        </ul>
      ) : null}
      {tool?.args ? <ToolArgs args={tool.args} /> : null}
    </div>
  )
}
