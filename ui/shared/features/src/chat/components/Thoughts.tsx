/**
 * What the agent thought aloud, folded away until opened: it is context, not the answer. "Thinking" (shimmering) while
 * the turn runs, "Thought" once it is over. AI Elements' Reasoning, on the shared `Trace`.
 */
import { Brain } from 'lucide-react'
import {
  TraceCollapsible,
  TraceCollapsibleContent,
  TraceCollapsibleTrigger,
  TraceIcon,
  TraceLine,
  TraceTitle,
} from '@nasiko/ui/primitives/trace'
import { copy } from '../copy'

export function Thoughts({ text, running = false }: { text: string; running?: boolean }) {
  if (!text.trim()) return null
  return (
    <TraceCollapsible data-testid="thoughts">
      <TraceCollapsibleTrigger>
        <TraceLine status={running ? 'running' : undefined}>
          <TraceIcon>
            <Brain />
          </TraceIcon>
          <TraceTitle>{running ? copy.coding.thinking : copy.coding.thought}</TraceTitle>
        </TraceLine>
      </TraceCollapsibleTrigger>
      <TraceCollapsibleContent className="max-h-64 overflow-auto text-xs whitespace-pre-wrap text-muted-foreground">
        {text}
      </TraceCollapsibleContent>
    </TraceCollapsible>
  )
}
