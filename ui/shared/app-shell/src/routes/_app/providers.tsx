import { createFileRoute } from '@tanstack/react-router'
import { ProvidersPage } from '@nasiko/features/router/ProvidersPage'
import { providersSearchSchema, type ProvidersSearch } from '@nasiko/features/router/search'
import { useSetSearch } from '@nasiko/ui/lib/search'

export const Route = createFileRoute('/_app/providers')({
  validateSearch: providersSearchSchema,
  component: ProvidersRoute,
})

function ProvidersRoute() {
  // Opening and closing the sheet replace history, as the MCP catalog's dialogs do.
  const setSearch = useSetSearch<ProvidersSearch>(Route.fullPath, true)
  return <ProvidersPage search={Route.useSearch()} setSearch={setSearch} />
}
