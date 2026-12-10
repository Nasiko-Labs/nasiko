/**
 * New eval for admins and team leads (PRD "Admins and team leads: screens"): Step 1 chooses a scope (teams, people,
 * repositories, dates, harness) with a live summary; Step 2 samples it, or picks sessions from a grouped list. A team
 * lead's scope is locked to their team, and a sample over their limit asks an admin first.
 */
import { useNavigate } from '@tanstack/react-router'
import {
  ChevronDown,
  ChevronLeft,
  ChevronRight,
  Clock,
  Lock,
  SlidersHorizontal,
} from 'lucide-react'
import { Fragment, useState } from 'react'
import { toast } from 'sonner'
import { SearchInput } from '@nasiko/ui/composites/search-input'
import { cn } from '@nasiko/ui/lib/utils'
import { asButton, Button } from '@nasiko/ui/primitives/button'
import { Checkbox } from '@nasiko/ui/primitives/checkbox'
import { Label } from '@nasiko/ui/primitives/label'
import { Slider } from '@nasiko/ui/primitives/slider'
import { Switch } from '@nasiko/ui/primitives/switch'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@nasiko/ui/primitives/table'
import { Segmented } from '@nasiko/features/tokenops/components/Segmented'
import { Link } from '@tanstack/react-router'
import { useCreateEval, useScope } from './api'
import { Choice } from './Choice'
import { copy } from './copy'
import { minutes, shortDate, usd, usdWhole } from './logic'
import { ActionBar, Callout, Chip, EvalSteps } from './parts'
import { Summary } from './PickSessions'
import {
  WORK_TYPES,
  type EvalSession,
  type EvalsContext,
  type SessionGroup,
  type WorkType,
} from './types'

const fmt = (n: number) => n.toLocaleString('en-US')

export function ScopeFlow({
  ctx,
  sessions,
  groups,
}: {
  ctx: EvalsContext
  sessions: EvalSession[]
  groups: SessionGroup[]
}) {
  const lead = ctx.role === 'team_lead'
  const [step, setStep] = useState<0 | 1>(0)
  const [mode, setMode] = useState<'sample' | 'pick'>('sample')
  const [teams, setTeams] = useState<string[]>(() =>
    lead ? [ctx.team ?? ''] : ctx.teams.slice(0, 4),
  )
  const [repos, setRepos] = useState<string[]>(ctx.repos)
  const [days, setDays] = useState<'7' | '30' | '90'>('30')
  const [size, setSize] = useState(50)
  const [picked, setPicked] = useState<ReadonlySet<string>>(new Set())
  const scope = useScope(teams, repos, days)
  const s = scope.data

  return (
    <>
      <h1 className="text-2xl font-semibold tracking-tight">{copy.newEval}</h1>
      <EvalSteps
        scoped
        active={step}
        details={[
          s ? copy.steps.sessionsCount(fmt(s.sessions)) : undefined,
          step === 1
            ? mode === 'sample'
              ? copy.steps.sampleOf(size)
              : copy.steps.selected(picked.size)
            : undefined,
        ]}
      />
      {step === 0 ? (
        <ScopeStep
          ctx={ctx}
          teams={teams}
          setTeams={setTeams}
          repos={repos}
          setRepos={setRepos}
          days={days}
          setDays={setDays}
          onNext={() => setStep(1)}
          scope={s}
        />
      ) : (
        <>
          <Segmented
            className="self-start"
            label={copy.admin.mode}
            value={mode}
            onChange={setMode}
            options={[
              { value: 'sample', label: copy.admin.sample },
              { value: 'pick', label: copy.admin.pickSessions },
            ]}
          />
          {mode === 'sample' ? (
            <SampleStep
              ctx={ctx}
              size={size}
              setSize={setSize}
              teams={teams}
              repos={repos}
              byRepo={s?.by_repo ?? []}
              onBack={() => setStep(0)}
            />
          ) : (
            <GroupedPick
              ctx={ctx}
              sessions={sessions.filter((x) => repos.includes(x.repo) && teams.includes(x.team))}
              groups={groups.filter((g) => repos.includes(g.repo))}
              picked={picked}
              setPicked={setPicked}
              onBack={() => setStep(0)}
            />
          )}
        </>
      )}
    </>
  )
}

