/**
 * The Model providers page's list (plan §4.1, §4.6): the providers the viewer's configs can use, as short lists: the ones they added
 * (theirs alone), the ones other superusers added (superusers share theirs), the built-in ones, and any the router
 * can't call. A provider is one line (its name, how many models it offers) that opens for its connection, model list
 * and prices; one that needs the viewer (a failed refresh, nothing using it yet) starts open. Below, folded away, the
 * read-only registry of the models used when a config picks by difficulty.
 */
import {
  AlertTriangle,
  Ban,
  ChevronRight,
  CircleDollarSign,
  Layers,
  Link2,
  List,
  MoreHorizontal,
  Package,
  Plus,
  User,
  Users,
  type LucideIcon,
} from 'lucide-react'
import { useId, useState, type ReactNode } from 'react'
import { EmptyState } from '@nasiko/ui/composites/state-card'
import { Badge } from '@nasiko/ui/primitives/badge'
import { Button } from '@nasiko/ui/primitives/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@nasiko/ui/primitives/dropdown-menu'
import { Skeleton } from '@nasiko/ui/primitives/skeleton'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@nasiko/ui/primitives/table'
import { ConfirmDialog } from '@nasiko/features/agents/components/dialogs'
import { relTime } from '@nasiko/features/agents/format'
import { cn } from '@nasiko/ui/lib/utils'
import { useAnnounce } from '../announce'
import { referencingConfigs, useDeleteCustomProvider, useSyncCustomProvider } from '../api'
import { copy } from '../copy'
import { routerError } from '../errors'
import { modelPriceLabel, providerName } from '../format'
import { isRoutable } from '../routing'
import { MODELS_INLINE } from '../tuning'
import type { CustomProvider, LlmConfig, ModelMapping, ProviderCatalog } from '../types'
import { ProviderMark } from './bits'
import { SectionError } from './SectionError'

interface Q<T> {
  data?: T
  isPending: boolean
  isError: boolean
  error: unknown
  refetch: () => unknown
}

const price = (v: number | null | undefined) =>
  v === null || v === undefined ? '—' : `$${v.toFixed(2)}`

/** The model list failed to refresh, or the last price update failed. */
const needsAttention = (p: CustomProvider) =>
  p.last_sync_status === 'error' || !!p.last_sync_error || p.last_pricing_sync_status === 'failed'

/** A base URL's host, or the text as typed when it isn't a URL. */
function host(url: string): string {
  try {
    return new URL(url).host
  } catch {
    return url
  }
}

