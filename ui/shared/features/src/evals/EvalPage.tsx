/**
 * `/evals/$evalId` (PRD "Step 2, build tasks and pick models" and "Step 3, results"): one screen in two phases while
 * the eval builds and its tasks are ready, then the results. Models can be picked during the build; the picks carry
 * into the ready phase. When the build finishes the page says so with a toast.
 */
import { Link, useNavigate } from '@tanstack/react-router'
import { ChevronDown, ChevronLeft, Clock, Eye, Pencil, XCircle } from 'lucide-react'
import { useEffect, useRef, useState } from 'react'
import { toast } from 'sonner'
import { PageLoader } from '@nasiko/ui/composites/page-loader'
import { cn } from '@nasiko/ui/lib/utils'
import { asButton, Button } from '@nasiko/ui/primitives/button'
import { Checkbox } from '@nasiko/ui/primitives/checkbox'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@nasiko/ui/primitives/collapsible'
import { Input } from '@nasiko/ui/primitives/input'
import { Label } from '@nasiko/ui/primitives/label'
import { useEval, useEvalsContext, useModels, useRetryTask, useRunEval, useUpdateEval } from './api'
import { copy } from './copy'
import { minutes, runEstimate, usdRough } from './logic'
import { ModelsPanel } from './ModelsPanel'
import { defaultPicks, runModels, type ModelPicks } from './picks'
import {
  ActionBar,
  Callout,
  Chip,
  EvalSteps,
  EvalsError,
  Page,
  Panel,
  SectionLabel,
  StageBar,
} from './parts'
import { Results } from './Results'
import type { EvalSearch } from './search'
import type { BuildRow, CantReason, EvalDetail, EvalTask, Role } from './types'

export function EvalPage({
  id,
  search,
  setSearch,
}: {
  id: string
  search: EvalSearch
  setSearch: (s: Partial<EvalSearch>) => void
}) {
  const ev = useEval(id)
  const ctx = useEvalsContext()
  // Models are the viewer's own configs: nothing to pick on someone else's eval.
  const models = useModels(id, ev.isSuccess && !ev.data.read_only)
  // Until the person picks, the server's suggestions are the picks.
  const [picked, setPicks] = useState<ModelPicks | null>(null)
  const picks = picked ?? defaultPicks(models.data)
  const [justRan, setJustRan] = useState(false)
  useReadyToast(ev.data)

  if (ev.isPending)
    return (
      <Page trail={[copy.newEval]}>
        <PageLoader label={copy.loading} />
      </Page>
    )
  if (ev.isError)
    return (
      <Page>
        <EvalsError error={ev.error} retry={() => void ev.refetch()} />
      </Page>
    )
  const d = ev.data
  if (d.read_only)
    return (
      <Page trail={[d.name]}>
        <ReadOnly
          ev={d}
          role={ctx.data?.role ?? 'engineer'}
          search={search}
          setSearch={setSearch}
        />
      </Page>
    )
  const email = ctx.data?.email ?? ''
  const scoped = d.kind === 'sample'
  const phase =
    d.status === 'building'
      ? 'building'
      : d.status === 'ready' || search.step === 'models'
        ? 'ready'
        : 'done'

  return (
    <Page trail={[phase === 'done' ? d.name : copy.newEval]}>
      {phase === 'building' ? (
        <Building ev={d} email={email} scoped={scoped} picks={picks} setPicks={setPicks} />
      ) : phase === 'ready' ? (
        <Ready
          ev={d}
          scoped={scoped}
          picks={picks}
          setPicks={setPicks}
          onRan={() => {
            setJustRan(true)
            setSearch({ step: undefined, run: undefined })
          }}
        />
      ) : (
        <Results
          ev={d}
          role={ctx.data?.role ?? 'engineer'}
          justRan={justRan}
          search={search}
          setSearch={setSearch}
        />
      )}
    </Page>
  )
}

/** "Tasks ready" once, when this page sees the build finish. */
function useReadyToast(ev: EvalDetail | undefined) {
  const navigate = useNavigate()
  const was = useRef(ev?.status)
  useEffect(() => {
    if (!ev) return
    if (was.current === 'building' && ev.status === 'ready')
      toast.success(copy.build.toastTitle, {
        description: copy.build.toastBody(ev.name, ev.funnel.ready),
        action: {
          label: copy.build.open,
          onClick: () => void navigate({ to: '/evals/$evalId', params: { evalId: ev.id } }),
        },
        cancel: { label: copy.build.dismiss, onClick: () => {} },
        duration: 10_000,
      })
    was.current = ev.status
  }, [ev, navigate])
}

