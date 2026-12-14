import { createFileRoute, redirect } from '@tanstack/react-router'
import { SettingsLayout } from '@nasiko/features/settings/SettingsLayout'
import { SettingsPage } from '@nasiko/features/settings/SettingsPage'
import { settingsSearchSchema, type SettingsSearch } from '@nasiko/features/settings/search'
import { canManageUsers, meQuery } from '@nasiko/data-access/auth'
import { useSetSearch } from '@nasiko/ui/lib/search'

export const Route = createFileRoute('/_app/settings/')({
  validateSearch: settingsSearchSchema,
  // The workspace sections are admin-gated on the API: everyone else manages their secrets (legacy settings-page.js).
  beforeLoad: async ({ context }) => {
    const me = await context.queryClient.ensureQueryData(meQuery)
    if (!canManageUsers(me)) throw redirect({ to: '/settings/secrets', replace: true })
  },
  component: SettingsRoute,
})

function SettingsRoute() {
  const setSearch = useSetSearch<SettingsSearch>(Route.fullPath, true)
  return (
    <SettingsLayout>
      <SettingsPage search={Route.useSearch()} setSearch={setSearch} />
    </SettingsLayout>
  )
}
