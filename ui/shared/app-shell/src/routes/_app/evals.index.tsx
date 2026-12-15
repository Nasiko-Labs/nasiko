import { createFileRoute } from '@tanstack/react-router'
import { EvalsHome } from '@nasiko/features/evals/EvalsHome'
import { evalsHomeSearchSchema, type EvalsHomeSearch } from '@nasiko/features/evals/search'
import { useSetSearch } from '@nasiko/ui/lib/search'

/** Every eval, cost first (docs/superpowers/specs/2026-11-27-evals-redesign.md). */
export const Route = createFileRoute('/_app/evals/')({
  validateSearch: evalsHomeSearchSchema,
  component: EvalsHomeRoute,
})

function EvalsHomeRoute() {
  // Sort and filters replace history, as on every list page.
  const setSearch = useSetSearch<EvalsHomeSearch>(Route.fullPath, true)
  return <EvalsHome search={Route.useSearch()} setSearch={setSearch} />
}
