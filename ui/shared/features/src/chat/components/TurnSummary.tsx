/**
 * What a harness turn did, once it is over: the files it changed and the commands it ran. For `auto`, where
 * nobody was asked about each step, so this is how a person finds out what happened.
 */
import { CircleAlert } from 'lucide-react'
import type { TurnSummaryData } from '../codingSummary'
import { copy } from '../copy'
import { keyed } from '../keyed'

/** Files and commands named before "…and N more". */
const LISTED = 10

export function TurnSummary({ summary }: { summary: TurnSummaryData }) {
  const files = keyed(summary.files.slice(0, LISTED), 'f')
  const commands = keyed(summary.commands.slice(0, LISTED), 'c')
  return (
    <section
      aria-label={copy.coding.summary}
      className="space-y-3 rounded-lg border bg-muted/20 p-3 text-sm"
      data-testid="turn-summary"
    >
      <h3 className="font-medium">{copy.coding.summary}</h3>
      <div className="space-y-1">
        <p>{copy.coding.summaryFiles(summary.files.length, summary.added, summary.removed)}</p>
        {files.length ? (
          <ul className="space-y-0.5 font-mono text-xs">
            {files.map((file) => (
              <li key={file.key} className="flex gap-2">
                <span className="min-w-0 flex-1 break-all">{file.path}</span>
                <span className="shrink-0 tabular-nums">
                  <span className="text-success">+{file.added}</span>{' '}
                  <span className="text-destructive">−{file.removed}</span>
                </span>
              </li>
            ))}
            {summary.files.length > LISTED ? (
              <li className="font-sans text-muted-foreground">
                {copy.coding.summaryMore(summary.files.length - LISTED)}
              </li>
            ) : null}
          </ul>
        ) : null}
      </div>
      <div className="space-y-1">
        <p>{copy.coding.summaryCommands(summary.commands.length, summary.failedCommands)}</p>
        {commands.length ? (
          <ul className="space-y-0.5 font-mono text-xs">
            {commands.map((command) => (
              <li key={command.key} className="flex items-start gap-1.5">
                {command.failed ? (
                  <>
                    <CircleAlert
                      className="mt-0.5 size-3.5 shrink-0 text-destructive"
                      aria-hidden
                    />
                    <span className="sr-only">{copy.coding.status.failed}: </span>
                  </>
                ) : null}
                <span className="min-w-0 break-all">{command.text}</span>
              </li>
            ))}
            {summary.commands.length > LISTED ? (
              <li className="font-sans text-muted-foreground">
                {copy.coding.summaryMore(summary.commands.length - LISTED)}
              </li>
            ) : null}
          </ul>
        ) : null}
      </div>
      <p className="text-xs text-muted-foreground">
        {copy.coding.summaryCalls(summary.calls, summary.failedCalls)}
      </p>
    </section>
  )
}