function Pick({
  on,
  disabled,
  onClick,
  children,
}: {
  on: boolean
  disabled?: boolean
  onClick?: () => void
  children: React.ReactNode
}) {
  return (
    <Button
      size="sm"
      variant="outline"
      aria-pressed={on}
      disabled={disabled}
      onClick={onClick}
      className={cn(
        'rounded-full',
        on &&
          'border-foreground bg-foreground text-background hover:bg-foreground/90 hover:text-background',
      )}
    >
      {children}
    </Button>
  )
}

const flip = (xs: string[], x: string) => (xs.includes(x) ? xs.filter((y) => y !== x) : [...xs, x])

function ScopeStep({
  ctx,
  teams,
  setTeams,
  repos,
  setRepos,
  days,
  setDays,
  onNext,
  scope,
}: {
  ctx: EvalsContext
  teams: string[]
  setTeams: (t: string[]) => void
  repos: string[]
  setRepos: (r: string[]) => void
  days: '7' | '30' | '90'
  setDays: (d: '7' | '30' | '90') => void
  onNext: () => void
  scope: ReturnType<typeof useScope>['data']
}) {
  const lead = ctx.role === 'team_lead'
  const [people, setPeople] = useState('everyone')
  return (
    <>
      <div className="grid grid-cols-1 items-start gap-4 lg:grid-cols-[minmax(0,1.55fr)_minmax(0,1fr)]">
        <div className="flex flex-col gap-5 rounded-xl border border-border bg-card px-5 py-4">
          <div>
            <h2 className="text-base font-semibold">{copy.admin.scopeTitle}</h2>
            <p className="text-xs text-muted-foreground">{copy.admin.scopeHint}</p>
          </div>
          <Field label={copy.admin.teams}>
            {lead ? (
              <div className="flex flex-wrap items-center gap-2">
                <Pick on disabled>
                  <Lock aria-hidden />
                  {ctx.team}
                </Pick>
                <span className="text-xs text-muted-foreground">{copy.admin.leadLocked}</span>
              </div>
            ) : (
              <div className="flex flex-wrap gap-2">
                {ctx.teams.map((t) => (
                  <Pick key={t} on={teams.includes(t)} onClick={() => setTeams(flip(teams, t))}>
                    {t}
                  </Pick>
                ))}
              </div>
            )}
          </Field>
          <Field label={copy.admin.people}>
            <Choice
              label={copy.admin.people}
              value={people}
              onChange={setPeople}
              className="w-fit"
              options={[
                { value: 'everyone', label: copy.admin.everyone },
                { value: 'choose', label: copy.admin.choosePeople },
              ]}
            />
          </Field>
          <Field label={copy.admin.repos}>
            <div className="flex flex-wrap gap-2">
              {ctx.repos.map((r) => (
                <Pick key={r} on={repos.includes(r)} onClick={() => setRepos(flip(repos, r))}>
                  {r}
                </Pick>
              ))}
            </div>
          </Field>
          <Field label={copy.admin.dates}>
            <Choice
              label={copy.admin.dates}
              value={days}
              onChange={setDays}
              className="w-fit"
              options={[
                { value: '30', label: copy.admin.last30 },
                { value: '7', label: copy.admin.last7 },
                { value: '90', label: copy.admin.last90 },
              ]}
            />
          </Field>
          <Field label={copy.admin.harness}>
            <div className="flex flex-wrap gap-2">
              <Pick on>{copy.admin.claudeCode}</Pick>
              <Pick on={false} disabled>
                {copy.admin.codexSoon}
              </Pick>
            </div>
          </Field>
        </div>

        <div className="rounded-xl border border-border bg-card px-5 py-4">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <h3 className="text-sm font-semibold">{copy.admin.inScope}</h3>
            <span className="text-xs text-muted-foreground">{copy.admin.updates}</span>
          </div>
          <div aria-live="polite" className="mt-3.5 grid grid-cols-2 gap-3.5">
            <Stat label={copy.admin.sessions} value={scope ? fmt(scope.sessions) : '—'} />
            <Stat label={copy.admin.spend} value={scope ? usdWhole(scope.spend) : '—'} />
            <Stat
              label={copy.admin.changed}
              value={scope ? fmt(scope.changed_code) : '—'}
              note={copy.admin.changedNote}
            />
            <Stat
              label={copy.admin.alreadyBuilt}
              value={scope ? fmt(scope.built) : '—'}
              note={copy.admin.builtNote}
            />
          </div>
          {scope ? <WorkTypes pct={scope.work_types} /> : null}
        </div>
      </div>
      <ActionBar
        step={copy.steps.stepOf(1, 4)}
        summary={
          scope ? (
            <>
              <b className="font-semibold">
                {copy.admin.scopeBar(fmt(scope.sessions), fmt(scope.changed_code))[0]}
              </b>
              {copy.admin.scopeBar(fmt(scope.sessions), fmt(scope.changed_code))[1]}
            </>
          ) : null
        }
      >
        <Link to="/evals" {...asButton({ variant: 'outline' })}>
          {copy.admin.cancel}
        </Link>
        <Button disabled={!scope?.sessions} onClick={onNext}>
          {copy.admin.nextSample}
        </Button>
      </ActionBar>
    </>
  )
}

