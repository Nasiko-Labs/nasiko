/**
 * `/code`: where coding sessions start and are found. Codex, Claude Code or OpenCode runs in a sandbox of its own on
 * Open Runtime, through the person's own harness agent (oss/docs/HARNESS_SESSIONS.md). The launcher starts one (Chat's
 * start flow, `chat/coding/start.ts`); "Your sessions" lists the person's own, each opening in its workspace
 * (`/code/$sessionId`). The page's one live region is Chat's `StatusAnnouncer`, which `announce()` speaks through. Its
 * own parts are drawn with the Nasiko UI Design System (`@nasiko/ui/nasiko`); what it reuses from Chat keeps Chat's look.
 */
import { useQuery } from '@tanstack/react-query'
import { PageLoader } from '@nasiko/ui/composites/page-loader'
import { NdsTitle } from '@nasiko/ui/nasiko/typography'
import { meQuery } from '@nasiko/data-access/auth'
import { useHarnesses } from '@nasiko/features/chat/coding/api'
import { StatusAnnouncer } from '@nasiko/features/chat/components/StatusAnnouncer'
import { ErrorState } from '@nasiko/features/observability/StateCard'
import { Launcher } from './components/Launcher'
import { SessionList } from './components/SessionList'
import { copy } from './copy'
import type { CodeSearch } from './search'

export function CodePage({ search }: { search: CodeSearch }) {
  const me = useQuery(meQuery)
  const harnesses = useHarnesses()
  // The launcher's drafts and remembered harness are the person's own, and a start runs on their turn registry.
  if (me.isError)
    return (
      <div className="mx-auto mt-12 w-full max-w-md px-4">
        <ErrorState error={me.error} onRetry={() => void me.refetch()} />
      </div>
    )
  if (!me.data) return <PageLoader label={copy.loading} />
  return (
    <div className="mx-auto flex w-full max-w-4xl flex-col gap-7 px-4 py-6 md:px-6 md:py-8">
      <header className="flex flex-col gap-2">
        <NdsTitle>{copy.title}</NdsTitle>
        <p className="font-nds-body text-nds-body-secondary text-nds-secondary">{copy.subline}</p>
      </header>
      <Launcher
        // Per person: a sign-in as someone else starts from their own draft and harness.
        key={me.data.sub}
        userId={me.data.sub}
        search={search}
        harnesses={{
          data: harnesses.data,
          isPending: harnesses.isPending,
          isError: harnesses.isError,
          refetch: () => void harnesses.refetch(),
        }}
      />
      <SessionList catalog={harnesses.data} carry={{ mock: search.mock, debug: search.debug }} />
      <StatusAnnouncer live={undefined} agentName="" />
    </div>
  )
}
