/**
 * The proposed `/api/evals/*` routes (docs/superpowers/specs/2026-11-27-evals-redesign.md), mocked under the `evals`
 * MOCKABLE group so the redesigned flow can be demoed end to end. No server has them: `?mock=evals-absent` answers the
 * bare 404 a server without them gives.
 *
 * A new eval builds on a compressed clock (one build minute is a fraction of a second, about 30 s in all), so the
 * demo shows the stages move and then the "Tasks ready" toast. Runs are worked out from the ids: the mockup's own
 * numbers where the task and model are the mockup's, a hash otherwise, so the same picks always give the same table.
 *
 * ponytail: state is per page load (module memory); a reload starts over, like the rest of the mock.
 */
import { delay, http, HttpResponse, type HttpHandler } from 'msw'
import type {
  Attempt,
  BuildRow,
  CantReason,
  Cell,
  DifficultyBand,
  Connections,
  EvalDetail,
  EvalSession,
  EvalSettings,
  EvalSummary,
  EvalTask,
  EvalsContext,
  ModelResult,
  Outcome,
  Role,
  RunRow,
  Schedule,
  Scope,
  TaskDetail,
  TeamRow,
  WorkType,
} from '@nasiko/features/evals/types'
import {
  BASELINE,
  BROKE_ROUTER,
  BUILDER,
  CONNECTION_TEAMS,
  DAY,
  GLM_FIX_ROUTER,
  GLM_STEPS,
  hash,
  MODELS,
  NEW_TESTS_ROUTER,
  ORG_TEAMS,
  personOf,
  planFor,
  providerOf,
  REAL_FIX_ROUTER,
  REPO_TEAM,
  REPOS,
  RUN_NOV25,
  RUN_NOV26,
  RUN_ORG,
  RUN_PAY,
  RUN_PLATFORM,
  RUNS_NOV24,
  SESSIONS,
  SETTINGS,
  seededTasks,
  type BuildPlan,
  type SeedSession,
} from './evals-data'

export interface EvalsCtx {
  loggedIn: () => boolean
  unauthorized: () => Response
  hasVariant: (v: string) => boolean
  /** The `?mock=` comma list as given. */
  entries: () => string[]
  now: () => number
}

const STICKY = 'nasiko.mock.evals'
/**
 * The `evals-*` variants in force: the URL's when it names any, remembered for the tab, else the remembered ones. Page
 * links drop `?mock=`, so without this a demo would lose its role on the first click (`evals-default` clears them).
 */
function evalsFlags(ctx: EvalsCtx): Set<string> {
  const fromUrl = ctx.entries().filter((e) => e.startsWith('evals-'))
  try {
    if (fromUrl.length) globalThis.sessionStorage?.setItem(STICKY, fromUrl.join(','))
    else return new Set((globalThis.sessionStorage?.getItem(STICKY) ?? '').split(','))
  } catch {
    // No storage (tests, private windows): the URL alone.
  }
  return new Set(fromUrl)
}
const has = (ctx: EvalsCtx, v: string) => ctx.hasVariant(v) || evalsFlags(ctx).has(v)

const notFound = (error: string, code: string) =>
  HttpResponse.json({ error, code }, { status: 404 })
const badRequest = (error: string, code: string) =>
  HttpResponse.json({ error, code }, { status: 400 })
const data = (d: unknown, status = 200) => HttpResponse.json({ data: d }, { status })

const STAGES = 5
const PARALLEL = 4
/** A whole new build takes about this long on the mock clock. */
const BUILD_MS = 30_000
const MINUTES_PER_SESSION = 10

interface MockRun {
  id: string
  at: number
  attempts: number
  models: ModelResult[]
  rows: RunRow[]
  original: number
  tasks: number
  byDifficulty: DifficultyBand[] | null
}

interface MockEval {
  id: string
  name: string
  was: string | null
  repo: string
  team: string | null
  created: number
  kind: 'sessions' | 'sample'
  roles: readonly Role[]
  sessions: SeedSession[]
  emailMe: boolean
  /** Building: when it started (on the mock clock) and how long a stage takes. */
  buildStart: number | null
  stageMs: number
  /** Seeded "Building now": its progress, frozen. */
  frozen: { at: number } | null
  /** Seeded evals' task count and tasks (a real build derives them from its sessions). */
  taskCount: number | null
  tasks: EvalTask[] | null
  runs: MockRun[]
  teams: string[]
  repos: number
  projection: number | null
  byTeam: TeamRow[] | null
  connections: Connections | null
  retries: Map<string, number>
}

let evals: MockEval[] | null = null
let schedules: Schedule[] | null = null
let settings: EvalSettings | null = null
let seq = 0

/** Drop the mock's state (tests call this between cases). */
export function resetEvalsMock() {
  evals = null
  schedules = null
  settings = null
  seq = 0
}

const shortDate = (ms: number) =>
  new Date(ms).toLocaleDateString('en-US', { month: 'short', day: 'numeric' })

const bySession = new Map(SESSIONS.map((s) => [s.id, s]))
const sessionsByIds = (ids: string[]) =>
  ids.map((id) => bySession.get(id)).filter((s): s is SeedSession => !!s)

function seedRun(
  id: string,
  at: number,
  r: { models: ModelResult[]; rows: RunRow[]; original: number; byDifficulty?: DifficultyBand[] },
  tasks: number,
): MockRun {
  return {
    id,
    at,
    attempts: 1,
    models: r.models,
    rows: r.rows,
    original: r.original,
    tasks,
    byDifficulty: r.byDifficulty ?? null,
  }
}

