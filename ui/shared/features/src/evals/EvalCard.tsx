/**
 * One eval on the home page (PRD "Eval card"): the whole card is a link to its results. Title, what it covered, the
 * cost-first headline, then a row per model: tasks solved, total cost, and the change against the baseline. With an
 * `owner` it is someone else's eval in an admin's team view: their results, no link, since the eval itself (requests,
 * fixes, agent steps) stays theirs.
 */
import { Link } from '@tanstack/react-router'
import { ArrowRight } from 'lucide-react'
import { cn } from '@nasiko/ui/lib/utils'
import { buttonVariants } from '@nasiko/ui/primitives/button'
import { copy } from './copy'
import {
  baselineOf,
  headline,
  leadModel,
  pctOff,
  shortDate,
  usd,
  usdWhole,
  withOriginal,
} from './logic'
import { Chip } from './parts'
import type { EvalSummary, Role } from './types'

const sameDay = (iso: string) => new Date(iso).toDateString() === new Date().toDateString()

export function EvalCard({ ev, role, owner }: { ev: EvalSummary; role: Role; owner?: string }) {
  const base = baselineOf(ev.models)
  // What each model is compared with: the re-run baseline, else the original session.
  const cmp = withOriginal(ev)
  const ref = baselineOf(cmp.models)
  const lead = leadModel(cmp.models) ?? ev.models[0] ?? null
  const others = ev.models.filter((m) => !m.baseline).length
  const sub =
    ev.kind === 'sample' && base
      ? copy.home.sampleSub(ev.tasks, ev.sessions, ev.teams.length, ev.repos, others, base.name)
      : [
          owner ? copy.home.by(owner) : null,
          `${ev.tasks} ${ev.tasks === 1 ? 'task' : 'tasks'}`,
          role !== 'engineer' && ev.team ? ev.team : null,
          ev.repo,
          base
            ? copy.home.against(others, base.name)
            : ev.models.length
              ? copy.home.vsOriginal
              : null,
          ev.was ? copy.home.was(ev.was) : null,
        ]
          .filter(Boolean)
          .join(' · ')
  const line = lead
    ? headline({ models: cmp.models, tasks: ev.tasks, original_cost: ev.original_cost ?? 0 }, lead)
        .card + (ev.projection ? copy.home.projected(usdWhole(ev.projection)) : '')
    : copy.home.readyToRun(ev.tasks)

  const body = (
    <>
      <div className="flex items-start justify-between gap-3">
        <div className="min-w-0">
          <h3 className="text-sm font-semibold">{ev.name}</h3>
          <p className="mt-1 text-xs text-muted-foreground">{sub}</p>
        </div>
        <div className="flex shrink-0 items-center gap-3">
          <span className="text-xs whitespace-nowrap text-muted-foreground">
            {sameDay(ev.created_at) ? copy.home.today : shortDate(ev.created_at)}
          </span>
          {/* The card is the link; this only looks like a button, so nothing interactive nests in it (the user
              2026-12-02: the corner chevron alone didn't read as a way in). */}
          {owner ? null : (
            <span aria-hidden className={buttonVariants({ size: 'sm' })}>
              {copy.home.viewResults}
              <ArrowRight />
            </span>
          )}
        </div>
      </div>
      <p className="mt-3.5 max-w-[72ch] text-base leading-snug font-medium">{line}</p>
      {ev.models.length ? (
        <div className="mt-3.5 text-sm">
          {base ? null : ev.original_cost !== null ? (
            <Row
              name={copy.home.originalSession}
              solved={copy.home.realFix}
              cost={usd(ev.original_cost)}
              delta={<span className="text-muted-foreground">{copy.home.reference}</span>}
            />
          ) : null}
          {ev.models.map((m) => {
            const less = ref ? m.cost < ref.cost : false
            return (
              <Row
                key={m.name}
                name={
                  <>
                    {m.name}
                    {m.baseline ? (
                      <Chip tone="line" className="ml-1.5">
                        {copy.home.baselineChip}
                      </Chip>
                    ) : null}
                  </>
                }
                solved={copy.home.solvedOf(m.solved, ev.tasks)}
                cost={usd(m.cost)}
                delta={
                  m.baseline ? (
                    <span className="text-muted-foreground">{copy.home.baselineRow}</span>
                  ) : ref && m.solved ? (
                    <span className={less ? 'text-success' : 'text-warning'}>
                      {(base ? copy.home.vsBaseline : copy.home.vsOriginalPct)(
                        less ? '−' : '+',
                        pctOff(m.cost, ref.cost),
                      )}
                    </span>
                  ) : (
                    <span className="text-muted-foreground">
                      {m.solved ? copy.home.vsOriginalRow : copy.home.unsolved}
                    </span>
                  )
                }
              />
            )
          })}
        </div>
      ) : null}
    </>
  )
  const card = 'block rounded-xl border border-border bg-card px-5 py-4'
  if (owner) return <div className={card}>{body}</div>
  return (
    <Link
      to="/evals/$evalId"
      params={{ evalId: ev.id }}
      aria-label={copy.home.openResults(ev.name)}
      className={cn(
        card,
        'transition-colors outline-none hover:border-foreground/25 focus-visible:ring-2 focus-visible:ring-ring',
      )}
    >
      {body}
    </Link>
  )
}

function Row({
  name,
  solved,
  cost,
  delta,
}: {
  name: React.ReactNode
  solved: string
  cost: string
  delta: React.ReactNode
}) {
  return (
    <div
      className={cn(
        'grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-4 border-t border-border py-1.5 sm:grid-cols-[minmax(0,1fr)_auto_auto_9rem]',
      )}
    >
      <span className="min-w-0 truncate">{name}</span>
      <span className="text-right text-muted-foreground tabular-nums max-sm:hidden">{solved}</span>
      <span className="text-right font-semibold tabular-nums">{cost}</span>
      <span className="text-right tabular-nums max-sm:col-span-2">{delta}</span>
    </div>
  )
}
