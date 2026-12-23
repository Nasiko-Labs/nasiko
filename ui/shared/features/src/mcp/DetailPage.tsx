/**
 * A custom MCP server's page (plans/feat-mcp.md §5), laid out like the agent detail: header with its status and
 * Connect, tabs in `?tab=`. Access, Logs and Settings are the owner's (or a superuser's): the server gates those reads.
 * A hidden or unknown tab falls back to Overview with replace. A 404 is "not found or not visible" (the server never
 * says which).
 */
import { useQuery } from '@tanstack/react-query'
import { Link, useNavigate } from '@tanstack/react-router'
import { MoreHorizontal } from 'lucide-react'
import { useEffect, useState } from 'react'
import { Badge } from '@nasiko/ui/primitives/badge'
import { Button } from '@nasiko/ui/primitives/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@nasiko/ui/primitives/dropdown-menu'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@nasiko/ui/primitives/tabs'
import { CopyButton, CopyMenuItem } from '@nasiko/ui/composites/copy-button'
import { PageHeader } from '@nasiko/ui/composites/page-header'
import { TopBar } from '@nasiko/app-core/shell/TopBar'
import { PageLoader } from '@nasiko/ui/composites/page-loader'
import { StateCard } from '@nasiko/ui/composites/state-card'
import { AgentMark } from '@nasiko/features/agents/components/bits'
import { isUuid } from '@nasiko/features/agents/normalize'
import { meQuery } from '@nasiko/data-access/auth'
import { ApiError } from '@nasiko/data-access/client'
import { useConnector } from './api'
import { ServerStatusBadge } from './components/bits'
import { ConnectControl } from './components/ConnectControl'
import { DeleteDialog } from './components/DeleteDialog'
import { copy, reason } from './copy'
import { AccessTab } from './detail/AccessTab'
import { AgentsTab } from './detail/AgentsTab'
import { LogsTab } from './detail/LogsTab'
import { OverviewTab } from './detail/OverviewTab'
import { SettingsTab } from './detail/SettingsTab'
import { authFlowOf, labelOf, serverStatus } from './logic'
import { useOAuthPopup } from './oauth'
import type { DetailSearch, DetailTab } from './search'
import type { ConnectorDetail } from './types'

export function DetailPage({ id, search }: { id: string; search: DetailSearch }) {
  // The server's path parameter is a UUID (anything else is a 400); ids are lowercase on the wire.
  if (!isUuid(id)) return <NotFound />
  return <Detail id={id.toLowerCase()} search={search} />
}

function NotFound() {
  return (
    <StateCard
      title={copy.notFound}
      fix={copy.notFoundFix}
      action={
        <Link
          to="/mcp"
          search={{}}
          className="text-sm text-primary-text underline-offset-4 hover:underline"
        >
          {copy.backToCatalog}
        </Link>
      }
    />
  )
}

function tabsFor(c: ConnectorDetail, manage: boolean, superuser: boolean): DetailTab[] {
  const tabs: DetailTab[] = ['overview', 'agents']
  if (manage) tabs.push('access')
  // Build logs are the owner's or a superuser's, not a workspace admin's.
  if ((c.is_owner || superuser) && c.source_kind === 'uploaded_build') tabs.push('logs')
  if (manage) tabs.push('settings')
  return tabs
}

