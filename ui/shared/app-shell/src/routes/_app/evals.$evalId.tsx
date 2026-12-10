import { createFileRoute } from '@tanstack/react-router'
import { EvalPage } from '@nasiko/features/evals/EvalPage'
import { evalSearchSchema, type EvalSearch } from '@nasiko/features/evals/search'
import { useSetSearch } from '@nasiko/ui/lib/search'

/** One eval: building, tasks ready, or its results (docs/superpowers/specs/2026-11-27-evals-redesign.md). */
export const Route = createFileRoute('/_app/evals/$evalId')({
  validateSearch: evalSearchSchema,
  component: EvalRoute,
})

function EvalRoute() {
  const { evalId } = Route.useParams()
  const setSearch = useSetSearch<EvalSearch>(Route.fullPath)
  return <EvalPage id={evalId} search={Route.useSearch()} setSearch={setSearch} />
}
