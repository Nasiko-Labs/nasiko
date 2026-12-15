/**
 * `/evals` (docs/superpowers/specs/2026-11-27-evals-redesign.md, PRD "Evals home"): every eval newest first, each card
 * stating its result in dollars; builds in progress on top. Admins and team leads also get coverage figures and the
 * scheduled evals, and admins a team filter and Eval settings.
 */
import { Link } from '@tanstack/react-router'
import { FlaskConical, Plus, Settings2 } from 'lucide-react'
import { PageHeader } from '@nasiko/ui/composites/page-header'
import { PageLoader } from '@nasiko/ui/composites/page-loader'
import { EmptyState } from '@nasiko/ui/composites/state-card'
import { asButton, Button } from '@nasiko/ui/primitives/button'
import { Progress } from '@nasiko/ui/primitives/progress'
import { Segmented } from '@nasiko/features/tokenops/components/Segmented'
import { useEvalList, useEvalsContext, usePauseSchedule, useTeamEvals } from './api'
import { Choice } from './Choice'
import { copy } from './copy'
import { EvalCard } from './EvalCard'
import { minutes, shortDate, usdWhole } from './logic'
import { Chip, EvalsError, Page } from './parts'
import type { EvalsHomeSearch } from './search'
import type { EvalSummary, EvalsContext, Schedule, TeamEval } from './types'

/** The page's URL state (`search.ts`), handed down to All evals. */
type SearchProps = {
  search: EvalsHomeSearch
  setSearch: (patch: Partial<EvalsHomeSearch>) => void
}

export function EvalsHome(url: SearchProps) {
  const ctx = useEvalsContext()
  const list = useEvalList()
  if (ctx.isPending || list.isPending)
    return (
      <Page>
        <PageLoader label={copy.loading} />
      </Page>
    )
  if (ctx.isError || list.isError)
    return (
      <Page>
        <EvalsError
          error={ctx.error ?? list.error}
          retry={() => {
            void ctx.refetch()
            void list.refetch()
          }}
        />
      </Page>
    )
  return <Home ctx={ctx.data} evals={list.data} url={url} />
}

function Home({ ctx, evals, url }: { ctx: EvalsContext; evals: EvalSummary[]; url: SearchProps }) {
  const role = ctx.role
  // The team's evals count too: an admin with none of their own but the team's below sees no empty state.
  const team = useTeamEvals(!!ctx.can_view_team)
  const building = evals.filter((e) => e.status === 'building')
  const done = evals.filter((e) => e.status !== 'building')
  return (
    <Page>
      <PageHeader
        title={copy.title}
        description={
          role === 'admin'
            ? copy.adminDescription
            : role === 'team_lead'
              ? copy.leadDescription(ctx.team ?? '')
              : copy.description
        }
        actions={
          <>
            {role === 'admin' ? (
              <Link to="/evals/settings" {...asButton({ variant: 'outline' })}>
                <Settings2 aria-hidden />
                {copy.settings}
              </Link>
            ) : null}
            <Link to="/evals/new" {...asButton({})}>
              <Plus aria-hidden />
              {copy.newEval}
            </Link>
          </>
        }
      />

      {ctx.coverage ? <Coverage ctx={ctx} /> : null}

      {ctx.schedules.length ? (
        <section className="mt-4">
          <h2 className="mb-3 text-base font-semibold">{copy.schedule.title}</h2>
          <div className="flex flex-col gap-3">
            {ctx.schedules.map((s) => (
              <ScheduleCard key={s.id} s={s} />
            ))}
          </div>
        </section>
      ) : null}

      {building.length ? (
        <section className="mt-4">
          <h2 className="mb-3 text-base font-semibold">{copy.home.building}</h2>
          <div className="flex flex-col gap-3">
            {building.map((e) => (
              <BuildingCard key={e.id} ev={e} />
            ))}
          </div>
        </section>
      ) : null}

      {done.length ? (
        <AllEvals evals={done} ctx={ctx} {...url} />
      ) : !building.length && !team.data?.length ? (
        <EmptyState
          icon={FlaskConical}
          title={copy.home.all}
          action={
            <Link to="/evals/new" {...asButton({})}>
              {copy.newEval}
            </Link>
          }
        >
          {copy.home.none}
        </EmptyState>
      ) : null}

      {team.data?.length ? <TeamEvals ctx={ctx} evals={team.data} /> : null}
    </Page>
  )
}