function Detail({ id, search }: { id: string; search: DetailSearch }) {
  const q = useConnector(id)
  const me = useQuery(meQuery).data
  const navigate = useNavigate()
  const openPopup = useOAuthPopup()
  const c = q.data
  const manage = !!c && (c.can_manage ?? (c.is_owner || !!me?.is_superuser))
  const allowed = c ? tabsFor(c, manage, !!me?.is_superuser) : []
  const current: DetailTab = allowed.includes(search.tab as DetailTab)
    ? (search.tab as DetailTab)
    : 'overview'
  const badTab = !!c && !!search.tab && current !== search.tab
  useEffect(() => {
    if (badTab) void navigate({ to: '.', search: (s) => ({ ...s, tab: undefined }), replace: true })
  }, [badTab, navigate])

  if (q.isPending) return <PageLoader label={copy.loadingServer} />
  if (q.isError)
    return q.error instanceof ApiError && (q.error.status === 404 || q.error.status === 403) ? (
      <NotFound />
    ) : (
      <StateCard
        tone="error"
        title={copy.loadFailed}
        fix={reason(q.error)}
        action={
          <Button size="sm" variant="outline" onClick={() => void q.refetch()}>
            {copy.retry}
          </Button>
        }
      />
    )

  if (!c) return null
  const setTab = (t: string) =>
    void navigate({ to: '.', search: t === 'overview' ? {} : { tab: t } })

  return (
    <div className="space-y-4">
      <Header connector={c} manage={manage} meName={me?.username} openPopup={openPopup} />
      <Tabs value={current} onValueChange={setTab}>
        <TabsList data-tour="mcp-detail-tabs" className="max-w-full justify-start overflow-x-auto">
          {allowed.map((t) => (
            <TabsTrigger key={t} value={t}>
              {copy.tabsNames[t]}
            </TabsTrigger>
          ))}
        </TabsList>
        <TabsContent data-tour="mcp-detail-overview" value="overview" className="pt-3">
          <OverviewTab connector={c} manage={manage} openPopup={openPopup} />
        </TabsContent>
        <TabsContent value="agents" className="pt-3">
          <AgentsTab connector={c} manage={manage} agentId={search.agent} openPopup={openPopup} />
        </TabsContent>
        {allowed.includes('access') ? (
          <TabsContent value="access" className="pt-3">
            <AccessTab connector={c} />
          </TabsContent>
        ) : null}
        {allowed.includes('logs') ? (
          <TabsContent value="logs" className="pt-3">
            <LogsTab connector={c} />
          </TabsContent>
        ) : null}
        {allowed.includes('settings') ? (
          <TabsContent value="settings" className="pt-3">
            <SettingsTab connector={c} />
          </TabsContent>
        ) : null}
      </Tabs>
    </div>
  )
}

function Header({
  connector: c,
  manage,
  meName,
  openPopup,
}: {
  connector: ConnectorDetail
  manage: boolean
  meName?: string
  openPopup: (url: string | undefined) => void
}) {
  const [delOpen, setDelOpen] = useState(false)
  const label = labelOf(c)
  const status = serverStatus(c)
  const link = `${globalThis.location?.origin ?? ''}/mcp/${c.connector_id}`
  const version = c.version ?? c.upload_info?.version
  const owner = c.is_owner ? copy.you : (c.owner_username ?? meName ?? '—')
  return (
    <div className="flex items-start gap-3">
      <TopBar trail={[label]} />
      <AgentMark name={label} iconUrl={c.logo_url} size={40} />
      <PageHeader
        className="min-w-0 flex-1"
        title={
          <span className="flex flex-wrap items-center gap-2">
            <span className="truncate">{label}</span>
            <ServerStatusBadge status={status} />
          </span>
        }
        description={
          <span className="mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 text-xs">
            <span className="font-mono">{c.name}</span>
            <span className="inline-flex items-center font-mono" title={c.connector_id}>
              {c.connector_id.slice(0, 8)}…
              <CopyButton text={c.connector_id} label={copy.copyId} />
            </span>
            {version ? <span className="font-mono">{version}</span> : null}
            <span>{copy.ownerLine(owner)}</span>
            <Badge variant="outline">{c.is_owner ? copy.yours : copy.sharedWithYou}</Badge>
            {c.is_public ? <Badge variant="outline">{copy.publicChip}</Badge> : null}
            {c.private_network ? (
              <Badge variant="outline" title={copy.privateNetworkHint}>
                {copy.privateNetwork}
              </Badge>
            ) : null}
          </span>
        }
        actions={
          <div data-tour="mcp-detail-actions" className="flex items-start gap-2">
            {status !== 'building' && status !== 'failed' ? (
              <ConnectControl
                target={{
                  id: c.connector_id,
                  label,
                  authFlow: authFlowOf(c.auth_type),
                  authType: c.auth_type ?? null,
                  connected: c.is_connected,
                }}
                openPopup={openPopup}
              />
            ) : null}
            <DropdownMenu>
              <DropdownMenuTrigger
                render={
                  <Button
                    variant="outline"
                    size="sm"
                    className="size-8 p-0 pointer-coarse:size-11"
                    aria-label={copy.moreActions(label)}
                  />
                }
              >
                <MoreHorizontal className="size-4" aria-hidden />
              </DropdownMenuTrigger>
              <DropdownMenuContent align="end" className="w-56">
                <CopyMenuItem text={c.connector_id} label={copy.copyId} />
                <CopyMenuItem text={link} label={copy.copyLink} />
                {manage ? (
                  <>
                    <DropdownMenuSeparator />
                    <DropdownMenuItem className="text-destructive" onClick={() => setDelOpen(true)}>
                      {copy.delete}
                    </DropdownMenuItem>
                  </>
                ) : null}
              </DropdownMenuContent>
            </DropdownMenu>
          </div>
        }
      />
      <DeleteDialog id={c.connector_id} label={label} open={delOpen} onOpenChange={setDelOpen} />
    </div>
  )
}