function Field({ label, children }: { label: string; children: React.ReactNode }) {
  return (
    <div className="flex flex-col gap-1.5">
      <span className="text-xs font-medium text-muted-foreground">{label}</span>
      {children}
    </div>
  )
}

function Stat({ label, value, note }: { label: string; value: string; note?: string }) {
  return (
    <div>
      <div className="text-xs text-muted-foreground">{label}</div>
      <div className="mt-1 text-2xl font-semibold tabular-nums">{value}</div>
      {note ? <div className="text-xs text-muted-foreground">{note}</div> : null}
    </div>
  )
}

const WORK_SHADE: Record<WorkType, string> = {
  bug_fix: 'bg-foreground',
  feature: 'bg-muted-foreground',
  review: 'bg-foreground/30',
  refactor: 'bg-foreground/20',
  tests: 'bg-foreground/15',
  unknown: 'bg-border',
}

function WorkTypes({ pct }: { pct: Partial<Record<WorkType, number>> }) {
  const shown = WORK_TYPES.filter((w) => (pct[w] ?? 0) > 0)
  return (
    <div className="mt-6">
      <div className="text-xs text-muted-foreground">{copy.admin.workType}</div>
      <div aria-hidden className="mt-2 flex h-2.5 overflow-hidden rounded-full">
        {shown.map((w) => (
          <span key={w} className={WORK_SHADE[w]} style={{ width: `${pct[w]}%` }} />
        ))}
      </div>
      <div className="mt-2 flex flex-wrap gap-3 text-xs">
        {shown.map((w) => (
          <span key={w} className={w === 'unknown' ? 'text-muted-foreground' : undefined}>
            {copy.work[w]} {pct[w]}%
          </span>
        ))}
      </div>
    </div>
  )
}

/** Allocate `size` over parts in proportion (largest remainder), so the preview adds up to the sample. */
function allocate(size: number, weights: number[]): number[] {
  const total = weights.reduce((a, w) => a + w, 0) || 1
  const raw = weights.map((w) => (w / total) * size)
  const out = raw.map(Math.floor)
  let left = size - out.reduce((a, n) => a + n, 0)
  const order = raw.map((r, i) => [r - Math.floor(r), i] as const).sort((a, b) => b[0] - a[0])
  for (const [, i] of order) {
    if (left-- <= 0) break
    out[i] = (out[i] ?? 0) + 1
  }
  return out
}

