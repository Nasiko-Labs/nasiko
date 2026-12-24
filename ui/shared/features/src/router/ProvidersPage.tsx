/**
 * Model providers: where calls can go. The providers the viewer can use (their own, the ones shared with them, the
 * built-in ones), then every model those offer in one table to compare. It is the first step of the path: connect a
 * provider here, use one of its models in a config on the LLM router, and give that config to agents. "Use in a
 * config" opens the router's config editor on that provider and model (`/router?provider=&model=`). The custom-provider
 * sheet is `?custom=` (`search.ts`), so a link can open it.
 */
import { useQuery } from '@tanstack/react-query'
import { useNavigate } from '@tanstack/react-router'
import { TopBar } from '@nasiko/app-core/shell/TopBar'
import { managesAllResources, meQuery } from '@nasiko/data-access/auth'
import { PageHeader } from '@nasiko/ui/composites/page-header'
import { PageLoader } from '@nasiko/ui/composites/page-loader'
import {
  useCatalog,
  useConfigs,
  useCustomProviders,
  useManagedCustomProviders,
  useRegistry,
} from './api'
import { Announcer } from './components/bits'
import { CustomProviderSheet, type CustomMode } from './components/CustomProviderSheet'
import { ManagedProviders } from './components/ManagedProviders'
import { ModelsSection } from './components/ModelsSection'
import { ProvidersSection } from './components/ProvidersSection'
import { copy } from './copy'
import type { ProvidersSearch } from './search'

export function ProvidersPage({
  search,
  setSearch,
}: {
  search: ProvidersSearch
  setSearch: (patch: Partial<ProvidersSearch>) => void
}) {
  const me = useQuery(meQuery).data
  const configs = useConfigs()
  const catalog = useCatalog()
  const custom = useCustomProviders()
  // A workspace manager also manages members' providers (All providers); same key, so the view shares this read.
  const manager = managesAllResources(me)
  const managed = useManagedCustomProviders(manager)
  const registry = useRegistry()
  const navigate = useNavigate()
  // The same rule as the provider's Edit menu (ProvidersSection `canManage`): a link can't open one the viewer doesn't manage.
  const editing =
    custom.data?.find((p) => p.id === search.custom) ??
    managed.data?.find((p) => p.id === search.custom)
  const mode: CustomMode | null =
    search.custom === 'new'
      ? { kind: 'create' }
      : editing &&
          (editing.can_manage ?? (me?.is_superuser || (!!me?.sub && editing.created_by === me.sub)))
        ? { kind: 'edit', provider: editing }
        : null
  const useInConfig = (provider: string, model: string) =>
    void navigate({ to: '/router', search: { provider, model } })
  return (
    <Announcer>
      <div className="space-y-8">
        <div className="space-y-3">
          <TopBar />
          <PageHeader title={copy.providersPageTitle} description={copy.providersPageSub} />
        </div>
        {catalog.isPending ? (
          <PageLoader label={copy.providersLoading} />
        ) : (
          <>
            <ProvidersSection
              catalog={catalog}
              custom={custom}
              registry={registry}
              superuser={!!me?.is_superuser}
              viewer={me?.sub}
              configs={configs.data}
              onUse={useInConfig}
              onAdd={() => setSearch({ custom: 'new' })}
              onEdit={(p) => setSearch({ custom: p.id })}
            />
            {manager ? <ManagedProviders onEdit={(p) => setSearch({ custom: p.id })} /> : null}
            <ModelsSection catalog={catalog} custom={custom.data} onUse={useInConfig} />
          </>
        )}
        <CustomProviderSheet
          mode={mode}
          onClose={() => setSearch({ custom: undefined })}
          catalog={catalog.data}
          onUse={useInConfig}
        />
      </div>
    </Announcer>
  )
}
