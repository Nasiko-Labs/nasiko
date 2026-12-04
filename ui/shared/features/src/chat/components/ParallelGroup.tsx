/**
 * The parallel tasks a `run_dynamic_workflow` call started, one lane each, under its tool row.
 * Regions differ by background only (no borders); a failed lane says so in its status word.
 */
import { Link } from '@tanstack/react-router'
import { fmtLatency } from '@nasiko/ui/lib/format'
import type { SubTask } from '../a2aReducer'
import { copy } from '../copy'
import { StepIcon } from './StepIcon'

const ICON: Record<SubTask['status'], 'running' | 'ok' | 'error'> = {
  started: 'running',
  working: 'running',
  awaiting_human: 'running',
  success: 'ok',
  failed: 'error',
}

export function ParallelGroup({ tasks, executionId }: { tasks: SubTask[]; executionId?: string }) {
  if (!tasks.length) return null
  const run = executionId || tasks.find((t) => t.executionId)?.executionId
  const runSearch = run ? { run } : undefined
  return (
    <div className="space-y-1.5 rounded-lg bg-muted p-2" data-testid="parallel-group">
      <div className="flex items-center justify-between gap-2 text-xs text-muted-foreground">
        <span>{copy.parallelAgents(tasks.length)}</span>
        {runSearch ? (
          <Link
            to="/workflows/runs"
            search={runSearch}
            className="text-primary-text underline-offset-2 hover:underline"
          >
            {copy.viewRun}
          </Link>
        ) : null}
      </div>
      <ul className="grid gap-1.5" aria-label={copy.parallelAgents(tasks.length)}>
        {tasks.map((t) => (
          <li key={t.stepIndex} className="rounded-md bg-card px-2 py-1.5 text-xs">
            <div className="flex items-center gap-2">
              <StepIcon status={ICON[t.status]} />
              <span className="min-w-0 flex-1 truncate font-medium">
                {t.agent || `#${t.stepIndex}`}
              </span>
              <span className="text-muted-foreground">{copy.subTaskStatus[t.status]}</span>
              {/* started/working frames carry zero totals: time and tokens show once the lane ends. */}
              {ICON[t.status] !== 'running' && t.durationMs ? (
                <span className="text-muted-foreground tabular-nums">
                  {fmtLatency(t.durationMs)}
                </span>
              ) : null}
              {/* The step's agent-call tokens are often unreported (0/0): show only real counts. */}
              {ICON[t.status] !== 'running' &&
              ((t.inputTokens ?? 0) > 0 || (t.outputTokens ?? 0) > 0) ? (
                <span className="text-muted-foreground tabular-nums">
                  {copy.subTaskTokens(t.inputTokens ?? 0, t.outputTokens ?? 0)}
                </span>
              ) : null}
            </div>
            {t.tools?.length ? (
              <div
                className="mt-1 truncate pl-6 font-mono text-[11px] text-muted-foreground"
                data-testid="lane-tools"
                title={copy.agentTools(t.tools)}
              >
                {copy.agentTools(t.tools)}
              </div>
            ) : null}
          </li>
        ))}
      </ul>
    </div>
  )
}
