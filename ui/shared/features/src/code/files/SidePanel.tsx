/**
 * A coding session's side panel, right of its conversation in the workspace (`CodeSessionPage`): tabs Files and
 * Preview (a placeholder until app previews exist, so the layout is final). From `INLINE_FROM_PX` it is a column with
 * a drag handle (the width and whether it is open are remembered per viewer, `prefs.ts`); below that it is a sheet the
 * header's button opens. Its state is the workspace's (`store.ts`), so closing or moving it never drops an edit, and
 * leaving the page with one unsaved asks first.
 */
import { AppWindow, FolderTree, PanelRightClose, PanelRightOpen, X } from 'lucide-react'
import { useEffect, useRef, useState, type ReactNode, type Ref, type RefObject } from 'react'
import { LeaveGuard } from '@nasiko/app-core/leave-guard'
import { Button } from '@nasiko/ui/primitives/button'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@nasiko/ui/primitives/tabs'
import { Tooltip, TooltipContent, TooltipTrigger } from '@nasiko/ui/primitives/tooltip'
import { cn } from '@nasiko/ui/lib/utils'
import { copy } from './copy'
import { FilesTab } from './FilesTab'
import { baseName } from './logic'
import { Centered, IconAction } from './parts'
import { writePanelPrefs, type PanelPrefs } from './prefs'
import { isDirty, useFiles, useFilesActions } from './store'
import { tuning } from './tuning'

export function SidePanel({
  sessionId,
  userId,
  repoName,
  onClose,
}: {
  sessionId: string
  userId: string
  repoName: string | null
  onClose(): void
}) {
  const tab = useFiles((s) => s.tab)
  const actions = useFilesActions()
  return (
    <Tabs
      value={tab}
      onValueChange={(v) => actions.setTab(v === 'preview' ? 'preview' : 'files')}
      className="flex h-full min-h-0 flex-col gap-0"
    >
      <div className="flex h-11 shrink-0 items-center gap-2 border-b border-border pr-1 pl-2">
        <TabsList variant="line" className="h-9">
          <TabsTrigger value="files" className="px-2.5">
            <FolderTree aria-hidden />
            {copy.tabs.files}
          </TabsTrigger>
          <TabsTrigger value="preview" className="px-2.5">
            <AppWindow aria-hidden />
            {copy.tabs.preview}
          </TabsTrigger>
        </TabsList>
        <span className="flex-1" />
        <IconAction label={copy.close} icon={X} onClick={onClose} />
      </div>
      <TabsContent value="files" className="flex min-h-0 flex-1 flex-col">
        <FilesTab sessionId={sessionId} userId={userId} repoName={repoName} />
      </TabsContent>
      <TabsContent value="preview" className="flex min-h-0 flex-1 flex-col">
        <Centered icon={AppWindow} title={copy.preview.title} body={copy.preview.body} />
      </TabsContent>
    </Tabs>
  )
}

/** The header's button: shows and hides the panel (opens its sheet on narrow screens). A dot marks an unsaved edit. */
export function PanelToggle({
  ref,
  open,
  onToggle,
}: {
  ref?: Ref<HTMLButtonElement>
  open: boolean
  onToggle(): void
}) {
  const dirty = useFiles(isDirty)
  const Icon = open ? PanelRightClose : PanelRightOpen
  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <Button
            ref={ref}
            size="icon-sm"
            variant="ghost"
            className="relative pointer-coarse:size-11"
            aria-label={dirty ? copy.toggle.unsaved : copy.label}
            aria-expanded={open}
            data-testid="files-panel-toggle"
            onClick={onToggle}
          />
        }
      >
        <Icon aria-hidden />
        {dirty ? (
          <span
            aria-hidden
            className="absolute top-1 right-1 size-1.5 rounded-full bg-foreground"
          />
        ) : null}
      </TooltipTrigger>
      <TooltipContent>{open ? copy.toggle.hide : copy.toggle.show}</TooltipContent>
    </Tooltip>
  )
}

