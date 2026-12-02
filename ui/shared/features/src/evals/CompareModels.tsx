/**
 * Compare models (replaces the model cards, the user 2026-11-27): a cost-against-tasks-solved chart beside a ranked
 * list. The chart's shaded corner is the goal (cheaper than the baseline, at least as many tasks solved); the list
 * carries every figure the cards did. A dot or a row puts that model in the headline. Mockup:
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

export function CompareModels({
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
    <div className="grid items-stretch gap-4 lg:grid-cols-[minmax(0,5fr)_minmax(0,7fr)]">
      <section className="flex min-w-0 flex-col gap-1.5 rounded-xl border border-border bg-card px-4 pt-4 pb-2.5">
        <h3 className="text-sm font-semibold">{copy.results.chartTitle}</h3>
        <p className="text-xs text-muted-foreground">{copy.results.chartHint}</p>
        <Chart run={run} base={base} focus={focus} onFocus={onFocus} />
      </section>
      <section className="min-w-0 overflow-hidden rounded-xl border border-border bg-card">
        <div className="overflow-x-auto">
          <Table className="min-w-[32rem]">
            <TableHeader>
              <TableRow>
                <TableHead className="pl-4">{copy.results.model}</TableHead>
                <TableHead className="text-right">{copy.results.totalCost}</TableHead>
                <TableHead className="text-right">{copy.results.vsBaseline}</TableHead>
                <TableHead>{copy.results.solvedCol}</TableHead>
                <TableHead className="pr-4 text-right">{copy.results.perSolvedCol}</TableHead>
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
                        'pl-4 whitespace-nowrap',
                        on && 'shadow-[inset_3px_0_0_var(--foreground)]',
                      )}
                    >
                      {m.baseline ? (
                        <span className="font-medium">{m.name}</span>
                      ) : (
                        <Button
                          variant="link"
                          aria-pressed={on}
                          aria-label={copy.results.focus(m.name)}
                          onClick={() => onFocus(m.name)}
                          className="h-auto p-0 font-medium text-foreground"
                        >
                          {m.name}
                        </Button>
                      )}
                      {m.baseline ? (
                        <Chip tone="line" className="ml-1.5">
                          {copy.home.baselineChip}
                        </Chip>
                      ) : (
                        <span className="ml-1.5 text-xs text-muted-foreground">{m.provider}</span>
                      )}
                      {m.builder ? (
                        <p className="mt-0.5 flex max-w-64 gap-1 text-xs whitespace-normal text-warning">
                          <AlertTriangle aria-hidden className="mt-0.5 size-3.5 shrink-0" />
                          {copy.results.inflated}
                        </p>
                      ) : null}
                    </TableCell>
                    <TableCell className="text-right font-semibold tabular-nums">
                      {usd(m.cost)}
                    </TableCell>
                    <TableCell className="text-right tabular-nums">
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
                          className="h-1.5 w-16 overflow-hidden rounded-full bg-muted"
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
                    <TableCell className="pr-4 text-right tabular-nums">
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
        </div>
        <p className="border-t border-border px-4 py-2.5 text-xs text-muted-foreground">
          {copy.results.listFoot}
        </p>
      </section>
    </div>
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
  onFocus,
}: {
  run: Run
  base: ModelResult | null
  focus: ModelResult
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

  // Each label takes the first spot (right, left, below, above its dot) that clears every dot and the labels already
  // placed, and stays inside the plot; with none clear, the least crowded right-hand spot.
  const points = run.models.map((m) => ({ x: x(m.cost), y: y(m.solved) }))
  const placed: { x0: number; x1: number; y0: number; y1: number }[] = []
  const dots = [...run.models]
    .sort((a, b) => a.cost - b.cost)
    .map((m) => {
      const cx = x(m.cost)
      const cy = y(m.solved)
      const w = m.name.length * 6.4 + 4
      const spots: { lx: number; ly: number; anchor: 'start' | 'end' | 'middle'; x0: number }[] = [
        { lx: cx + 10, ly: cy + 4, anchor: 'start', x0: cx + 10 },
        { lx: cx - 10, ly: cy + 4, anchor: 'end', x0: cx - 10 - w },
        { lx: cx, ly: cy + 21, anchor: 'middle', x0: cx - w / 2 },
        { lx: cx, ly: cy - 12, anchor: 'middle', x0: cx - w / 2 },
      ]
      const boxOf = (p: (typeof spots)[number]) => ({
        x0: p.x0,
        x1: p.x0 + w,
        y0: p.ly - 11,
        y1: p.ly + 3,
      })
      const clash = (p: (typeof spots)[number]) => {
        const bx = boxOf(p)
        const out = bx.x0 < L - 4 || bx.x1 > W - 2 || bx.y0 < 2 || bx.y1 > B - 2
        const onDot = points.some(
          (d) => d.x > bx.x0 - 7 && d.x < bx.x1 + 7 && d.y > bx.y0 - 7 && d.y < bx.y1 + 7,
        )
        const onLabel = placed.some(
          (q) => bx.x0 < q.x1 && bx.x1 > q.x0 && bx.y0 < q.y1 && bx.y1 > q.y0,
        )
        return (out ? 4 : 0) + (onDot ? 2 : 0) + (onLabel ? 1 : 0)
      }
      const best = spots.reduce((p, q) => (clash(q) < clash(p) ? q : p))
      placed.push(boxOf(best))
      return { m, cx, cy, lx: best.lx, ly: best.ly, anchor: best.anchor }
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
          <rect
            x={L}
            y={T}
            width={x(base.cost) - L}
            height={y(base.solved) - T}
            className="fill-success/10"
          />
          <text x={L + 6} y={T + 13} className="fill-success text-[11px] font-medium">
            {copy.results.goal}
          </text>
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
      {dots.map(({ m, cx, cy, lx, ly, anchor }) => {
        const on = m === focus && !m.baseline
        return (
          <g key={m.name}>
            <circle
              cx={cx}
              cy={cy}
              r={on ? 7 : 5.5}
              strokeWidth={1.5}
              className={cn(
                m.baseline ? 'fill-muted stroke-muted-foreground' : 'stroke-foreground',
                !m.baseline && (on ? 'fill-foreground' : 'fill-card'),
                !m.baseline && 'cursor-pointer',
              )}
              onClick={m.baseline ? undefined : () => onFocus(m.name)}
            >
              <title>{copy.results.dotTitle(m.name, usd(m.cost), m.solved, run.tasks)}</title>
            </circle>
            <text
              x={lx}
              y={ly}
              textAnchor={anchor}
              className={cn(
                'pointer-events-none text-[11.5px]',
                on || m.baseline ? 'fill-foreground font-medium' : 'fill-muted-foreground',
              )}
            >
              {m.name}
            </text>
          </g>
        )
      })}
    </svg>
  )
}
