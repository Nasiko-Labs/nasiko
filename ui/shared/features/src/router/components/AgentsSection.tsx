/**
 * Agents (plan §4.2): one row per agent the viewer owns, then per agent shared with them, a page at a time. An owned
 * row has its configured routing, key, 30-day router spend and Change (the routing sheet); a shared one is SharedRow.
 * Each row's routing arrives separately (fan-out), so a pending or failed row never blocks the others. Agent and
 * Spend sort; a name search appears from AGENT_SEARCH_MIN agents. The viewer's own rows can be ticked to give several
 * agents one config in a single write (the bar above the table).
 */
import { Link } from '@tanstack/react-router'
import { ArrowDown, ArrowUp, Bot, RotateCw, SearchX } from 'lucide-react'
import { useState, type ReactNode } from 'react'
import { Pager } from '@nasiko/ui/composites/pager'
import { SearchInput } from '@nasiko/ui/composites/search-input'
import { EmptyState } from '@nasiko/ui/composites/state-card'
import { Button, asButton } from '@nasiko/ui/primitives/button'
import { Checkbox } from '@nasiko/ui/primitives/checkbox'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@nasiko/ui/primitives/select'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@nasiko/ui/primitives/table'
import { Tooltip, TooltipContent, TooltipTrigger } from '@nasiko/ui/primitives/tooltip'
import { AgentLinkTo } from '@nasiko/features/agents/components/bits'
import { harnessIntegration, isHarness, isSessionAgent } from '@nasiko/features/agents/status'
import type { Agent } from '@nasiko/features/agents/types'
import { fmtInt, fmtLocalTime } from '@nasiko/ui/lib/format'
import { cn } from '@nasiko/ui/lib/utils'
import { useAnnounce } from '../announce'
import { useBatchAttach } from '../api'
import { copy } from '../copy'
import { rowClick } from '../focus'
import { routerError } from '../errors'
import { sourceLabel } from '../format'
import { matchesAgent, routingUnsupported, type RowRead } from '../routing'
import { AGENT_SEARCH_MIN, AGENTS_PAGE, CONFIG_CACHE_SECONDS } from '../tuning'
import type { LlmConfig } from '../types'
import {
  CELL,
  CHANGE_BUTTON,
  ModelCell,
  PaidCell,
  ROW,
  ROW_OPENS,
  ROW_STILL,
  SpendCell,
  type SpendState,
} from './agentCells'
import { AgentTile, LinkButton } from './bits'
import { SharedRow, type SharedAgents } from './SharedRows'

export interface AgentRow {
  agent: Agent
  read: RowRead
}

const HEAD = 'h-auto px-1.5 py-2 text-xs text-muted-foreground first:pl-4 last:pr-4'
/** The bulk bar's choice for "detach": a config id is a UUID, so it cannot collide. */
const FOLLOW_DEFAULT = 'default'

/** An agent whose routing this page can change: it read, and the router can route it. */
const changeable = (r: AgentRow) =>
  r.read.state === 'ok' && !routingUnsupported(harnessIntegration(r.agent))

/** A row of the table: an agent of the viewer's own (with its routing read), or one shared with them. */
interface Item {
  agent: Agent
  row?: AgentRow
}
type SortKey = 'agent' | 'spend'
interface Sort {
  key: SortKey
  up: boolean
}
const nameOf = (a: Agent) => a.display_name || a.name
// Not in copy.ts: that module is in an app's shell chunk, whose size budget has no room left.
const SHARED_LIST_FAILED = 'Couldn’t list the agents shared with you'

/** By name, or by 30-day spend with agents that have none last whichever way it runs; ties by name. */
const compare = (sort: Sort, spend: SpendState) => (a: Item, b: Item) => {
  const dir = sort.up ? 1 : -1
  const byName = nameOf(a.agent).localeCompare(nameOf(b.agent))
  if (sort.key === 'agent') return dir * byName
  const cost = (i: Item) => spend.byAgent.get(i.agent.id)?.total_cost_usd
  const [x, y] = [cost(a), cost(b)]
  if (x === undefined || y === undefined) return x === y ? byName : x === undefined ? 1 : -1
  return dir * (x - y) || byName
}

