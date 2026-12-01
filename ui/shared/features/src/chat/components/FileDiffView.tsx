/**
 * One file's change from a harness session: what kind of change, which file, how many lines, then its hunks as
 * + and − lines, unified or side by side (a per-file toggle, unified first). The server marks a diff
 * `exact: false` when the agent gave no line numbers (an edit that sent only the changed snippet), and
 * `truncated` when it cut the hunks to keep the event small.
 */
import { useState } from 'react'
import { Badge } from '@nasiko/ui/primitives/badge'
import { ToggleGroup, ToggleGroupItem } from '@nasiko/ui/primitives/toggle-group'
import { cn } from '@nasiko/ui/lib/utils'
import type { FileDiff } from '../codingEvents'
import { copy } from '../copy'
import { splitRows, type DiffLine } from '../diffRows'
import { keyed } from '../keyed'

type Layout = 'unified' | 'split'

const LINE_CLASS = {
  add: 'bg-success/10 text-success',
  del: 'bg-destructive/10 text-destructive',
  ctx: 'text-muted-foreground',
} as const
const LINE_MARK = { add: '+', del: '−', ctx: ' ' } as const

function HunkHeader({ hunk }: { hunk: FileDiff['hunks'][number] }) {
  if (hunk.old_start == null || hunk.new_start == null) return null
  return (
    <span className="block px-2 text-muted-foreground">
      @@ −{hunk.old_start} +{hunk.new_start} @@
    </span>
  )
}

function Line({ line }: { line: DiffLine }) {
  return (
    <span className={cn('block px-2 break-all whitespace-pre-wrap', LINE_CLASS[line.t])}>
      {LINE_MARK[line.t]}
      {line.s}
    </span>
  )
}

/** One side of a split row: a line, or an empty cell where the other side has the only change. */
function Cell({ line, side }: { line?: DiffLine; side: 'left' | 'right' }) {
  return (
    <span
      className={cn(
        'block min-w-0 px-2 break-all whitespace-pre-wrap',
        side === 'right' && 'border-l',
        line ? LINE_CLASS[line.t] : 'bg-muted/30',
      )}
    >
      {line ? `${LINE_MARK[line.t]}${line.s}` : ' '}
    </span>
  )
}

function Hunks({ hunks, layout }: { hunks: FileDiff['hunks']; layout: Layout }) {
  const keyedHunks = keyed(hunks, 'h')
  return (
    <pre
      className="max-h-64 overflow-auto py-1 font-mono leading-5"
      data-testid={layout === 'split' ? 'diff-split' : 'diff-unified'}
    >
      {layout === 'split' ? (
        <span className="sr-only">
          {copy.coding.before} | {copy.coding.after}
        </span>
      ) : null}
      {keyedHunks.map((hunk) => (
        <span key={hunk.key} className="block">
          <HunkHeader hunk={hunk} />
          {layout === 'split'
            ? keyed(splitRows(hunk.lines), `${hunk.key}r`).map((row) => (
                <span key={row.key} className="grid grid-cols-2">
                  <Cell line={row.left} side="left" />
                  <Cell line={row.right} side="right" />
                </span>
              ))
            : keyed(hunk.lines, `${hunk.key}l`).map((line) => <Line key={line.key} line={line} />)}
        </span>
      ))}
    </pre>
  )
}

export function FileDiffView({
  file,
  hideHeader = false,
}: {
  file: FileDiff
  /** The caller already names the file and its counts (a row that opens onto this diff). */
  hideHeader?: boolean
}) {
  const [layout, setLayout] = useState<Layout>('unified')
  const hasLines = file.hunks.length > 0
  const toggle = hasLines ? (
    <ToggleGroup
      variant="outline"
      size="sm"
      value={[layout]}
      onValueChange={(values) => {
        const next = values[0]
        if (next === 'unified' || next === 'split') setLayout(next)
      }}
      aria-label={copy.coding.diffLayout}
    >
      <ToggleGroupItem value="unified" aria-label={copy.coding.unified}>
        {copy.coding.unified}
      </ToggleGroupItem>
      <ToggleGroupItem value="split" aria-label={copy.coding.split}>
        {copy.coding.split}
      </ToggleGroupItem>
    </ToggleGroup>
  ) : null
  return (
    <div className="rounded-md border bg-muted/20 text-xs" data-testid="file-diff">
      <div className="flex flex-wrap items-center gap-x-2 gap-y-1 border-b px-2 py-1.5">
        {hideHeader ? null : (
          <>
            <Badge variant="muted">{copy.coding.op[file.op] ?? file.op}</Badge>
            <span className="min-w-0 font-mono break-all">{file.path}</span>
            {file.old_path ? (
              <span className="text-muted-foreground">{copy.coding.movedFrom(file.old_path)}</span>
            ) : null}
          </>
        )}
        <span className="ml-auto flex items-center gap-2">
          {toggle}
          {hideHeader ? null : (
            <span className="flex gap-2 tabular-nums">
              <span className="sr-only">{copy.coding.linesAdded(file.added)}</span>
              <span className="text-success" aria-hidden>
                +{file.added}
              </span>
              <span className="sr-only">{copy.coding.linesRemoved(file.removed)}</span>
              <span className="text-destructive" aria-hidden>
                −{file.removed}
              </span>
            </span>
          )}
        </span>
      </div>
      {hasLines ? (
        <Hunks hunks={file.hunks} layout={layout} />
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
