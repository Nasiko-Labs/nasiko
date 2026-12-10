/**
 * `/code/$sessionId`, a coding session's workspace: the rail of the caller's coding sessions beside the session's
 * conversation, which is Chat's own (`CodingConversation`: header, thread, composer, Stop, saved tool calls, the live
 * turn). As on Chat, the rail is the sidebar's drill-in panel (`SidebarPanel`) while the sidebar can hold it; with
 * the sidebar collapsed it sits beside the conversation from 1024 px, in a sheet below that. While a session is open,
 * what it says is seen (`seen.ts` `markSeen`): the list's Finished and Failed are about turns that ended since.
 * Right of the conversation is the session's side panel (`files/SidePanel.tsx`: its files, and a Preview to come), a
 * column from 1280 px and a sheet below, opened from the header; its state lives here, one per session.
 */
import { useQuery } from '@tanstack/react-query'
import { useNavigate } from '@tanstack/react-router'
import { PanelLeft } from 'lucide-react'
import { use, useEffect, useRef, useState } from 'react'
import { SidebarPanel } from '@nasiko/app-core/shell/SidebarPanel'
import { SidebarPanelContext } from '@nasiko/app-core/shell/panelSlot'
import { siblingsAround } from '@nasiko/app-core/siblings'
import { meQuery } from '@nasiko/data-access/auth'
import { PageLoader } from '@nasiko/ui/composites/page-loader'
import { PrevNext, type StepVia } from '@nasiko/ui/composites/prev-next'
import { Button } from '@nasiko/ui/primitives/button'
import { Sheet, SheetContent, SheetTitle } from '@nasiko/ui/primitives/sheet'
import { useSidebar } from '@nasiko/ui/primitives/sidebar'
import { useMediaQuery } from '@nasiko/ui/lib/useMediaQuery'
import { CodingConversation } from '@nasiko/features/chat/CodingConversation'
import {
  codingSessionRows,
  useCodingSession,
  useCodingSessions,
  useHarnesses,
} from '@nasiko/features/chat/coding/api'
import { ModalAnnouncer } from '@nasiko/features/chat/components/StatusAnnouncer'
import { repoLink } from '@nasiko/features/chat/coding/session'
import { ErrorState } from '@nasiko/features/observability/StateCard'
import { copy } from './copy'
import { SessionRail } from './components/SessionRail'
import { copy as filesCopy } from './files/copy'
import { readPanelPrefs, writePanelPrefs } from './files/prefs'
import { FilesLeaveGuard, InlinePanel, PanelToggle, SidePanel } from './files/SidePanel'
import { createFilesStore, filesActions, FilesContext } from './files/store'
import { tuning as filesTuning } from './files/tuning'
import type { CodeSessionSearch } from './search'
import { markSeen } from './seen'

export function CodeSessionPage({
  sessionId,
  search,
}: {
  sessionId: string
  search: CodeSessionSearch
}) {
  const me = useQuery(meQuery)
  // Wait for the real user: the turn registry is keyed by them (as Chat's page does).
  if (me.isError)
    return (
      <div className="mx-auto mt-12 w-full max-w-md px-4">
        <ErrorState error={me.error} onRetry={() => void me.refetch()} />
      </div>
    )
  if (!me.data) return <PageLoader label={copy.loading} />
  return (
    <Workspace
      userId={me.data.sub}
      username={me.data.username}
      sessionId={sessionId}
      search={search}
    />
  )
}