// --- Someone else's eval -------------------------------------------------------------------------------------------

/**
 * An admin's view of someone else's eval: the same results and task drawer the owner sees, or, before any run, its
 * tasks as they build. Nothing on it changes the eval: no rename, run, retry or model picks.
 */
function ReadOnly({
  ev,
  role,
  search,
  setSearch,
}: {
  ev: EvalDetail
  role: Role
  search: EvalSearch
  setSearch: (s: Partial<EvalSearch>) => void
}) {
  const banner = (
    <Callout icon={Eye} tone="info">
      <b className="font-semibold">{copy.readOnly.banner(ev.owner ?? '')}</b>{' '}
      {copy.readOnly.bannerRest}
    </Callout>
  )
  if (ev.runs.length)
    return (
      <>
        {banner}
        <Results
          ev={ev}
          role={role}
          justRan={false}
          search={search}
          setSearch={setSearch}
          readOnly
        />
      </>
    )
  const usable = ev.tasks_list.filter((t) => t.usable)
  const [s1, s2, s3] = copy.ready.funnel(ev.funnel.sessions, ev.funnel.became, ev.funnel.ready)
  return (
    <>
      <h1 className="text-2xl font-semibold tracking-tight">{ev.name}</h1>
      {banner}
      <p className="flex flex-wrap items-center gap-2 text-[15px]">
        <span>{s1}</span>
        <span aria-hidden className="text-muted-foreground">
          →
        </span>
        <span>{s2}</span>
        <span aria-hidden className="text-muted-foreground">
          →
        </span>
        <b className="font-semibold">{s3}</b>
      </p>
      <Panel title={copy.build.tasks} hint={copy.readOnly.noRuns}>
        {ev.status === 'building' ? (
          <ul aria-live="polite">
            {ev.build_rows.map((r) => (
              <BuildRowItem key={r.task_id ?? r.session_id} r={r} />
            ))}
          </ul>
        ) : (
          <>
            <SectionLabel>{copy.ready.readyToRun}</SectionLabel>
            {usable.length ? (
              <ul>
                {usable.map((t) => (
                  <TaskSummary key={t.id} t={t} />
                ))}
              </ul>
            ) : (
              <p className="px-4 pb-3 text-sm text-muted-foreground">{copy.ready.noReady}</p>
            )}
            {ev.build_rows.some((r) => r.state === 'cant_use') ? (
              <ul className="border-t border-border">
                {ev.build_rows
                  .filter((r) => r.state === 'cant_use')
                  .map((r) => (
                    <BuildRowItem key={r.task_id ?? r.session_id} r={r} />
                  ))}
              </ul>
            ) : null}
          </>
        )}
      </Panel>
    </>
  )
}

/** A ready task as text: what it asks, how hard, its tests. */
function TaskSummary({ t }: { t: EvalTask }) {
  return (
    <li className="border-b border-border px-4 pt-3 pb-3.5 last:border-b-0">
      <div className="text-sm font-medium">{t.title}</div>
      <div className="mt-2 text-xs text-muted-foreground">{copy.ready.requestLabel}</div>
      <p className="mt-0.5 line-clamp-2 text-sm">{t.request}</p>
      <div className="mt-2 flex flex-wrap items-center gap-1.5">
        {t.difficulty ? <Chip>{copy.difficulty[t.difficulty]}</Chip> : null}
        <Chip>{copy.ready.tests(t.new_tests, t.keep_tests)}</Chip>
      </div>
    </li>
  )
}

function stepsFor(scoped: boolean, sessions: number, second: string) {
  return scoped
    ? [
        copy.steps.sessionsCount(sessions.toLocaleString('en-US')),
        copy.steps.sampleOf(sessions),
        second,
      ]
    : [copy.steps.selected(sessions), second]
}

/** What the original sessions cost for these tasks; null when none of them is priced. */
function originalCost(tasks: EvalTask[], count: number | null) {
  const priced = tasks.filter((t) => t.original_cost != null)
  if (!priced.length) return null
  return { cost: priced.reduce((a, t) => a + (t.original_cost ?? 0), 0), tasks: count }
}

// --- Building ------------------------------------------------------------------------------------------------------

