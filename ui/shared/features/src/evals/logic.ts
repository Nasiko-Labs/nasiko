/** Evals arithmetic and wording rules (docs/superpowers/specs/2026-11-27-evals-redesign.md): pure, tested in logic.test.ts. */
import { copy } from './copy'
import { DIFFICULTIES, type DifficultyBand, type ModelResult, type Run, type RunRow } from './types'

const usdFmt = new Intl.NumberFormat('en-US', {
  style: 'currency',
  currency: 'USD',
  minimumFractionDigits: 2,
})
const usdWholeFmt = new Intl.NumberFormat('en-US', {
  style: 'currency',
  currency: 'USD',
  maximumFractionDigits: 0,
})
/** Dollars and cents: "$1,486.30". */
export const usd = (v: number) => usdFmt.format(v)
/** Whole dollars, for spend and projections: "$4,530". */
export const usdWhole = (v: number) => usdWholeFmt.format(v)
/** The Run button's estimate: cents under a dollar, whole dollars above. */
export const usdRough = (v: number) => (v < 1 ? `$${v.toFixed(2)}` : usdWhole(v))

/** "35 min", "1 h 20 min", "3 h". */
export function minutes(m: number): string {
  const r = Math.max(1, Math.round(m))
  if (r < 60) return `${r} min`
  const h = Math.floor(r / 60)
  const rest = r % 60
  return rest ? `${h} h ${rest} min` : `${h} h`
}

/** "Nov 26". */
export const shortDate = (iso: string) =>
  new Date(iso).toLocaleDateString('en-US', { month: 'short', day: 'numeric' })
/** "Nov 26, 4:10 PM". */
export const dateTime = (iso: string) =>
  new Date(iso).toLocaleString('en-US', {
    month: 'short',
    day: 'numeric',
    hour: 'numeric',
    minute: '2-digit',
  })

/** How far a model's cost is from the baseline's, as a whole percent (sign separately). */
export const pctOff = (cost: number, base: number) =>
  base ? Math.round(Math.abs(1 - cost / base) * 100) : 0

export const baselineOf = (models: readonly ModelResult[]) => models.find((m) => m.baseline) ?? null

/** The name of the stand-in baseline `withOriginal` adds. */
export const ORIGINAL = 'Original session'

/**
 * With no re-run baseline, the original sessions are the baseline: they solved every task (the real fix) at what they
 * cost, so each model's `matched` is what it solved. Unchanged when a baseline was re-run or nothing is priced.
 */
export function withOriginal<
  T extends { models: ModelResult[]; tasks: number; original_cost: number | null },
>(r: T): T {
  if (baselineOf(r.models) || !r.original_cost || !r.models.length) return r
  const original: ModelResult = {
    name: ORIGINAL,
    provider: '',
    baseline: true,
    solved: r.tasks,
    matched: null,
    cost: r.original_cost,
    builder: false,
  }
  return {
    ...r,
    models: [original, ...r.models.map((m) => ({ ...m, matched: m.matched ?? m.solved }))],
  }
}
/** "Opus" for claude-opus-*, the name otherwise (the headline's short name). */
export const shortName = (name: string) => (/opus/i.test(name) ? 'Opus' : name)

/**
 * The model a result leads with: of the models cheaper than the baseline, the one that matched the most tasks (then
 * the cheapest). With none cheaper, the one that matched most; with no baseline, the first. Also the model the routing
 * banner names (PRD: "the cheapest model that cost less than the baseline and matched the most tasks").
 */
export function leadModel(models: readonly ModelResult[]): ModelResult | null {
  const base = baselineOf(models)
  const others = models.filter((m) => !m.baseline)
  if (!others.length) return null
  const best = (xs: ModelResult[]) =>
    [...xs].sort(
      (a, b) => (b.matched ?? b.solved) - (a.matched ?? a.solved) || a.cost - b.cost,
    )[0] ?? null
  if (!base) return others[0] ?? null
  return best(others.filter((m) => m.cost < base.cost && (m.matched ?? 0) > 0)) ?? best(others)
}

/** The same rule, for the routing banner: only a model that is actually cheaper. */
export function routeModel(models: readonly ModelResult[]): ModelResult | null {
  const base = baselineOf(models)
  if (!base) return null
  return (
    [...models.filter((m) => !m.baseline && m.cost < base.cost && (m.matched ?? 0) > 0)].sort(
      (a, b) => (b.matched ?? 0) - (a.matched ?? 0) || a.cost - b.cost,
    )[0] ?? null
  )
}

export interface Headline {
  /** The sentence in large type. */
  line: string
  /** The dollars under it. */
  sub: string
  /** The card's one-sentence version on the home page. */
  card: string
  /** No baseline was re-run: say so. */
  noBaseline: boolean
}