function SampleStep({
  ctx,
  size,
  setSize,
  teams,
  repos,
  byRepo,
  onBack,
}: {
  ctx: EvalsContext
  size: number
  setSize: (n: number) => void
  teams: string[]
  repos: string[]
  byRepo: { repo: string; sessions: number }[]
  onBack: () => void
}) {
  const navigate = useNavigate()
  const create = useCreateEval()
  const lead = ctx.role === 'team_lead'
  const [cap, setCap] = useState<'25' | '50'>('25')
  const [repeat, setRepeat] = useState(false)
  const alloc = allocate(
    size,
    byRepo.map((r) => r.sessions),
  )
  const [c1 = 0, c2 = 0, c3 = 0] = allocate(size, [15, 22, 13])
  const [w1 = 0, w2 = 0, w3 = 0, w4 = 0, w5 = 0] = allocate(size, [19, 14, 6, 5, 6])
  const time = minutes(Math.round((size * 10) / 4 / 5) * 5 + 5)
  const lo = Math.round(size * 0.36)
  const hi = Math.round(size * 0.6)
  const overLimit = lead && Number(cap) > 20
  const start = () =>
    create.mutate(
      { sample: { size, teams, repos }, email_me: true },
      { onSuccess: ({ id }) => void navigate({ to: '/evals/$evalId', params: { evalId: id } }) },
    )
  const [bold, rest] = copy.admin.sampleBar(size, time)
  return (
    <>
      <div className="grid grid-cols-1 items-start gap-4 lg:grid-cols-[minmax(0,1.55fr)_minmax(0,1fr)]">
        <div className="flex flex-col gap-5 rounded-xl border border-border bg-card px-5 py-4">
          <Field label={copy.admin.size}>
            <div className="flex items-center gap-4">
              <Slider
                className="w-72"
                min={10}
                max={200}
                step={10}
                value={[size]}
                onValueChange={(v) => setSize(Array.isArray(v) ? (v[0] ?? 50) : (v as number))}
                thumbLabel={copy.admin.size}
              />
              <b className="text-sm font-semibold">{copy.admin.sizeValue(size)}</b>
            </div>
          </Field>
          <Field label={copy.admin.spread}>
            <Check label={copy.admin.spreadRepos} />
            {lead ? null : <Check label={copy.admin.spreadTeams} />}
            <Check label={copy.admin.spreadCost} />
            <Check label={copy.admin.spreadWork} />
          </Field>
          <Field label={copy.admin.leaveOut}>
            <Check label={copy.admin.skipBuilt} />
            <Check label={copy.admin.skipNoCode} />
          </Field>
          <Field label={copy.admin.spending}>
            <div className="flex items-center gap-2 text-sm">
              {copy.admin.stopAt}
              <Choice
                label={copy.admin.stopAt}
                value={cap}
                onChange={setCap}
                options={[
                  { value: '25', label: '$25' },
                  { value: '50', label: '$50' },
                ]}
              />
            </div>
            {overLimit ? (
              <Callout icon={Lock} className="mt-1 text-xs">
                {copy.admin.overLimit('$20')}
              </Callout>
            ) : null}
          </Field>
          <Field label={copy.admin.repeat}>
            <label className="flex items-center gap-2.5 text-sm">
              <Switch checked={repeat} onCheckedChange={setRepeat} aria-label={copy.admin.weekly} />
              {copy.admin.weekly}
            </label>
            {repeat ? (
              <p className="ml-11 text-xs text-muted-foreground">{copy.admin.weeklyLine}</p>
            ) : null}
          </Field>
        </div>
        <div className="rounded-xl border border-border bg-card px-5 py-4">
          <h3 className="text-sm font-semibold">{copy.admin.preview}</h3>
          <div className="mt-3 overflow-hidden rounded-lg border border-border">
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>{copy.pick.repository}</TableHead>
                  <TableHead className="text-right">{copy.admin.inScopeCol}</TableHead>
                  <TableHead className="text-right">{copy.admin.inSample}</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {byRepo.map((r, i) => (
                  <TableRow key={r.repo}>
                    <TableCell>{r.repo}</TableCell>
                    <TableCell className="text-right tabular-nums">{fmt(r.sessions)}</TableCell>
                    <TableCell className="text-right tabular-nums">{alloc[i]}</TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </div>
          <p className="mt-3 text-xs text-muted-foreground">{copy.admin.costBands(c1, c2, c3)}</p>
          <p className="text-xs text-muted-foreground">
            {copy.admin.workBands(w1, w2, w3, w4, w5)}
          </p>
          <Callout icon={Clock} tone="info" className="mt-4 text-xs">
            <b className="font-semibold">
              {copy.admin.estimate(time, usd(size * 0.18), lo, hi)[0]}
            </b>
            {copy.admin.estimate(time, usdWhole(size * 0.18), lo, hi)[1]}
          </Callout>
        </div>
      </div>
      <ActionBar
        step={copy.steps.stepOf(2, 4)}
        summary={
          <>
            <b className="font-semibold">{bold}</b>
            {rest}
          </>
        }
      >
        <Button variant="outline" onClick={onBack}>
          <ChevronLeft aria-hidden />
          {copy.build.back}
        </Button>
        {overLimit ? (
          <Button onClick={() => toast.success(copy.admin.approvalSent)}>
            {copy.admin.requestApproval}
          </Button>
        ) : (
          <Button disabled={create.isPending} onClick={start}>
            {copy.admin.buildSample(size)}
          </Button>
        )}
      </ActionBar>
    </>
  )
}

function Check({ label }: { label: string }) {
  const [on, setOn] = useState(true)
  return (
    <Label className="flex items-center gap-2 text-sm font-normal">
      <Checkbox checked={on} onCheckedChange={(v) => setOn(!!v)} />
      {label}
    </Label>
  )
}

const ALL = '*'
type GroupBy = 'repo' | 'team' | 'person'

function GroupedPick({
  ctx,
  sessions,
  groups,
  picked,
  setPicked,
  onBack,
}: {
  ctx: EvalsContext
  sessions: EvalSession[]
  groups: SessionGroup[]
  picked: ReadonlySet<string>
  setPicked: (s: ReadonlySet<string>) => void
  onBack: () => void
}) {
  const navigate = useNavigate()
  const create = useCreateEval()
  const admin = ctx.role === 'admin'
  const [by, setBy] = useState<GroupBy>('repo')
  const [query, setQuery] = useState('')
  const [team, setTeam] = useState(ALL)
  const [person, setPerson] = useState(ALL)
  const [work, setWork] = useState(ALL)
  const [status, setStatus] = useState(ALL)
  const [open, setOpen] = useState<ReadonlySet<string>>(() => new Set([groups[0]?.repo ?? '']))
  const people = [...new Set(sessions.map((s) => s.person))].sort()
  const shown = sessions.filter(
    (s) =>
      (!query || s.title.toLowerCase().includes(query.toLowerCase())) &&
      (team === ALL || s.team === team) &&
      (person === ALL || s.person === person) &&
      (work === ALL || s.work_type === work) &&
      (status === ALL || s.status === status),
  )
  const keyOf = (s: EvalSession) => (by === 'repo' ? s.repo : by === 'team' ? s.team : s.person)
  const keys = [...new Set(shown.map(keyOf))]
  const totals = (k: string) => {
    const g = by === 'repo' ? groups.find((x) => x.repo === k) : null
    const rows = shown.filter((s) => keyOf(s) === k)
    return g
      ? copy.admin.groupLine(g.sessions, usdWhole(g.spend), g.built)
      : copy.admin.groupLine(
          rows.length,
          usdWhole(rows.reduce((a, s) => a + s.cost, 0)),
          rows.filter((s) => s.status === 'in_eval').length,
        )
  }
  const pickable = (s: EvalSession) => s.status !== 'building' && s.status !== 'cant_use'
  const set = (ids: string[], on: boolean) => {
    const next = new Set(picked)
    for (const id of ids) {
      if (on) next.add(id)
      else next.delete(id)
    }
    setPicked(next)
  }
  const time = minutes(picked.size * 10)
  const build = () =>
    create.mutate(
      { session_ids: [...picked], email_me: true },
      { onSuccess: ({ id }) => void navigate({ to: '/evals/$evalId', params: { evalId: id } }) },
    )
  const cols = admin ? 9 : 8
  return (
    <>
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex items-center gap-2">
          <span className="text-xs text-muted-foreground">{copy.admin.groupBy}</span>
          <Segmented
            label={copy.admin.groupBy}
            value={by}
            onChange={setBy}
            options={[
              { value: 'repo', label: copy.admin.byRepo },
              ...(admin ? [{ value: 'team' as const, label: copy.admin.byTeam }] : []),
              { value: 'person', label: copy.admin.byPerson },
            ]}
          />
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <SearchInput
            aria-label={copy.pick.search}
            placeholder={copy.pick.search}
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            className="h-8 w-52"
          />
          {admin ? (
            <Choice
              label={copy.admin.team}
              value={team}
              onChange={setTeam}
              options={[
                { value: ALL, label: copy.home.allTeams },
                ...ctx.teams.map((t) => ({ value: t, label: t })),
              ]}
            />
          ) : null}
          <Choice
            label={copy.admin.person}
            value={person}
            onChange={setPerson}
            options={[
              { value: ALL, label: copy.admin.allPeople },
              ...people.map((p) => ({ value: p, label: p })),
            ]}
          />
          <Choice
            label={copy.admin.workCol}
            value={work}
            onChange={setWork}
            options={[
              { value: ALL, label: copy.admin.anyWork },
              ...WORK_TYPES.filter((w) => w !== 'review').map((w) => ({
                value: w,
                label: copy.work[w],
              })),
            ]}
          />
          <Choice
            label={copy.admin.status}
            value={status}
            onChange={setStatus}
            options={[
              { value: ALL, label: copy.admin.anyStatus },
              { value: 'not_tried', label: copy.admin.statusFilter.not_tried },
              { value: 'in_eval', label: copy.admin.statusFilter.in_eval },
              { value: 'cant_use', label: copy.admin.statusFilter.cant_use },
            ]}
          />
          <Button size="sm" variant="outline">
            <SlidersHorizontal aria-hidden />
            {copy.admin.moreFilters}
          </Button>
        </div>
      </div>
      <p className="-mt-2 text-xs text-muted-foreground">{copy.admin.moreFiltersNote}</p>
      <div className="overflow-hidden rounded-xl border border-border bg-card">
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead className="w-11 pl-4" />
              <TableHead>{copy.pick.session}</TableHead>
              <TableHead>{copy.admin.person}</TableHead>
              {admin ? <TableHead>{copy.admin.team}</TableHead> : null}
              <TableHead>{copy.admin.workCol}</TableHead>
              <TableHead>{copy.pick.started}</TableHead>
              <TableHead className="text-right">{copy.pick.turns}</TableHead>
              <TableHead className="text-right">{copy.admin.cost}</TableHead>
              <TableHead className="pr-4">{copy.admin.status}</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {keys.map((k) => {
              const rows = shown.filter((s) => keyOf(s) === k)
              const ids = rows.filter(pickable).map((s) => s.id)
              const isOpen = open.has(k)
              return (
                <Fragment key={k}>
                  <TableRow className="bg-muted/60 hover:bg-muted/60">
                    <TableCell className="pl-4">
                      <Checkbox
                        checked={ids.length > 0 && ids.every((id) => picked.has(id))}
                        disabled={!ids.length}
                        onCheckedChange={(v) => set(ids, !!v)}
                        aria-label={copy.admin.selectGroup(k)}
                      />
                    </TableCell>
                    <TableCell colSpan={cols - 1}>
                      <Button
                        variant="ghost"
                        size="sm"
                        aria-expanded={isOpen}
                        className="-ml-2 h-7 px-2 font-medium"
                        onClick={() => {
                          const next = new Set(open)
                          if (isOpen) next.delete(k)
                          else next.add(k)
                          setOpen(next)
                        }}
                      >
                        {isOpen ? <ChevronDown aria-hidden /> : <ChevronRight aria-hidden />}
                        {k}
                      </Button>
                      <span className="text-muted-foreground">{totals(k)}</span>
                    </TableCell>
                  </TableRow>
                  {isOpen
                    ? rows.map((s) => (
                        <TableRow key={s.id} data-state={picked.has(s.id) ? 'selected' : undefined}>
                          <TableCell className="pl-4">
                            <Checkbox
                              checked={picked.has(s.id)}
                              disabled={!pickable(s)}
                              onCheckedChange={(v) => set([s.id], !!v)}
                              aria-label={copy.pick.select(s.title)}
                            />
                          </TableCell>
                          <TableCell className="max-w-0 min-w-56 truncate font-medium">
                            {s.title}
                          </TableCell>
                          <TableCell>{s.person}</TableCell>
                          {admin ? <TableCell>{s.team}</TableCell> : null}
                          <TableCell>
                            <Chip>{copy.work[s.work_type]}</Chip>
                            {s.work_type !== 'unknown' ? (
                              <span className="ml-1 text-[11px] text-muted-foreground">
                                {copy.est}
                              </span>
                            ) : null}
                          </TableCell>
                          <TableCell className="whitespace-nowrap text-muted-foreground">
                            {shortDate(s.started_at)}
                          </TableCell>
                          <TableCell className="text-right tabular-nums">{s.turns}</TableCell>
                          <TableCell className="text-right tabular-nums">{usd(s.cost)}</TableCell>
                          <TableCell className="pr-4">
                            <SessionStatus s={s} />
                          </TableCell>
                        </TableRow>
                      ))
                    : null}
                </Fragment>
              )
            })}
          </TableBody>
        </Table>
      </div>
      <ActionBar
        step={copy.steps.stepOf(2, 4)}
        summary={
          picked.size ? (
            <Summary
              text={copy.admin.pickBar(picked.size, time)}
              bold={copy.steps.selected(picked.size)}
            />
          ) : (
            <span className="text-muted-foreground">{copy.pick.noneSelected}</span>
          )
        }
      >
        <Button variant="outline" onClick={onBack}>
          <ChevronLeft aria-hidden />
          {copy.build.back}
        </Button>
        <Button disabled={!picked.size || create.isPending} onClick={build}>
          {copy.pick.build(picked.size)}
        </Button>
      </ActionBar>
    </>
  )
}

function SessionStatus({ s }: { s: EvalSession }) {
  if (s.status === 'in_eval')
    return <Chip tone="ok">{copy.admin.statusLabel.in_eval(s.eval_name ?? '')}</Chip>
  if (s.status === 'building') return <Chip tone="info">{copy.admin.statusLabel.building}</Chip>
  if (s.status === 'cant_use')
    return (
      <Chip tone="bad">
        {copy.admin.statusLabel.cant_use(s.reason ? copy.reasonShort[s.reason] : '')}
      </Chip>
    )
  return <Chip>{copy.admin.statusLabel.not_tried}</Chip>
}