function Building({
  ev,
  email,
  scoped,
  picks,
  setPicks,
}: {
  ev: EvalDetail
  email: string
  scoped: boolean
  picks: ModelPicks
  setPicks: (p: ModelPicks) => void
}) {
  const update = useUpdateEval(ev.id)
  const [name, setName] = useState(ev.name)
  const left = minutes(ev.build?.minutes_left ?? 0)
  const rows = ev.build_rows
  return (
    <>
      <h1 className="text-2xl font-semibold tracking-tight">{copy.newEval}</h1>
      <EvalSteps
        scoped={scoped}
        active={scoped ? 2 : 1}
        details={stepsFor(scoped, ev.sessions, copy.steps.buildingLeft(left))}
      />

      <div className="flex flex-col gap-1.5">
        <Label htmlFor="eval-name" className="text-xs text-muted-foreground">
          {copy.build.name}
        </Label>
        <div className="flex flex-wrap items-center gap-3">
          <Input
            id="eval-name"
            value={name}
            onChange={(e) => setName(e.target.value)}
            onBlur={() => name.trim() && name !== ev.name && update.mutate({ name })}
            className="w-80"
          />
          <span className="text-xs text-muted-foreground">{copy.build.nameHelp}</span>
        </div>
      </div>

      <Callout icon={Clock} tone="info">
        <b className="font-semibold">{copy.build.notice(rows.length, left)}</b>{' '}
        {copy.build.noticeRest}
        <Label className="mt-2 flex items-center gap-2 text-sm font-normal">
          <Checkbox
            checked={ev.email_me}
            onCheckedChange={(v) => update.mutate({ email_me: !!v })}
          />
          {copy.build.emailMe(email)}
        </Label>
      </Callout>

      <div className="grid grid-cols-1 items-start gap-4 lg:grid-cols-[minmax(0,1.55fr)_minmax(0,1fr)]">
        <Panel title={copy.build.tasks} hint={copy.build.stagesHint}>
          <ul aria-live="polite">
            {rows.map((r) => (
              <BuildRowItem key={r.task_id ?? r.session_id} r={r} />
            ))}
          </ul>
        </Panel>
        <div>
          <p className="mb-1.5 text-xs text-muted-foreground">{copy.build.pickWhile}</p>
          <ModelsPanel
            evalId={ev.id}
            picks={picks}
            setPicks={setPicks}
            builders={ev.builders}
            original={originalCost(
              ev.tasks_list.filter((t) => t.usable),
              null,
            )}
          />
        </div>
      </div>

      <ActionBar
        summary={<span className="text-muted-foreground">{copy.build.runLater}</span>}
        step={copy.steps.stepOf(scoped ? 3 : 2, scoped ? 4 : 3)}
      >
        <Link to="/evals/new" {...asButton({ variant: 'outline' })}>
          <ChevronLeft aria-hidden />
          {copy.build.back}
        </Link>
        <Button disabled>{copy.build.run}</Button>
      </ActionBar>
    </>
  )
}

const CHIP_TONE = { ready: 'ok', building: 'info', cant_use: 'bad', queued: 'muted' } as const

function BuildRowItem({ r }: { r: BuildRow }) {
  const message =
    r.state === 'ready'
      ? copy.build.became(r.task_title ?? r.session_title)
      : r.state === 'cant_use'
        ? r.reason
          ? copy.reason[r.reason]
          : ''
        : r.state === 'building'
          ? copy.build.step(copy.build.stages[r.stage] ?? '', r.stage + 1, r.minutes_left)
          : copy.build.queued
  return (
    <li className="flex items-center gap-3.5 border-b border-border px-4 py-3 last:border-b-0">
      <div className="min-w-0 flex-1">
        <div className="truncate text-sm font-medium">{r.session_title}</div>
        <div
          className={cn(
            'text-xs',
            r.state === 'cant_use' ? 'text-destructive' : 'text-muted-foreground',
          )}
        >
          {message}
        </div>
      </div>
      <StageBar stage={r.stage} state={r.state} />
      <Chip tone={CHIP_TONE[r.state]}>{copy.build.chip[r.state]}</Chip>
    </li>
  )
}

// --- Tasks ready ---------------------------------------------------------------------------------------------------

/** What to offer next to a reason: a retry for temporary ones, the build settings, or more to read. */
const ACTION: Partial<Record<CantReason, 'retry' | 'buildSettings' | 'learnMore'>> = {
  fetch_failed: 'retry',
  gold_does_not_build: 'buildSettings',
  needs_services: 'learnMore',
}

interface CantRow {
  key: string
  title: string
  fromSession: boolean
  reason: CantReason
  taskId: string
}