export function AgentsSection({
  rows,
  total,
  spend,
  updated,
  onChange,
  onRetry,
  onShowConfig,
  filterLabel,
  filters,
  configs,
  onBulkSaved,
  shared,
  sharedOnly,
}: {
  /** The Shared with you tab: no agents of the viewer's own, so an empty table says nothing is shared. */
  sharedOnly: boolean
  /** The agents others shared with the viewer: rows of the same table, after their own. */
  shared: SharedAgents
  /** The viewer's configs, for the bar that sets one on every ticked agent. */
  configs: readonly LlmConfig[] | undefined
  /** After a bulk save: the agents changed and when, for each row's "Updated" marker. */
  onBulkSaved: (ids: readonly string[], at: number) => void
  rows: readonly AgentRow[]
  /** All owned agents, before a filter: decides whether the search shows (so a filter never hides a typed query). */
  total: number
  /** Scroll to and focus a config's row in Your configs (plan §4.1). */
  onShowConfig: (configId: string) => void
  spend: SpendState
  updated: ReadonlyMap<string, number>
  /** Opens the routing sheet; `order` is the rows that can be changed, as shown, for its Previous/Next. */
  onChange: (a: Agent, order: readonly string[]) => void
  onRetry: (id: string) => void
  filterLabel: string | null
  /** The routing summary's filter tabs: the left of the table's toolbar. */
  filters: ReactNode
}) {
  const [query, setQuery] = useState('')
  const [sort, setSort] = useState<Sort | null>(null)
  const [ticked, setTicked] = useState<ReadonlySet<string>>(new Set())
  const [paging, setPaging] = useState({ view: '', page: 0 })
  const searchable = total + shared.count >= AGENT_SEARCH_MIN
  const q = searchable ? query : ''
  // The viewer's own agents, then the ones shared with them, each by name; a sort mixes the two.
  const items = [
    ...rows.map((row): Item => ({ agent: row.agent, row })),
    ...shared.agents.map((agent): Item => ({ agent })),
  ].filter((i) => matchesAgent(i.agent, q))
  if (sort) items.sort(compare(sort, spend))
  // A page at a time, on every tab: a shared row is a read of its own, so only the page's are made. Another filter,
  // search or sort is another list, which starts on its first page.
  const view = `${filterLabel}|${q.trim()}|${sort?.key}|${sort?.up}`
  const pages = Math.max(1, Math.ceil(items.length / AGENTS_PAGE))
  const page = paging.view === view ? Math.min(paging.page, pages - 1) : 0
  const shown = items.slice(page * AGENTS_PAGE, (page + 1) * AGENTS_PAGE)
  const mine = (list: readonly Item[]) =>
    list.flatMap((i) => (i.row && changeable(i.row) ? [i.agent.id] : []))
  // The sheet steps through the viewer's own agents on the page, as shown; rows whose routing didn't read can't be
  // changed, so they're skipped, and so are harnesses the LLM router can't route (Cursor).
  const order = mine(shown)
  // A tick only counts while its row is in view, so a page, filter or search never leaves hidden agents in a bulk
  // change. A shared agent can be ticked with the viewer's own: one write sets both.
  const tickable = shown.flatMap((i) => (!i.row || changeable(i.row) ? [i.agent.id] : []))
  const chosen = tickable.filter((id) => ticked.has(id))
  const tick = (ids: readonly string[], on: boolean) =>
    setTicked((prev) => {
      const next = new Set(prev)
      for (const id of ids) {
        if (on) next.add(id)
        else next.delete(id)
      }
      return next
    })
  const sortBy = (key: SortKey) =>
    // Names start A to Z, spend starts with the largest.
    setSort(sort?.key === key ? { key, up: !sort.up } : { key, up: key === 'agent' })
  const ariaSort = (key: SortKey) =>
    sort?.key === key ? (sort.up ? 'ascending' : 'descending') : undefined
  const arrow = (key: SortKey) => {
    if (sort?.key !== key) return null
    const Icon = sort.up ? ArrowUp : ArrowDown
    return <Icon className="size-3" aria-hidden />
  }
  const none = rows.length + shared.agents.length === 0 && !shared.failed
  const row = (r: AgentRow) => (
    <Row
      key={r.agent.id}
      row={r}
      spend={spend}
      updatedAt={updated.get(r.agent.id)}
      onChange={() => onChange(r.agent, order)}
      onRetry={() => onRetry(r.agent.id)}
      onShowConfig={onShowConfig}
      ticked={ticked.has(r.agent.id)}
      onTick={changeable(r) ? (on) => tick([r.agent.id], on) : undefined}
    />
  )
  return (
    <section
      data-tour="router-agents"
      id="router-agents"
      aria-labelledby="router-agents-h"
      className="scroll-mt-4"
    >
      <div className="mb-2">
        <h2 id="router-agents-h" tabIndex={-1} className="text-base font-medium outline-none">
          {copy.agentsTitle}
        </h2>
        <p className="text-sm text-muted-foreground">{copy.agentsSub}</p>
      </div>
      {/* One object: the toolbar is the table's top edge, so its filters read as the table's own. */}
      <div className="rounded-lg border border-border bg-card">
        <div
          data-tour="router-agent-filters"
          className="flex flex-wrap items-center gap-2 border-b border-border p-2"
        >
          {filters}
          {searchable ? (
            <SearchInput
              aria-label={copy.searchAgents}
              placeholder={copy.searchAgents}
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              className="max-w-none sm:ml-auto sm:w-64"
            />
          ) : null}
        </div>
        {!none && items.length === 0 && q.trim() ? (
          <EmptyState icon={SearchX} title={copy.searchNone(query.trim())} className="border-0">
            {copy.searchNoneText}
          </EmptyState>
        ) : none ? (
          filterLabel ? (
            // The All tab above clears the filter.
            <EmptyState
              icon={SearchX}
              title={sharedOnly ? copy.noneShared : copy.noneInFilter}
              className="border-0"
            >
              {sharedOnly ? copy.noneSharedText : copy.noneInFilterText}
            </EmptyState>
          ) : (
            <EmptyState
              icon={Bot}
              title={copy.noAgents}
              className="border-0"
              action={
                <Link
                  to="/agents"
                  search={{}}
                  {...asButton({
                    variant: 'outline',
                    size: 'sm',
                    className: 'pointer-coarse:min-h-11',
                  })}
                >
                  {copy.toAgents}
                </Link>
              }
            >
              {copy.noAgentsText}
            </EmptyState>
          )
        ) : (
          <>
            {chosen.length ? (
              <BulkBar
                ids={chosen}
                configs={configs ?? []}
                onClear={() => setTicked(new Set())}
                onSaved={(at) => {
                  onBulkSaved(chosen, at)
                  setTicked(new Set())
                }}
              />
            ) : null}
            <Table aria-label={copy.agentsTitle} className="max-md:block md:table-fixed">
              <TableHeader className="max-md:sr-only">
                <TableRow className="hover:bg-transparent">
                  <TableHead className={cn(HEAD, 'w-10')}>
                    <Checkbox
                      aria-label={copy.selectAll}
                      disabled={!tickable.length}
                      checked={tickable.length > 0 && chosen.length === tickable.length}
                      indeterminate={chosen.length > 0 && chosen.length < tickable.length}
                      onCheckedChange={(on) => tick(tickable, on)}
                    />
                  </TableHead>
                  <TableHead className={HEAD} aria-sort={ariaSort('agent')}>
                    <LinkButton
                      className="inline-flex items-center gap-1 text-xs font-medium text-inherit hover:text-foreground hover:no-underline"
                      onClick={() => sortBy('agent')}
                    >
                      {copy.colAgent}
                      {arrow('agent')}
                    </LinkButton>
                  </TableHead>
                  <TableHead className={cn(HEAD, 'w-[11%]')}>{copy.colOwner}</TableHead>
                  <TableHead className={cn(HEAD, 'w-[17%]')}>{copy.colConfig}</TableHead>
                  <TableHead className={cn(HEAD, 'w-[19%]')}>{copy.colModel}</TableHead>
                  <TableHead className={cn(HEAD, 'w-[10%]')}>{copy.colPaid}</TableHead>
                  <TableHead className={cn(HEAD, 'w-28 text-right')} aria-sort={ariaSort('spend')}>
                    <Tooltip>
                      <TooltipTrigger
                        render={
                          <LinkButton
                            className="inline-flex items-center gap-1 font-medium text-inherit underline decoration-dotted"
                            onClick={() => sortBy('spend')}
                          />
                        }
                      >
                        {copy.colSpend}
                        {arrow('spend')}
                      </TooltipTrigger>
                      <TooltipContent className="max-w-xs">{copy.spendTip}</TooltipContent>
                    </Tooltip>
                  </TableHead>
                  <TableHead className={cn(HEAD, 'w-24')}>
                    <span className="sr-only">{copy.colActions}</span>
                  </TableHead>
                </TableRow>
              </TableHeader>
              <TableBody className="max-md:block">
                {shown.map((i) =>
                  i.row ? (
                    row(i.row)
                  ) : (
                    <SharedRow
                      key={i.agent.id}
                      agent={i.agent}
                      configs={configs ?? []}
                      spend={spend}
                      onShowConfig={onShowConfig}
                      ticked={ticked.has(i.agent.id)}
                      onTick={(on) => tick([i.agent.id], on)}
                    />
                  ),
                )}
              </TableBody>
            </Table>
            {shared.failed ? (
              <div className="flex flex-wrap items-center gap-2 border-t border-border px-4 py-2 text-sm">
                <span className="text-destructive">{SHARED_LIST_FAILED}</span>
                <Button
                  size="sm"
                  variant="outline"
                  className="h-7 pointer-coarse:min-h-11"
                  onClick={shared.onRetry}
                >
                  {copy.retry}
                </Button>
              </div>
            ) : null}
            {pages > 1 ? (
              <div className="flex flex-wrap items-center justify-between gap-2 border-t border-border px-4 py-2 text-xs text-muted-foreground">
                <span>
                  {copy.pageRange(
                    fmtInt(page * AGENTS_PAGE + 1),
                    fmtInt(page * AGENTS_PAGE + shown.length),
                    fmtInt(items.length),
                  )}
                </span>
                <Pager page={page} pages={pages} onPage={(n) => setPaging({ view, page: n })} />
              </div>
            ) : null}
            <Footer spend={spend} />
          </>
        )}
      </div>
    </section>
  )
}