export function headline(
  run: Pick<Run, 'models' | 'tasks' | 'original_cost'>,
  focus: ModelResult,
): Headline {
  const base = baselineOf(run.models)
  // Against the original session, a model that solved nothing has no saving to state.
  if (!base || (base.name === ORIGINAL && !focus.solved)) {
    const line = copy.results.noBaseHeadline(focus.name, focus.solved, run.tasks)
    const sub = copy.results.noBaseSub(usd(focus.cost), usd(run.original_cost))
    return {
      line,
      sub,
      card: `${line} It cost ${usd(focus.cost)}; the original session cost ${usd(run.original_cost)}.`,
      noBaseline: true,
    }
  }
  const less = focus.cost < base.cost
  const pct = pctOff(focus.cost, base.cost)
  const original = base.name === ORIGINAL
  const line = original
    ? copy.results.originalHeadline(focus.name, focus.solved, run.tasks, pct, less)
    : copy.results.headline(
        focus.name,
        focus.matched ?? 0,
        base.solved,
        shortName(base.name),
        pct,
        less,
      )
  const sub = copy.results.headlineSub(
    usd(focus.cost),
    usd(base.cost),
    run.tasks,
    usd(Math.abs(base.cost - focus.cost)),
    less,
  )
  return {
    line,
    sub,
    card: `${line.slice(0, -1)}: ${usd(focus.cost)} instead of ${usd(base.cost)}.`,
    noBaseline: original,
  }
}

/** The column of the cheapest model that solved this task (a cheap failure saves nothing); -1 when none did. */
export function lowestCost(row: RunRow): number {
  let at = -1
  row.cells.forEach((c, i) => {
    if (c.solved && (at < 0 || c.cost < (row.cells[at]?.cost ?? Infinity))) at = i
  })
  return at
}

/** Building time and expected yield for the sticky bar (10 min a session; 35–60 % survive, a placeholder). */
export function buildEstimate(ready: number) {
  const lo = Math.max(1, Math.round(ready * 0.35))
  return { minutes: ready * 10, lo, hi: Math.max(lo, Math.round(ready * 0.6)) }
}

/** The Run button's time and cost (the mockup's formula). */
export function runEstimate(tasks: number, perTask: readonly number[], attempts: number) {
  const cost = perTask.reduce((a, c) => a + c, 0) * tasks * attempts
  const mins = Math.max(5, Math.round((tasks * perTask.length * attempts * 3.5) / 5) * 5)
  return { cost, minutes: mins }
}

/** Cost per solved task; null when it solved none. */
export const perSolved = (m: ModelResult) => (m.solved ? m.cost / m.solved : null)

/** Models in card order: the baseline first, then by savings (cheapest) or by tasks solved. */
export function cardOrder(models: readonly ModelResult[], by: 'save' | 'solved'): ModelResult[] {
  const base = baselineOf(models)
  const rest = models
    .filter((m) => !m.baseline)
    .sort((a, b) => (by === 'save' ? a.cost - b.cost : b.solved - a.solved || a.cost - b.cost))
  return base ? [base, ...rest] : rest
}

/** The fewest tasks a difficulty band needs before the takeaway compares it. */
export const MIN_BAND_TASKS = 5

/** Tasks solved per difficulty band: the server's totals when the rows are a page, else counted from the rows. */
export function difficultyBands(run: Pick<Run, 'rows' | 'by_difficulty'>): DifficultyBand[] {
  if (run.by_difficulty?.length) return run.by_difficulty
  return DIFFICULTIES.map((difficulty) => {
    const rows = run.rows.filter((r) => r.difficulty === difficulty)
    const solved: Record<string, number> = {}
    for (const r of rows)
      for (const c of r.cells) solved[c.model] = (solved[c.model] ?? 0) + (c.solved ? 1 : 0)
    return { difficulty, tasks: rows.length, solved }
  }).filter((b) => b.tasks > 0)
}

/** Tasks a model solved in a band; the original session solved them all. */
export const bandSolved = (b: DifficultyBand, model: string) =>
  model === ORIGINAL ? b.tasks : (b.solved[model] ?? 0)

export const bandShare = (b: DifficultyBand, model: string) =>
  b.tasks ? bandSolved(b, model) / b.tasks : 0

/**
 * The takeaway for one model against the baseline: where it keeps up and where it falls behind, in points of the
 * share solved. Null without a baseline or with fewer than two bands (nothing to contrast).
 */
export function difficultyTakeaway(
  bands: readonly DifficultyBand[],
  model: string,
  base: string,
): { keeps: DifficultyBand; keepsGap: number; drops: DifficultyBand; dropsGap: number } | null {
  // A band of a handful of tasks says nothing (one task is 100 points); compare only bands with enough of them.
  const enough = bands.filter((b) => b.tasks >= MIN_BAND_TASKS)
  if (enough.length < 2) return null
  const gaps = enough.map((b) => ({
    b,
    gap: Math.round((bandShare(b, base) - bandShare(b, model)) * 100),
  }))
  const sorted = [...gaps].sort((x, y) => x.gap - y.gap)
  const keeps = sorted[0]
  const drops = sorted.at(-1)
  if (!keeps || !drops) return null
  return { keeps: keeps.b, keepsGap: keeps.gap, drops: drops.b, dropsGap: drops.gap }
}