function Ready({
  ev,
  scoped,
  picks,
  setPicks,
  onRan,
}: {
  ev: EvalDetail
  scoped: boolean
  picks: ModelPicks
  setPicks: (p: ModelPicks) => void
  onRan: () => void
}) {
  const models = useModels(ev.id)
  const run = useRunEval(ev.id)
  const retry = useRetryTask(ev.id)
  const update = useUpdateEval(ev.id)
  const usable = ev.tasks_list.filter((t) => t.usable)
  const [ticked, setTicked] = useState<ReadonlySet<string>>(() => new Set(usable.map((t) => t.id)))
  const [renaming, setRenaming] = useState(false)
  const [name, setName] = useState(ev.name)
  const [open, setOpen] = useState(false)

  const cant: CantRow[] = [
    ...ev.tasks_list
      .filter((t) => !t.usable && t.reason)
      .map((t) => ({
        key: t.id,
        title: t.title,
        fromSession: t.title_from_session,
        reason: t.reason ?? 'unfair_tests',
        taskId: t.id,
      })),
    ...ev.build_rows
      .filter((r) => r.state === 'cant_use' && !r.task_title && r.reason)
      .map((r) => ({
        key: r.session_id,
        title: r.session_title,
        fromSession: false,
        reason: r.reason ?? 'gold_does_not_build',
        taskId: `${ev.id}:${r.session_id}`,
      })),
  ]
  const chosen = models.data ? runModels(models.data, picks) : []
  const tasks = usable.filter((t) => ticked.has(t.id)).length
  const est = runEstimate(
    tasks,
    chosen.map((m) => m.per_task),
    picks.attempts,
  )
  // At least one task, and a model to compare (the baseline alone compares nothing).
  const canRun = tasks > 0 && chosen.some((m) => m.id !== models.data?.baseline.id)
  const label = canRun
    ? copy.ready.run(tasks, chosen.length, minutes(est.minutes), usdRough(est.cost))
    : copy.ready.runBare
  const [s1, s2, s3] = copy.ready.funnel(ev.funnel.sessions, ev.funnel.became, ev.funnel.ready)

  return (
    <>
      <h1 className="text-2xl font-semibold tracking-tight">{copy.newEval}</h1>
      <EvalSteps
        scoped={scoped}
        active={scoped ? 2 : 1}
        details={stepsFor(scoped, ev.sessions, copy.steps.tasksModels(tasks, chosen.length))}
      />

      <div className="flex flex-wrap items-center gap-2">
        {renaming ? (
          <form
            className="flex items-center gap-2"
            onSubmit={(e) => {
              e.preventDefault()
              if (name.trim()) update.mutate({ name })
              setRenaming(false)
            }}
          >
            <Input
              aria-label={copy.build.name}
              value={name}
              onChange={(e) => setName(e.target.value)}
              className="w-80"
            />
            <Button type="submit" size="sm">
              {copy.build.save}
            </Button>
            <Button type="button" size="sm" variant="ghost" onClick={() => setRenaming(false)}>
              {copy.build.cancel}
            </Button>
          </form>
        ) : (
          <>
            <h2 className="text-lg font-semibold">{ev.name}</h2>
            <Button
              size="icon-sm"
              variant="ghost"
              aria-label={copy.build.rename}
              onClick={() => setRenaming(true)}
            >
              <Pencil aria-hidden />
            </Button>
          </>
        )}
      </div>
      <p className="-mt-2 flex flex-wrap items-center gap-2 text-[15px]">
        <span>{s1}</span>
        <span aria-hidden className="text-muted-foreground">
          →
        </span>
        <span>{s2}</span>
        <span aria-hidden className="text-muted-foreground">
          →
        </span>
        <b className="font-semibold">{s3}</b>
      </p>

      <div className="grid grid-cols-1 items-start gap-4 lg:grid-cols-[minmax(0,1.55fr)_minmax(0,1fr)]">
        <Panel title={copy.build.tasks} hint={copy.ready.tasksHint}>
          <SectionLabel>{copy.ready.readyToRun}</SectionLabel>
          {usable.length ? (
            <ul>
              {usable.map((t) => (
                <ReadyTask
                  key={t.id}
                  t={t}
                  on={ticked.has(t.id)}
                  onChange={(on) => {
                    const next = new Set(ticked)
                    if (on) next.add(t.id)
                    else next.delete(t.id)
                    setTicked(next)
                  }}
                />
              ))}
            </ul>
          ) : (
            <p className="px-4 pb-3 text-sm text-muted-foreground">{copy.ready.noReady}</p>
          )}
          {cant.length ? (
            <Collapsible open={open} onOpenChange={setOpen} className="border-t border-border">
              <CollapsibleTrigger
                render={
                  <Button
                    variant="ghost"
                    className="h-auto w-full justify-between rounded-none px-4 py-3 font-medium"
                  >
                    <span className="flex items-center gap-2">
                      <ChevronDown
                        aria-hidden
                        className={cn('transition-transform', !open && '-rotate-90')}
                      />
                      {copy.ready.cantUse(cant.length)}
                    </span>
                    <span className="text-xs font-normal text-muted-foreground">
                      {copy.ready.notCounted}
                    </span>
                  </Button>
                }
              />
              <CollapsibleContent>
                <ul>
                  {cant.map((c) => (
                    <li
                      key={c.key}
                      className="flex items-start gap-3 border-t border-border px-4 py-3"
                    >
                      <XCircle aria-hidden className="mt-0.5 size-4 shrink-0 text-destructive" />
                      <div className="min-w-0 flex-1">
                        <div className="text-sm font-medium">
                          {c.title}
                          {c.fromSession ? (
                            <span className="ml-1.5 text-xs font-normal text-muted-foreground">
                              {copy.ready.fromSessionTitle}
                            </span>
                          ) : null}
                        </div>
                        <div className="text-xs text-muted-foreground">{copy.reason[c.reason]}</div>
                      </div>
                      <CantAction
                        kind={ACTION[c.reason]}
                        pending={retry.isPending}
                        onRetry={() =>
                          retry.mutate(c.taskId, { onSuccess: () => toast(copy.ready.retrying) })
                        }
                      />
                    </li>
                  ))}
                </ul>
              </CollapsibleContent>
            </Collapsible>
          ) : null}
        </Panel>
        <ModelsPanel
          evalId={ev.id}
          picks={picks}
          setPicks={setPicks}
          builders={ev.builders}
          original={originalCost(
            usable.filter((t) => ticked.has(t.id)),
            usable.filter((t) => ticked.has(t.id)).length,
          )}
        />
      </div>

      <ActionBar
        summary={<span className="text-xs text-muted-foreground">{copy.ready.every}</span>}
        step={copy.steps.stepOf(scoped ? 3 : 2, scoped ? 4 : 3)}
      >
        <Link to="/evals/new" {...asButton({ variant: 'outline' })}>
          <ChevronLeft aria-hidden />
          {copy.build.back}
        </Link>
        <Button
          disabled={!canRun || run.isPending}
          onClick={() =>
            run.mutate(
              {
                task_ids: usable.filter((t) => ticked.has(t.id)).map((t) => t.id),
                models: chosen.map((m) => m.name),
                attempts: picks.attempts,
              },
              { onSuccess: onRan, onError: () => toast.error(copy.ready.runFailed) },
            )
          }
        >
          {run.isPending ? copy.ready.running : label}
        </Button>
      </ActionBar>
    </>
  )
}