function Row({
  row,
  spend,
  updatedAt,
  onChange,
  onRetry,
  onShowConfig,
  ticked,
  onTick,
}: {
  row: AgentRow
  spend: SpendState
  updatedAt?: number
  onChange: () => void
  onRetry: () => void
  onShowConfig: (id: string) => void
  ticked: boolean
  /** Absent when this agent's routing can't be changed here: its box is off. */
  onTick?: (on: boolean) => void
}) {
  const { agent, read } = row
  const name = agent.display_name || agent.name
  const harness = isHarness(agent)
  const unsupported = routingUnsupported(harnessIntegration(agent))
  const config = read.state === 'ok' ? read.routing.llm_config : null
  const canChange = read.state === 'ok' && !unsupported
  return (
    <TableRow
      data-agent={agent.id}
      data-state={ticked ? 'selected' : undefined}
      className={cn(ROW, canChange ? ROW_OPENS : ROW_STILL)}
      onClick={canChange ? rowClick(onChange) : undefined}
    >
      <TableCell data-row-own-click className={CELL}>
        <Checkbox
          aria-label={copy.selectAgent(name)}
          disabled={!onTick}
          checked={ticked}
          onCheckedChange={(on) => onTick?.(on)}
        />
      </TableCell>
      <TableCell className={CELL}>
        <div className="flex min-w-0 items-center gap-2" title={name}>
          <AgentTile agent={agent} />
          <div className="min-w-0">
            <AgentLinkTo id={agent.id} className="block truncate font-medium">
              {name}
            </AgentLinkTo>
            {unsupported ? (
              <span
                id={`routing-unsupported-${agent.id}`}
                className="block truncate text-xs text-muted-foreground"
                title={copy.routingUnsupported}
              >
                {copy.routingUnsupported}
              </span>
            ) : harness || isSessionAgent(agent) ? (
              <span className="block truncate text-xs text-muted-foreground">
                {harness ? copy.codingHarness : copy.codingSessions}
              </span>
            ) : null}
          </div>
        </div>
      </TableCell>
      <TableCell className={cn(CELL, 'text-muted-foreground max-md:hidden')}>
        {copy.ownerYou}
      </TableCell>
      {read.state === 'ok' ? (
        <>
          <TableCell className={cn(CELL, 'min-w-0')} data-source={read.routing.source}>
            {config ? (
              <span className="flex min-w-0 items-baseline gap-2">
                <LinkButton
                  className="block min-w-0 truncate text-sm font-normal text-foreground"
                  onClick={() => onShowConfig(config.id)}
                >
                  {config.name}
                </LinkButton>
                {/* A row on the viewer's default says so beside the config's name. */}
                {read.routing.source === 'owner-default' ? (
                  <span className="shrink-0 text-xs text-muted-foreground">
                    {sourceLabel(read.routing.source, true)}
                  </span>
                ) : null}
              </span>
            ) : (
              <span className="text-muted-foreground">
                {read.routing.granted ? copy.providedKey : copy.source.none}
              </span>
            )}
          </TableCell>
          <TableCell className={cn(CELL, 'min-w-0')}>
            <ModelCell
              config={config}
              pinned={read.routing.pinned_model}
              granted={read.routing.granted}
            />
            {updatedAt ? (
              <span className="block text-xs text-muted-foreground">
                {copy.updatedMarker(
                  fmtLocalTime(updatedAt),
                  fmtLocalTime(updatedAt + CONFIG_CACHE_SECONDS * 1000),
                )}
              </span>
            ) : null}
          </TableCell>
          <TableCell className={cn(CELL, 'min-w-0')}>
            <PaidCell config={config} granted={read.routing.granted} />
          </TableCell>
        </>
      ) : read.state === 'pending' ? (
        <TableCell colSpan={3} className={cn(CELL, 'text-muted-foreground')}>
          {copy.readingRouting}
        </TableCell>
      ) : (
        <TableCell colSpan={3} className={CELL}>
          <div className="flex items-center gap-2">
            <span className="text-destructive">{copy.couldntRead}</span>
            <Button
              size="sm"
              variant="outline"
              className="h-7 pointer-coarse:min-h-11"
              onClick={onRetry}
            >
              <RotateCw className="size-3.5" aria-hidden /> {copy.retry}
            </Button>
          </div>
        </TableCell>
      )}
      <TableCell className={cn(CELL, 'text-muted-foreground md:text-right')}>
        <SpendCell agentId={agent.id} spend={spend} />
      </TableCell>
      <TableCell className={cn(CELL, 'md:text-right')}>
        <Button
          size="sm"
          variant="ghost"
          className={CHANGE_BUTTON}
          data-agent-id={agent.id}
          onClick={onChange}
          disabled={!canChange}
          aria-label={`${copy.changeRouting}: ${name}`}
          aria-describedby={unsupported ? `routing-unsupported-${agent.id}` : undefined}
        >
          {copy.changeShort}
        </Button>
      </TableCell>
    </TableRow>
  )
}

