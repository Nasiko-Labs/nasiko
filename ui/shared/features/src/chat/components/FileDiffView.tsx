/**
 * One file's change from a harness session's `diff` view: what kind of change, which file, how many
 * lines, then its hunks as + and − lines. The server marks a diff `exact: false` when the agent gave
 * no line numbers (an edit that sent only the changed snippet), and `truncated` when it cut the hunks
 * to keep the event small.
 */
import { Badge } from '@nasiko/ui/primitives/badge'
import { cn } from '@nasiko/ui/lib/utils'
import type { FileDiff } from '../codingEvents'
import { copy } from '../copy'
import { keyed } from '../keyed'

const LINE_CLASS = {
  add: 'bg-success/10 text-success',
  del: 'bg-destructive/10 text-destructive',
  ctx: 'text-muted-foreground',
} as const
const LINE_MARK = { add: '+', del: '−', ctx: ' ' } as const

export function FileDiffView({ file }: { file: FileDiff }) {
  const hunks = keyed(file.hunks, 'h')
  return (
    <div className="rounded-md border bg-muted/20 text-xs" data-testid="file-diff">
      <div className="flex flex-wrap items-center gap-x-2 gap-y-1 border-b px-2 py-1.5">
        <Badge variant="muted">{copy.coding.op[file.op] ?? file.op}</Badge>
        <span className="min-w-0 font-mono break-all">{file.path}</span>
        {file.old_path ? (
          <span className="text-muted-foreground">{copy.coding.movedFrom(file.old_path)}</span>
        ) : null}
        <span className="ml-auto flex gap-2 tabular-nums">
          <span className="sr-only">{copy.coding.linesAdded(file.added)}</span>
          <span className="text-success" aria-hidden>
            +{file.added}
          </span>
          <span className="sr-only">{copy.coding.linesRemoved(file.removed)}</span>
          <span className="text-destructive" aria-hidden>
            −{file.removed}
          </span>
        </span>
      </div>
      {hunks.length ? (
        <pre className="max-h-64 overflow-auto py-1 font-mono leading-5">
          {hunks.map((hunk) => (
            <span key={hunk.key} className="block">
              {hunk.old_start != null && hunk.new_start != null ? (
                <span className="block px-2 text-muted-foreground">
                  @@ −{hunk.old_start} +{hunk.new_start} @@
                </span>
              ) : null}
              {keyed(hunk.lines, `${hunk.key}l`).map((line) => (
                <span
                  key={line.key}
                  className={cn('block px-2 break-all whitespace-pre-wrap', LINE_CLASS[line.t])}
                >
                  {LINE_MARK[line.t]}
                  {line.s}
                </span>
              ))}
            </span>
          ))}
        </pre>
      ) : (
        <p className="px-2 py-1.5 text-muted-foreground">{copy.coding.noChange}</p>
      )}
      {!file.exact ? (
        <p className="border-t px-2 py-1 text-muted-foreground">
          {copy.coding.approximatePosition}
        </p>
      ) : null}
      {file.truncated ? (
        <p className="border-t px-2 py-1 text-muted-foreground">{copy.coding.changeCut}</p>
      ) : null}
    </div>
  )
}
