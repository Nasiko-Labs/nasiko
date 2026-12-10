/**
 * Compare models (replaces the model cards, the user 2026-11-27): a cost-against-tasks-solved chart and a ranked
 * list, placed apart since 2026-12-02 (the chart beside Solved by difficulty, the list under them). The chart's
 * tinted side is cheaper than the baseline (higher up solved more); the list carries every figure the cards did. A dot or a row puts that model in the headline. Mockup:
 * https://claude.ai/artifact/HgBm1XsqQvXai9yRYnFbjS
 */
import { AlertTriangle } from 'lucide-react'
import { cn } from '@nasiko/ui/lib/utils'
import { Button } from '@nasiko/ui/primitives/button'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@nasiko/ui/primitives/table'
import { copy } from './copy'
import { cardOrder, pctOff, perSolved, usd } from './logic'
import { Chip } from './parts'
import type { ModelResult, Run } from './types'

/** The cost-against-solved chart, in its own card (beside Solved by difficulty). */
export function CostChart({
  run,
  base,
  focus,
  onFocus,
}: {
  run: Run
  base: ModelResult | null
  focus: ModelResult
  onFocus: (name: string) => void
}) {
  // Numbered dots and a legend, not names in the plot: models of a similar cost and score sit on top of each other,
  // and their names collided (the user 2026-12-02). The number is the model's place in the legend.
  const order = cardOrder(run.models, 'save')
  return (
    <section className="flex min-w-0 flex-col gap-1.5 rounded-xl border border-border bg-card px-4 pt-4 pb-3">
      <h3 className="text-sm font-semibold">{copy.results.chartTitle}</h3>
      <p className="text-xs text-muted-foreground">{copy.results.chartHint}</p>
      <Chart run={run} base={base} focus={focus} order={order} onFocus={onFocus} />
      <ul className="mt-1 flex flex-wrap gap-x-4 gap-y-1.5 text-xs">
        {order.map((m, i) => {
          const on = m === focus && !m.baseline
          return (
            <li key={m.name} className="min-w-0">
              <Button
                variant="ghost"
                size="sm"
                disabled={m.baseline}
                aria-pressed={m.baseline ? undefined : on}
                onClick={() => onFocus(m.name)}
                className={cn(
                  'h-auto gap-1.5 px-1 py-0.5 text-xs font-normal disabled:opacity-100',
                  on || m.baseline ? 'font-medium text-foreground' : 'text-muted-foreground',
                )}
              >
                <Marker n={i + 1} on={on} baseline={m.baseline} />
                <span className="truncate">{m.name}</span>
              </Button>
            </li>
          )
        })}
      </ul>
    </section>
  )
}

function Marker({ n, on, baseline }: { n: number; on: boolean; baseline: boolean }) {
  return (
    <span
      aria-hidden
      className={cn(
        'flex size-[18px] shrink-0 items-center justify-center rounded-full border-[1.5px] text-[10px] font-semibold tabular-nums',
        baseline
          ? 'border-muted-foreground bg-muted text-muted-foreground'
          : on
            ? 'border-foreground bg-foreground text-background'
            : 'border-foreground bg-card text-foreground',
      )}
    >
      {n}
    </span>
  )
}