function seed(now: number): MockEval[] {
  const base = {
    was: null,
    team: null,
    kind: 'sessions' as const,
    emailMe: true,
    buildStart: null,
    stageMs: 0,
    frozen: null,
    teams: [] as string[],
    repos: 1,
    projection: null,
    byTeam: null,
    connections: null,
    retries: new Map<string, number>(),
  }
  const at = (days: number) => now - days * DAY
  const nov26 = at(0.05)
  const nov24 = at(2)
  const orgConnections: Connections = {
    connected: 12,
    engineers: 48,
    teams: CONNECTION_TEAMS,
    default_router: 'coding-default',
    routers: ['coding-default', 'easy-fixes'],
  }
  return [
    {
      ...base,
      id: 'ev-desktop',
      name: `nasiko-desktop · ${shortDate(at(0.01))}`,
      repo: 'Nasiko-Labs/nasiko-desktop',
      created: at(0.01),
      roles: ['engineer'],
      sessions: sessionsByIds([
        's1',
        's2',
        's4',
        's3',
        's6',
        's10',
        's7',
        's9',
        's5',
        's8',
        's11',
        's12',
      ]),
      buildStart: 0,
      stageMs: 2_000,
      // 5 done (one of them failed fast), 7 to go: frozen there, the mockup's card.
      frozen: { at: 13_000 },
      taskCount: null,
      tasks: null,
      runs: [],
    },
    {
      ...base,
      id: 'ev-nov26',
      name: `nasiko-cloud-rs · ${shortDate(nov26)}`,
      repo: 'Nasiko-Labs/nasiko-cloud-rs',
      created: nov26,
      roles: ['engineer', 'team_lead'],
      sessions: sessionsByIds(['s1', 's2', 's4', 's3', 's10', 's6', 's7', 's9']),
      // Built long ago on the mock clock: its rows are the mockup's ready and can't-use tasks.
      buildStart: nov26 - 60_000,
      stageMs: 1_000,
      taskCount: 3,
      tasks: null,
      runs: [seedRun('run-nov26', nov26, RUN_NOV26, 3)],
    },
    {
      ...base,
      id: 'ev-nov25',
      name: `nasiko-cloud-rs · ${shortDate(at(1))}`,
      was: 'openai-setup',
      repo: 'Nasiko-Labs/nasiko-cloud-rs',
      created: at(1),
      roles: ['engineer'],
      sessions: sessionsByIds(['s2']),
      taskCount: 1,
      tasks: seededTasks(RUN_NOV25.rows, sessionsByIds(['s2'])),
      runs: [seedRun('run-nov25', at(1), RUN_NOV25, 1)],
    },
    {
      ...base,
      id: 'ev-nov24',
      name: `nasiko-cloud-rs · ${shortDate(nov24)}`,
      repo: 'Nasiko-Labs/nasiko-cloud-rs',
      created: nov24,
      roles: ['engineer'],
      sessions: SESSIONS.filter((s) => s.label === 'ready'),
      taskCount: 182,
      tasks: seededTasks(RUNS_NOV24[0]!.rows, SESSIONS),
      runs: RUNS_NOV24.map((r, i) => seedRun(`run-nov24-${i}`, at(r.ago), r, 182)),
    },
    {
      ...base,
      id: 'ev-org',
      name: `Organisation sample · ${shortDate(nov24)}`,
      repo: 'Nasiko-Labs/nasiko-cloud-rs',
      created: nov24,
      kind: 'sample',
      roles: ['admin'],
      sessions: SESSIONS.slice(0, 50),
      taskCount: 26,
      tasks: seededTasks(RUN_ORG.rows, SESSIONS),
      runs: [seedRun('run-org', nov24, RUN_ORG, 26)],
      teams: ['Platform', 'Payments', 'Desktop', 'Infra'],
      repos: 4,
      projection: 4530,
      byTeam: ORG_TEAMS,
      connections: orgConnections,
    },
    {
      ...base,
      id: 'ev-platform',
      name: `Platform sample · ${shortDate(nov24)}`,
      repo: 'Nasiko-Labs/nasiko-cloud-rs',
      team: 'Platform',
      created: nov24,
      kind: 'sample',
      roles: ['team_lead'],
      sessions: SESSIONS.filter((s) => s.repo === 'Nasiko-Labs/nasiko-cloud-rs').slice(0, 20),
      taskCount: 10,
      tasks: seededTasks(RUN_PLATFORM.rows, SESSIONS),
      runs: [seedRun('run-platform', nov24, RUN_PLATFORM, 10)],
      teams: ['Platform'],
      projection: 2260,
      byTeam: ORG_TEAMS.slice(0, 1),
      connections: {
        ...orgConnections,
        connected: 7,
        engineers: 14,
        teams: CONNECTION_TEAMS.slice(0, 1),
      },
    },
    {
      ...base,
      id: 'ev-weekly',
      name: `nasiko-cloud-rs weekly · ${shortDate(nov24)}`,
      repo: 'Nasiko-Labs/nasiko-cloud-rs',
      team: 'Platform',
      created: nov24,
      roles: ['admin', 'team_lead'],
      sessions: SESSIONS.filter((s) => s.label === 'ready'),
      taskCount: 182,
      tasks: seededTasks(RUNS_NOV24[0]!.rows, SESSIONS),
      runs: [seedRun('run-weekly', nov24, RUNS_NOV24[0]!, 182)],
    },
    {
      ...base,
      id: 'ev-pay',
      name: `payments-api · ${shortDate(at(23))}`,
      repo: 'Nasiko-Labs/payments-api',
      team: 'Payments',
      created: at(23),
      roles: ['engineer', 'admin'],
      sessions: SESSIONS.filter((s) => s.repo === 'Nasiko-Labs/payments-api'),
      taskCount: 23,
      tasks: seededTasks(RUN_PAY.rows, SESSIONS),
      runs: [seedRun('run-pay', at(23), RUN_PAY, 23)],
    },
  ]
}