/** Leaving the workspace (another session, another page, the tab) with an unsaved edit asks first. */
export function FilesLeaveGuard() {
  const dirty = useFiles(isDirty)
  const name = useFiles((s) => (s.buffer ? baseName(s.buffer.path) : ''))
  return (
    <LeaveGuard
      when={dirty}
      title={copy.discard.leaveTitle}
      description={copy.discard.body(name)}
    />
  )
}

/** The element's width as laid out, or 0 before. */
function useWidth(ref: RefObject<HTMLElement | null>): number {
  const [width, setWidth] = useState(0)
  useEffect(() => {
    const el = ref.current
    if (!el) return
    const observer = new ResizeObserver(([entry]) => {
      if (entry) setWidth(Math.floor(entry.contentRect.width))
    })
    observer.observe(el)
    return () => observer.disconnect()
  }, [ref])
  return width
}

/**
 * The panel as a column right of the conversation, with a handle to resize it (the window splitter pattern: drag it,
 * or focus it and use ←/→, Shift for bigger steps, Home/End for the narrowest and widest). Its width is its own state,
 * so a drag re-renders the column only, and is remembered when the drag or key ends.
 */
export function InlinePanel({
  userId,
  prefs,
  rowRef,
  children,
}: {
  userId: string
  prefs: PanelPrefs
  /** The workspace's row: the panel takes at most `PANEL_MAX_SHARE` of it. */
  rowRef: RefObject<HTMLElement | null>
  children: ReactNode
}) {
  const [width, setWidth] = useState(prefs.width)
  const rowWidth = useWidth(rowRef)
  const max = Math.max(
    tuning.PANEL_MIN_PX,
    rowWidth ? Math.floor(rowWidth * tuning.PANEL_MAX_SHARE) : width,
  )
  const shown = Math.min(Math.max(width, tuning.PANEL_MIN_PX), max)
  const drag = useRef<{ x: number; width: number } | null>(null)
  const clamp = (w: number) => Math.round(Math.min(Math.max(w, tuning.PANEL_MIN_PX), max))
  const commit = (w: number) => writePanelPrefs(userId, { open: true, width: w })
  return (
    <>
      {/* eslint-disable-next-line jsx-a11y/no-noninteractive-element-interactions -- a focusable separator is the WAI-ARIA window splitter, a widget: it takes the keys and the drag */}
      <div
        role="separator"
        aria-orientation="vertical"
        aria-label={copy.resize}
        aria-valuenow={shown}
        aria-valuemin={tuning.PANEL_MIN_PX}
        aria-valuemax={max}
        // eslint-disable-next-line jsx-a11y/no-noninteractive-tabindex -- the window splitter is focusable by definition
        tabIndex={0}
        data-testid="files-panel-resize"
        className={cn(
          'relative z-10 w-px shrink-0 cursor-col-resize touch-none bg-border outline-none select-none',
          // A wider target than the line, and the focus ring as the line itself.
          'before:absolute before:inset-y-0 before:-right-1.5 before:-left-1.5 before:content-[""]',
          'hover:bg-ring focus-visible:w-0.5 focus-visible:bg-ring',
        )}
        onPointerDown={(e) => {
          e.currentTarget.setPointerCapture(e.pointerId)
          drag.current = { x: e.clientX, width: shown }
        }}
        onPointerMove={(e) => {
          const start = drag.current
          if (start) setWidth(clamp(start.width - (e.clientX - start.x)))
        }}
        onPointerUp={(e) => {
          if (!drag.current) return
          drag.current = null
          e.currentTarget.releasePointerCapture(e.pointerId)
          commit(shown)
        }}
        onKeyDown={(e) => {
          const step = tuning.RESIZE_STEP_PX * (e.shiftKey ? 4 : 1)
          const next =
            e.key === 'ArrowLeft'
              ? shown + step
              : e.key === 'ArrowRight'
                ? shown - step
                : e.key === 'Home'
                  ? tuning.PANEL_MIN_PX
                  : e.key === 'End'
                    ? max
                    : null
          if (next === null) return
          e.preventDefault()
          const w = clamp(next)
          setWidth(w)
          commit(w)
        }}
      />
      <aside
        aria-label={copy.label}
        style={{ width: shown }}
        className="flex min-h-0 shrink-0 flex-col bg-background"
        data-testid="files-panel"
      >
        {children}
      </aside>
    </>
  )
}