/** Every model's figures, one row each, the full width of the page. */
export function ModelTable({
  run,
  base,
  focus,
  sort,
  onFocus,
}: {
  run: Run
  base: ModelResult | null
  focus: ModelResult
  sort: 'save' | 'solved'
  onFocus: (name: string) => void
}) {
  return (
    <section className="min-w-0 overflow-hidden rounded-xl border border-border bg-card">
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead className="pl-4">{copy.results.model}</TableHead>
            <TableHead className="text-right">{copy.results.totalCost}</TableHead>
            <TableHead className="text-right max-sm:hidden">{copy.results.vsBaseline}</TableHead>
            <TableHead>{copy.results.solvedCol}</TableHead>
            <TableHead className="pr-4 text-right max-md:hidden">
              {copy.results.perSolvedCol}
            </TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {cardOrder(run.models, sort).map((m) => {
            const on = m === focus && !m.baseline
            const per = perSolved(m)
            return (
              <TableRow key={m.name} data-state={on ? 'selected' : undefined}>
                <TableCell
                  className={cn(
                    'pl-4 whitespace-normal',
                    on && 'shadow-[inset_3px_0_0_var(--foreground)]',
                  )}
                >
                  <span className="flex flex-wrap items-center gap-x-1.5 gap-y-0.5">
                    {m.baseline ? (
                      <span className="font-medium break-all">{m.name}</span>
                    ) : (
                      <Button
                        variant="link"
                        aria-pressed={on}
                        aria-label={copy.results.focus(m.name)}
                        onClick={() => onFocus(m.name)}
                        className="h-auto p-0 text-left font-medium break-all whitespace-normal text-foreground"
                      >
                        {m.name}
                      </Button>
                    )}
                    {m.baseline ? (
                      <Chip tone="line">{copy.home.baselineChip}</Chip>
                    ) : (
                      <span className="text-xs text-muted-foreground">{m.provider}</span>
                    )}
                  </span>
                  {m.builder ? (
                    <p className="mt-0.5 flex gap-1 text-xs text-warning">
                      <AlertTriangle aria-hidden className="mt-0.5 size-3.5 shrink-0" />
                      {copy.results.inflated}
                    </p>
                  ) : null}
                </TableCell>
                <TableCell className="text-right font-semibold tabular-nums">
                  {usd(m.cost)}
                </TableCell>
                <TableCell className="text-right whitespace-nowrap tabular-nums max-sm:hidden">
                  {m.baseline || !base || !m.solved ? (
                    <span className="text-muted-foreground">
                      {m.baseline ? copy.home.baselineRow : '—'}
                    </span>
                  ) : m.cost < base.cost ? (
                    <span className="text-success">
                      −{pctOff(m.cost, base.cost)}% · {usd(base.cost - m.cost)}
                    </span>
                  ) : (
                    <span className="text-warning">
                      +{pctOff(m.cost, base.cost)}% · {usd(m.cost - base.cost)}
                    </span>
                  )}
                </TableCell>
                <TableCell>
                  <span className="flex items-center gap-2">
                    <span
                      aria-hidden
                      className="h-1.5 w-16 shrink-0 overflow-hidden rounded-full bg-muted max-sm:hidden"
                    >
                      <span
                        className="block h-full bg-foreground"
                        style={{ width: `${run.tasks ? (m.solved / run.tasks) * 100 : 0}%` }}
                      />
                    </span>
                    <span className="flex flex-col leading-tight tabular-nums">
                      {m.solved}/{run.tasks}
                      {!m.baseline && base ? (
                        <span className="text-xs text-muted-foreground">
                          {copy.results.matchedShort(m.matched ?? 0)}
                        </span>
                      ) : null}
                    </span>
                  </span>
                </TableCell>
                <TableCell className="pr-4 text-right tabular-nums max-md:hidden">
                  {per === null ? (
                    <span className="text-muted-foreground">{copy.results.noneSolved}</span>
                  ) : (
                    usd(per)
                  )}
                </TableCell>
              </TableRow>
            )
          })}
        </TableBody>
      </Table>
      <p className="border-t border-border px-4 py-2.5 text-xs text-muted-foreground">
        {copy.results.listFoot}
      </p>
    </section>
  )
}

const W = 420
const L = 46
const R = 404
const T = 18
const B = 254

/** A round step for about four ticks: 1, 2 or 5 times a power of ten. */
function niceStep(raw: number) {
  const p = 10 ** Math.floor(Math.log10(raw || 1))
  const n = raw / p
  return (n <= 1 ? 1 : n <= 2 ? 2 : n <= 5 ? 5 : 10) * p
}