// --- Building -----------------------------------------------------------------------------------------------------

/** When a reason shows up while building: at the stage that finds it. */
const FAILS_AT: Record<CantReason, number> = {
  fetch_failed: 0,
  no_code: 0,
  no_tests: 0,
  no_commit: 0,
  unsupported: 0,
  unclear_request: 1,
  gold_does_not_build: 2,
  needs_services: 3,
  tests_already_pass: 3,
  flaky_tests: 3,
  unfair_tests: 4,
  needs_review: 4,
}

function plan(ev: MockEval, s: SeedSession): BuildPlan {
  // A retried session that failed for a temporary reason comes back as a task.
  if (ev.retries.has(s.id)) {
    const p = planFor(s)
    return {
      ...p,
      task: p.task ?? s.title,
      reason: null,
      failsAt: null,
      request: p.request || `${s.title}.`,
    }
  }
  return planFor(s)
}

/** One session's row on the build clock. */
function buildRow(ev: MockEval, s: SeedSession, i: number, elapsed: number): BuildRow {
  const p = plan(ev, s)
  const retry = ev.retries.get(s.id)
  const start = retry ?? Math.floor(i / PARALLEL) * STAGES * ev.stageMs
  const at = elapsed - start
  const failsAt = p.reason ? FAILS_AT[p.reason] : null
  const stage = Math.max(0, Math.min(STAGES, Math.floor(at / ev.stageMs)))
  const base = { session_id: s.id, session_title: s.title, task_title: null, reason: null }
  if (at < 0) return { ...base, stage: 0, state: 'queued', minutes_left: null }
  if (failsAt !== null && stage > failsAt)
    return {
      ...base,
      stage: failsAt,
      state: 'cant_use',
      reason: p.reason,
      task_title: p.task,
      minutes_left: null,
    }
  if (stage >= STAGES)
    return { ...base, stage, state: 'ready', task_title: p.task, minutes_left: null }
  const leftMs = (STAGES - stage) * ev.stageMs - (at % ev.stageMs)
  return {
    ...base,
    stage,
    state: 'building',
    minutes_left: Math.max(1, Math.ceil(minutesOf(ev, leftMs))),
  }
}

/** Mock milliseconds to build minutes: a session's five stages are its ten minutes. */
const minutesOf = (ev: MockEval, ms: number) => (ms / (STAGES * ev.stageMs)) * MINUTES_PER_SESSION

function elapsedOf(ev: MockEval, now: number) {
  if (ev.frozen) return ev.frozen.at
  return ev.buildStart === null ? Infinity : now - ev.buildStart
}

function buildRows(ev: MockEval, now: number): BuildRow[] {
  if (ev.buildStart === null && !ev.frozen) return []
  const elapsed = elapsedOf(ev, now)
  return ev.sessions.map((s, i) => buildRow(ev, s, i, elapsed))
}

function tasksOf(ev: MockEval, now: number): EvalTask[] {
  if (ev.tasks) return ev.tasks
  return buildRows(ev, now).flatMap((r) => {
    const s = bySession.get(r.session_id) ?? ev.sessions.find((x) => x.id === r.session_id)
    if (!s || !r.task_title || (r.state !== 'ready' && r.state !== 'cant_use')) return []
    const p = plan(ev, s)
    return [
      {
        id: `${ev.id}:${s.id}`,
        title: r.task_title,
        title_from_session: r.task_title === s.title,
        session_id: s.id,
        session_title: s.title,
        difficulty: p.difficulty,
        request: p.request,
        new_tests: p.newTests,
        keep_tests: p.keepTests,
        usable: r.state === 'ready',
        reason: r.reason,
        original_cost: s.cost,
      },
    ]
  })
}

function statusOf(ev: MockEval, now: number): EvalSummary['status'] {
  const rows = buildRows(ev, now)
  if (rows.some((r) => r.state === 'queued' || r.state === 'building')) return 'building'
  return ev.runs.length ? 'done' : 'ready'
}

function summary(ev: MockEval, now: number): EvalSummary {
  const rows = buildRows(ev, now)
  const status = statusOf(ev, now)
  const last = ev.runs[0]
  const done = rows.filter((r) => r.state === 'ready' || r.state === 'cant_use').length
  const elapsed = elapsedOf(ev, now)
  const totalMs = Math.ceil(ev.sessions.length / PARALLEL) * STAGES * ev.stageMs
  return {
    id: ev.id,
    name: ev.name,
    was: ev.was,
    repo: ev.repo,
    team: ev.team,
    created_at: new Date(ev.created).toISOString(),
    status,
    kind: ev.kind,
    tasks: last?.tasks ?? ev.taskCount ?? tasksOf(ev, now).filter((t) => t.usable).length,
    sessions: ev.sessions.length,
    build:
      status === 'building'
        ? {
            done,
            total: rows.length,
            minutes_left: Math.max(1, Math.ceil(minutesOf(ev, Math.max(0, totalMs - elapsed)))),
          }
        : null,
    models: last?.models ?? [],
    original_cost: last?.original ?? null,
    teams: ev.teams,
    repos: ev.repos,
    projection: ev.projection,
  }
}

