/**
 * What the agent thought aloud, folded away until opened: it is context, not the answer.
 */
import { Brain, ChevronDown } from 'lucide-react'
import { Button } from '@nasiko/ui/primitives/button'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@nasiko/ui/primitives/collapsible'
import { copy } from '../copy'

export function Thoughts({ text }: { text: string }) {
  if (!text.trim()) return null
  return (
    <Collapsible className="rounded-md border bg-muted/20 text-xs" data-testid="thoughts">
      <CollapsibleTrigger
        render={
          <Button
            variant="ghost"
            className="h-auto min-h-11 w-full justify-start gap-2 rounded-md px-3 py-2 text-left"
          />
        }
      >
        <Brain className="size-4 shrink-0 text-muted-foreground" aria-hidden />
        <span className="flex-1 font-medium">{copy.coding.thinking}</span>
        <ChevronDown className="size-4 shrink-0 text-muted-foreground" aria-hidden />
      </CollapsibleTrigger>
      <CollapsibleContent>
        <p className="max-h-64 overflow-auto border-t px-3 py-2 whitespace-pre-wrap text-muted-foreground">
          {text}
        </p>
      </CollapsibleContent>
    </Collapsible>
  )
}