function Chart({
  run,
  base,
  focus,
  order,
  onFocus,
}: {
  run: Run
  base: ModelResult | null
  focus: ModelResult
  order: ModelResult[]
  onFocus: (name: string) => void
}) {
  const maxCost = Math.max(...run.models.map((m) => m.cost), 0.01)
  const step = niceStep(maxCost / 4)
  const xMax = Math.ceil((maxCost * 1.08) / step) * step
  const x = (c: number) => L + (c / xMax) * (R - L)
  const y = (s: number) => B - (run.tasks ? s / run.tasks : 0) * (B - T)
  const ticks = Array.from({ length: Math.round(xMax / step) + 1 }, (_, i) => i * step)
  const money = (v: number) =>
    step < 1 ? `$${v.toFixed(1)}` : `$${Math.round(v).toLocaleString('en-US')}`

  // ponytail: a dot that would land on one already drawn moves right by a dot's width, so both numbers read; the
  // legend and the table carry the exact figures.
  const drawn: { cx: number; cy: number }[] = []
  const dots = order.map((m, i) => {
    const cy = y(m.solved)
    let cx = x(m.cost)
    while (drawn.some((d) => Math.abs(d.cx - cx) < 17 && Math.abs(d.cy - cy) < 17)) cx += 17
    drawn.push({ cx, cy })
    return { m, n: i + 1, cx, cy }
  })

  return (
    <svg
      viewBox={`0 0 ${W} 300`}
      className="h-auto w-full overflow-visible"
      role="img"
      aria-label={copy.results.chartLabel}
    >
      {base ? (
        <>
          {/* Everything left of the baseline costs less: a faint tint, unlabelled (the hint says it). */}
          <rect x={L} y={T} width={x(base.cost) - L} height={B - T} className="fill-success/5" />
          <line
            x1={x(base.cost)}
            x2={x(base.cost)}
            y1={T}
            y2={B}
            className="stroke-muted-foreground"
            strokeDasharray="3 3"
          />
        </>
      ) : null}
      {ticks.map((v) => (
        <g key={v}>
          <line x1={x(v)} x2={x(v)} y1={B} y2={B + 4} className="stroke-border" />
          <text
            x={x(v)}
            y={B + 17}
            textAnchor="middle"
            className="fill-muted-foreground font-mono text-[11px]"
          >
            {money(v)}
          </text>
        </g>
      ))}
      {[0, 0.5, 1].map((s) => (
        <g key={s}>
          <line
            x1={L - 4}
            x2={R}
            y1={y(s * run.tasks)}
            y2={y(s * run.tasks)}
            className="stroke-border"
          />
          <text
            x={L - 8}
            y={y(s * run.tasks) + 4}
            textAnchor="end"
            className="fill-muted-foreground font-mono text-[11px]"
          >
            {Math.round(s * 100)}%
          </text>
        </g>
      ))}
      <text
        x={(L + R) / 2}
        y={294}
        textAnchor="middle"
        className="fill-muted-foreground text-[11.5px]"
      >
        {copy.results.totalCost}
      </text>
      <text
        x={12}
        y={(T + B) / 2}
        textAnchor="middle"
        transform={`rotate(-90 12 ${(T + B) / 2})`}
        className="fill-muted-foreground text-[11.5px]"
      >
        {copy.results.solvedAxis}
      </text>
      {dots.map(({ m, n, cx, cy }) => {
        const on = m === focus && !m.baseline
        return (
          <g
            key={m.name}
            className={m.baseline ? undefined : 'cursor-pointer'}
            onClick={m.baseline ? undefined : () => onFocus(m.name)}
          >
            <title>{copy.results.dotTitle(m.name, usd(m.cost), m.solved, run.tasks)}</title>
            <circle
              cx={cx}
              cy={cy}
              r={8}
              strokeWidth={1.5}
              className={cn(
                m.baseline
                  ? 'fill-muted stroke-muted-foreground'
                  : on
                    ? 'fill-foreground stroke-foreground'
                    : 'fill-card stroke-foreground',
              )}
            />
            <text
              x={cx}
              y={cy + 3.5}
              textAnchor="middle"
              className={cn(
                'pointer-events-none text-[10px] font-semibold',
                m.baseline ? 'fill-muted-foreground' : on ? 'fill-background' : 'fill-foreground',
              )}
            >
              {n}
            </text>
          </g>
        )
      })}
    </svg>
  )
}