function detail(ev: MockEval, now: number): EvalDetail {
  const rows = buildRows(ev, now)
  const tasks = tasksOf(ev, now)
  const seeded = !rows.length
  return {
    ...summary(ev, now),
    email_me: ev.emailMe,
    funnel: {
      sessions: seeded ? ev.sessions.length : rows.length,
      became: seeded ? tasks.length : rows.filter((r) => r.task_title).length,
      ready: tasks.filter((t) => t.usable).length,
    },
    build_rows: rows,
    tasks_list: tasks,
    runs: ev.runs.map((r) => ({
      id: r.id,
      at: new Date(r.at).toISOString(),
      tasks: r.tasks,
      attempts: r.attempts,
      models: r.models,
      original_cost: r.original,
      rows: r.rows,
      by_difficulty: r.byDifficulty,
    })),
    builders: [BUILDER],
    by_team: ev.byTeam,
    connections: ev.connections,
  }
}

// --- Runs ---------------------------------------------------------------------------------------------------------

/** How often a model solves a task in the generated runs. */
const STRENGTH: Record<string, number> = {
  [BASELINE]: 0.93,
  'GLM-5.3': 0.82,
  'GLM-5.3-Flash': 0.48,
  'Kimi-K3': 0.9,
  'GPT-5.6-sol': 0.7,
}
const FAILURES: Outcome[] = [
  'no_patch',
  'regression',
  'tests_failed',
  'build_failed',
  'budget',
  'patch_failed',
]

/** The mockup's own cells, by task title and model, so the flow the mockup shows gives the mockup's table. */
const KNOWN = new Map<string, Cell>()
for (const r of [...RUN_NOV26.rows, ...RUNS_NOV24[0]!.rows])
  for (const c of r.cells) KNOWN.set(`${r.title}|${c.model}`, c)

function cell(task: EvalTask, model: string, attempts: number): Cell {
  const known = KNOWN.get(`${task.title}|${model}`)
  if (known) return { ...known, cost: Math.round(known.cost * attempts * 100) / 100 }
  const h = hash(`${task.id}|${model}`)
  const m = MODELS.find((x) => x.name === model)
  const solved = (h % 1000) / 1000 < (STRENGTH[model] ?? 0.6)
  const outcome = solved ? null : FAILURES[(h >>> 10) % FAILURES.length]!
  return {
    model,
    solved,
    cost: Math.round((m?.per_task ?? 0.2) * (0.5 + ((h >>> 4) % 100) / 100) * attempts * 100) / 100,
    minutes: 1 + ((h >>> 12) % 9),
    outcome,
    broke: outcome === 'regression' ? 1 + ((h >>> 16) % 4) : null,
  }
}

function makeRun(
  ev: MockEval,
  taskIds: string[],
  models: string[],
  attempts: number,
  now: number,
): MockRun {
  const tasks = tasksOf(ev, now).filter((t) => taskIds.includes(t.id))
  const rows: RunRow[] = tasks.map((t) => {
    const s = bySession.get(t.session_id)
    return {
      task_id: t.id,
      title: t.title,
      difficulty: t.difficulty ?? '15_60',
      original: { cost: s?.cost ?? 1, minutes: Math.max(5, (s?.turns ?? 4) * 3) },
      cells: models.map((m) => cell(t, m, attempts)),
    }
  })
  const base = models.includes(BASELINE)
  const totals: ModelResult[] = models.map((m, i) => {
    const cells = rows.map((r) => r.cells[i]!)
    return {
      name: m,
      provider: providerOf(m),
      baseline: m === BASELINE,
      solved: cells.filter((c) => c.solved).length,
      matched:
        m === BASELINE
          ? null
          : base
            ? rows.filter((r) => r.cells[0]!.solved && r.cells[i]!.solved).length
            : cells.filter((c) => c.solved).length,
      cost: Math.round(cells.reduce((a, c) => a + c.cost, 0) * 100) / 100,
      builder: m === BUILDER,
    }
  })
  return {
    id: `run-${ev.id}-${++seq}`,
    at: now,
    attempts,
    models: totals,
    rows,
    original: Math.round(rows.reduce((a, r) => a + r.original.cost, 0) * 100) / 100,
    tasks: rows.length,
    byDifficulty: null,
  }
}

/** A sample's results by team: spend this month × share matched × the cost difference. */
function teamRows(run: MockRun): TeamRow[] | null {
  const bi = run.models.findIndex((m) => m.baseline)
  const ci = run.models.findIndex((m) => !m.baseline)
  if (bi < 0 || ci < 0) return null
  const spend: Record<string, number> = { Platform: 3180, Payments: 2240, Desktop: 960, Infra: 640 }
  const groups = new Map<string, RunRow[]>()
  for (const r of run.rows) {
    const team = REPO_TEAM[repoOfTask(r.task_id)] ?? 'Platform'
    groups.set(team, [...(groups.get(team) ?? []), r])
  }
  return [...groups].map(([team, rs]) => {
    const baseSolved = rs.filter((r) => r.cells[bi]!.solved).length
    const matched = rs.filter((r) => r.cells[bi]!.solved && r.cells[ci]!.solved).length
    const cb = rs.reduce((a, r) => a + r.cells[bi]!.cost, 0)
    const cc = rs.reduce((a, r) => a + r.cells[ci]!.cost, 0)
    const ratio = cb ? cc / cb : 1
    const s = spend[team] ?? 500
    return {
      team,
      repo:
        Object.keys(REPO_TEAM).find((k) => REPO_TEAM[k] === team) ?? 'Nasiko-Labs/nasiko-cloud-rs',
      tasks: rs.length,
      base_solved: baseSolved,
      matched,
      delta_pct: Math.round((ratio - 1) * 100),
      spend: s,
      saving: Math.round((s * (baseSolved ? matched / baseSolved : 0) * (1 - ratio)) / 10) * 10,
    }
  })
}
function repoOfTask(taskId: string) {
  const sid = taskId.split(':')[1]?.split('~')[0] ?? ''
  return bySession.get(sid)?.repo ?? 'Nasiko-Labs/nasiko-cloud-rs'
}