/** An admin's view of everyone else's evals, each card naming its owner and opening it read-only. */
function TeamEvals({ ctx, evals }: { ctx: EvalsContext; evals: TeamEval[] }) {
  return (
    <section className="mt-6">
      <h2 className="text-base font-semibold">{copy.home.teamEvals}</h2>
      <p className="mt-1 mb-3 text-xs text-muted-foreground">{copy.home.teamHint}</p>
      <div className="flex flex-col gap-3">
        {evals.map((e) => (
          <EvalCard key={e.id} ev={e} role={ctx.role} owner={e.owner} />
        ))}
      </div>
    </section>
  )
}

function Coverage({ ctx }: { ctx: EvalsContext }) {
  const c = ctx.coverage
  if (!c) return null
  const lead = ctx.role === 'team_lead'
  const figures: [string, string, string][] = [
    [
      copy.coverage.sessions,
      c.sessions.toLocaleString('en-US'),
      lead ? copy.coverage.inTeam(ctx.team ?? '') : copy.coverage.acrossTeams(c.teams),
    ],
    [
      copy.coverage.built,
      c.built.toLocaleString('en-US'),
      copy.coverage.builtPct(Math.round((c.built / c.sessions) * 100)),
    ],
    [copy.coverage.evals, String(c.evals), copy.coverage.scheduled(c.scheduled)],
    [copy.coverage.routed, `${c.connected} of ${c.engineers}`, copy.coverage.engineers],
  ]
  return (
    <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
      {figures.map(([label, value, note]) => (
        <div key={label} className="rounded-xl border border-border bg-card px-5 py-4">
          <div className="text-xs text-muted-foreground">{label}</div>
          <div className="mt-1 text-2xl font-semibold tabular-nums">{value}</div>
          <div className="text-xs text-muted-foreground">{note}</div>
        </div>
      ))}
    </div>
  )
}

function ScheduleCard({ s }: { s: Schedule }) {
  const pause = usePauseSchedule()
  return (
    <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-border bg-card px-5 py-4">
      <div className="min-w-0">
        <div className="flex items-center gap-2">
          <h3 className="text-sm font-semibold">{s.name}</h3>
          <Chip tone={s.active ? 'ok' : 'muted'}>
            {s.active ? copy.schedule.active : copy.schedule.paused}
          </Chip>
        </div>
        <p className="mt-2 text-xs text-muted-foreground">
          {copy.schedule.line(s.every, s.max_sessions, usdWhole(s.cap_usd), s.models, s.baseline)}
        </p>
        <p className="mt-2 text-xs">
          {copy.schedule.last(s.last_added, s.last_became, shortDate(s.next_run))}
        </p>
      </div>
      <div className="flex gap-2">
        <Button
          size="sm"
          variant="outline"
          disabled={pause.isPending}
          onClick={() => pause.mutate(s.id)}
        >
          {s.active ? copy.schedule.pause : copy.schedule.resume}
        </Button>
        <Link to="/evals/new" {...asButton({ size: 'sm', variant: 'outline' })}>
          {copy.schedule.edit}
        </Link>
      </div>
    </div>
  )
}