export function ProvidersSection({
  catalog,
  custom,
  registry,
  superuser,
  viewer,
  configs,
  onAdd,
  onEdit,
  onUse,
}: {
  /** The viewer's configs: a provider of theirs that none names gets "Create a config with it". */
  configs: readonly LlmConfig[] | undefined
  /** Start a config on a provider and its default model. */
  onUse: (provider: string, model: string) => void
  catalog: Q<ProviderCatalog[]>
  custom: Q<CustomProvider[]>
  registry: Q<ModelMapping[]>
  superuser: boolean
  /** The signed-in user's id: a provider they registered gets its actions. */
  viewer?: string
  onAdd: () => void
  onEdit: (p: CustomProvider) => void
}) {
  const canManage = (p: CustomProvider) => superuser || (!!viewer && p.created_by === viewer)
  const customs = custom.data ?? []
  const labels = customs.map((c) => c.label)
  const byLabel = new Map(customs.map((c) => [c.label, c]))
  // Custom providers with nothing in the catalog yet (never synced) still get a row.
  const groups = [...(catalog.data ?? [])]
  for (const c of customs)
    if (!groups.some((g) => g.provider === c.label))
      groups.push({
        provider: c.label,
        provider_id: c.id,
        display_name: c.display_name,
        models: [],
      })
  const used = new Set((configs ?? []).map((c) => c.provider))
  const mine = (g: ProviderCatalog) => {
    const c = byLabel.get(g.provider)
    return !!c && !!viewer && c.created_by === viewer
  }
  const routable = (g: ProviderCatalog) => isRoutable(g.provider, labels)
  // Yours first, then what other superusers share, then the built-in ones, then what can't be called.
  const sections = [
    {
      icon: User,
      title: copy.groups.yours,
      note: copy.groups.yoursNote,
      rows: groups.filter(mine),
    },
    {
      icon: Users,
      title: superuser ? copy.groups.shared : copy.groups.sharedWithYou,
      note: superuser ? copy.groups.sharedNote : copy.groups.sharedWithYouNote,
      rows: groups.filter((g) => byLabel.has(g.provider) && !mine(g)),
    },
    {
      icon: Package,
      title: copy.groups.builtIn,
      note: copy.groups.builtInNote,
      rows: groups.filter((g) => !byLabel.has(g.provider) && routable(g)),
    },
    {
      icon: Ban,
      title: copy.groups.unavailable,
      note: copy.groups.unavailableNote,
      rows: groups.filter((g) => !byLabel.has(g.provider) && !routable(g)),
    },
  ].filter((s) => s.rows.length)
  const usable = groups.filter(routable)
  const models = usable.reduce((n, g) => n + g.models.length, 0)
  const attention = customs.filter(needsAttention).length
  return (
    <section
      id="router-providers"
      aria-labelledby="router-providers-h"
      className="scroll-mt-4 space-y-6"
    >
      <h2 id="router-providers-h" tabIndex={-1} className="sr-only">
        {copy.providersTitle}
      </h2>
      <div className="flex flex-wrap items-center justify-between gap-3">
        <p className="text-sm text-muted-foreground">
          {catalog.data ? copy.providersSummary(usable.length, models, attention) : null}
        </p>
        <Button size="sm" onClick={onAdd} className="pointer-coarse:min-h-11">
          <Plus aria-hidden /> {copy.addCustom}
        </Button>
      </div>
      {catalog.isPending ? (
        <Skeleton className="h-32" />
      ) : catalog.isError && !catalog.data ? (
        <SectionError
          title={copy.catalogFailed}
          error={catalog.error}
          onRetry={() => void catalog.refetch()}
        />
      ) : (
        <>
          {/* No provider of anyone's adding to show: say what adding one is for, where "Yours" would be. */}
          {custom.data && !customs.length ? (
            <div className="space-y-2">
              <h3 className="flex items-center gap-1.5 text-sm font-medium">
                <User className="size-4 text-muted-foreground" aria-hidden />
                {copy.groups.yours}
              </h3>
              <div className="flex flex-wrap items-center justify-between gap-x-6 gap-y-3 rounded-lg border border-dashed border-border px-4 py-4">
                <div className="min-w-0 flex-1 basis-80">
                  <p className="text-sm font-medium">{copy.noProvidersTitle}</p>
                  <p className="text-sm text-muted-foreground">{copy.noProvidersText}</p>
                </div>
                <Button
                  size="sm"
                  variant="outline"
                  onClick={onAdd}
                  className="pointer-coarse:min-h-11"
                >
                  <Plus aria-hidden /> {copy.noProvidersAdd}
                </Button>
              </div>
            </div>
          ) : null}
          {sections.map((s) => (
            <div key={s.title} className="space-y-2">
              <div>
                <h3 className="flex items-center gap-1.5 text-sm font-medium">
                  <s.icon className="size-4 text-muted-foreground" aria-hidden />
                  {s.title}
                </h3>
                <p className="text-xs text-muted-foreground">{s.note}</p>
              </div>
              <ul
                aria-label={s.title}
                className="divide-y divide-border rounded-lg border border-border bg-card"
              >
                {s.rows.map((g) => {
                  const c = byLabel.get(g.provider)
                  const manage = !!c && canManage(c)
                  return (
                    <ProviderItem
                      key={g.provider}
                      group={g}
                      custom={c}
                      routable={routable(g)}
                      manage={manage}
                      // Only while the configs are read: an unread list must not make every provider look unused.
                      unused={!!c && manage && !!configs && !used.has(g.provider)}
                      onEdit={onEdit}
                      onUse={onUse}
                    />
                  )
                })}
              </ul>
            </div>
          ))}
        </>
      )}
      {custom.isError ? (
        <SectionError
          error={custom.error}
          onRetry={() => void custom.refetch()}
          title={copy.customProviders}
        />
      ) : null}
      <Registry registry={registry} />
    </section>
  )
}