// --- Task detail --------------------------------------------------------------------------------------------------

function attemptOf(row: RunRow, c: Cell, newTotal: number, keep: number): Attempt {
  const isRouter = row.title.startsWith('Router and harness token counts')
  if (isRouter && c.model === 'GLM-5.3')
    return {
      model: c.model,
      solved: false,
      outcome: 'regression',
      broke: 3,
      new_tests: { passed: 3, total: 3, names: NEW_TESTS_ROUTER },
      existing: { passed: 409, total: 412, broke: BROKE_ROUTER },
      diff: GLM_FIX_ROUTER,
      steps: GLM_STEPS.map((s) => ({ ...s })),
      input_tokens: 182_400,
      output_tokens: 9_350,
      cost: 0.31,
      time: '4 min 10 s',
    }
  const h = hash(`${row.task_id}|${c.model}|detail`)
  const passedNew = c.solved
    ? newTotal
    : c.outcome === 'tests_failed'
      ? h % newTotal
      : c.outcome === 'regression'
        ? newTotal
        : 0
  const broke = c.outcome === 'regression' ? (c.broke ?? 1) : 0
  const file = `src/${row.title.split(' ')[0]!.toLowerCase()}.rs`
  const edited = c.outcome !== 'no_patch'
  return {
    model: c.model,
    solved: c.solved,
    outcome: c.outcome,
    broke: c.broke,
    new_tests: {
      passed: passedNew,
      total: newTotal,
      names: Array.from({ length: newTotal }, (_, i) => `tests::case_${i + 1}`),
    },
    existing: {
      passed: keep - broke,
      total: keep,
      broke: Array.from({ length: broke }, (_, i) => `tests::existing_${i + 1}`),
    },
    diff: edited
      ? [
          {
            file,
            lines: [
              { op: ' ', text: '  // ' + row.title },
              { op: '-', text: '  let value = read(input);' },
              { op: '+', text: '  let value = read(input).context("reading input")?;' },
              ...(c.solved ? [] : [{ op: '+' as const, text: '  value.normalize();' }]),
            ],
          },
        ]
      : [],
    steps: [
      {
        depth: 0,
        text: `Agent run · ${c.model}`,
        time: `${c.minutes} min`,
        tokens: `${40 + (h % 160)}k`,
        tone: null,
      },
      { depth: 1, text: `Read ${file}`, time: '3 s', tokens: '12.0k', tone: null },
      ...(edited
        ? [{ depth: 1, text: `Edit ${file}`, time: '6 s', tokens: '18.4k', tone: null }]
        : []),
      { depth: 1, text: 'Run the tests', time: '1 min 12 s', tokens: '30.2k', tone: null },
      {
        depth: 2,
        text: c.solved
          ? 'New tests pass'
          : edited
            ? 'New tests still fail'
            : 'Gave up without editing code',
        time: null,
        tokens: null,
        tone: c.solved ? ('ok' as const) : ('warn' as const),
      },
    ],
    input_tokens: 60_000 + (h % 140_000),
    output_tokens: 2_000 + (h % 9_000),
    cost: c.cost,
    time: `${c.minutes} min`,
  }
}

function taskDetail(ev: MockEval, run: MockRun, taskId: string, now: number): TaskDetail | null {
  const row = run.rows.find((r) => r.task_id === taskId)
  if (!row) return null
  const task = tasksOf(ev, now).find((t) => t.id === taskId)
  const newTotal = task?.new_tests ?? 3
  const keep = task?.keep_tests ?? 412
  const router = row.title.startsWith('Router and harness token counts')
  return {
    id: row.task_id,
    title: row.title,
    difficulty: row.difficulty,
    session_title:
      task?.session_title ??
      (router ? 'Token and cost discrepancy between Codex, Claude Code and router' : row.title),
    request:
      task?.request && task.request !== `${row.title}.`
        ? task.request
        : router
          ? planFor(bySession.get('s1')!).request
          : `${row.title}.`,
    real_fix: router
      ? REAL_FIX_ROUTER
      : [
          {
            file: `src/${row.title.split(' ')[0]!.toLowerCase()}.rs`,
            lines: [
              { op: '-', text: '  let value = read(input);' },
              { op: '+', text: '  let value = read(input).context("reading input")?;' },
            ],
          },
        ],
    attempts: row.cells.map((c) => attemptOf(row, c, newTotal, keep)),
  }
}

// --- Sessions, scope, context -------------------------------------------------------------------------------------

/** A session's build status for admins: what earlier evals did with it. */
function statusOfSession(s: SeedSession): Pick<EvalSession, 'status' | 'eval_name' | 'reason'> {
  if (s.id === 's1' || s.id === 's2')
    return { status: 'in_eval', eval_name: 'Nov 24', reason: null }
  if (s.id === 's7') return { status: 'building', eval_name: null, reason: null }
  if (s.label === 'no_tests') return { status: 'cant_use', eval_name: null, reason: 'no_tests' }
  if (s.label === 'no_code') return { status: 'cant_use', eval_name: null, reason: 'no_code' }
  return { status: 'not_tried', eval_name: null, reason: null }
}