/** One config for every ticked agent, in one write (`useBatchAttach`): they all change or none does. */
function BulkBar({
  ids,
  configs,
  onClear,
  onSaved,
}: {
  ids: readonly string[]
  configs: readonly LlmConfig[]
  onClear: () => void
  onSaved: (at: number) => void
}) {
  const [choice, setChoice] = useState<string | null>(null)
  const save = useBatchAttach()
  const announce = useAnnounce()
  const apply = () => {
    if (!choice) return
    const config = configs.find((c) => c.id === choice)
    save.mutate(
      { agentIds: ids, configId: config ? config.id : null },
      {
        onSuccess: () => {
          announce(
            config ? copy.bulkSaved(ids.length, config.name) : copy.bulkSavedDefault(ids.length),
          )
          onSaved(Date.now())
        },
      },
    )
  }
  return (
    <div
      role="region"
      aria-label={copy.bulkLabel}
      className="flex flex-wrap items-center gap-x-3 gap-y-2 border-b border-border bg-accent/40 px-4 py-2 text-sm"
    >
      <span className="font-medium">{copy.bulkCount(ids.length)}</span>
      <span className="text-xs text-muted-foreground">{copy.bulkNote}</span>
      <div className="flex flex-wrap items-center gap-2 sm:ml-auto">
        <Select value={choice} disabled={save.isPending} onValueChange={(v) => setChoice(v)}>
          <SelectTrigger
            size="sm"
            aria-label={copy.bulkPick}
            className="min-w-44 bg-card pointer-coarse:min-h-11"
          >
            <SelectValue placeholder={copy.bulkPlaceholder} />
          </SelectTrigger>
          <SelectContent>
            {configs.map((c) => (
              <SelectItem key={c.id} value={c.id}>
                {c.name}
              </SelectItem>
            ))}
            <SelectItem value={FOLLOW_DEFAULT}>{copy.bulkDefault}</SelectItem>
          </SelectContent>
        </Select>
        <Button
          size="sm"
          className="pointer-coarse:min-h-11"
          disabled={!choice || save.isPending}
          onClick={apply}
        >
          {save.isPending ? copy.saving : copy.bulkApply(ids.length)}
        </Button>
        <Button
          size="sm"
          variant="ghost"
          className="pointer-coarse:min-h-11"
          disabled={save.isPending}
          onClick={onClear}
        >
          {copy.bulkClear}
        </Button>
      </div>
      {save.isError ? (
        <p role="alert" className="basis-full text-xs text-destructive">
          {routerError(save.error).problem}
        </p>
      ) : null}
    </div>
  )
}

function Footer({ spend }: { spend: SpendState }) {
  const notes = [
    spend.failed ? copy.spendFailed : null,
    spend.anyUnpriced ? copy.unpricedNote : null,
    spend.dropped ? copy.droppedNote(fmtInt(spend.dropped)) : null,
    spend.partial ? copy.partialNote : null,
  ].filter(Boolean)
  if (!notes.length) return null
  return (
    <div className="space-y-0.5 border-t border-border px-4 py-2 text-xs text-muted-foreground">
      {notes.map((n) => (
        <p key={n}>{n}</p>
      ))}
    </div>
  )
}
