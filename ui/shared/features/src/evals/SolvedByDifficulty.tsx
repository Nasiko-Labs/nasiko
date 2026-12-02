/**
 * Solved by difficulty (the user 2026-11-27, the one extra chart): for each difficulty band, the share of its tasks
 * each model solved, and one line on where the headline's model keeps up with the baseline and where it falls behind.
 * It tells a customer which kind of work is safe to route to a cheaper model.
 */
import { cn } from '@nasiko/ui/lib/utils'
import { copy } from './copy'
import { bandShare, bandSolved, difficultyBands, difficultyTakeaway, shortName } from './logic'
import type { ModelResult, Run } from './types'

export function SolvedByDifficulty({
  run,
  base,
  focus,
}: {
  run: Run
  base: ModelResult | null
  focus: ModelResult
}) {
  const bands = difficultyBands(run)
  if (!bands.length) return null
  const models = base ? [base, ...run.models.filter((m) => !m.baseline)] : run.models
  const t = base && !focus.baseline ? difficultyTakeaway(bands, focus.name, base.name) : null
  const takeaway = !t
    ? null
    : t.dropsGap <= 2
      ? copy.results.keepsUp(focus.name, shortName(base?.name ?? ''))
      : copy.results.takeaway(
          focus.name,
          shortName(base?.name ?? ''),
          copy.difficultyPhrase[t.keeps.difficulty],
          t.keepsGap,
          copy.difficultyPhrase[t.drops.difficulty],
          t.dropsGap,
        )
  return (
    <section className="mt-4 rounded-xl border border-border bg-card px-5 py-4">
      <h3 className="text-sm font-semibold">{copy.results.byDifficulty}</h3>
      <p className="text-xs text-muted-foreground">{copy.results.byDifficultyHint}</p>
      {takeaway ? <p className="mt-3 text-[15px] font-medium">{takeaway}</p> : null}
      <div className="mt-4 grid gap-x-8 gap-y-5 md:grid-cols-3">
        {bands.map((b) => (
          <div key={b.difficulty} className="min-w-0">
            <div className="mb-2 text-xs font-medium text-muted-foreground">
              {copy.results.bandLabel(copy.difficulty[b.difficulty], b.tasks)}
            </div>
            <ul className="flex flex-col gap-1.5">
              {models.map((m) => {
                const share = bandShare(b, m.name)
                const on = m === focus && !m.baseline
                return (
                  <li
                    key={m.name}
                    className="grid grid-cols-[minmax(0,7.5rem)_minmax(0,1fr)_auto] items-center gap-2 text-xs"
                  >
                    <span
                      className={cn(
                        'truncate',
                        on ? 'font-medium text-foreground' : 'text-muted-foreground',
                      )}
                    >
                      {m.name}
                    </span>
                    <span aria-hidden className="h-2 overflow-hidden rounded-full bg-muted">
                      <span
                        className={cn(
                          'block h-full rounded-full',
                          m.baseline
                            ? 'bg-muted-foreground/60'
                            : on
                              ? 'bg-foreground'
                              : 'bg-foreground/35',
                        )}
                        style={{ width: `${Math.round(share * 100)}%` }}
                      />
                    </span>
                    <span
                      className={cn(
                        'text-right tabular-nums',
                        on ? 'text-foreground' : 'text-muted-foreground',
                      )}
                    >
                      {copy.results.bandValue(
                        bandSolved(b, m.name),
                        b.tasks,
                        Math.round(share * 100),
                      )}
                    </span>
                  </li>
                )
              })}
            </ul>
          </div>
        ))}
      </div>
    </section>
  )
}
