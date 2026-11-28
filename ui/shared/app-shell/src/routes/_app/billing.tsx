import { useQuery } from '@tanstack/react-query'
import { createFileRoute } from '@tanstack/react-router'
import { useMemo, useState } from 'react'
import { TopBar } from '@nasiko/app-core/shell/TopBar'
import { PageHeader } from '@nasiko/ui/composites/page-header'
import { PageLoader } from '@nasiko/ui/composites/page-loader'
import { ErrorState } from '@nasiko/features/observability/StateCard'
import { Card, CardContent, CardHeader, CardTitle } from '@nasiko/ui/primitives/card'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@nasiko/ui/primitives/tabs'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@nasiko/ui/primitives/table'
import { apiData } from '@nasiko/data-access/client'
import { fmtMoney, fmtTokens } from '@nasiko/ui/lib/format'
import { useDashboard, useProviders } from '@nasiko/features/tokenops/api'
import { resolveWindow } from '@nasiko/features/tokenops/window'

export const Route = createFileRoute('/_app/billing')({
  component: BillingRoute,
})

type Range = '24h' | '7d' | '30d'
type BillingTab = 'usage' | 'agents' | 'models'

interface AgentHoursRow {
  agent_id: string
  agent_name: string
  hours: number
  live_replicas: number
  deleted: boolean
}

interface AgentHoursData {
  total_hours: number
  agents: AgentHoursRow[]
}

