/**
 * The MCP catalog (plans/feat-mcp.md §2): custom servers ∪ platform toolkits in one grid, laid out like the Agents
 * catalog. One toolbar row: connection tabs with counts (`?tab=`), then a source select (`?view=`) and search (`?q=`),
 * all replacing history; Upload and Register open their dialogs from `?add=`. The page's actions sit in the shell's
 * top bar.
 * A custom server's name links to its page; its Connect control sits beside the link, never inside it.
 */
import { useQuery } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { CheckCircle2, Plug, Plus, RotateCw, SearchX, Settings, Upload } from 'lucide-react'
import { memo, useEffect, useMemo, useRef } from 'react'
import { TopBar } from '@nasiko/app-core/shell/TopBar'
import { canManageUsers, managesAllResources, meQuery } from '@nasiko/data-access/auth'
import { Badge } from '@nasiko/ui/primitives/badge'
import { Button, asButton } from '@nasiko/ui/primitives/button'
import { Card } from '@nasiko/ui/primitives/card'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@nasiko/ui/primitives/select'
import { Tabs, TabsList, TabsTrigger } from '@nasiko/ui/primitives/tabs'
import { PageHeader } from '@nasiko/ui/composites/page-header'
import { PageLoader } from '@nasiko/ui/composites/page-loader'
import { SearchInput } from '@nasiko/ui/composites/search-input'
import { EmptyState, StateCard } from '@nasiko/ui/composites/state-card'
import { AgentMark } from '@nasiko/features/agents/components/bits'
import { useConnectors, useToolkits } from './api'
import { ServerStatusBadge } from './components/bits'
import { ConnectControl } from './components/ConnectControl'
import { ManagedServers } from './components/ManagedServers'
import { McpNav } from './components/McpNav'
import { RegisterDialog } from './components/RegisterDialog'
import { UploadDialog } from './components/UploadDialog'
import { copy, reason } from './copy'
import {
  canConnect,
  inTab,
  inView,
  matchesQuery,
  tabCounts,
  toServices,
  type Service,
} from './logic'
import { useOAuthPopup } from './oauth'
import { TABS, VIEWS, type CatalogSearch, type Tab, type View } from './search'