function session(s: SeedSession, now: number): EvalSession {
  return {
    id: s.id,
    title: s.title,
    repo: s.repo,
    started_at: new Date(now - s.ago * DAY).toISOString(),
    turns: s.turns,
    cost: s.cost,
    label: s.label,
    ...statusOfSession(s),
    person: personOf(s.id),
    team: REPO_TEAM[s.repo] ?? 'Platform',
    work_type: s.work,
  }
}

/** An id from Observe › Sessions the list doesn't have: a Claude Code session of its own, labelled from its hash. */
const LABEL_BY_HASH = ['ready', 'ready', 'no_tests', 'ready', 'no_code', 'no_commit'] as const
const labelOf = (id: string) => LABEL_BY_HASH[hash(`label-${id}`) % LABEL_BY_HASH.length]!
function included(id: string): SeedSession {
  const h = hash(id)
  const s: SeedSession = {
    id,
    title: `Claude Code session ${id.slice(0, 8)}`,
    repo: 'Nasiko-Labs/nasiko-cloud-rs',
    ago: 1 + (h % 20),
    turns: 3 + (h % 30),
    cost: Math.round((0.5 + (h % 3000) / 100) * 100) / 100,
    label: labelOf(id),
    work: 'unknown',
  }
  bySession.set(id, s)
  return s
}

/** The scope's numbers by repository (the mockup's: 1,284 sessions, $7,020 over the four). */
const REPO_SCOPE: Record<
  string,
  { sessions: number; spend: number; changed: number; built: number }
> = {
  'Nasiko-Labs/nasiko-cloud-rs': { sessions: 486, spend: 3180, changed: 318, built: 132 },
  'Nasiko-Labs/payments-api': { sessions: 312, spend: 2240, changed: 210, built: 64 },
  'Nasiko-Labs/nasiko-desktop': { sessions: 198, spend: 960, changed: 124, built: 31 },
  'Nasiko-Labs/nasiko-infra': { sessions: 288, spend: 640, changed: 160, built: 0 },
}
const DAYS_FACTOR: Record<string, number> = { '7': 0.25, '30': 1, '90': 2.8 }

function scope(teams: string[], repos: string[], days: string): Scope {
  const picked = REPOS.filter((r) => repos.includes(r) && teams.includes(REPO_TEAM[r]!))
  const f = DAYS_FACTOR[days] ?? 1
  const sum = (k: 'sessions' | 'spend' | 'changed' | 'built') =>
    Math.round(picked.reduce((a, r) => a + REPO_SCOPE[r]![k], 0) * f)
  const work: Record<WorkType, number> = {
    bug_fix: 36,
    feature: 26,
    review: 21,
    refactor: 9,
    tests: 0,
    unknown: 8,
  }
  return {
    sessions: sum('sessions'),
    spend: sum('spend'),
    changed_code: sum('changed'),
    built: Math.min(sum('built'), Math.round(picked.reduce((a, r) => a + REPO_SCOPE[r]!.built, 0))),
    work_types: work,
    by_repo: picked.map((r) => ({ repo: r, sessions: Math.round(REPO_SCOPE[r]!.sessions * f) })),
  }
}

function roleOf(ctx: EvalsCtx): Role {
  if (has(ctx, 'evals-admin')) return 'admin'
  if (has(ctx, 'evals-lead')) return 'team_lead'
  return 'engineer'
}

function context(ctx: EvalsCtx, now: number): EvalsContext {
  const role = roleOf(ctx)
  const lead = role === 'team_lead'
  return {
    role,
    team: lead ? 'Platform' : null,
    email:
      role === 'admin'
        ? 'admin@nasiko.com'
        : lead
          ? 'lead.platform@nasiko.com'
          : 'neeraj@nasiko.com',
    teams: lead ? ['Platform'] : [...Object.values(REPO_TEAM), 'Data', 'Growth'],
    repos: lead ? ['Nasiko-Labs/nasiko-cloud-rs'] : REPOS,
    coverage:
      role === 'engineer'
        ? null
        : lead
          ? {
              sessions: 486,
              teams: 1,
              built: 132,
              evals: 5,
              scheduled: 1,
              connected: 7,
              engineers: 14,
            }
          : {
              sessions: 3214,
              teams: 6,
              built: 640,
              evals: 14,
              scheduled: 1,
              connected: 12,
              engineers: 48,
            },
    schedules: role === 'engineer' ? [] : (schedules ??= [weekly(now)]),
    github_connected: true,
    runner_available: true,
    can_view_team: role === 'admin',
  }
}

function weekly(now: number): Schedule {
  const next = new Date(now)
  next.setDate(next.getDate() + ((8 - next.getDay()) % 7 || 7))
  return {
    id: 'sch-weekly',
    name: 'nasiko-cloud-rs weekly',
    active: true,
    every: 'Monday',
    max_sessions: 30,
    cap_usd: 40,
    models: ['GLM-5.3', 'GLM-5.3-Flash'],
    baseline: BASELINE,
    last_added: 24,
    last_became: 11,
    next_run: next.toISOString(),
  }
}

// --- Handlers -----------------------------------------------------------------------------------------------------

