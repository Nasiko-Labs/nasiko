/**
 * shadcn's Trace (AI Elements: Reasoning, Chain of Thought, Tool, Subagent, Plan are built on it): quiet lines of what an
 * agent did, muted until hovered, the title shimmering while it runs, a failed one in the destructive tone, a pending one
 * faded; a line with more to say opens onto it, indented under a hairline. Adapted to this app: rows keep the 32 px /
 * 44 px touch height, the focus ring is the app's one style, and the chevron is lucide's.
 */
import * as React from 'react'
import { ChevronRight } from 'lucide-react'

import { cn } from '../lib/utils'
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from './collapsible'

const FOCUS =
  'outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background'

function Trace({ className, ...props }: React.ComponentProps<'div'>) {
  return (
    <div data-slot="trace" className={cn('flex w-full min-w-0 flex-col', className)} {...props} />
  )
}

type TraceStatus = 'running' | 'error' | 'pending'

function TraceLine({
  className,
  status,
  ...props
}: React.ComponentProps<'span'> & { status?: TraceStatus }) {
  return (
    <span
      data-slot="trace-line"
      data-status={status}
      className={cn(
        'flex min-h-8 w-fit max-w-full min-w-0 items-center gap-2 text-sm text-muted-foreground transition-colors pointer-coarse:min-h-11 in-[button:hover]:text-foreground motion-reduce:transition-none data-[status=error]:text-destructive data-[status=error]:in-[button:hover]:text-destructive data-[status=pending]:opacity-60 data-[status=running]:*:data-[slot=trace-title]:shimmer',
        className,
      )}
      {...props}
    />
  )
}

function TraceIcon({ className, ...props }: React.ComponentProps<'span'>) {
  return (
    <span
      data-slot="trace-icon"
      aria-hidden="true"
      className={cn(
        'flex size-4 shrink-0 items-center justify-center [&_svg]:pointer-events-none [&_svg:not([class*=size-])]:size-4',
        className,
      )}
      {...props}
    />
  )
}

function TraceTitle({ className, ...props }: React.ComponentProps<'span'>) {
  return <span data-slot="trace-title" className={cn('min-w-0 truncate', className)} {...props} />
}

function TraceDescription({ className, ...props }: React.ComponentProps<'span'>) {
  return (
    <span
      data-slot="trace-description"
      className={cn('shrink-0 text-xs text-muted-foreground tabular-nums', className)}
      {...props}
    />
  )
}

function TraceCollapsible({ className, ...props }: React.ComponentProps<typeof Collapsible>) {
  return (
    <Collapsible
      data-slot="trace-collapsible"
      className={cn('flex w-full min-w-0 flex-col', className)}
      {...props}
    />
  )
}

function TraceCollapsibleTrigger({
  className,
  children,
  ...props
}: React.ComponentProps<typeof CollapsibleTrigger>) {
  return (
    <CollapsibleTrigger
      data-slot="trace-collapsible-trigger"
      className={cn(
        'group/trace flex w-fit max-w-full min-w-0 cursor-pointer items-center gap-1 rounded-md text-left text-muted-foreground transition-colors hover:text-foreground motion-reduce:transition-none has-[[data-status=error]]:text-destructive',
        FOCUS,
        className,
      )}
      {...props}
    >
      {children}
      <TraceIcon className="transition-transform group-data-panel-open/trace:rotate-90 motion-reduce:transition-none">
        <ChevronRight />
      </TraceIcon>
    </CollapsibleTrigger>
  )
}

function TraceCollapsibleContent({
  className,
  children,
  ...props
}: React.ComponentProps<typeof CollapsibleContent>) {
  return (
    <CollapsibleContent
      data-slot="trace-collapsible-content"
      className="h-(--collapsible-panel-height) min-w-0 overflow-hidden transition-[height] duration-200 ease-out data-ending-style:h-0 data-starting-style:h-0 motion-reduce:transition-none"
      {...props}
    >
      <div
        data-slot="trace-collapsible-content-inner"
        className={cn(
          'mb-1 ml-[calc(--spacing(2)-1px)] min-w-0 border-l pr-1 pl-4 text-sm leading-relaxed wrap-break-word',
          className,
        )}
      >
        {children}
      </div>
    </CollapsibleContent>
  )
}

export {
  Trace,
  TraceLine,
  TraceIcon,
  TraceTitle,
  TraceDescription,
  TraceCollapsible,
  TraceCollapsibleTrigger,
  TraceCollapsibleContent,
  type TraceStatus,
}
