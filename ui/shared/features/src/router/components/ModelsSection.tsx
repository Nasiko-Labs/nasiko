/**
 * Models: every model the viewer's configs can name, across providers, in one table: price per 1M tokens, whether it
 * can call tools, and "Use in a config". It reads the same catalog as the config editor, so what is listed here is
 * what can be picked there. A price-gated provider's hidden models are counted below the table, with the reason.
 */
import { ArrowDown, ArrowUp, Check, SearchX } from 'lucide-react'
import { useMemo, useState } from 'react'
import { SearchInput } from '@nasiko/ui/composites/search-input'
import { EmptyState } from '@nasiko/ui/composites/state-card'
import { Badge } from '@nasiko/ui/primitives/badge'
import { Button } from '@nasiko/ui/primitives/button'
import { Checkbox } from '@nasiko/ui/primitives/checkbox'
import { Skeleton } from '@nasiko/ui/primitives/skeleton'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@nasiko/ui/primitives/table'
import { Tabs, TabsList, TabsTrigger } from '@nasiko/ui/primitives/tabs'
import { cn } from '@nasiko/ui/lib/utils'
import { copy } from '../copy'
import { providerName } from '../format'
import { isRoutable } from '../routing'
import { MODELS_PAGE } from '../tuning'
import type { CustomProvider, ProviderCatalog } from '../types'
import { LinkButton, ProviderGlyph } from './bits'
import { SectionError } from './SectionError'

interface Q<T> {
  data?: T
  isPending: boolean
  isError: boolean
  error: unknown
  refetch: () => unknown
}

type Model = ProviderCatalog['models'][number]
interface Row {
  provider: string
  providerName: string
  model: Model
}
type SortKey = 'model' | 'provider' | 'input' | 'output'
interface Sort {
  key: SortKey
  up: boolean
}

const ALL = 'all'
const HEAD = 'h-auto px-1.5 py-2 text-xs text-muted-foreground first:pl-4 last:pr-4'
const CELL = 'px-1.5 py-2.5 whitespace-normal first:pl-4 last:pr-4'

const price = (v: number | null | undefined) =>
  v === null || v === undefined ? null : `$${v.toFixed(2)}`

/** Rows without a price sort last, whichever way the column runs. */
function compare(a: Row, b: Row, { key, up }: Sort): number {
  const dir = up ? 1 : -1
  if (key === 'model') return dir * a.model.model.localeCompare(b.model.model)
  if (key === 'provider')
    return (
      dir * a.providerName.localeCompare(b.providerName) ||
      a.model.model.localeCompare(b.model.model)
    )
  const of = (r: Row) =>
    r.model.pricing_available
      ? key === 'input'
        ? r.model.input_price_per_1m
        : r.model.output_price_per_1m
      : null
  const [x, y] = [of(a), of(b)]
  if (x == null || y == null) return x == null ? (y == null ? 0 : 1) : -1
  return dir * (x - y) || a.model.model.localeCompare(b.model.model)
}

