/**
 * A coding agent's approval in its turn's work log, at its call's place: a warning-toned row with the call's kind,
 * what it wants (a command, a file change, or the call's title), which subagent asked (when one did), the command or
 * the files, the mode's reason for
 * asking, its risk and what changed since the preview, then "Waiting for approval" with Approve and Decline, and the
 * rest the card offers (decline with a reason, dismiss) behind ⋯. Presentational: `RequestCard` owns the answer (its
 * resolve and cancel, and the coding rules: approve once, or tell the agent no), so both draw the same request alike.
 *
 * After T3 Code's pending approval row (MIT, Copyright (c) 2026 T3 Tools Inc.; `TimelinePendingApprovalRow.tsx`), laid
 * out as AI Elements' Confirmation: the question as a card in the log (a prompt, not activity), its answers in a footer,
 * the primary one last.
 */
import type { ReactNode } from 'react'
import { cn } from '@nasiko/ui/lib/utils'
import { Ellipsis, ShieldQuestion, TriangleAlert } from 'lucide-react'
import { Button } from '@nasiko/ui/primitives/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@nasiko/ui/primitives/dropdown-menu'
import type { Asker, CodingApprovalView, CodingTool } from '../codingEvents'
import { approvalWhat, toolKind, toolTarget } from '../codingLog'
import { copy } from '../copy'
import { keyed } from '../keyed'
import { McpFacts } from './CodingAction'
import { RiskBanner } from './RiskBanner'
import { KindIcon } from './ToolCallList'
import { PROMPT, ToolArgs } from './ToolArgs'

const PRE =
  'max-h-40 overflow-auto rounded-md border bg-background/60 px-2 py-1.5 font-mono text-xs break-all whitespace-pre-wrap'

/** What the call will do: the command as it will run, the change itself, or the files and address it names. */
function Asked({ tool, preview }: { tool: CodingTool; preview: string | null }) {
  const args = tool.args
  if (args?.view === 'command')
    return (
      <div className="space-y-1">
        <pre className={cn(PRE, PROMPT)}>{args.cmd}</pre>
        {args.cwd ? (
          <p className="text-xs text-muted-foreground">{copy.coding.runsIn(args.cwd)}</p>
        ) : null}
      </div>
    )
  if (args?.view === 'diff' || args?.view === 'form' || args?.view === 'raw')
    return <ToolArgs args={args} />
  if (args || tool.locations?.length)
    return <p className="font-mono text-xs break-all">{toolTarget(tool)}</p>
  return preview ? <pre className={PRE}>{preview}</pre> : null
}

export function ApprovalRow({
  id,
  view,
  tool,
  mode,
  askedBy,
  preview,
  busy,
  error,
  note,
  canCancel,
  feedback,
  onApprove,
  onDecline,
  onDeclineWithFeedback,
  onDismiss,
}: {
  id?: string
  view: CodingApprovalView
  tool: CodingTool
  /** The session's mode, for why it asks. */
  mode: string | null
  /** The subagent that asked, when the turn's own session didn't. */
  askedBy?: Asker | null
  /** The question's own summary, for a call the stream has said nothing about. */
  preview: string | null
  busy: string | null
  error: string | null
  note: string | null
  canCancel: boolean
  /** The decline-with-a-reason form, while it is open. */
  feedback: ReactNode
  onApprove(): void
  onDecline(): void
  onDeclineWithFeedback(): void
  onDismiss(): void
}) {
  const reason = mode ? copy.coding.asksBecause[mode] : undefined
  const warnings = keyed(view.approval.warnings ?? [], 'w')
  return (
    <section
      id={id}
      tabIndex={-1}
      aria-label={copy.request.header}
      className="rounded-lg border border-warning/40 bg-card p-3 text-sm shadow-xs outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background"
      data-testid="approval-row"
    >
      <div className="flex items-start gap-3">
        <span className="flex size-8 shrink-0 items-center justify-center rounded-md bg-warning/10">
          <KindIcon kind={toolKind(tool)} className="text-warning" />
        </span>
        <div className="min-w-0 flex-1 space-y-2">
          <div className="space-y-0.5">
            <p className="font-medium">{approvalWhat(tool)}</p>
            {askedBy ? (
              <p className="text-xs text-muted-foreground" data-testid="asked-by">
                {copy.coding.askedBy(askedBy.title)}
              </p>
            ) : null}
            {reason ? <p className="text-xs text-muted-foreground">{reason}</p> : null}
          </div>
          <Asked tool={tool} preview={preview} />
          {tool.mcp ? <McpFacts mcp={tool.mcp} /> : null}
          {tool.risk ? <RiskBanner risk={tool.risk} /> : null}
          {warnings.length ? (
            <ul className="space-y-1 text-xs" data-testid="approval-warnings">
              {warnings.map((warning) => (
                <li key={warning.key} className="flex items-start gap-2 text-warning">
                  <TriangleAlert className="mt-0.5 size-3.5 shrink-0" aria-hidden />
                  <span>{warning.message}</span>
                </li>
              ))}
            </ul>
          ) : null}
        </div>
      </div>
      <div className="mt-3 flex flex-wrap items-center justify-between gap-2 border-t pt-3">
        <span className="inline-flex items-center gap-1.5 text-xs text-warning">
          <ShieldQuestion className="size-3.5 shrink-0" aria-hidden />
          {copy.coding.waitingForApproval}
        </span>
        <div className="flex items-center gap-2">
          <DropdownMenu>
            <DropdownMenuTrigger
              render={
                <Button
                  size="icon-sm"
                  variant="ghost"
                  className="pointer-coarse:size-11"
                  disabled={!!busy}
                  aria-label={copy.coding.moreAnswers}
                />
              }
            >
              <Ellipsis aria-hidden />
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end">
              <DropdownMenuItem className="pointer-coarse:min-h-11" onClick={onDeclineWithFeedback}>
                {copy.coding.declineWithFeedback}
              </DropdownMenuItem>
              {canCancel ? (
                <DropdownMenuItem className="pointer-coarse:min-h-11" onClick={onDismiss}>
                  {copy.request.dismiss}
                </DropdownMenuItem>
              ) : null}
            </DropdownMenuContent>
          </DropdownMenu>
          <Button
            size="sm"
            variant="outline"
            className="pointer-coarse:min-h-11"
            disabled={!!busy}
            onClick={onDecline}
          >
            {copy.coding.decline}
          </Button>
          <Button
            size="sm"
            className="pointer-coarse:min-h-11"
            disabled={!!busy}
            onClick={onApprove}
          >
            {copy.coding.approve}
          </Button>
        </div>
      </div>
      {feedback || error || note ? (
        <div className="mt-2 space-y-2">
          {feedback}
          {error ? <p className="text-xs text-destructive">{error}</p> : null}
          {note ? <p className="text-xs text-muted-foreground">{note}</p> : null}
        </div>
      ) : null}
    </section>
  )
}
