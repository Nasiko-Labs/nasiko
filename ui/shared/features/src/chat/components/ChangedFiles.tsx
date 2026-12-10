/**
 * The files a harness turn changed, as git sees them against `HEAD` after each edit (the server's `changes`
 * events, merged by path): each file, relative to the workspace, with its kind of change and its "+12 −3" counts,
 * opening onto its diff. Shown open after the turn's work log, inside the fold under its timer row. In a workspace that
 * is no git repository the files are the agent's own diffs (`source: agent`, with no whole-diff link), and a quiet line
 * says so.
 */
import { ChevronRight } from 'lucide-react'
import { Badge } from '@nasiko/ui/primitives/badge'
import { Button } from '@nasiko/ui/primitives/button'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@nasiko/ui/primitives/collapsible'
import type { FileDiff } from '../codingEvents'
import { inWorkspace } from '../codingLog'
import { copy } from '../copy'
import { FileDiffView } from './FileDiffView'

const CHEVRON =
  'size-4 shrink-0 text-muted-foreground transition-transform group-data-panel-open/row:rotate-90 motion-reduce:transition-none'

/** "+12 −3" in the success and destructive text colours, said in words to a screen reader. */
function LineCounts({ added, removed }: { added: number; removed: number }) {
  return (
    <span className="flex shrink-0 gap-1.5 font-mono text-xs tabular-nums">
      <span className="sr-only">
        {copy.coding.linesAdded(added)}, {copy.coding.linesRemoved(removed)}
      </span>
      <span className="text-success" aria-hidden>
        +{added}
      </span>
      <span className="text-destructive" aria-hidden>
        −{removed}
      </span>
    </span>
  )
}

function ChangedFile({ file }: { file: FileDiff }) {
  return (
    <Collapsible data-testid="changed-file">
      <CollapsibleTrigger
        render={
          <Button
            variant="ghost"
            className="group/row h-auto min-h-8 w-full justify-start gap-2 rounded-md px-2 py-1 text-left font-normal pointer-coarse:min-h-11"
          />
        }
      >
        <Badge variant="muted">{copy.coding.op[file.op] ?? file.op}</Badge>
        <span className="min-w-0 flex-1 truncate font-mono text-xs">{inWorkspace(file.path)}</span>
        <LineCounts added={file.added} removed={file.removed} />
        <ChevronRight className={CHEVRON} aria-hidden />
      </CollapsibleTrigger>
      <CollapsibleContent>
        <div className="py-2 pl-2">
          <FileDiffView file={file} hideHeader />
        </div>
      </CollapsibleContent>
    </Collapsible>
  )
}

export function ChangedFiles({
  files,
  defaultOpen = true,
}: {
  files: FileDiff[]
  defaultOpen?: boolean
}) {
  if (!files.length) return null
  const added = files.reduce((sum, file) => sum + file.added, 0)
  const removed = files.reduce((sum, file) => sum + file.removed, 0)
  const fromAgent = files.every((file) => file.source === 'agent')
  return (
    <section aria-label={copy.coding.changedFiles} data-testid="changed-files">
      <Collapsible defaultOpen={defaultOpen} className="rounded-lg border bg-card text-sm">
        <CollapsibleTrigger
          render={
            <Button
              variant="ghost"
              className="group/row h-auto min-h-8 w-full justify-start gap-2 rounded-lg px-3 py-1.5 text-left pointer-coarse:min-h-11"
            />
          }
        >
          <span className="font-medium">{copy.coding.changedFiles}</span>
          <span className="flex-1 text-xs font-normal text-muted-foreground">
            {copy.coding.filesCount(files.length)}
          </span>
          <LineCounts added={added} removed={removed} />
          <ChevronRight className={CHEVRON} aria-hidden />
        </CollapsibleTrigger>
        {fromAgent ? (
          <p className="px-3 pb-1.5 text-xs text-muted-foreground" data-testid="changes-from-agent">
            {copy.coding.changesFromAgent}
          </p>
        ) : null}
        <CollapsibleContent>
          <ul className="space-y-0.5 border-t p-1.5">
            {files.map((file) => (
              <li key={file.path}>
                <ChangedFile file={file} />
              </li>
            ))}
          </ul>
        </CollapsibleContent>
      </Collapsible>
    </section>
  )
}