function BillingRoute() {
  const [range, setRange] = useState<Range>('30d')
  const [tab, setTab] = useState<BillingTab>('usage')
  const win = useMemo(() => resolveWindow({ preset: range }, new Date()), [range])
  const dash = useDashboard(win, {}, 'agent', 'current', true)
  const providers = useProviders(true)

  const hours = useQuery({
    queryKey: ['billing', 'agent-hours', win.key],
    queryFn: ({ signal }) =>
      apiData<{ data: AgentHoursData }>(
        `/api/observability/finops/agent-hours?${new URLSearchParams(
          win.params as unknown as Record<string, string>,
        ).toString()}`,
        { signal },
      ),
  })

  if (dash.isPending || hours.isPending) {
    return (
      <div className="space-y-4">
        <TopBar trail={['Billing']} />
        <PageHeader title="Billing" description="Live usage and metering for this workspace." />
        <PageLoader label="Loading billing data" />
      </div>
    )
  }

  if (dash.isError) {
    return (
      <div className="space-y-4">
        <TopBar trail={['Billing']} />
        <PageHeader title="Billing" description="Live usage and metering for this workspace." />
        <ErrorState error={dash.error} onRetry={() => void dash.refetch()} />
      </div>
    )
  }

  const summary = dash.data?.summary
  const agentRows = dash.data?.agents ?? []
  const hourRows = hours.data?.data.agents ?? []
  const hourTotal = hours.data?.data.total_hours ?? 0

  return (
    <div className="@container mx-auto flex w-full max-w-page flex-col gap-4">
      <TopBar trail={['Billing']} />
      <PageHeader title="Billing" description="Live usage and metering for this workspace." />

      <Tabs value={range} onValueChange={(value) => setRange(value as Range)}>
        <TabsList aria-label="Billing range">
          {(['24h', '7d', '30d'] as const).map((option) => (
            <TabsTrigger key={option} value={option}>
              {option === '24h' ? 'Last 24 hours' : option === '7d' ? 'Last 7 days' : 'Last 30 days'}
            </TabsTrigger>
          ))}
        </TabsList>
      </Tabs>

      <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-4">
        <Card className="gap-2 py-4">
          <CardHeader><CardTitle className="text-sm">Model spend</CardTitle></CardHeader>
          <CardContent className="text-2xl font-semibold">
            {fmtMoney(summary?.total_cost ?? 0)}
          </CardContent>
        </Card>
        <Card className="gap-2 py-4">
          <CardHeader><CardTitle className="text-sm">Token usage</CardTitle></CardHeader>
          <CardContent className="text-2xl font-semibold">
            {fmtTokens(dash.data?.token_usage.total_tokens)}
          </CardContent>
        </Card>
        <Card className="gap-2 py-4">
          <CardHeader><CardTitle className="text-sm">Operations</CardTitle></CardHeader>
          <CardContent className="text-2xl font-semibold">
            {(summary?.total_operations ?? 0).toLocaleString()}
          </CardContent>
        </Card>
        <Card className="gap-2 py-4">
          <CardHeader><CardTitle className="text-sm">Agent runtime</CardTitle></CardHeader>
          <CardContent className="text-2xl font-semibold">
            {hourTotal.toLocaleString(undefined, { maximumFractionDigits: 2 })} h
          </CardContent>
        </Card>
      </div>

      <Tabs value={tab} onValueChange={(value) => setTab(value as BillingTab)}>
        <TabsList aria-label="Billing views">
          <TabsTrigger value="usage">Usage</TabsTrigger>
          <TabsTrigger value="agents">Agents</TabsTrigger>
          <TabsTrigger value="models">Models</TabsTrigger>
        </TabsList>

        <TabsContent value="usage" className="pt-3">
          <Card>
            <CardHeader><CardTitle>Agent usage</CardTitle></CardHeader>
            <CardContent className="p-0">
              <Table>
                <TableHeader>
                  <TableRow>
                    <TableHead>Agent</TableHead>
                    <TableHead className="text-right">Spend</TableHead>
                    <TableHead className="text-right">Tokens</TableHead>
                    <TableHead className="text-right">Operations</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {agentRows.map((row) => (
                    <TableRow key={row.agent_id}>
                      <TableCell>{row.agent_name}</TableCell>
                      <TableCell className="text-right">{fmtMoney(row.total_cost)}</TableCell>
                      <TableCell className="text-right">{fmtTokens(row.total_tokens)}</TableCell>
                      <TableCell className="text-right">{row.operations.toLocaleString()}</TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            </CardContent>
          </Card>
        </TabsContent>

        <TabsContent value="agents" className="pt-3">
          <Card>
            <CardHeader><CardTitle>Runtime meter</CardTitle></CardHeader>
            <CardContent className="p-0">
              {hours.isError ? (
                <ErrorState error={hours.error} onRetry={() => void hours.refetch()} />
              ) : (
                <Table>
                  <TableHeader>
                    <TableRow>
                      <TableHead>Agent</TableHead>
                      <TableHead className="text-right">Replica-hours</TableHead>
                      <TableHead className="text-right">Live replicas</TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {hourRows.map((row) => (
                      <TableRow key={row.agent_id}>
                        <TableCell>{row.agent_name}{row.deleted ? ' (deleted)' : ''}</TableCell>
                        <TableCell className="text-right">{row.hours.toLocaleString(undefined, { maximumFractionDigits: 4 })}</TableCell>
                        <TableCell className="text-right">{row.live_replicas}</TableCell>
                      </TableRow>
                    ))}
                  </TableBody>
                </Table>
              )}
            </CardContent>
          </Card>
        </TabsContent>

        <TabsContent value="models" className="pt-3">
          <Card>
            <CardHeader><CardTitle>Configured providers and models</CardTitle></CardHeader>
            <CardContent className="p-0">
              {providers.isPending ? (
                <PageLoader label="Loading providers" />
              ) : providers.isError ? (
                <ErrorState error={providers.error} onRetry={() => void providers.refetch()} />
              ) : (
                <Table>
                  <TableHeader>
                    <TableRow>
                      <TableHead>Provider</TableHead>
                      <TableHead>Model</TableHead>
                      <TableHead className="text-right">Tracked pricing</TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {(providers.data ?? []).flatMap((provider) =>
                      provider.models.map((model) => (
                        <TableRow key={`${provider.provider}:${model.model}`}>
                          <TableCell>{provider.display_name ?? provider.provider}</TableCell>
                          <TableCell>{model.model}</TableCell>
                          <TableCell className="text-right">
                            {model.pricing_available ? 'Available' : 'Not tracked'}
                          </TableCell>
                        </TableRow>
                      )),
                    )}
                  </TableBody>
                </Table>
              )}
            </CardContent>
          </Card>
        </TabsContent>
      </Tabs>
    </div>
  )
}
