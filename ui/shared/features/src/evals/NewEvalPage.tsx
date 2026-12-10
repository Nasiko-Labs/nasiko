/**
 * `/evals/new`: engineers pick sessions (three steps); admins and team leads choose a scope first (four steps).
 * `sessions` pre-ticks the ones picked in Observe › Sessions.
 */
import { PageLoader } from '@nasiko/ui/composites/page-loader'
import { useEvalSessions, useEvalsContext } from './api'
import { copy } from './copy'
import { EvalsError, Page } from './parts'
import { PickSessions } from './PickSessions'
import { ScopeFlow } from './ScopeFlow'

export function NewEvalPage({ preset = [] }: { preset?: readonly string[] }) {
  const ctx = useEvalsContext()
  const sessions = useEvalSessions(preset)
  return (
    <Page trail={[copy.newEval]}>
      {ctx.isPending || sessions.isPending ? (
        <PageLoader label={copy.loading} />
      ) : ctx.isError || sessions.isError ? (
        <EvalsError
          error={ctx.error ?? sessions.error}
          retry={() => {
            void ctx.refetch()
            void sessions.refetch()
          }}
        />
      ) : ctx.data.role === 'engineer' ? (
        <PickSessions sessions={sessions.data.sessions} preset={preset} />
      ) : (
        <ScopeFlow ctx={ctx.data} sessions={sessions.data.sessions} groups={sessions.data.groups} />
      )}
    </Page>
  )
}
