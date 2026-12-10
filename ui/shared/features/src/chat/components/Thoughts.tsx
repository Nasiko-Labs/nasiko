/**
 * What the agent thought aloud, folded away until opened: it is context, not the answer. "Thinking" while the turn
 * runs, "Thought" once it is over.
 */
import { Brain, ChevronRight } from 'lucide-react'
import { Button } from '@nasiko/ui/primitives/button'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@nasiko/ui/primitives/collapsible'
import { copy } from '../copy'

export function Thoughts({ text, running = false }: { text: string; running?: boolean }) {
  if (!text.trim()) return null
  return (
    <Collapsible className="text-sm" data-testid="thoughts">
      <CollapsibleTrigger
        render={
          <Button
            variant="ghost"
            className="group/row h-auto min-h-8 w-full justify-start gap-2 rounded-md px-2 py-1 text-left font-normal pointer-coarse:min-h-11"
          />
        }
      >
        <Brain className="size-4 shrink-0 text-muted-foreground" aria-hidden />
        <span className="flex-1">{running ? copy.coding.thinking : copy.coding.thought}</span>
        <ChevronRight
          className="size-4 shrink-0 text-muted-foreground transition-transform group-data-panel-open/row:rotate-90 motion-reduce:transition-none"
          aria-hidden
        />
      </CollapsibleTrigger>
      <CollapsibleContent>
        <p className="ml-8 max-h-64 overflow-auto py-1 pr-2 text-xs whitespace-pre-wrap text-muted-foreground">
          {text}
        </p>
      </CollapsibleContent>
    </Collapsible>
  )
}