function BuildingCard({ ev }: { ev: EvalSummary }) {
  const b = ev.build ?? { done: 0, total: ev.sessions, minutes_left: 0 }
  return (
    <div className="rounded-xl border border-border bg-card px-5 py-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="min-w-0">
          <h3 className="text-sm font-semibold">{ev.name}</h3>
          <p className="mt-2 text-xs text-muted-foreground">
            {copy.home.buildingLine(b.total, b.done, minutes(b.minutes_left))}
          </p>
        </div>
        <Link
          to="/evals/$evalId"
          params={{ evalId: ev.id }}
          {...asButton({ size: 'sm', variant: 'outline' })}
        >
          {copy.home.viewProgress}
        </Link>
      </div>
      <Progress
        className="mt-3 h-1.5"
        value={b.total ? Math.round((b.done / b.total) * 100) : 0}
        aria-label={copy.home.buildingLine(b.total, b.done, minutes(b.minutes_left))}
      />
    </div>
  )
}

const ALL = '*'

function AllEvals({
  evals,
  ctx,
  search,
  setSearch,
}: { evals: EvalSummary[]; ctx: EvalsContext } & SearchProps) {
  const repos = [...new Set(evals.map((e) => e.repo))]
  const models = [
    ...new Set(evals.flatMap((e) => e.models.filter((m) => !m.baseline).map((m) => m.name))),
  ]
  const teams = [...new Set(evals.map((e) => e.team).filter((t): t is string => !!t))]
  // From the URL; a value none of these evals has (a stale link) shows all rather than an empty list.
  const sort = search.sort ?? 'new'
  const pick = (v: string | undefined, known: string[]) => (v && known.includes(v) ? v : ALL)
  const repo = pick(search.repo, repos)
  const model = pick(search.model, models)
  const team = ctx.role === 'admin' ? pick(search.team, teams) : ALL
  const param = (v: string) => (v === ALL ? undefined : v)
  const setSort = (v: 'new' | 'old') => setSearch({ sort: v === 'new' ? undefined : v })
  const setRepo = (v: string) => setSearch({ repo: param(v) })
  const setModel = (v: string) => setSearch({ model: param(v) })
  const setTeam = (v: string) => setSearch({ team: param(v) })
  const shown = evals
    .filter(
      (e) =>
        (repo === ALL || e.repo === repo) &&
        (model === ALL || e.models.some((m) => m.name === model)) &&
        (team === ALL || e.team === team || e.teams.includes(team)),
    )
    .sort((a, b) => (sort === 'new' ? -1 : 1) * a.created_at.localeCompare(b.created_at))
  return (
    <section className="mt-6">
      <div className="mb-3 flex flex-wrap items-center justify-between gap-3">
        <h2 className="text-base font-semibold">{copy.home.all}</h2>
        <div className="flex flex-wrap items-center gap-2">
          <Segmented
            label={copy.home.sort}
            value={sort}
            onChange={setSort}
            options={[
              { value: 'new', label: copy.home.latest },
              { value: 'old', label: copy.home.oldest },
            ]}
          />
          {ctx.role === 'admin' ? (
            <Choice
              label={copy.home.team}
              value={team}
              onChange={setTeam}
              options={[
                { value: ALL, label: copy.home.allTeams },
                ...teams.map((t) => ({ value: t, label: t })),
              ]}
            />
          ) : null}
          <Choice
            label={copy.home.repo}
            value={repo}
            onChange={setRepo}
            options={[
              { value: ALL, label: copy.home.allRepos },
              ...repos.map((r) => ({ value: r, label: r })),
            ]}
          />
          <Choice
            label={copy.home.model}
            value={model}
            onChange={setModel}
            options={[
              { value: ALL, label: copy.home.allModels },
              ...models.map((m) => ({ value: m, label: m })),
            ]}
          />
        </div>
      </div>
      {shown.length ? (
        <div className="flex flex-col gap-3.5">
          {shown.map((e) => (
            <EvalCard key={e.id} ev={e} role={ctx.role} />
          ))}
        </div>
      ) : (
        <p className="rounded-xl border border-border bg-card px-5 py-4 text-sm text-muted-foreground">
          {copy.home.noMatch}
        </p>
      )}
    </section>
  )
}
