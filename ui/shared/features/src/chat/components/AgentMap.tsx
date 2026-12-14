/**
 * A coding session's agent map, beside the composer: a chip saying how many subagents its turns started, how many
 * commands its agents left running in the background, and how many still work ("3 agents · 1 command · 2 running"),
 * hidden while there are none. It opens the map (`AgentMapPanel`, loaded the first time it opens). On a wide screen the
 * list is a panel anchored on the chip, and an agent opened from it (its details, then its transcript) is a large
 * overlay over the page, to read at length, which a button makes full screen; All agents goes back to the list. On a
 * narrow screen every view is one sheet (as the Files panel's sheet). The entries
 * are the page's (`agentMap.ts`), read from the same state as each turn's own subagent rows, so the two always agree.
 */
import { Bot, Loader2, Maximize2, Minimize2, X } from 'lucide-react'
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
import { Dialog, DialogClose, DialogContent } from '@nasiko/ui/primitives/dialog'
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

/** From this width the map is a panel anchored on its chip, and an agent an overlay; below, a sheet. */
const ANCHORED_FROM = '(min-width: 640px)'

/** Which of the map's views shows: the list, an agent's details, or its transcript. */
export type MapView =
  { kind: 'list' } | { kind: 'detail'; key: string } | { kind: 'transcript'; key: string }

/** The map's view, held by the map so the anchored list and the overlay show one place between them. */
export interface MapNav {
  view: MapView
  /** The row an agent was opened from: focus goes back to it on the way back to the list. */
  cameFrom: string | null
  open(key: string): void
  go(view: MapView): void
}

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
  /** Each time the map opens: what it lists may be read again then (an OpenCode session's ports). */
  onOpen?: () => void
  /** The map's heading, which takes focus when it opens (set by the map; the panel draws it). */
  headingRef?: RefObject<HTMLHeadingElement | null>
  /** What ends each view's header: the anchored panel's close, and the overlay's full-screen and close. */
  closeButton?: ReactNode
  /** The map's view (set by the map). */
  nav?: MapNav
  /** Drawn in the overlay: larger type and more room. */
  roomy?: boolean
}

const LIST: MapView = { kind: 'list' }

const ICON_BUTTON = 'shrink-0 text-muted-foreground pointer-coarse:size-11'

export function AgentMap(props: AgentMapProps) {
  const anchored = useMediaQuery(ANCHORED_FROM)
  const [open, setOpen] = useState(false)
  const [view, setView] = useState<MapView>(LIST)
  const [cameFrom, setCameFrom] = useState<string | null>(null)
  const [full, setFull] = useState(false)
  const headingRef = useRef<HTMLHeadingElement>(null)
  const chipRef = useRef<HTMLButtonElement>(null)
  const overlayRef = useRef<HTMLDivElement>(null)
  const listRef = useRef<HTMLDivElement>(null)
  /** The overlay is closing back to the list, which focuses the agent's row: the overlay gives focus to nothing. */
  const toList = useRef(false)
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
  const openMap = () => {
    setOpen(true)
    props.onOpen?.()
  }
  const close = () => {
    setOpen(false)
    setView(LIST)
    setCameFrom(null)
    setFull(false)
  }
  const nav: MapNav = {
    view,
    cameFrom,
    open: (key) => {
      setCameFrom(key)
      setView({ kind: 'detail', key })
    },
    go: (next) => {
      if (next.kind === 'list') toList.current = true
      setView(next)
    },
  }
  const counts = agentCounts(props.entries)
  const text = chipText(counts)
  const working = counts.running + counts.asking > 0
  const Icon = working ? Loader2 : Bot
  const chip = (
    <Button
      ref={chipRef}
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
  const panel = (closeButton?: ReactNode, roomy?: boolean) => {
    const own = { ...props, headingRef, closeButton, nav, roomy }
    return Panel ? <Panel {...own} /> : <DeferredPanel {...own} />
  }
  if (anchored) {
    const opened = view.kind === 'list' ? undefined : props.entries.find((e) => e.key === view.key)
    return (
      <>
        {/* Modal: while it is open the conversation behind does not scroll, so the map never floats over a page that
            moved; a click outside or Esc closes it. */}
        <Popover
          open={open && view.kind === 'list'}
          onOpenChange={(next) => (next ? openMap() : close())}
          modal
        >
          <PopoverTrigger render={chip}>{face}</PopoverTrigger>
          <PopoverContent
            side="top"
            align="start"
            ref={listRef}
            // Back from an agent, its row takes focus; opened from the chip, the heading.
            initialFocus={() =>
              (cameFrom
                ? [
                    ...(listRef.current?.querySelectorAll<HTMLElement>('[data-agent-key]') ?? []),
                  ].find((row) => row.dataset.agentKey === cameFrom)
                : headingRef.current) ?? true
            }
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
                    className={ICON_BUTTON}
                    aria-label={agentCopy.agentMap.close}
                    data-testid="agent-map-close"
                  />
                }
              >
                <X aria-hidden />
              </PopoverClose>,
            )}
            {/* The panel is modal: the page's announcer is hidden while it is open. */}
            <ModalAnnouncer />
          </PopoverContent>
        </Popover>
        <Dialog open={open && !!opened} onOpenChange={(next) => (next ? undefined : close())}>
          <DialogContent
            ref={overlayRef}
            showCloseButton={false}
            aria-label={opened?.card.title ?? agentCopy.agentMap.title}
            initialFocus={() =>
              overlayRef.current?.querySelector<HTMLElement>('h2[tabindex="-1"]') ?? true
            }
            finalFocus={() => {
              const back = toList.current
              toList.current = false
              return back ? false : chipRef.current
            }}
            className={cn(
              'flex flex-col gap-0 overflow-hidden p-0',
              full
                ? // The whole window, its text in a readable column: the body's sides take what is left over.
                  'top-0 left-0 h-dvh max-h-dvh w-dvw max-w-none translate-x-0 translate-y-0 rounded-none border-0 sm:max-w-none [&_[data-slot=agent-map-body]]:px-[max(1.5rem,calc((100%-56rem)/2))]'
                : 'max-h-[calc(100dvh-4rem)] sm:max-w-3xl',
            )}
            data-testid="agent-map"
            data-full={full || undefined}
          >
            {panel(
              <span className="flex shrink-0 items-center gap-1">
                <Button
                  type="button"
                  size="icon-sm"
                  variant="ghost"
                  className={ICON_BUTTON}
                  aria-label={
                    full ? agentCopy.agentMap.exitFullScreen : agentCopy.agentMap.fullScreen
                  }
                  aria-pressed={full}
                  onClick={() => setFull(!full)}
                  data-testid="agent-map-full-screen"
                >
                  {full ? <Minimize2 aria-hidden /> : <Maximize2 aria-hidden />}
                </Button>
                <DialogClose
                  render={
                    <Button
                      type="button"
                      size="icon-sm"
                      variant="ghost"
                      className={ICON_BUTTON}
                      aria-label={agentCopy.agentMap.close}
                      data-testid="agent-map-close"
                    />
                  }
                >
                  <X aria-hidden />
                </DialogClose>
              </span>,
              true,
            )}
            <ModalAnnouncer />
          </DialogContent>
        </Dialog>
      </>
    )
  }
  return (
    <Sheet open={open} onOpenChange={(next) => (next ? openMap() : close())}>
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