export function CatalogPage({
  search,
  setSearch,
}: {
  search: CatalogSearch
  setSearch: (patch: Partial<CatalogSearch>) => void
}) {
  const servers = useConnectors()
  const toolkits = useToolkits()
  const me = useQuery(meQuery).data
  const admin = canManageUsers(me)
  // All servers is a workspace manager's view only; anyone else's `?view=managed` reads as All sources.
  const manager = managesAllResources(me)
  const view = search.view === 'managed' && !manager ? undefined : search.view
  const managed = view === 'managed'
  const openPopup = useOAuthPopup()
  const dialog = search.add
  const setDialog = (add: CatalogSearch['add']) => setSearch({ add })
  const inputRef = useRef<HTMLInputElement>(null)

  // "/" focuses search unless the user is already typing somewhere (as in Agents).
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== '/' || e.metaKey || e.ctrlKey || e.altKey) return
      const t = e.target as HTMLElement | null
      if (t && (t.isContentEditable || ['INPUT', 'TEXTAREA', 'SELECT'].includes(t.tagName))) return
      e.preventDefault()
      inputRef.current?.focus()
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [])

  const all = useMemo(
    () => toServices(servers.data, toolkits.data?.toolkits ?? []),
    [servers.data, toolkits.data],
  )
  const scoped = useMemo(() => all.filter((s) => inView(s, view)), [all, view])
  const counts = tabCounts(scoped)
  const tab: Tab = search.tab ?? 'all'
  const q = search.q ?? ''
  const shown = useMemo(
    () => scoped.filter((s) => inTab(s, tab) && matchesQuery(s, q)),
    [scoped, tab, q],
  )
  // The empty card repeats both header actions, so the header drops them (legacy: never each button twice).
  const scopeEmpty =
    !!servers.data &&
    !scoped.length &&
    view !== 'shared' &&
    view !== 'external' &&
    view !== 'toolkits' &&
    !managed
  // No toolkit yet: how to get some, in every view that would list them. Seeded servers (SEED_CONNECTORS) keep "All"
  // from ever being empty, so this can't wait for the empty card. In "Toolkits" it is the empty card.
  const noToolkits =
    toolkits.data?.toolkits.length === 0 &&
    view !== 'yours' &&
    view !== 'shared' &&
    view !== 'external' &&
    !managed

  const actions = (
    <>
      <Button
        variant="outline"
        size="sm"
        className="pointer-coarse:min-h-11"
        onClick={() => setDialog('upload')}
      >
        <Upload aria-hidden /> {copy.upload}
      </Button>
      <Button size="sm" className="pointer-coarse:min-h-11" onClick={() => setDialog('register')}>
        <Plus aria-hidden /> {copy.register}
      </Button>
    </>
  )
  const dialogs =
    dialog === 'register' ? (
      <RegisterDialog onClose={() => setDialog(undefined)} />
    ) : dialog === 'upload' ? (
      <UploadDialog onClose={() => setDialog(undefined)} />
    ) : null
  // Extra space below: the header stands apart from the toolbar it introduces.
  const header = (
    <>
      <TopBar actions={scopeEmpty ? null : actions} />
      <PageHeader title={copy.title} description={copy.sub} />
      <McpNav current="/mcp" />
    </>
  )

  if (servers.isPending)
    return (
      <div className="space-y-4">
        {header}
        <PageLoader label={copy.loadingCatalog} />
        {dialogs}
      </div>
    )
  if (servers.isError && !servers.data)
    return (
      <div className="space-y-4">
        {header}
        <StateCard
          tone="error"
          title={copy.loadFailed}
          fix={`${copy.loadFailedFix} (${reason(servers.error)})`}
          action={
            <Button size="sm" variant="outline" onClick={() => void servers.refetch()}>
              <RotateCw className="size-3.5" aria-hidden /> {copy.retry}
            </Button>
          }
        />
        {dialogs}
      </div>
    )

  return (
    <div className="space-y-4">
      {header}
      {/* One row, every control h-9: what to show (tabs) on the left, how to narrow it on the right. */}
      <div data-tour="mcp-toolbar" className="flex flex-wrap items-center gap-2">
        {scoped.length && !managed ? (
          <Tabs
            value={tab}
            onValueChange={(t) => setSearch({ tab: t === 'all' ? undefined : (t as Tab) })}
          >
            <TabsList aria-label={copy.tabsLabel}>
              {TABS.map((t) => (
                <TabsTrigger key={t} value={t}>
                  {copy.tabs[t]}
                  <span className="text-xs text-muted-foreground tabular-nums">{counts[t]}</span>
                </TabsTrigger>
              ))}
            </TabsList>
          </Tabs>
        ) : null}
        <div className="flex w-full items-center gap-2 sm:ml-auto sm:w-auto">
          <Select
            value={view ?? 'all'}
            onValueChange={(v) =>
              setSearch({ view: v === 'all' ? undefined : (v as View), tab: undefined })
            }
          >
            <SelectTrigger aria-label={copy.viewLabel} className="shrink-0">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value="all">{copy.allViews}</SelectItem>
              {VIEWS.filter((v) => v !== 'managed' || manager).map((v) => (
                <SelectItem key={v} value={v}>
                  {copy.views[v]}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
          <SearchInput
            ref={inputRef}
            aria-label={copy.searchLabel}
            value={q}
            onChange={(e) => setSearch({ q: e.target.value || undefined })}
            placeholder={copy.searchPlaceholder}
            aria-keyshortcuts="/"
            className="max-w-none min-w-0 flex-1 sm:w-72 sm:flex-none"
          />
        </div>
      </div>
      {toolkits.isError && !managed ? (
        <StateCard
          tone="warning"
          title={copy.toolkitsFailed}
          action={
            <Button size="sm" variant="outline" onClick={() => void toolkits.refetch()}>
              <RotateCw className="size-3.5" aria-hidden /> {copy.retry}
            </Button>
          }
        />
      ) : null}
      {managed ? (
        <ManagedServers q={q} />
      ) : !scoped.length ? (
        noToolkits && view === 'toolkits' ? null : (
          <ScopeEmpty view={view} actions={scopeEmpty ? actions : null} />
        )
      ) : shown.length ? (
        <ul data-tour="mcp-grid" className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
          {shown.map((s) => (
            <li key={s.id}>
              <ServiceCard service={s} openPopup={openPopup} />
            </li>
          ))}
        </ul>
      ) : q.trim() ? (
        <EmptyState
          icon={SearchX}
          title={copy.noResults(q.trim())}
          action={
            <Button size="sm" variant="outline" onClick={() => setSearch({ q: undefined })}>
              {copy.clearSearch}
            </Button>
          }
        >
          {copy.noResultsHint}
        </EmptyState>
      ) : tab === 'connected' ? (
        <EmptyState
          icon={Plug}
          title={copy.nothingConnected}
          action={
            <Button size="sm" onClick={() => setSearch({ tab: 'available' })}>
              {copy.browseAvailable}
            </Button>
          }
        >
          {copy.nothingConnectedDesc}
        </EmptyState>
      ) : (
        <EmptyState icon={CheckCircle2} title={copy.allConnected}>
          {copy.allConnectedDesc}
        </EmptyState>
      )}
      {noToolkits ? <ToolkitSetup admin={admin} /> : null}
      {dialogs}
    </div>
  )
}

/** Every scope gets the same card; only the copy and the actions differ (legacy `CATALOG_SCOPES`). */
function ScopeEmpty({ view, actions }: { view: CatalogSearch['view']; actions: React.ReactNode }) {
  const e = copy.empty[view ?? 'all']
  return (
    <EmptyState icon={Plug} title={e.title} action={actions ?? undefined}>
      {e.desc}
    </EmptyState>
  )
}

/** The steps to the first toolkit. The Settings link is for admins only: that route sends everyone else away. */
function ToolkitSetup({ admin }: { admin: boolean }) {
  const s = copy.toolkitSetup
  return (
    <StateCard
      title={s.title}
      fix={admin ? undefined : s.askAdmin}
      action={
        admin ? (
          <Link
            to="/settings"
            search={{ section: 'mcp' }}
            {...asButton({ variant: 'outline', size: 'sm', className: 'pointer-coarse:min-h-11' })}
          >
            <Settings aria-hidden /> {s.open}
          </Link>
        ) : undefined
      }
    >
      <p>{s.intro}</p>
      <ol className="mt-1 list-decimal space-y-0.5 pl-5">
        {s.steps.map((step) => (
          <li key={step}>{step}</li>
        ))}
      </ol>
    </StateCard>
  )
}

/** Memoized: every search keystroke re-renders the page. */
const ServiceCard = memo(function ServiceCard({
  service: s,
  openPopup,
}: {
  service: Service
  openPopup: (url: string | undefined) => void
}) {
  const building = s.status === 'building'
  const failed = s.status === 'failed'
  const title =
    s.kind === 'server' ? (
      <Link
        to="/mcp/$connectorId"
        params={{ connectorId: s.id }}
        search={{}}
        className="truncate font-medium underline-offset-4 after:absolute after:inset-0 after:rounded-xl hover:underline focus-visible:outline-none"
      >
        {s.label}
      </Link>
    ) : (
      <span className="truncate font-medium">{s.label}</span>
    )
  return (
    // The title link stretches over the card; the Connect control sits above it (z-10).
    <Card className="relative h-full gap-2 p-4 transition-colors hover:border-primary/40 has-[a:focus-visible]:outline-2 has-[a:focus-visible]:outline-ring">
      <div className="flex items-start gap-3">
        <AgentMark name={s.label} iconUrl={s.logoUrl} size={36} />
        <div className="flex min-w-0 flex-1 flex-col">
          {title}
          <span className="truncate font-mono text-xs text-muted-foreground">{s.name}</span>
        </div>
      </div>
      {building ? (
        <div className="text-sm">
          <p className="font-medium">{copy.building}</p>
          <p className="text-muted-foreground">{copy.buildingHint}</p>
        </div>
      ) : failed ? (
        <div className="text-sm">
          <p className="font-medium text-destructive">{copy.buildFailed}</p>
          <p className="text-muted-foreground">{copy.buildFailedHint}</p>
        </div>
      ) : (
        <p
          className="line-clamp-2 text-sm text-muted-foreground"
          title={s.description ?? undefined}
        >
          {s.description || copy.noDescription}
        </p>
      )}
      <div className="mt-auto flex flex-wrap items-center gap-1.5 pt-1 text-xs">
        <Badge variant="secondary" className="font-normal">
          {copy.tools(s.toolCount)}
        </Badge>
        {s.version ? (
          <Badge variant="outline" className="font-mono font-normal">
            {s.version}
          </Badge>
        ) : null}
        <Badge variant="outline" className="font-normal">
          {s.kind === 'toolkit'
            ? copy.toolkit
            : s.builtin
              ? copy.external
              : s.shared
                ? copy.sharedBy(s.owner)
                : copy.yours}
        </Badge>
        {s.kind === 'server' && (s.shared || s.builtin) ? (
          <Badge variant={s.official ? 'success' : 'muted'} className="font-normal">
            {s.official ? copy.official : copy.community}
          </Badge>
        ) : null}
        {s.privateNetwork ? (
          <Badge variant="outline" className="font-normal" title={copy.privateNetworkHint}>
            {copy.privateNetwork}
          </Badge>
        ) : null}
        <div className="ml-auto flex items-center gap-1.5">
          {s.status && s.status !== 'active' ? <ServerStatusBadge status={s.status} /> : null}
          {canConnect(s) ? (
            <ConnectControl target={s} openPopup={openPopup} className="relative z-10" />
          ) : null}
        </div>
      </div>
    </Card>
  )
})