function ReadyTask({
  t,
  on,
  onChange,
}: {
  t: EvalTask
  on: boolean
  onChange: (on: boolean) => void
}) {
  const id = `task-${t.id}`
  return (
    <li className="flex items-start gap-2.5 border-b border-border px-4 pt-3 pb-3.5 last:border-b-0">
      <Checkbox id={id} checked={on} onCheckedChange={(v) => onChange(!!v)} className="mt-0.5" />
      <div className="min-w-0 flex-1">
        <Label htmlFor={id} className="text-sm font-medium">
          {t.title}
        </Label>
        <div className="mt-2 text-xs text-muted-foreground">{copy.ready.requestLabel}</div>
        <p className="mt-0.5 line-clamp-2 text-sm">{t.request}</p>
        <div className="mt-2 flex flex-wrap items-center gap-1.5">
          {t.difficulty ? <Chip>{copy.difficulty[t.difficulty]}</Chip> : null}
          <Chip>{copy.ready.tests(t.new_tests, t.keep_tests)}</Chip>
          <Link to="/sessions" className="text-xs font-medium underline underline-offset-2">
            {copy.ready.fromSession(t.session_title)}
          </Link>
        </div>
      </div>
    </li>
  )
}

function CantAction({
  kind,
  pending,
  onRetry,
}: {
  kind: 'retry' | 'buildSettings' | 'learnMore' | undefined
  pending: boolean
  onRetry: () => void
}) {
  if (!kind) return null
  if (kind === 'retry')
    return (
      <Button size="sm" variant="outline" disabled={pending} onClick={onRetry}>
        {copy.action.retry}
      </Button>
    )
  return (
    <Link to="/settings" {...asButton({ size: 'sm', variant: 'outline' })}>
      {kind === 'buildSettings' ? copy.action.buildSettings : copy.action.learnMore}
    </Link>
  )
}
