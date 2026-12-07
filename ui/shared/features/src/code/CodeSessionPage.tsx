/**
 * `/code/$sessionId`, a coding session's workspace: the rail of the caller's coding sessions beside the session's
 * conversation, which is Chat's own (`CodingConversation`: header, thread, composer, Stop, saved tool calls, the live
 * turn). As on Chat, the rail is the sidebar's drill-in panel (`SidebarPanel`) while the sidebar can hold it; with
 * the sidebar collapsed it sits beside the conversation from 1024 px, in a sheet below that.
 */
import { useQuery } from '@tanstack/react-query'
import { useNavigate } from '@tanstack/react-router'
import { PanelLeft } from 'lucide-react'
import { use, useRef, useState } from 'react'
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
  useCodingSessions,
  useHarnesses,
} from '@nasiko/features/chat/coding/api'
import { ModalAnnouncer } from '@nasiko/features/chat/components/StatusAnnouncer'
import { ErrorState } from '@nasiko/features/observability/StateCard'
import { copy } from './copy'
import { SessionRail } from './components/SessionRail'
import type { CodeSessionSearch } from './search'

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
  const rail = (
    <SessionRail
      ref={newSessionRef}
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
        <div className="flex h-full min-h-0">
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
            />
          </section>
        </div>
      )}
    </SidebarPanel>
  )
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