export function ModelsSection({
  catalog,
  custom,
  onUse,
}: {
  catalog: Q<ProviderCatalog[]>
  custom: readonly CustomProvider[] | undefined
  /** Start a new config on this provider and model. */
  onUse: (provider: string, model: string) => void
}) {
  const [query, setQuery] = useState('')
  const [provider, setProvider] = useState(ALL)
  const [toolsOnly, setToolsOnly] = useState(false)
  const [sort, setSort] = useState<Sort>({ key: 'input', up: true })
  const [all, setAll] = useState(false)

  const labels = useMemo(() => (custom ?? []).map((c) => c.label), [custom])
  const groups = useMemo(() => catalog.data ?? [], [catalog.data])
  const usable = useMemo(
    () => groups.filter((g) => isRoutable(g.provider, labels)),
    [groups, labels],
  )
  const rows = useMemo(
    () =>
      usable.flatMap((g): Row[] =>
        g.models.map((model) => ({
          provider: g.provider,
          providerName: providerName(g.provider, g.display_name),
          model,
        })),
      ),
    [usable],
  )
  // Most providers say nothing about tools: the column appears only when one does.
  const toolsKnown = rows.some((r) => r.model.supports_tools != null)
  const q = query.trim().toLowerCase()
  const visible = rows
    .filter((r) => provider === ALL || r.provider === provider)
    .filter((r) => !toolsOnly || r.model.supports_tools !== false)
    .filter(
      (r) =>
        !q || r.model.model.toLowerCase().includes(q) || r.providerName.toLowerCase().includes(q),
    )
    .sort((a, b) => compare(a, b, sort))
  const page = all ? visible : visible.slice(0, MODELS_PAGE)
  const hidden = usable.filter(
    (g) => g.hidden_models > 0 && (provider === ALL || g.provider === provider),
  )

  const head = (key: SortKey, label: string, right = false) => {
    const on = sort.key === key
    const Icon = sort.up ? ArrowUp : ArrowDown
    return (
      <TableHead
        className={cn(HEAD, right && 'text-right')}
        aria-sort={on ? (sort.up ? 'ascending' : 'descending') : undefined}
      >
        <LinkButton
          className="inline-flex items-center gap-1 text-xs font-medium text-inherit hover:text-foreground hover:no-underline"
          onClick={() => setSort({ key, up: on ? !sort.up : true })}
        >
          {label}
          {on ? <Icon className="size-3" aria-hidden /> : null}
        </LinkButton>
      </TableHead>
    )
  }

  return (
    <section id="router-models" aria-labelledby="router-models-h" className="scroll-mt-4 space-y-3">
      <div>
        <h2 id="router-models-h" tabIndex={-1} className="text-base font-medium">
          {copy.modelsTitle}
        </h2>
        <p className="text-sm text-muted-foreground">{copy.modelsSub}</p>
      </div>
      {catalog.isPending ? (
        <Skeleton className="h-48" />
      ) : catalog.isError && !catalog.data ? (
        <SectionError
          title={copy.catalogFailed}
          error={catalog.error}
          onRetry={() => void catalog.refetch()}
        />
      ) : (
        <>
          <div className="rounded-lg border border-border bg-card">
            <div className="flex flex-wrap items-center gap-2 border-b border-border p-2">
              <Tabs
                value={provider}
                onValueChange={(v) => setProvider(String(v))}
                className="max-w-full min-w-0"
              >
                <TabsList
                  aria-label={copy.modelsProviderFilter}
                  className="max-w-full justify-start overflow-x-auto"
                >
                  <TabsTrigger value={ALL} aria-controls="router-models-table">
                    {copy.filterAll}{' '}
                    <span className="text-xs text-muted-foreground tabular-nums">
                      {rows.length}
                    </span>
                  </TabsTrigger>
                  {usable
                    .filter((g) => g.models.length)
                    .map((g) => (
                      <TabsTrigger
                        key={g.provider}
                        value={g.provider}
                        aria-controls="router-models-table"
                      >
                        <ProviderGlyph provider={g.provider} />
                        {providerName(g.provider, g.display_name)}{' '}
                        <span className="text-xs text-muted-foreground tabular-nums">
                          {g.models.length}
                        </span>
                      </TabsTrigger>
                    ))}
                </TabsList>
              </Tabs>
              {toolsKnown ? (
                <label className="flex items-center gap-2 px-1 text-sm pointer-coarse:min-h-11">
                  <Checkbox checked={toolsOnly} onCheckedChange={(on) => setToolsOnly(on)} />
                  {copy.modelsToolsOnly}
                </label>
              ) : null}
              <SearchInput
                aria-label={copy.modelsSearch}
                placeholder={copy.modelsSearch}
                value={query}
                onChange={(e) => setQuery(e.target.value)}
                className="max-w-none sm:ml-auto sm:w-64"
              />
            </div>
            {visible.length === 0 ? (
              <EmptyState icon={SearchX} title={copy.modelsNone} className="border-0">
                {copy.modelsNoneText}
              </EmptyState>
            ) : (
              <div className="overflow-x-auto">
                <Table
                  id="router-models-table"
                  aria-label={copy.modelsTitle}
                  className="min-w-[44rem]"
                >
                  <TableHeader>
                    <TableRow className="hover:bg-transparent">
                      {head('model', copy.labelModel)}
                      {head('provider', copy.labelProvider)}
                      {head('input', copy.modelsInput, true)}
                      {head('output', copy.modelsOutput, true)}
                      {toolsKnown ? (
                        <TableHead className={HEAD}>{copy.modelsTools}</TableHead>
                      ) : null}
                      <TableHead className={cn(HEAD, 'w-36')}>
                        <span className="sr-only">{copy.colActions}</span>
                      </TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {page.map((r) => (
                      <TableRow
                        key={`${r.provider}/${r.model.model}`}
                        className="text-sm hover:bg-transparent"
                      >
                        <TableCell className={cn(CELL, 'font-mono text-xs break-all')}>
                          {r.model.model}
                        </TableCell>
                        <TableCell className={CELL}>
                          <span className="flex items-center gap-2">
                            <ProviderGlyph provider={r.provider} />
                            {r.providerName}
                          </span>
                        </TableCell>
                        {r.model.pricing_available ? (
                          <>
                            <TableCell className={cn(CELL, 'text-right tabular-nums')}>
                              {price(r.model.input_price_per_1m) ?? '—'}
                            </TableCell>
                            <TableCell className={cn(CELL, 'text-right tabular-nums')}>
                              {price(r.model.output_price_per_1m) ?? '—'}
                            </TableCell>
                          </>
                        ) : (
                          <TableCell
                            colSpan={2}
                            className={cn(CELL, 'text-right text-muted-foreground')}
                          >
                            {copy.modelsNoPrice}
                          </TableCell>
                        )}
                        {toolsKnown ? (
                          <TableCell className={CELL}>
                            {r.model.supports_tools === false ? (
                              <Badge variant="outline" className="text-warning">
                                {copy.modelsNoTools}
                              </Badge>
                            ) : r.model.supports_tools ? (
                              <span className="inline-flex items-center gap-1">
                                <Check className="size-3.5 text-success" aria-hidden />
                                {copy.modelsToolsYes}
                              </span>
                            ) : (
                              <span className="text-muted-foreground">
                                {copy.modelsToolsUnknown}
                              </span>
                            )}
                          </TableCell>
                        ) : null}
                        <TableCell className={cn(CELL, 'text-right')}>
                          <Button
                            size="sm"
                            variant="ghost"
                            className="h-8 px-2 text-primary-text pointer-coarse:min-h-11"
                            aria-label={`${copy.modelsUse}: ${r.model.model}`}
                            onClick={() => onUse(r.provider, r.model.model)}
                          >
                            {copy.modelsUse}
                          </Button>
                        </TableCell>
                      </TableRow>
                    ))}
                  </TableBody>
                </Table>
              </div>
            )}
            {visible.length > MODELS_PAGE ? (
              <div className="flex items-center justify-between gap-2 border-t border-border px-4 py-2 text-xs text-muted-foreground">
                <span>{copy.modelsShowing(page.length, visible.length)}</span>
                <Button size="sm" variant="ghost" className="h-7" onClick={() => setAll(!all)}>
                  {all ? copy.modelsShowFewer : copy.modelsShowAll(visible.length)}
                </Button>
              </div>
            ) : null}
          </div>
          {hidden.length ? (
            <div className="flex flex-wrap items-start justify-between gap-3 rounded-lg border border-border bg-muted/30 p-4 text-sm">
              <div className="min-w-0 flex-1 basis-80 space-y-1">
                <p className="font-medium">{copy.modelsMissingTitle}</p>
                {hidden.map((g) => (
                  <p key={g.provider} className="text-muted-foreground">
                    {copy.modelsMissing(g.display_name || g.provider, g.hidden_models)}
                  </p>
                ))}
              </div>
            </div>
          ) : null}
        </>
      )}
    </section>
  )
}