export function evalsHandlers(ctx: EvalsCtx): HttpHandler[] {
  const gate = () =>
    !ctx.loggedIn()
      ? ctx.unauthorized()
      : has(ctx, 'evals-absent')
        ? new HttpResponse(null, { status: 404 })
        : null
  const all = () => (evals ??= has(ctx, 'evals-empty') ? [] : seed(ctx.now()))
  const visible = () => {
    const role = roleOf(ctx)
    return all().filter((e) => e.roles.includes(role))
  }
  const find = (id: string) => visible().find((e) => e.id === id)
  // The team's evals for an admin: two seed evals under other people's names and ids of their own, opened read-only.
  // The seed, not `all()`: an admin with no evals of their own (`evals-empty`) still sees the team's.
  const team = (now: number) =>
    seed(now)
      .slice(0, 2)
      .map((e, i) => ({
        ev: { ...e, id: `team-${e.id}` },
        owner: ['Priya Shah', 'Arjun Mehta'][i],
      }))
  const teamEval = (id: string) =>
    roleOf(ctx) === 'admin' ? team(ctx.now()).find((t) => t.ev.id === id) : undefined

  return [
    http.get('/api/evals/context', () => gate() ?? data(context(ctx, ctx.now()))),

    http.get('/api/evals', () => {
      const stop = gate()
      if (stop) return stop
      const now = ctx.now()
      return data({ evals: visible().map((e) => summary(e, now)) })
    }),

    // Everyone else's evals, for admins.
    http.get('/api/evals/team', () => {
      const stop = gate()
      if (stop) return stop
      if (roleOf(ctx) !== 'admin')
        return HttpResponse.json(
          { error: "the team's eval results are for admins", code: 'forbidden' },
          { status: 403 },
        )
      const now = ctx.now()
      return data({ evals: team(now).map((t) => ({ ...summary(t.ev, now), owner: t.owner })) })
    }),

    http.get('/api/evals/sessions', ({ request }) => {
      const stop = gate()
      if (stop) return stop
      const now = ctx.now()
      const url = new URL(request.url)
      const include = (url.searchParams.get('include') ?? '').split(',').filter(Boolean)
      const extra = include
        .filter((id) => !SESSIONS.some((s) => s.id === id))
        .map((id) => bySession.get(id) ?? included(id))
      const role = roleOf(ctx)
      const pool =
        role === 'team_lead'
          ? SESSIONS.filter((s) => s.repo === 'Nasiko-Labs/nasiko-cloud-rs')
          : SESSIONS
      const sessions = [...extra.filter((s) => !pool.includes(s)), ...pool].map((s) =>
        session(s, now),
      )
      const groups = REPOS.filter(
        (r) => role !== 'team_lead' || r === 'Nasiko-Labs/nasiko-cloud-rs',
      ).map((r) => ({
        repo: r,
        team: REPO_TEAM[r]!,
        sessions: REPO_SCOPE[r]!.sessions,
        spend: REPO_SCOPE[r]!.spend,
        built: REPO_SCOPE[r]!.built,
      }))
      return data({ sessions, groups })
    }),

    http.get('/api/evals/eligibility', ({ request }) => {
      const stop = gate()
      if (stop) return stop
      const ids = (new URL(request.url).searchParams.get('ids') ?? '').split(',').filter(Boolean)
      return data({ labels: Object.fromEntries(ids.map((id) => [id, labelOf(id)])) })
    }),

    http.get('/api/evals/scope', ({ request }) => {
      const stop = gate()
      if (stop) return stop
      const p = new URL(request.url).searchParams
      const list = (k: string) => (p.get(k) ?? '').split(',').filter(Boolean)
      return data(scope(list('teams'), list('repos'), p.get('days') ?? '30'))
    }),

    http.get(
      '/api/evals/models',
      () =>
        gate() ??
        data({
          baseline: MODELS[0],
          baseline_connected: !has(ctx, 'evals-no-baseline'),
          models: MODELS.slice(1),
        }),
    ),

    http.get('/api/evals/routing', () => {
      const stop = gate()
      if (stop) return stop
      const inRouter = has(ctx, 'evals-routing-in-router')
      const connected = inRouter || has(ctx, 'evals-routing-connected')
      return data({
        state: inRouter ? 'model_in_router' : connected ? 'connected' : 'not_connected',
        router: connected ? 'coding-default' : null,
        router_models: inRouter ? [BASELINE, 'GLM-5.3'] : connected ? [BASELINE] : [],
        since: inRouter ? new Date(ctx.now() - 8 * DAY).toISOString() : null,
        requests: inRouter ? 214 : 0,
        saved: inRouter ? 38.4 : 0,
        fell_back_pct: inRouter ? 3 : 0,
      })
    }),

    http.get(
      '/api/evals/monitor-hint',
      () => gate() ?? data({ spend: 1284, sessions: 212, show: true }),
    ),

    http.post('/api/evals', async ({ request }) => {
      const stop = gate()
      if (stop) return stop
      const now = ctx.now()
      const body = (await request.json().catch(() => ({}))) as {
        name?: string
        session_ids?: string[]
        email_me?: boolean
        sample?: { size?: number; repos?: string[] }
      }
      let sessions: SeedSession[]
      let kind: 'sessions' | 'sample' = 'sessions'
      if (body.sample) {
        kind = 'sample'
        const repos = body.sample.repos?.length ? body.sample.repos : REPOS
        const pool = SESSIONS.filter((s) => repos.includes(s.repo) && s.label === 'ready')
        const size = Math.max(10, Math.min(200, body.sample.size ?? 50))
        sessions = Array.from({ length: size }, (_, i) => {
          const s = pool[i % pool.length]!
          const id = i < pool.length ? s.id : `${s.id}~${i}`
          const copy = { ...s, id }
          bySession.set(id, copy)
          return copy
        })
      } else {
        sessions = (body.session_ids ?? [])
          .map((id) => bySession.get(id))
          .filter((s): s is SeedSession => !!s && s.label === 'ready')
      }
      if (!sessions.length)
        return badRequest('pick at least one session that can become a task', 'no_sessions')
      const repo = sessions[0]!.repo
      const rounds = Math.ceil(sessions.length / PARALLEL)
      const ev: MockEval = {
        id: `ev-${++seq}-${now.toString(36)}`,
        name:
          body.name?.trim() ||
          (kind === 'sample'
            ? `Organisation sample · ${shortDate(now)}`
            : `${repo.split('/').pop() ?? repo} · ${shortDate(now)}`),
        was: null,
        repo,
        team: REPO_TEAM[repo] ?? null,
        created: now,
        kind,
        roles: ['engineer', 'team_lead', 'admin'],
        sessions,
        emailMe: body.email_me ?? true,
        buildStart: now,
        stageMs: Math.max(300, Math.min(2_000, Math.round(BUILD_MS / (rounds * STAGES)))),
        frozen: null,
        taskCount: null,
        tasks: null,
        runs: [],
        teams:
          kind === 'sample'
            ? [...new Set(sessions.map((s) => REPO_TEAM[s.repo] ?? 'Platform'))]
            : [],
        repos: new Set(sessions.map((s) => s.repo)).size,
        projection: null,
        byTeam: null,
        connections: null,
        retries: new Map(),
      }
      all().unshift(ev)
      return data({ id: ev.id }, 201)
    }),

    http.get('/api/evals/settings', () => gate() ?? data((settings ??= structuredClone(SETTINGS)))),
    http.put('/api/evals/settings', async ({ request }) => {
      const stop = gate()
      if (stop) return stop
      if (roleOf(ctx) !== 'admin')
        return HttpResponse.json({ error: 'admins only', code: 'forbidden' }, { status: 403 })
      settings = {
        ...(settings ?? structuredClone(SETTINGS)),
        ...((await request.json()) as Partial<EvalSettings>),
      }
      return data(settings)
    }),

    http.post('/api/evals/schedules/:id/pause', ({ params }) => {
      const stop = gate()
      if (stop) return stop
      const s = (schedules ??= [weekly(ctx.now())]).find((x) => x.id === params.id)
      if (!s) return notFound('no such schedule', 'schedule_not_found')
      s.active = !s.active
      return data(s)
    }),

    http.get('/api/evals/:id', ({ params }) => {
      const stop = gate()
      if (stop) return stop
      const ev = find(String(params.id))
      if (ev) return data(detail(ev, ctx.now()))
      const t = teamEval(String(params.id))
      return t
        ? data({ ...detail(t.ev, ctx.now()), owner: t.owner, read_only: true })
        : notFound('no such eval', 'eval_not_found')
    }),

    http.patch('/api/evals/:id', async ({ params, request }) => {
      const stop = gate()
      if (stop) return stop
      const ev = find(String(params.id))
      if (!ev) return notFound('no such eval', 'eval_not_found')
      const body = (await request.json().catch(() => ({}))) as { name?: string; email_me?: boolean }
      if (body.name?.trim()) ev.name = body.name.trim()
      if (body.email_me !== undefined) ev.emailMe = body.email_me
      return data(detail(ev, ctx.now()))
    }),

    http.post('/api/evals/:id/tasks/:task/retry', ({ params }) => {
      const stop = gate()
      if (stop) return stop
      const ev = find(String(params.id))
      if (!ev) return notFound('no such eval', 'eval_not_found')
      const sid = String(params.task).split(':')[1] ?? String(params.task)
      const now = ctx.now()
      if (ev.buildStart === null) {
        ev.buildStart = now - 10 * DAY
        ev.stageMs = 1_000
      }
      ev.tasks = null
      ev.retries.set(sid, now - ev.buildStart)
      return data(detail(ev, now))
    }),

    http.post('/api/evals/:id/runs', async ({ params, request }) => {
      const stop = gate()
      if (stop) return stop
      const ev = find(String(params.id))
      if (!ev) return notFound('no such eval', 'eval_not_found')
      const body = (await request.json().catch(() => ({}))) as {
        task_ids?: string[]
        models?: string[]
        attempts?: number
      }
      const taskIds = body.task_ids ?? []
      const models = body.models ?? []
      if (!taskIds.length || !models.length)
        return badRequest('pick at least one task and one model', 'empty_selection')
      // A run takes a while on a real server; a moment here (none under Node).
      await delay(1_500)
      const now = ctx.now()
      const ordered = [...models].sort((a, b) => Number(b === BASELINE) - Number(a === BASELINE))
      const run = makeRun(ev, taskIds, ordered, body.attempts ?? 1, now)
      ev.runs.unshift(run)
      if (ev.kind === 'sample') {
        ev.byTeam = teamRows(run)
        ev.projection = ev.byTeam ? ev.byTeam.reduce((a, r) => a + r.saving, 0) : null
        ev.connections ??= {
          connected: 12,
          engineers: 48,
          teams: CONNECTION_TEAMS,
          default_router: 'coding-default',
          routers: ['coding-default', 'easy-fixes'],
        }
      }
      return data(detail(ev, now), 201)
    }),

    http.get('/api/evals/:id/tasks/:task', ({ params, request }) => {
      const stop = gate()
      if (stop) return stop
      const ev = find(String(params.id)) ?? teamEval(String(params.id))?.ev
      if (!ev) return notFound('no such eval', 'eval_not_found')
      const runId = new URL(request.url).searchParams.get('run')
      const run = ev.runs.find((r) => r.id === runId) ?? ev.runs[0]
      const d = run ? taskDetail(ev, run, String(params.task), ctx.now()) : null
      return d ? data(d) : notFound('no such task', 'task_not_found')
    }),
  ]
}
