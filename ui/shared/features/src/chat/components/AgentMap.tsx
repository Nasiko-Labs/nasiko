/**
 * A coding session's agent map, beside the composer: a chip saying how many subagents its turns started and how many
 * still work ("3 agents · 2 running"), hidden while there are none. It opens the map (`AgentMapPanel`, loaded the first
 * time it opens): a panel anchored on the chip, or a sheet on a narrow screen (as the Files panel's sheet). The entries
 * are the page's (`agentMap.ts`), read from the same state as each turn's own subagent rows, so the two always agree.
 */
import { Bot, Loader2, X } from 'lucide-react'
import {
  useEffect,
  useRef,
  useState,
  type ComponentType,
  type ReactNode,
  type RefObject,
} from 'react'
import { deferred } from '@nasiko/app-core/deferred'
import { Button } from '@nasiko/ui/primitives/button'
import {
  Popover,
  PopoverClose,
  PopoverContent,
  PopoverTrigger,
} from '@nasiko/ui/primitives/popover'
import { Sheet, SheetContent, SheetTitle, SheetTrigger } from '@nasiko/ui/primitives/sheet'
import { useMediaQuery } from '@nasiko/ui/lib/useMediaQuery'
import { cn } from '@nasiko/ui/lib/utils'
import { agentCounts, chipText, type AgentEntry } from '../agentMap'
import { agentCopy } from '../coding/agentCopy'
import { ModalAnnouncer } from './StatusAnnouncer'

/** The map's body: its own chunk, fetched once the chip shows, so it is there when the map first opens. */
const loadPanel = () => import('./AgentMapPanel').then((m) => m.AgentMapPanel)
/** The body while its chunk is still on its way (a click faster than the fetch). */
const DeferredPanel = deferred(loadPanel)

/** From this width the map is a panel anchored on its chip; below, a sheet. */
const ANCHORED_FROM = '(min-width: 640px)'

export interface AgentMapProps {
  sessionId: string
  entries: readonly AgentEntry[]
  /** Whether its subagents' transcripts can be read (OpenCode keeps none). */
  transcripts: boolean
  /** Stop every agent still at work, while a background phase this page follows runs; resolves to what to say. */
  onStopAll?: () => Promise<string>
  /** Stop all was asked and the phase has not said the agents stopped yet. */
  stoppingAll?: boolean
  /** Why the session's background phase ended, once it has. */
  ended?: string | null
  /** The map's heading, which takes focus when it opens (set by the map; the panel draws it). */
  headingRef?: RefObject<HTMLHeadingElement | null>
  /** A close button for the end of each view's header (the anchored panel's; the phone sheet draws its own). */
  closeButton?: ReactNode
}

export function AgentMap(props: AgentMapProps) {
  const anchored = useMediaQuery(ANCHORED_FROM)
  const [open, setOpen] = useState(false)
  const headingRef = useRef<HTMLHeadingElement>(null)
  // Loaded before it is opened, so the map opens whole and its heading takes focus at once.
  const [Panel, setPanel] = useState<ComponentType<AgentMapProps> | null>(null)
  const shown = props.entries.length > 0
  useEffect(() => {
    // A chunk that fails to load here is tried again when the map opens (`DeferredPanel`).
    if (shown)
      void loadPanel().then(
        (loaded) => setPanel(() => loaded),
        () => undefined,
      )
  }, [shown])
  if (!shown) return null
  const counts = agentCounts(props.entries)
  const text = chipText(counts)
  const working = counts.running + counts.asking > 0
  const Icon = working ? Loader2 : Bot
  const chip = (
    <Button
      type="button"
      size="sm"
      variant="outline"
      aria-label={agentCopy.agentMap.chipLabel(text)}
      data-testid="agent-map-chip"
      className="h-8 max-w-full min-w-0 gap-1.5 rounded-full px-2.5 font-normal pointer-coarse:min-h-11"
    />
  )
  const face = (
    <>
      <Icon
        aria-hidden
        className={cn(
          'size-3.5 shrink-0',
          working ? 'animate-spin text-info motion-reduce:animate-none' : 'text-muted-foreground',
        )}
      />
      <span className="truncate tabular-nums">{text}</span>
    </>
  )
  const panel = (closeButton?: ReactNode) =>
    Panel ? (
      <Panel {...props} headingRef={headingRef} closeButton={closeButton} />
    ) : (
      <DeferredPanel {...props} headingRef={headingRef} closeButton={closeButton} />
    )
  if (anchored)
    return (
      // Modal: while it is open the conversation behind does not scroll, so the map never floats over a page that moved;
      // a click outside or Esc closes it.
      <Popover open={open} onOpenChange={setOpen} modal>
        <PopoverTrigger render={chip}>{face}</PopoverTrigger>
        <PopoverContent
          side="top"
          align="start"
          initialFocus={headingRef}
          aria-label={agentCopy.agentMap.title}
          // At most 36rem tall: a panel above its chip, never a full-height column over the page.
          className="flex max-h-[min(var(--available-height),36rem)] w-96 max-w-(--available-width) flex-col p-0"
          data-testid="agent-map"
        >
          {panel(
            <PopoverClose
              render={
                <Button
                  type="button"
                  size="icon-sm"
                  variant="ghost"
                  className="shrink-0 text-muted-foreground pointer-coarse:size-11"
                  aria-label={agentCopy.agentMap.close}
                  data-testid="agent-map-close"
                />
              }
            >
              <X aria-hidden />
            </PopoverClose>,
          )}
        </PopoverContent>
      </Popover>
    )
  return (
    <Sheet open={open} onOpenChange={setOpen}>
      <SheetTrigger render={chip}>{face}</SheetTrigger>
      <SheetContent
        side="right"
        initialFocus={headingRef}
        className="w-full gap-0 p-0 sm:max-w-sheet"
        data-testid="agent-map"
      >
        <SheetTitle className="sr-only">{agentCopy.agentMap.title}</SheetTitle>
        {/* The sheet's close button sits top-right: the map starts below it. */}
        <div className="flex min-h-0 flex-1 flex-col pt-10">{panel()}</div>
        {/* The sheet is modal: the page's announcer is hidden while it is open. */}
        <ModalAnnouncer />
      </SheetContent>
    </Sheet>
  )
}
