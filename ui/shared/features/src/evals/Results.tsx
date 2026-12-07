/**
 * Results (PRD "Step 3, results"): dollars first. The run line with its history, the headline, the model cards
 * (sort, click to put one in the headline), the routing banner above the task table, then By task with the
 * cheapest solver marked; every model cell opens the task drawer. Organisation and team samples add a projected
 * monthly saving, results by team and repository, and who routes Claude Code through Nasiko.
 */
import { Link } from '@tanstack/react-router'
import {
  CheckCircle2,
  Clock,
  Copy,
  DollarSign,
  Download,
  ExternalLink,
  GitCommit,
  History,
  Info,
  Plug,
  Plus,
  Route,
  Send,
  Share2,
  TrendingDown,
  XCircle,
} from 'lucide-react'
import { useState } from 'react'
import { toast } from 'sonner'
import { useCopy } from '@nasiko/ui/lib/useCopy'
import { cn } from '@nasiko/ui/lib/utils'
import {
  AlertDialog,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from '@nasiko/ui/primitives/alert-dialog'
import { asButton, Button } from '@nasiko/ui/primitives/button'
import {
  Table,
  TableBody,
  TableCaption,
  TableCell,
  TableFooter,
  TableHead,
  TableHeader,
  TableRow,
} from '@nasiko/ui/primitives/table'
import { Segmented } from '@nasiko/features/tokenops/components/Segmented'
import { useRouting } from './api'
import { Choice } from './Choice'
import { copy } from './copy'
import {
  baselineOf,
  dateTime,
  headline,
  leadModel,
  lowestCost,
  pctOff,
  routeModel,
  shortDate,
  shortName,
  usd,
  usdWhole,
  withOriginal,
} from './logic'
import { ActionBar, Callout, Chip, EvalSteps } from './parts'
import type { EvalSearch } from './search'
import { TaskDrawer } from './TaskDrawer'
import { CostChart, ModelTable } from './CompareModels'
import { SolvedByDifficulty } from './SolvedByDifficulty'
import type { Connections, EvalDetail, ModelResult, Role, Run, TeamRow } from './types'

const PAGE = 10

export function Results({
  ev,
  role,
  justRan,
  search,
  setSearch,
  readOnly = false,
}: {
  ev: EvalDetail
  role: Role
  justRan: boolean
  search: EvalSearch
  setSearch: (s: Partial<EvalSearch>) => void
  /** Someone else's eval: no new run, and no routing banner (that one is the viewer's own). */
  readOnly?: boolean
}) {
  const run = ev.runs.find((r) => r.id === search.run) ?? ev.runs[0]
  const [focusName, setFocusName] = useState<string | null>(null)
  const [sort, setSort] = useState<'save' | 'solved'>('save')
  const [, copyLink] = useCopy()
  if (!run) return null
  // The comparisons (headline, chart, list, difficulty) take the original session as the baseline when none was
  // re-run; the task table keeps its own Real fix column.
  const cmp = withOriginal(run)
  const base = baselineOf(cmp.models)
  const focus =
    cmp.models.find((m) => m.name === focusName && !m.baseline) ??
    leadModel(cmp.models) ??
    cmp.models[0]
  if (!focus) return null
  const hl = headline(cmp, focus)
  const saving = !!base && focus.solved > 0 && focus.cost < base.cost
  const sample = ev.kind === 'sample'
  const others = run.models.filter((m) => !m.baseline).length
  const runDesc =
    base && !hl.noBaseline ? copy.results.againstBaseline(others, base.name) : copy.home.vsOriginal
  const scoped = sample

  return (
    <>
      <h1 className="text-2xl font-semibold tracking-tight">{ev.name}</h1>
      {justRan ? (
        <EvalSteps
          scoped={scoped}
          active={scoped ? 3 : 2}
          details={
            scoped
              ? [
                  copy.steps.sessionsCount(String(ev.sessions)),
                  copy.steps.sampleOf(ev.sessions),
                  copy.steps.tasksModels(run.tasks, run.models.length),
                  copy.steps.ranOn(shortDate(run.at)),
                ]
              : [
                  copy.steps.selected(ev.sessions),
                  copy.steps.tasksModels(run.tasks, run.models.length),
                  copy.steps.ranOn(shortDate(run.at)),
                ]
          }
        />
      ) : (
        <p className="-mt-2 text-sm text-muted-foreground">
          {sample
            ? role === 'team_lead' && ev.team
              ? copy.admin.resultsSubTeam(run.tasks, ev.team, ev.repo)
              : copy.admin.resultsSub(run.tasks, ev.sessions, ev.teams)
            : `${run.tasks} ${run.tasks === 1 ? 'task' : 'tasks'} from ${ev.repo}.`}
        </p>
      )}

      {run.status === 'running' ? (
        <Callout icon={Clock} tone="info">
          {copy.results.running(run.progress?.done ?? 0, run.progress?.total ?? 0)}
        </Callout>
      ) : null}

      <div className="flex flex-wrap items-center justify-between gap-3">
        <p className="flex items-center gap-1.5 text-xs text-muted-foreground">
          <History aria-hidden className="size-3.5" />
          {copy.results.runLine(dateTime(run.at), run.tasks, runDesc)}
        </p>
        <Choice
          label={copy.results.history}
          value={run.id}
          onChange={(id) => setSearch({ run: id === ev.runs[0]?.id ? undefined : id })}
          options={ev.runs.map((r, i) => ({
            value: r.id,
            label: copy.results.historyItem(
              shortDate(r.at),
              r.models.filter((m) => !m.baseline).map((m) => m.name),
              i === 0,
            ),
          }))}
        />
      </div>

      {/* The highlight, styled as TokenOps' savings highlight (the user 2026-12-02): green when the model in it
          solved work for less than the baseline, plain otherwise. */}
      <section
        aria-labelledby="eval-highlight"
        className={cn(
          'flex flex-wrap items-center justify-between gap-x-6 gap-y-3 rounded-lg border px-4 py-3',
          saving ? 'border-success/30 bg-success/5' : 'border-border bg-card',
        )}
      >
        <div className="flex min-w-0 items-center gap-3">
          <span
            aria-hidden
            className={cn(
              'flex size-9 shrink-0 items-center justify-center rounded-full',
              saving ? 'bg-success/15 text-success' : 'bg-muted text-muted-foreground',
            )}
          >
            {saving ? <TrendingDown className="size-5" /> : <Info className="size-5" />}
          </span>
          <div className="min-w-0">
            <h2 id="eval-highlight" className="text-sm font-medium">
              {hl.line}
            </h2>
            <p className="text-xs text-muted-foreground">
              {hl.sub}
              {hl.noBaseline ? ` ${copy.results.noBaseNote}` : ''}
              {sample && ev.projection
                ? ` ${copy.admin.projection(
                    usdWhole(ev.projection),
                    role === 'team_lead' && ev.team
                      ? copy.admin.projectionWho.team(ev.team)
                      : copy.admin.projectionWho.org,
                  )} ${copy.admin.rough}`
                : ''}
            </p>
          </div>
        </div>
        <Button
          variant="outline"
          size="sm"
          onClick={() =>
            document.getElementById('eval-models')?.scrollIntoView({ behavior: 'smooth' })
          }
        >
          {copy.results.seeModels} <span aria-hidden>↓</span>
        </Button>
      </section>

      {sample && ev.by_team && base ? (
        <ByTeam rows={ev.by_team} base={base} focus={focus} lead={role === 'team_lead'} />
      ) : null}

      <ByTask run={run} focus={focus} onOpen={(task, model) => setSearch({ task, model })} />

      <div className="mt-4 grid items-stretch gap-4 lg:grid-cols-2">
        <CostChart run={cmp} base={base} focus={focus} onFocus={setFocusName} />
        <SolvedByDifficulty run={cmp} base={base} focus={focus} />
      </div>

      <div
        id="eval-models"
        className="mt-4 flex scroll-mt-4 flex-wrap items-center justify-between gap-3"
      >
        <h2 className="text-base font-semibold">{copy.results.compare}</h2>
        <div className="flex items-center gap-2">
          <span className="text-xs text-muted-foreground">{copy.results.sortBy}</span>
          <Segmented
            label={copy.results.sortBy}
            value={sort}
            onChange={setSort}
            options={[
              { value: 'save', label: copy.results.savings },
              { value: 'solved', label: copy.results.solved },
            ]}
          />
        </div>
      </div>
      <ModelTable run={cmp} base={base} focus={focus} sort={sort} onFocus={setFocusName} />

      {sample && ev.connections ? (
        <WhoRoutes c={ev.connections} lead={role === 'team_lead'} />
      ) : readOnly ? null : (
        <RoutingBanner models={run.models} />
      )}

      <ActionBar step={justRan ? copy.steps.stepOf(scoped ? 4 : 3, scoped ? 4 : 3) : undefined}>
        {justRan ? (
          <Button variant="outline" onClick={() => setSearch({ step: 'models' })}>
            {copy.build.back}
          </Button>
        ) : null}
        <Button variant="outline" onClick={() => window.print()}>
          <Download aria-hidden />
          {copy.results.exportPdf}
        </Button>
        <Button
          variant="outline"
          onClick={() => void copyLink(window.location.href).then(() => toast(copy.results.shared))}
        >
          <Share2 aria-hidden />
          {copy.results.share}
        </Button>
        {readOnly ? null : (
          <Button onClick={() => setSearch({ step: 'models', run: undefined })}>
            <Plus aria-hidden />
            {copy.results.testAnother}
          </Button>
        )}
      </ActionBar>

      <TaskDrawer
        evalId={ev.id}
        runId={run.id}
        task={search.task ?? null}
        model={search.model ?? null}
        models={run.models.map((m) => m.name)}
        setModel={(model) => setSearch({ model })}
        onClose={() => setSearch({ task: undefined, model: undefined })}
      />
    </>
  )
}

// --- Routing ---------------------------------------------------------------------------------------------------------

export function CopyCommand({ command }: { command: string }) {
  const [state, run] = useCopy(command)
  return (
    <div className="flex min-w-0 items-center gap-2.5 rounded-lg border border-border bg-muted/60 py-1.5 pr-1.5 pl-3.5">
      <code className="min-w-0 flex-1 overflow-x-auto font-mono text-[13px] whitespace-nowrap">
        {command}
      </code>
      <Button size="sm" variant="outline" onClick={() => void run()}>
        <Copy aria-hidden />
        <span aria-live="polite">
          {state === 'copied' ? copy.routing.copied : copy.routing.copy}
        </span>
      </Button>
    </div>
  )
}

function RoutingBanner({ models }: { models: ModelResult[] }) {
  const routing = useRouting()
  const r = routing.data
  if (!r) return null
  const base = baselineOf(models)
  const model = (routeModel(models) ?? models.find((m) => !m.baseline))?.name ?? 'GLM-5.3'
  return (
    <section className="mt-4 flex flex-wrap items-center gap-4 rounded-xl border border-border bg-card px-5 py-4">
      {r.state === 'not_connected' ? (
        <Route aria-hidden className="size-5 text-muted-foreground" />
      ) : (
        <Plug aria-hidden className="size-5 text-muted-foreground" />
      )}
      <div className="min-w-64 flex-1">
        {r.state === 'not_connected' ? (
          <>
            <h3 className="text-sm font-semibold">{copy.routing.setUp}</h3>
            <p className="mt-1 text-xs text-muted-foreground">{copy.routing.setUpBody}</p>
          </>
        ) : (
          <>
            <div className="flex flex-wrap items-center gap-2">
              <Chip tone="ok">{copy.routing.connected}</Chip>
              <h3 className="text-sm font-semibold">
                {r.state === 'connected'
                  ? copy.routing.routesThrough(r.router ?? '')
                  : copy.routing.inRouter(model, r.router ?? '')}
              </h3>
            </div>
            <p className="mt-1 text-xs text-muted-foreground">
              {r.state === 'connected'
                ? copy.routing.routesBody(r.router ?? '', base?.name ?? 'claude-opus-5-5', model)
                : copy.routing.since(r.since ? shortDate(r.since) : '', model)}
            </p>
          </>
        )}
      </div>
      <div className="flex flex-wrap items-center gap-3">
        {r.state === 'not_connected' ? (
          <div className="min-w-0 sm:min-w-[22rem]">
            <CopyCommand command={copy.routing.command} />
          </div>
        ) : r.state === 'connected' ? (
          <Link to="/router" {...asButton({ variant: 'outline' })}>
            <ExternalLink aria-hidden />
            {copy.routing.openRouter}
          </Link>
        ) : (
          <>
            <div className="mr-2 flex gap-5">
              <Figure label={copy.routing.requests} value={String(r.requests)} />
              <Figure label={copy.routing.saved} value={usd(r.saved)} good />
              <Figure label={copy.routing.fellBack} value={`${r.fell_back_pct}%`} />
            </div>
            <Link to="/tokenops" {...asButton({ variant: 'outline' })}>
              <DollarSign aria-hidden />
              {copy.routing.viewMonitor}
            </Link>
          </>
        )}
      </div>
    </section>
  )
}

function Figure({ label, value, good }: { label: string; value: string; good?: boolean }) {
  return (
    <div>
      <div className="text-xs text-muted-foreground">{label}</div>
      <div className={cn('text-lg font-semibold tabular-nums', good && 'text-success')}>
        {value}
      </div>
    </div>
  )
}

// --- By task -------------------------------------------------------------------------------------------------------

function ByTask({
  run,
  focus,
  onOpen,
}: {
  run: Run
  focus: ModelResult
  onOpen: (task: string, model: string) => void
}) {
  const [page, setPage] = useState(0)
  const pages = Math.max(1, Math.ceil(run.rows.length / PAGE))
  const rows = run.rows.slice(page * PAGE, page * PAGE + PAGE)
  const shownAll = run.rows.length >= run.tasks
  return (
    <section className="mt-4">
      <div className="mb-3 flex flex-wrap items-end justify-between gap-3">
        <h2 className="text-base font-semibold">{copy.results.byTask}</h2>
        <span className="text-xs text-muted-foreground">{copy.results.lowestHint}</span>
      </div>
      <div className="overflow-x-auto rounded-xl border border-border bg-card">
        <Table className="min-w-[45rem]">
          <TableCaption className="sr-only">{copy.results.byTask}</TableCaption>
          <TableHeader>
            <TableRow>
              <TableHead className="pl-4">{copy.results.task}</TableHead>
              <TableHead>{copy.results.original}</TableHead>
              {run.models.map((m) => (
                <TableHead key={m.name} className={cn(m === focus && 'bg-muted/60')}>
                  {m.baseline ? copy.results.baselineCol(m.name) : m.name}
                </TableHead>
              ))}
            </TableRow>
          </TableHeader>
          <TableBody>
            {rows.map((r) => {
              const low = lowestCost(r)
              return (
                <TableRow key={r.task_id} className="hover:bg-transparent">
                  <TableCell className="max-w-0 min-w-56 pl-4 whitespace-normal">
                    <div className="font-medium">{r.title}</div>
                    <div className="text-xs text-muted-foreground">
                      {copy.difficulty[r.difficulty]}
                    </div>
                  </TableCell>
                  <TableCell>
                    <div className="font-semibold tabular-nums">{usd(r.original.cost)}</div>
                    <div className="flex items-center gap-1 text-xs text-muted-foreground">
                      <GitCommit aria-hidden className="size-3.5" />
                      {copy.results.realFix}
                    </div>
                    <div className="text-xs text-muted-foreground">
                      {copy.results.sessionLen(r.original.minutes)}
                    </div>
                  </TableCell>
                  {r.cells.map((c, i) => (
                    <TableCell
                      key={c.model}
                      className={cn('p-0', run.models[i] === focus && 'bg-muted/60')}
                    >
                      <Button
                        variant="ghost"
                        onClick={() => onOpen(r.task_id, c.model)}
                        aria-label={copy.results.openTask(r.title, c.model)}
                        className="block h-auto w-full rounded-none px-2 py-2.5 text-left font-normal whitespace-normal"
                      >
                        <span className="flex items-center gap-2">
                          <span className="font-semibold tabular-nums">{usd(c.cost)}</span>
                          {i === low && run.models.length > 1 ? (
                            <Chip tone="ok">{copy.results.lowest}</Chip>
                          ) : null}
                        </span>
                        <span
                          className={cn(
                            'mt-0.5 flex items-center gap-1 text-xs',
                            c.solved ? 'text-success' : 'text-destructive',
                          )}
                        >
                          {c.solved ? (
                            <CheckCircle2 aria-hidden className="size-3.5" />
                          ) : (
                            <XCircle aria-hidden className="size-3.5" />
                          )}
                          {c.solved
                            ? copy.results.solvedOutcome
                            : c.outcome === 'regression' && c.broke
                              ? copy.broke(c.broke)
                              : c.outcome
                                ? copy.outcome[c.outcome]
                                : ''}
                        </span>
                        <span className="block text-xs text-muted-foreground">{c.minutes} min</span>
                      </Button>
                    </TableCell>
                  ))}
                </TableRow>
              )
            })}
          </TableBody>
          <TableFooter>
            <TableRow>
              <TableCell className="pl-4 font-medium">
                {copy.results.allTasks(run.tasks, run.rows.length)}
              </TableCell>
              <TableCell className="font-medium tabular-nums">{usd(run.original_cost)}</TableCell>
              {run.models.map((m) => (
                <TableCell
                  key={m.name}
                  className={cn('font-medium tabular-nums', m === focus && 'bg-muted/60')}
                >
                  {usd(m.cost)}
                  <div className="text-xs font-normal text-muted-foreground">
                    {copy.results.ofSolved(m.solved, run.tasks)}
                  </div>
                </TableCell>
              ))}
            </TableRow>
          </TableFooter>
        </Table>
      </div>
      {!shownAll || pages > 1 ? (
        <div className="flex items-center justify-between py-3 text-sm text-muted-foreground">
          <span>{copy.results.showing(rows.length, run.tasks)}</span>
          <span className="flex gap-2">
            <Button
              size="sm"
              variant="outline"
              disabled={page === 0}
              onClick={() => setPage(page - 1)}
            >
              {copy.pick.previous}
            </Button>
            <Button
              size="sm"
              variant="outline"
              disabled={page >= pages - 1}
              onClick={() => setPage(page + 1)}
            >
              {copy.pick.next}
            </Button>
          </span>
        </div>
      ) : null}
      <p className="mt-3 max-w-[90ch] text-xs text-muted-foreground">{copy.results.footnote}</p>
    </section>
  )
}

// --- Admin ---------------------------------------------------------------------------------------------------------

function ByTeam({
  rows,
  base,
  focus,
  lead,
}: {
  rows: TeamRow[]
  base: ModelResult
  focus: ModelResult
  lead: boolean
}) {
  const b = shortName(base.name)
  const sum = (k: 'tasks' | 'base_solved' | 'matched' | 'spend' | 'saving') =>
    rows.reduce((a, r) => a + r[k], 0)
  return (
    <section className="mt-4">
      <div className="mb-3 flex flex-wrap items-end justify-between gap-3">
        <h2 className="text-base font-semibold">{copy.admin.byTeamTitle}</h2>
        <span className="text-xs text-muted-foreground">{copy.admin.exactNote}</span>
      </div>
      <div className="overflow-x-auto rounded-xl border border-border bg-card">
        <Table className="min-w-[45rem]">
          <TableHeader>
            <TableRow>
              <TableHead className="pl-4">{copy.admin.cols.team}</TableHead>
              <TableHead className="text-right">{copy.admin.cols.tasks}</TableHead>
              <TableHead className="text-right">{copy.admin.cols.baseSolved(b)}</TableHead>
              <TableHead className="text-right">{copy.admin.cols.matched(focus.name)}</TableHead>
              <TableHead className="text-right">{copy.admin.cols.vs(b)}</TableHead>
              <TableHead className="text-right">{copy.admin.cols.spend}</TableHead>
              <TableHead className="pr-4 text-right">{copy.admin.cols.saving}</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {rows.map((r) => (
              <TableRow key={r.team}>
                <TableCell className="pl-4 font-medium whitespace-nowrap">
                  {r.team} · {r.repo}
                </TableCell>
                <TableCell className="text-right tabular-nums">{r.tasks}</TableCell>
                <TableCell className="text-right tabular-nums">{r.base_solved}</TableCell>
                <TableCell className="text-right tabular-nums">
                  {r.matched} of {r.base_solved}
                </TableCell>
                <TableCell
                  className={cn(
                    'text-right tabular-nums',
                    r.delta_pct < 0 ? 'text-success' : 'text-warning',
                  )}
                >
                  {r.delta_pct < 0 ? '−' : '+'}
                  {Math.abs(r.delta_pct)}%
                </TableCell>
                <TableCell className="text-right tabular-nums">{usdWhole(r.spend)}</TableCell>
                <TableCell className="pr-4 text-right font-semibold tabular-nums">
                  {copy.admin.about(usdWhole(r.saving))}
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
          {!lead && rows.length > 1 ? (
            <TableFooter>
              <TableRow>
                <TableCell className="pl-4">{copy.admin.allTeamsRow}</TableCell>
                <TableCell className="text-right tabular-nums">{sum('tasks')}</TableCell>
                <TableCell className="text-right tabular-nums">{sum('base_solved')}</TableCell>
                <TableCell className="text-right tabular-nums">
                  {sum('matched')} of {sum('base_solved')}
                </TableCell>
                <TableCell className="text-right tabular-nums">
                  −{pctOff(focus.cost, base.cost)}%
                </TableCell>
                <TableCell className="text-right tabular-nums">{usdWhole(sum('spend'))}</TableCell>
                <TableCell className="pr-4 text-right tabular-nums">
                  {copy.admin.about(usdWhole(sum('saving')))}
                </TableCell>
              </TableRow>
            </TableFooter>
          ) : null}
        </Table>
      </div>
      <p className="mt-3 max-w-[92ch] text-xs text-muted-foreground">
        {copy.admin.formula(b, focus.name)}
      </p>
    </section>
  )
}

function WhoRoutes({ c, lead }: { c: Connections; lead: boolean }) {
  const [router, setRouter] = useState(c.default_router)
  const [confirm, setConfirm] = useState(false)
  const toSend = c.engineers - c.connected
  return (
    <section className="mt-6 rounded-xl border border-border bg-card px-6 py-5">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <h2 className="text-base font-semibold">{copy.admin.whoRoutes}</h2>
        <Chip>{copy.admin.connectedOf(c.connected, c.engineers)}</Chip>
      </div>
      <p className="mt-1 text-sm text-muted-foreground">{copy.admin.whoRoutesBody}</p>
      <div className="mt-4 overflow-hidden rounded-lg border border-border">
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead className="pl-4">{copy.admin.team}</TableHead>
              <TableHead className="text-right">{copy.admin.engineers}</TableHead>
              <TableHead className="text-right">{copy.admin.connectedCol}</TableHead>
              <TableHead className="pr-4">{copy.admin.router}</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {c.teams.map((t) => (
              <TableRow key={t.team}>
                <TableCell className="pl-4">{t.team}</TableCell>
                <TableCell className="text-right tabular-nums">{t.engineers}</TableCell>
                <TableCell className="text-right tabular-nums">{t.connected}</TableCell>
                <TableCell className={cn('pr-4', !t.router && 'text-muted-foreground')}>
                  {t.router ?? '—'}
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </div>
      <div className="mt-4 grid gap-4 md:grid-cols-2">
        <div>
          <div className="mb-1.5 text-xs text-muted-foreground">{copy.admin.runOnce}</div>
          <CopyCommand command={copy.routing.command} />
        </div>
        <div className="flex flex-col gap-1.5">
          <span className="text-xs font-medium text-muted-foreground">
            {copy.admin.defaultRouter}
          </span>
          {lead ? (
            <span className="text-sm text-muted-foreground">
              {copy.admin.setByAdmin(c.default_router)}
            </span>
          ) : (
            <Choice
              label={copy.admin.defaultRouter}
              value={router}
              onChange={setRouter}
              className="w-fit"
              options={c.routers.map((r) => ({ value: r, label: r }))}
            />
          )}
        </div>
      </div>
      <Button variant="outline" className="mt-4" onClick={() => setConfirm(true)}>
        <Send aria-hidden />
        {copy.admin.sendSetup(toSend)}
      </Button>
      <AlertDialog open={confirm} onOpenChange={setConfirm}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>{copy.admin.sendConfirmTitle}</AlertDialogTitle>
            <AlertDialogDescription>{copy.admin.sendConfirmBody(toSend)}</AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>{copy.build.cancel}</AlertDialogCancel>
            <Button
              onClick={() => {
                setConfirm(false)
                toast.success(copy.admin.sent(toSend))
              }}
            >
              {copy.admin.send}
            </Button>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </section>
  )
}
