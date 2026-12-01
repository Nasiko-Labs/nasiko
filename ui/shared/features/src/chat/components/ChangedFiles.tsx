/**
 * The files a harness turn changed, as git sees them against `HEAD` after each edit (the server's `changes`
 * events, merged by path): each file with its kind of change and its +/- counts, opening onto its diff. Shown
 * open in `auto_edit` (where edits run without asking, so this is how a person sees them) and closed in `auto`,
 * where the turn summary names them.
 */
import { ChevronDown } from 'lucide-react'
import { Badge } from '@nasiko/ui/primitives/badge'
import { Button } from '@nasiko/ui/primitives/button'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@nasiko/ui/primitives/collapsible'
import type { FileDiff } from '../codingEvents'
import { copy } from '../copy'
import { FileDiffView } from './FileDiffView'

function ChangedFile({ file }: { file: FileDiff }) {
  return (
    <Collapsible className="rounded-md border bg-background/40" data-testid="changed-file">
      <CollapsibleTrigger
        render={
          <Button
            variant="ghost"
            className="h-auto min-h-11 w-full justify-start gap-2 rounded-md px-2 py-1.5 text-left"
          />
        }
      >
        <Badge variant="muted">{copy.coding.op[file.op] ?? file.op}</Badge>
        <span className="min-w-0 flex-1 truncate font-mono text-xs">{file.path}</span>
        <span className="flex shrink-0 gap-2 text-xs tabular-nums">
          <span className="sr-only">{copy.coding.linesAdded(file.added)}</span>
          <span className="text-success" aria-hidden>
            +{file.added}
          </span>
          <span className="sr-only">{copy.coding.linesRemoved(file.removed)}</span>
          <span className="text-destructive" aria-hidden>
            −{file.removed}
          </span>
        </span>
        <ChevronDown className="size-4 shrink-0 text-muted-foreground" aria-hidden />
      </CollapsibleTrigger>
      <CollapsibleContent>
        <div className="border-t p-2">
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
  return (
    <section aria-label={copy.coding.changedFiles} data-testid="changed-files">
      <Collapsible defaultOpen={defaultOpen} className="rounded-lg border bg-muted/20 text-sm">
        <CollapsibleTrigger
          render={
            <Button
              variant="ghost"
              className="h-auto min-h-11 w-full justify-start gap-2 rounded-lg px-3 py-2 text-left"
            />
          }
        >
          <span className="font-medium">{copy.coding.changedFiles}</span>
          <span className="flex-1 text-xs font-normal text-muted-foreground tabular-nums">
            {copy.coding.changedFilesTotal(files.length, added, removed)}
          </span>
          <ChevronDown className="size-4 shrink-0 text-muted-foreground" aria-hidden />
        </CollapsibleTrigger>
        <CollapsibleContent>
          <ul className="space-y-2 border-t p-3">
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