function ProviderItem({
  group,
  custom,
  routable,
  manage,
  unused,
  onEdit,
  onUse,
}: {
  group: ProviderCatalog
  custom?: CustomProvider
  routable: boolean
  manage: boolean
  /** A provider the viewer manages that none of their configs names. */
  unused: boolean
  onEdit: (p: CustomProvider) => void
  onUse: (provider: string, model: string) => void
}) {
  const id = useId()
  const attention = !!custom && needsAttention(custom)
  // What needs the viewer starts open; the rest is one line until asked for.
  const [open, setOpen] = useState(attention || unused)
  const [all, setAll] = useState(false)
  const name = providerName(group.provider, group.display_name)
  const shown = all ? group.models : group.models.slice(0, MODELS_INLINE)
  const toolsKnown = group.models.some((m) => m.supports_tools != null)
  // Listed, but with no token price: its cost isn't tracked (a speech model's unit price is not one).
  const unpriced = group.models.filter((m) => !m.pricing_available).length
  return (
    <li data-provider={group.provider} className="text-sm">
      <div className="flex items-center gap-2 py-1 pr-3 pl-1">
        <Button
          variant="ghost"
          aria-expanded={open}
          aria-controls={id}
          onClick={() => setOpen(!open)}
          className="h-auto min-w-0 flex-1 justify-start gap-3 px-3 py-2 text-left font-normal whitespace-normal pointer-coarse:min-h-11"
        >
          <ChevronRight
            className={cn(
              'size-4 shrink-0 text-muted-foreground transition-transform motion-reduce:transition-none',
              open && 'rotate-90',
            )}
            aria-hidden
          />
          <ProviderMark provider={group.provider} name={name} />
          <span className="min-w-0">
            <span className="block truncate font-medium">{name}</span>
            <span className="block text-xs text-muted-foreground">
              {routable
                ? copy.providerModels(group.models.length, unpriced)
                : copy.providerCantCall}
            </span>
          </span>
        </Button>
        {attention ? (
          <Badge variant="outline" className="text-warning">
            {copy.needsAttention}
          </Badge>
        ) : unused ? (
          <Badge variant="outline">{copy.notUsedBadge}</Badge>
        ) : null}
        {custom && manage ? <CustomMenu p={custom} onEdit={onEdit} /> : null}
      </div>
      {open ? (
        <div id={id} className="space-y-4 border-t border-border bg-muted/20 px-4 py-4 sm:pl-12">
          {!routable ? (
            <p className="flex items-start gap-1.5 text-xs text-warning">
              <AlertTriangle className="mt-0.5 size-3.5 shrink-0" aria-hidden />
              {copy.notRoutable(group.provider)}
            </p>
          ) : null}
          {custom ? (
            <dl className="grid gap-x-6 gap-y-3 text-xs sm:grid-cols-3">
              <Fact icon={Link2} label={copy.factConnection}>
                {copy.connection(host(custom.base_url), custom.api_key_set)}
                <span className="block font-mono text-muted-foreground">{custom.label}</span>
              </Fact>
              <Fact icon={List} label={copy.factModels}>
                <SyncStatus p={custom} />
              </Fact>
              <Fact icon={CircleDollarSign} label={copy.factPrices}>
                <PriceStatus p={custom} />
              </Fact>
            </dl>
          ) : null}
          {custom && unused ? (
            <div className="flex flex-wrap items-center gap-3">
              <span className="text-xs text-muted-foreground">{copy.notUsedYetProvider}</span>
              <Button
                size="sm"
                className="pointer-coarse:min-h-11"
                onClick={() => onUse(custom.label, custom.default_model ?? '')}
              >
                {copy.cpReadyUse}
              </Button>
            </div>
          ) : null}
          {group.models.length ? (
            <div className="max-w-2xl overflow-x-auto">
              <Table className="text-xs">
                <TableHeader>
                  <TableRow className="hover:bg-transparent">
                    <TableHead className={MODEL_HEAD}>{copy.labelModel}</TableHead>
                    <TableHead className={cn(MODEL_HEAD, 'text-right')}>
                      {copy.modelsInput}
                    </TableHead>
                    <TableHead className={cn(MODEL_HEAD, 'text-right')}>
                      {copy.modelsOutput}
                    </TableHead>
                    {toolsKnown ? (
                      <TableHead className={MODEL_HEAD}>{copy.modelsTools}</TableHead>
                    ) : null}
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {shown.map((m) => (
                    <TableRow key={m.model} className="border-t border-border hover:bg-transparent">
                      <TableCell className="px-0 py-1.5 pr-4 font-mono">
                        {m.model}
                        {m.is_voice ? (
                          <span className="ml-2 font-sans text-muted-foreground">{copy.voice}</span>
                        ) : null}
                      </TableCell>
                      {m.pricing_available ? (
                        <>
                          <TableCell className="px-0 py-1.5 pr-4 text-right tabular-nums">
                            {price(m.input_price_per_1m)}
                          </TableCell>
                          <TableCell className="px-0 py-1.5 pr-4 text-right tabular-nums">
                            {price(m.output_price_per_1m)}
                          </TableCell>
                        </>
                      ) : (
                        <TableCell
                          colSpan={2}
                          className="px-0 py-1.5 pr-4 text-right text-muted-foreground"
                        >
                          {/* A speech model's per-minute or per-character price, else "no price". */}
                          {modelPriceLabel({ ...m, is_voice: false })}
                        </TableCell>
                      )}
                      {toolsKnown ? (
                        <TableCell className="px-0 py-1.5">
                          {m.supports_tools === false ? (
                            <Badge variant="outline" className="text-warning">
                              {copy.noTools}
                            </Badge>
                          ) : m.supports_tools ? (
                            copy.modelsToolsYes
                          ) : null}
                        </TableCell>
                      ) : null}
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            </div>
          ) : (
            <p className="text-xs text-muted-foreground">{copy.noModels}</p>
          )}
          {group.models.length > MODELS_INLINE ? (
            <Button
              size="sm"
              variant="ghost"
              className="h-7 px-2 text-xs text-primary-text"
              aria-expanded={all}
              onClick={() => setAll(!all)}
            >
              {all ? copy.modelsShowFewer : copy.modelsShowAll(group.models.length)}
            </Button>
          ) : null}
          {unpriced ? (
            <p className="max-w-prose text-xs text-muted-foreground">
              {copy.unpricedModels(unpriced)} {copy.unpricedWhy}
            </p>
          ) : null}
        </div>
      ) : null}
    </li>
  )
}

const MODEL_HEAD = 'h-auto px-0 py-1 pr-4 text-xs font-normal text-muted-foreground'

function Fact({
  icon: Icon,
  label,
  children,
}: {
  icon: LucideIcon
  label: string
  children: ReactNode
}) {
  return (
    <div className="min-w-0">
      <dt className="flex items-center gap-1.5 text-muted-foreground">
        <Icon className="size-3.5 shrink-0" aria-hidden />
        {label}
      </dt>
      <dd className="mt-0.5">{children}</dd>
    </div>
  )
}

function SyncStatus({ p }: { p: CustomProvider }) {
  const text =
    p.last_sync_status === 'error' || p.last_sync_error
      ? copy.sync.failed(p.last_sync_error ?? 'unknown error')
      : p.last_sync_at
        ? copy.sync.synced(relTime(p.last_sync_at))
        : copy.sync.never
  return <span className={cn(p.last_sync_error && 'text-warning')}>{text}</span>
}

/** The price update's outcome; a dash on a server that doesn't report one. */
function PriceStatus({ p }: { p: CustomProvider }) {
  if (p.last_pricing_sync_status === undefined) return <span>—</span>
  const failed = p.last_pricing_sync_status === 'failed'
  const err = p.last_pricing_sync_error ?? 'unknown error'
  const text = failed
    ? p.last_pricing_success_at
      ? copy.prices.failedStale(err, relTime(p.last_pricing_success_at))
      : copy.prices.failedNone(err)
    : p.last_pricing_success_at
      ? copy.prices.updated(relTime(p.last_pricing_success_at), p.last_pricing_success_models)
      : copy.prices.never
  return <span className={cn(failed && 'text-warning')}>{text}</span>
}

function CustomMenu({ p, onEdit }: { p: CustomProvider; onEdit: (p: CustomProvider) => void }) {
  const sync = useSyncCustomProvider()
  const del = useDeleteCustomProvider()
  const announce = useAnnounce()
  const [confirming, setConfirming] = useState(false)
  const refs = referencingConfigs(del.error)
  return (
    <div className="space-y-1">
      <DropdownMenu>
        <DropdownMenuTrigger
          render={
            <Button
              size="sm"
              variant="ghost"
              className="size-8 px-0 pointer-coarse:size-11"
              aria-label={copy.configActions(p.display_name)}
            />
          }
        >
          <MoreHorizontal className="size-4" aria-hidden />
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end">
          <DropdownMenuItem onClick={() => onEdit(p)}>{copy.edit}</DropdownMenuItem>
          <DropdownMenuItem
            disabled={sync.isPending}
            onClick={() =>
              sync.mutate(p.id, {
                onSuccess: (r) => announce(copy.syncDone(p.display_name, r.discovered_models)),
                onError: (e) => announce(routerError(e).problem),
              })
            }
          >
            {sync.isPending ? copy.sync.syncing : copy.syncNow}
          </DropdownMenuItem>
          <DropdownMenuSeparator />
          <DropdownMenuItem
            className="text-destructive"
            onClick={() => {
              del.reset()
              setConfirming(true)
            }}
          >
            {copy.delete}
          </DropdownMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>
      {sync.isError ? (
        <p className="text-xs text-destructive">{routerError(sync.error).problem}</p>
      ) : null}
      <ConfirmDialog
        open={confirming}
        onOpenChange={setConfirming}
        title={copy.deleteTitle(p.display_name)}
        body={copy.deleteBody}
        confirmLabel={copy.delete}
        destructive
        pending={del.isPending}
        onConfirm={() =>
          del.mutate(p.id, {
            onSuccess: () => {
              setConfirming(false)
              announce(copy.deleted(p.display_name))
            },
          })
        }
      >
        {refs ? (
          <p role="alert" className="text-sm text-destructive">
            {copy.cpDeleteRefs(refs.join(', '))}
          </p>
        ) : null}
        {del.isError && !refs ? (
          <p role="alert" className="text-sm text-destructive">
            {routerError(del.error).problem}
          </p>
        ) : null}
      </ConfirmDialog>
    </div>
  )
}

const TIER_HEAD = 'h-auto px-0 py-1 pr-2 text-xs text-muted-foreground'

/** The models used when a config picks by difficulty: superuser-set and read-only here, so folded away by default. */
function Registry({ registry }: { registry: Q<ModelMapping[]> }) {
  const id = useId()
  const [open, setOpen] = useState(false)
  if (registry.isPending) return <Skeleton className="h-11" />
  const rows = registry.data ?? []
  const providers = [...new Set(rows.map((r) => r.provider))]
  return (
    <div className="rounded-lg border border-border bg-card text-sm">
      <Button
        variant="ghost"
        aria-expanded={open}
        aria-controls={id}
        onClick={() => setOpen(!open)}
        className="h-auto w-full justify-start gap-3 px-4 py-3 text-left font-normal whitespace-normal pointer-coarse:min-h-11"
      >
        <ChevronRight
          className={cn(
            'size-4 shrink-0 text-muted-foreground transition-transform motion-reduce:transition-none',
            open && 'rotate-90',
          )}
          aria-hidden
        />
        <Layers className="size-4 shrink-0 text-muted-foreground" aria-hidden />
        <span className="min-w-0">
          <span className="block font-medium">{copy.registryTitle}</span>
          <span className="block text-xs text-muted-foreground">{copy.registryWayOut}</span>
        </span>
      </Button>
      {open ? (
        <div id={id} className="border-t border-border px-4 py-3 sm:pl-12">
          {registry.isError && !registry.data ? (
            <SectionError
              title={copy.registryTitle}
              error={registry.error}
              onRetry={() => void registry.refetch()}
            />
          ) : rows.length === 0 ? (
            <EmptyState title={copy.registryEmpty} />
          ) : (
            <Table className="text-xs">
              <TableHeader>
                <TableRow className="hover:bg-transparent">
                  <TableHead className={TIER_HEAD}>{copy.colProvider}</TableHead>
                  {copy.tierLabels.map((t) => (
                    <TableHead key={t} className={TIER_HEAD}>
                      {t}
                    </TableHead>
                  ))}
                </TableRow>
              </TableHeader>
              <TableBody>
                {providers.map((p) => (
                  <TableRow key={p} className="border-t border-border hover:bg-transparent">
                    <TableCell className="px-0 py-1 pr-2">{providerName(p)}</TableCell>
                    {[1, 2, 3].map((tier) => (
                      <TableCell key={tier} className="px-0 py-1 pr-2 font-mono">
                        {rows.find((r) => r.provider === p && r.tier === tier)?.model ?? '—'}
                      </TableCell>
                    ))}
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          )}
        </div>
      ) : null}
    </div>
  )
}
