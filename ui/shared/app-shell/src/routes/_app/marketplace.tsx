import { useQuery } from '@tanstack/react-query'
import { createFileRoute } from '@tanstack/react-router'
import { meQuery } from '@nasiko/data-access/auth'
import { TopBar } from '@nasiko/app-core/shell/TopBar'
import { copy as shellCopy } from '@nasiko/app-core/shell/copy'
import { PageHeader } from '@nasiko/ui/composites/page-header'
import { Skeleton } from '@nasiko/ui/primitives/skeleton'
import { RegistryTab } from '@nasiko/features/deploy/RegistryTab'

export const Route = createFileRoute('/_app/marketplace')({
  component: MarketplaceRoute,
})

function MarketplaceRoute() {
  const me = useQuery(meQuery)

  return (
    <div className="@container mx-auto flex w-full max-w-page flex-col gap-4">
      <TopBar trail={[shellCopy.marketplace.title]} />
      <PageHeader
        title={shellCopy.marketplace.title}
        description={shellCopy.marketplace.description}
      />
      {me.data ? (
        <RegistryTab userId={me.data.sub} keyNotice />
      ) : (
        <Skeleton className="h-48 w-full" />
      )}
    </div>
  )
}