function Workspace({
  userId,
  username,
  sessionId,
  search,
}: {
  userId: string
  username?: string
  sessionId: string
  search: CodeSessionSearch
}) {
  // In the sidebar while it can hold the rail; otherwise inline from 1024 px, a sheet below that (as Chat).
  const inSidebar = use(SidebarPanelContext).target !== null
  const { isMobile, setOpenMobile } = useSidebar()
  const wide = useMediaQuery('(min-width: 1024px)')
  // `/code`'s View all lands here to show the whole list: where the rail is a sheet, it starts open.
  // ponytail: `rail` stays in the URL, so a reload on a phone opens the sheet again.
  const [railOpen, setRailOpen] = useState(!!search.rail)
  const newSessionRef = useRef<HTMLAnchorElement>(null)
  const carry = { mock: search.mock, debug: search.debug }
  const harnesses = useHarnesses()
  useMarkSeen(userId, sessionId)
  const files = useFilesState(sessionId)
  const session = useCodingSession(sessionId)
  const repo = session.data?.workspace_repo
  const repoName = repo ? repoLink(repo).label : null
  // The side panel: a column from 1280 px (open or closed as this viewer left it), a sheet below.
  const inlinePanel = useMediaQuery(`(min-width: ${filesTuning.INLINE_FROM_PX}px)`)
  const [prefs, setPrefs] = useState(() => readPanelPrefs(userId))
  const [panelSheet, setPanelSheet] = useState(false)
  const rowRef = useRef<HTMLDivElement>(null)
  const panelOpen = inlinePanel ? prefs.open : panelSheet
  const togglePanel = () => {
    if (!inlinePanel) return setPanelSheet((o) => !o)
    // The width is the column's own (it saves it as it changes): keep the stored one.
    const next = { ...readPanelPrefs(userId), open: !prefs.open }
    writePanelPrefs(userId, next)
    setPrefs(next)
  }
  const panelToggleRef = useRef<HTMLButtonElement>(null)
  const closePanel = () => {
    if (!inlinePanel) return setPanelSheet(false)
    if (!prefs.open) return
    togglePanel()
    // The panel's own Close button goes with it: focus lands on the header's button that brings it back.
    requestAnimationFrame(() => panelToggleRef.current?.focus())
  }
  const panel = (
    <SidePanel
      // One session's tree and files: another session starts its own (the workspace itself stays mounted).
      key={sessionId}
      sessionId={sessionId}
      userId={userId}
      repoName={repoName}
      onClose={closePanel}
    />
  )
  const rail = (
    <SessionRail
      ref={newSessionRef}
      userId={userId}
      activeId={sessionId}
      catalog={harnesses.data}
      carry={carry}
      onNavigate={() => {
        setRailOpen(false)
        setOpenMobile(false)
      }}
    />
  )
  const railButton =
    wide || inSidebar ? null : (
      <Button
        size="icon-sm"
        variant="ghost"
        className="pointer-coarse:size-11"
        aria-label={copy.rail.open}
        onClick={() => setRailOpen(true)}
      >
        <PanelLeft aria-hidden />
      </Button>
    )
  return (
    <FilesContext value={files}>
      <SidebarPanel
        panel={
          <>
            {rail}
            {/* The phone sheet is modal: the page's announcer is hidden while it is open. */}
            {isMobile ? <ModalAnnouncer /> : null}
          </>
        }
      >
        {() => (
          <div ref={rowRef} className="flex h-full min-h-0">
            {inSidebar ? null : wide ? (
              <aside className="w-64 shrink-0 border-r border-border">{rail}</aside>
            ) : (
              <Sheet open={railOpen} onOpenChange={setRailOpen}>
                <SheetContent side="left" className="w-[85vw] max-w-80 p-0">
                  <SheetTitle className="sr-only">{copy.rail.label}</SheetTitle>
                  {/* The sheet's close button sits top-right; start the list below it. */}
                  <div className="h-full min-h-0 pt-10">{rail}</div>
                  <ModalAnnouncer />
                </SheetContent>
              </Sheet>
            )}
            <section className="@container relative isolate flex min-w-0 flex-1 flex-col">
              <CodingConversation
                sessionId={sessionId}
                userId={userId}
                username={username}
                search={carry}
                railButton={railButton}
                newSessionRef={newSessionRef}
                stepper={<SessionSiblings sessionId={sessionId} carry={carry} />}
                panelButton={
                  <PanelToggle ref={panelToggleRef} open={panelOpen} onToggle={togglePanel} />
                }
              />
            </section>
            {inlinePanel ? (
              prefs.open ? (
                <InlinePanel userId={userId} prefs={prefs} rowRef={rowRef}>
                  {panel}
                </InlinePanel>
              ) : null
            ) : (
              <Sheet open={panelSheet} onOpenChange={setPanelSheet}>
                <SheetContent
                  side="right"
                  showCloseButton={false}
                  className="w-full gap-0 p-0 sm:max-w-sheet-lg"
                  data-testid="files-panel-sheet"
                >
                  <SheetTitle className="sr-only">{filesCopy.label}</SheetTitle>
                  {panel}
                  <ModalAnnouncer />
                </SheetContent>
              </Sheet>
            )}
          </div>
        )}
      </SidebarPanel>
      <FilesLeaveGuard />
    </FilesContext>
  )
}

/**
 * The side panel's state for the open session: a fresh one for each session (the workspace itself stays mounted from
 * session to session), made while rendering so the panel never shows one session's file on another.
 */
function useFilesState(sessionId: string) {
  const make = () => {
    const store = createFilesStore()
    return { sessionId, store, actions: filesActions(store) }
  }
  const [files, setFiles] = useState(make)
  if (files.sessionId !== sessionId) {
    const next = make()
    setFiles(next)
    return next
  }
  return files
}

/**
 * The open session is seen as it stands: its last turn's end, from its own read or the list's, whichever is newer (both
 * are read again after every turn). Nothing is recorded until one of them has loaded.
 */
function useMarkSeen(userId: string, sessionId: string) {
  const list = useCodingSessions()
  const row = codingSessionRows(list.data).find((s) => s.session_id === sessionId)
  const session = useCodingSession(sessionId)
  const stamps = [row?.last_turn_at, session.data?.last_turn_at]
  const known = !!row || !!session.data
  const lastTurnAt =
    stamps
      .filter((s): s is string => !!s)
      .sort((a, b) => Date.parse(a) - Date.parse(b))
      .at(-1) ?? null
  useEffect(() => {
    if (known) markSeen(userId, sessionId, lastTurnAt)
  }, [userId, sessionId, known, lastTurnAt])
}

/**
 * Previous/Next through the rail's sessions, in its order. Pushes, like a rail click; a click lands in the composer,
 * J/K leaves focus alone so the next key steps again. Below 480 px of pane width the buttons hide (the rail is the way
 * there), but J/K still work.
 */
function SessionSiblings({ sessionId, carry }: { sessionId: string; carry: CodeSessionSearch }) {
  const navigate = useNavigate()
  const list = useCodingSessions()
  const around = siblingsAround(
    codingSessionRows(list.data).map((s) => s.session_id),
    sessionId,
  )
  if (!around) return null
  const go = (id: string | undefined, via: StepVia) => {
    if (id)
      void navigate({
        to: '/code/$sessionId',
        params: { sessionId: id },
        search: carry,
        state: { chatFocus: via === 'key' ? 'none' : 'composer' },
      })
  }
  return (
    <PrevNext
      noun="session"
      index={around.index}
      count={around.count}
      onPrev={(via) => go(around.prev, via)}
      onNext={(via) => go(around.next, via)}
      restoreFocus={false}
      className="hidden @min-[480px]:flex"
    />
  )
}
