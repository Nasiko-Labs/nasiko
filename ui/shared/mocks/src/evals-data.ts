/**
 * The Evals mock's seed data (docs/superpowers/specs/2026-11-27-evals-redesign.md): the review mockups' own sessions,
 * evals, tasks, build rows and agent steps, so the demo shows what was designed. All numbers are made up.
 */
import type {
  CantReason,
  Cell,
  Difficulty,
  DiffFile,
  EvalSettings,
  EvalTask,
  ModelOption,
  ModelResult,
  Outcome,
  RunRow,
  TeamRow,
  WorkType,
} from '@nasiko/features/evals/types'

export const DAY = 86_400_000

/** FNV-1a: a stable 32-bit hash, so an id always gets the same numbers. */
export function hash(s: string): number {
  let h = 0x811c9dc5
  for (let i = 0; i < s.length; i++) h = Math.imul(h ^ s.charCodeAt(i), 0x01000193)
  return h >>> 0
}

export const BASELINE = 'claude-opus-5-5'

/** Models from the connected providers; per-task cost is the Run button's estimate (the mockup's numbers). */
export const MODELS: ModelOption[] = [
  {
    id: BASELINE,
    name: BASELINE,
    provider: 'Anthropic',
    setup: null,
    input: 4,
    output: 20,
    per_task: 0.62,
  },
  {
    id: 'glm-5.3',
    name: 'GLM-5.3',
    provider: 'Nebius Token Factory',
    setup: 'nebius-prod',
    input: 1.4,
    output: 4.4,
    per_task: 0.2,
    suggested: true,
  },
  {
    id: 'glm-5.3-flash',
    name: 'GLM-5.3-Flash',
    provider: 'Nebius Token Factory',
    setup: 'nebius-prod',
    input: 0.15,
    output: 0.5,
    per_task: 0.03,
    suggested: true,
  },
  {
    id: 'kimi-k3',
    name: 'Kimi-K3',
    provider: 'Nebius Token Factory',
    setup: 'nebius-prod',
    input: 3,
    output: 15,
    per_task: 0.75,
  },
  {
    id: 'gpt-5.6-sol',
    name: 'GPT-5.6-sol',
    provider: 'OpenAI',
    setup: 'openai-setup',
    input: 2.5,
    output: 15,
    per_task: 0.5,
  },
  {
    id: 'flint',
    name: 'flint',
    provider: 'llama.cpp (local)',
    setup: null,
    input: null,
    output: null,
    per_task: 0,
  },
]
/** The model that wrote and checked the tasks in these mocks (its own score may be inflated). */
export const BUILDER = 'GPT-5.6-sol'
const PROVIDER_SHORT: Record<string, string> = {
  [BASELINE]: 'Anthropic',
  'GLM-5.3': 'Nebius',
  'GLM-5.3-Flash': 'Nebius',
  'Kimi-K3': 'Nebius',
  'GPT-5.6-sol': 'OpenAI',
  'GLM-5.2': 'Nebius',
  'GLM-5.2-Flash': 'Nebius',
}
export const providerOf = (name: string) => PROVIDER_SHORT[name] ?? 'Other'

export const TEAMS = ['Platform', 'Payments', 'Desktop', 'Infra', 'Data', 'Growth'] as const
export const REPO_TEAM: Record<string, string> = {
  'Nasiko-Labs/nasiko-cloud-rs': 'Platform',
  'Nasiko-Labs/payments-api': 'Payments',
  'Nasiko-Labs/nasiko-desktop': 'Desktop',
  'Nasiko-Labs/nasiko-infra': 'Infra',
}
export const REPOS = Object.keys(REPO_TEAM)
const PEOPLE = [
  'Arjun K.',
  'Priya M.',
  'Leah T.',
  'Omar F.',
  'Sana R.',
  'Dev P.',
  'Mei L.',
  'Tom H.',
]

export interface SeedSession {
  id: string
  title: string
  repo: string
  /** Days and hours ago. */
  ago: number
  turns: number
  cost: number
  label: 'ready' | 'no_tests' | 'no_code' | 'no_commit'
  work: WorkType
}

/** The mockup's sessions first (Step 1 and the admin pick list), then more to page through. */
const MOCKUP_SESSIONS: SeedSession[] = [
  {
    id: 's1',
    title: 'Token and cost discrepancy between Codex, Claude Code and router',
    repo: 'Nasiko-Labs/nasiko-cloud-rs',
    ago: 34.4,
    turns: 13,
    cost: 11.44,
    label: 'ready',
    work: 'bug_fix',
  },
  {
    id: 's2',
    title: 'Recovery call drops the original request',
    repo: 'Nasiko-Labs/nasiko-cloud-rs',
    ago: 5.6,
    turns: 9,
    cost: 0.91,
    label: 'ready',
    work: 'bug_fix',
  },
  {
    id: 's3',
    title: 'Nasiko workspace store environment variables',
    repo: 'Nasiko-Labs/nasiko-cloud-rs',
    ago: 30.2,
    turns: 10,
    cost: 6.9,
    label: 'ready',
    work: 'feature',
  },
  {
    id: 's4',
    title: 'Server build failure after merge',
    repo: 'Nasiko-Labs/nasiko-cloud-rs',
    ago: 30.3,
    turns: 9,
    cost: 6.19,
    label: 'ready',
    work: 'bug_fix',
  },
  {
    id: 's5',
    title: 'Uninstall app data removal',
    repo: 'Nasiko-Labs/nasiko-desktop',
    ago: 35.3,
    turns: 6,
    cost: 10.44,
    label: 'ready',
    work: 'feature',
  },
  {
    id: 's6',
    title: 'Assessment form to S3 integration',
    repo: 'Nasiko-Labs/nasiko-cloud-rs',
    ago: 35.1,
    turns: 31,
    cost: 11.22,
    label: 'ready',
    work: 'feature',
  },
  {
    id: 's7',
    title: 'Memory layer scale tests with Lance',
    repo: 'Nasiko-Labs/nasiko-cloud-rs',
    ago: 28.6,
    turns: 131,
    cost: 20.33,
    label: 'ready',
    work: 'tests',
  },
  {
    id: 's8',
    title: 'Nasiko server horizontal scaling',
    repo: 'Nasiko-Labs/nasiko-cloud-rs',
    ago: 7.5,
    turns: 62,
    cost: 77.69,
    label: 'ready',
    work: 'feature',
  },
  {
    id: 's9',
    title: 'LLM config attachment in desktop app UI',
    repo: 'Nasiko-Labs/nasiko-desktop',
    ago: 35.4,
    turns: 18,
    cost: 23.56,
    label: 'ready',
    work: 'feature',
  },
  {
    id: 's10',
    title: 'Enhance uninstall and reset function',
    repo: 'Nasiko-Labs/nasiko-desktop',
    ago: 14.4,
    turns: 11,
    cost: 8.12,
    label: 'ready',
    work: 'refactor',
  },
  {
    id: 's11',
    title: 'PR 646 multimodal support testing',
    repo: 'Nasiko-Labs/nasiko-cloud-rs',
    ago: 28.4,
    turns: 22,
    cost: 9.65,
    label: 'no_tests',
    work: 'tests',
  },
  {
    id: 's12',
    title: 'PR 12009',
    repo: 'Nasiko-Labs/nasiko-cloud-rs',
    ago: 2.5,
    turns: 8,
    cost: 4,
    label: 'no_tests',
    work: 'unknown',
  },
  {
    id: 's13',
    title: 'Luma hackathon participants audience split',
    repo: 'Nasiko-Labs/nasiko-cloud-rs',
    ago: 1.4,
    turns: 2,
    cost: 0.67,
    label: 'no_code',
    work: 'review',
  },
  {
    id: 's14',
    title: 'Agent scaling architecture',
    repo: 'Nasiko-Labs/nasiko-cloud-rs',
    ago: 27.5,
    turns: 7,
    cost: 0.76,
    label: 'no_code',
    work: 'review',
  },
  {
    id: 's15',
    title: 'Scim provisioning troubleshooting',
    repo: 'Nasiko-Labs/nasiko-cloud-rs',
    ago: 30.3,
    turns: 13,
    cost: 2.63,
    label: 'no_code',
    work: 'review',
  },
  {
    id: 's16',
    title: 'Codex pricing branch status',
    repo: 'Nasiko-Labs/nasiko-cloud-rs',
    ago: 30.5,
    turns: 1,
    cost: 0.43,
    label: 'no_code',
    work: 'review',
  },
  {
    id: 's17',
    title: 'PR 806 severity review',
    repo: 'Nasiko-Labs/nasiko-cloud-rs',
    ago: 23.5,
    turns: 3,
    cost: 3.17,
    label: 'no_code',
    work: 'review',
  },
  {
    id: 's18',
    title: 'PR 834 review',
    repo: 'Nasiko-Labs/nasiko-cloud-rs',
    ago: 22.4,
    turns: 9,
    cost: 6.98,
    label: 'no_code',
    work: 'review',
  },
  {
    id: 's19',
    title: 'PR 1192 SSRF vulnerability review',
    repo: 'Nasiko-Labs/nasiko-cloud-rs',
    ago: 2.6,
    turns: 14,
    cost: 10.26,
    label: 'no_code',
    work: 'review',
  },
  {
    id: 's20',
    title: 'Nasiko Kubernetes deployment on AWS EKS',
    repo: 'Nasiko-Labs/nasiko-cloud-rs',
    ago: 30.5,
    turns: 78,
    cost: 28.35,
    label: 'no_commit',
    work: 'feature',
  },
]

const MORE_TITLES: [string, WorkType][] = [
  ['Retry failed webhooks with backoff', 'bug_fix'],
  ['Round currency amounts at settlement, not at display', 'bug_fix'],
  ['Reject refunds above the original charge', 'bug_fix'],
  ['Reject router calls without a live flow header', 'bug_fix'],
  ['Map Token Factory host to Nebius prices in price sync', 'bug_fix'],
  ['Compress history per agent instead of once per flow', 'refactor'],
  ['Add pagination to the agents list endpoint', 'feature'],
  ['Speed up the dashboard query that times out on large orgs', 'refactor'],
  ['Write unit tests for the rate limiter', 'tests'],
  ['Rename the config keys to the new naming scheme', 'refactor'],
  ['Fix the flaky date test in the invoices suite', 'bug_fix'],
  ['Add input validation to the connector registration form', 'feature'],
  ['Port the CSV export from Python to TypeScript', 'feature'],
  ['Find and fix the memory leak in the SSE reader', 'bug_fix'],
  ['Tray icon stays after the app quits', 'bug_fix'],
  ['Terraform plan drifts on the node pool labels', 'bug_fix'],
  ['Explain why the build cache misses on CI', 'review'],
  ['Review the settlement batch job design', 'review'],
  ['Add an audit log entry for role changes', 'feature'],
  ['Cache the price book between requests', 'refactor'],
  ['Idempotency keys for payout requests', 'feature'],
  ['Stripe webhook signature check fails on retries', 'bug_fix'],
  ['Split the ledger service into read and write paths', 'refactor'],
  ['Currency rounding tests for JPY', 'tests'],
  ['Auto-update stalls on the macOS installer', 'bug_fix'],
  ['Keyboard shortcuts for the chat window', 'feature'],
  ['Crash when the vault folder is renamed', 'bug_fix'],
  ['Migrate the settings store to SQLite', 'refactor'],
  ['Node pool autoscaler ignores GPU taints', 'bug_fix'],
  ['Rotate the registry TLS certificate automatically', 'feature'],
  ['Helm chart drops custom annotations', 'bug_fix'],
  ['Walk through the backup restore runbook', 'review'],
  ['Streaming replies cut off after 30 seconds', 'bug_fix'],
  ['Add a dark mode to the onboarding guide', 'feature'],
  ['Sort agents by last activity', 'feature'],
  ['Trace view hangs on 10k spans', 'bug_fix'],
  ['Tests for the MCP tool permission rules', 'tests'],
  ['Deduplicate model price rows on import', 'bug_fix'],
  ['Plan the router fallback for rate limits', 'review'],
  ['Move the build worker to a job queue', 'refactor'],
  ['Show token usage per subagent', 'feature'],
  ['Fix the off-by-one in the spend calendar', 'bug_fix'],
  ['Explain the p99 latency spike on Monday', 'review'],
  ['Add retry budgets to the agent proxy', 'feature'],
]

/** 64 sessions in all, 23 of them ready (the mockup's "Showing 10 of 23 ready sessions"); reviews never change code. */
export const SESSIONS: SeedSession[] = (() => {
  let ready = MOCKUP_SESSIONS.filter((s) => s.label === 'ready').length
  const more = MORE_TITLES.map(([title, work], i): SeedSession => {
    const h = hash(`more-${i}`)
    const label: SeedSession['label'] =
      work === 'review'
        ? 'no_code'
        : ready < 23 && i % 3 !== 2
          ? 'ready'
          : (['no_tests', 'no_commit', 'no_code'] as const)[i % 3]!
    if (label === 'ready') ready++
    return {
      id: `s${21 + i}`,
      title,
      repo: REPOS[h % REPOS.length]!,
      ago: 1 + (h % 58) + ((h >>> 8) % 24) / 24,
      turns: 2 + (h % 40),
      cost: Math.round((0.4 + ((h >>> 4) % 2400) / 100) * 100) / 100,
      label,
      work,
    }
  })
  return [...MOCKUP_SESSIONS, ...more]
})()

export const personOf = (id: string) => PEOPLE[hash(id) % PEOPLE.length]!

/** What building one session produces: a task (usable or not), or a failure at a stage. */
export interface BuildPlan {
  task: string | null
  /** Usable task, or the reason it can't be used. */
  reason: CantReason | null
  /** The stage it fails at (0–4) for build failures; null when it became a task. */
  failsAt: number | null
  difficulty: Difficulty
  request: string
  newTests: number
  keepTests: number
}

/** The mockup's build outcomes, keyed by session; any other session gets one from its hash. */
const PLANS: Record<string, BuildPlan> = {
  s1: {
    task: 'Router and harness token counts disagree for cached tokens',
    reason: null,
    failsAt: null,
    difficulty: '15_60',
    newTests: 3,
    keepTests: 412,
    request:
      'Token counts recorded by the router and by the coding harness disagree whenever cached input is involved. Cache reads should be counted once and priced at the cache-read rate, so the router’s totals match the harness’s totals for the same session.',
  },
  s2: {
    task: 'Send the original request whole after a recovery call',
    reason: null,
    failsAt: null,
    difficulty: 'under_15',
    newTests: 2,
    keepTests: 958,
    request:
      'After a recovery call, the next model call receives a shortened version of the original request. It should receive the original request in full, exactly as the user sent it.',
  },
  s4: {
    task: 'Server fails to build after merging workspace changes',
    reason: null,
    failsAt: null,
    difficulty: 'under_15',
    newTests: 1,
    keepTests: 958,
    request:
      'Since the workspace changes were merged, the server crate no longer builds. Restore the build without changing how workspaces behave.',
  },
  s3: {
    task: 'Store workspace environment variables encrypted',
    reason: 'unfair_tests',
    failsAt: null,
    difficulty: '15_60',
    newTests: 4,
    keepTests: 958,
    request:
      'Workspace environment variables are stored in plain text. Store them encrypted at rest, and decrypt them only when a workspace starts.',
  },
  s10: {
    task: null,
    reason: 'gold_does_not_build',
    failsAt: 2,
    difficulty: 'under_15',
    newTests: 0,
    keepTests: 0,
    request: '',
  },
  s6: {
    task: null,
    reason: 'fetch_failed',
    failsAt: 0,
    difficulty: 'under_15',
    newTests: 0,
    keepTests: 0,
    request: '',
  },
  s7: {
    task: null,
    reason: 'needs_services',
    failsAt: 3,
    difficulty: 'over_60',
    newTests: 0,
    keepTests: 0,
    request: '',
  },
  s9: {
    task: 'LLM config attachment in desktop app UI',
    reason: 'tests_already_pass',
    failsAt: null,
    difficulty: '15_60',
    newTests: 2,
    keepTests: 640,
    request:
      'In the desktop app, an LLM config attached to an agent should show on the agent’s page and be removable from there.',
  },
  s5: {
    task: 'Remove app data when the desktop app is uninstalled',
    reason: null,
    failsAt: null,
    difficulty: '15_60',
    newTests: 2,
    keepTests: 640,
    request:
      'Uninstalling the desktop app leaves its data folder behind. Remove the app’s data folder on uninstall, but keep anything the user exported.',
  },
  s8: {
    task: 'Spread agent work across server replicas',
    reason: null,
    failsAt: null,
    difficulty: 'over_60',
    newTests: 5,
    keepTests: 958,
    request:
      'Background work runs on every server replica at once. Make each periodic job run on one replica at a time, and take it over when that replica stops.',
  },
}
const FALLBACK_REASONS: (CantReason | null)[] = [
  null,
  null,
  'gold_does_not_build',
  null,
  'tests_already_pass',
  'fetch_failed',
]

export function planFor(s: SeedSession): BuildPlan {
  const known = PLANS[s.id]
  if (known) return known
  const h = hash(`plan-${s.id}`)
  const reason = FALLBACK_REASONS[h % FALLBACK_REASONS.length]!
  const fails = reason === 'gold_does_not_build' || reason === 'fetch_failed'
  return {
    task: fails ? null : s.title,
    reason,
    failsAt: reason === 'gold_does_not_build' ? 2 : reason === 'fetch_failed' ? 0 : null,
    difficulty: (['under_15', '15_60', 'over_60'] as const)[h % 3]!,
    newTests: 1 + (h % 4),
    keepTests: 300 + (h % 700),
    request: `${s.title}. Make the change in ${s.repo} so the new tests pass and nothing that passed before breaks.`,
  }
}

// --- Runs ---------------------------------------------------------------------------------------------------------

const WHY: Record<string, { outcome: Outcome; broke?: number }> = {
  'Broke 3 existing tests': { outcome: 'regression', broke: 3 },
  'Broke 2 existing tests': { outcome: 'regression', broke: 2 },
  'Gave up without editing code': { outcome: 'no_patch' },
  'Code no longer compiles': { outcome: 'build_failed' },
  'New tests still fail': { outcome: 'tests_failed' },
  'Ran out of steps': { outcome: 'budget' },
}
const D: Record<string, Difficulty> = { 'Under 15 min': 'under_15', '15 min – 1 hour': '15_60' }

type RawCell = { s: 0 | 1; c: number; tm: string; why?: string }
interface RawRow {
  id: string
  t: string
  d: string
  o: { c: number; len: string }
  r: RawCell[]
}

export function rows(models: string[], raw: RawRow[]): RunRow[] {
  return raw.map((r) => ({
    task_id: r.id,
    title: r.t,
    difficulty: D[r.d] ?? 'under_15',
    original: { cost: r.o.c, minutes: parseInt(r.o.len, 10) },
    cells: r.r.map((x, i): Cell => ({
      model: models[i]!,
      solved: !!x.s,
      cost: x.c,
      minutes: parseInt(x.tm, 10),
      outcome: x.why ? WHY[x.why]!.outcome : null,
      broke: x.why ? (WHY[x.why]!.broke ?? null) : null,
    })),
  }))
}

export function results(
  models: [string, number, number | null, number][],
  builder?: string,
): ModelResult[] {
  return models.map(([name, solved, matched, cost]) => ({
    name,
    provider: providerOf(name),
    baseline: name === BASELINE,
    solved,
    matched: name === BASELINE ? null : matched,
    cost,
    builder: name === builder,
  }))
}

const ROUTER_TASK: RawRow = {
  id: 't-router-cache',
  t: 'Router and harness token counts disagree for cached tokens',
  d: '15 min – 1 hour',
  o: { c: 3.1, len: '38 min' },
  r: [],
}
const RECOVERY_TASK: RawRow = {
  id: 't-recovery',
  t: 'Send the original request whole after a recovery call',
  d: 'Under 15 min',
  o: { c: 0.91, len: '12 min' },
  r: [],
}
const BUILD_TASK: RawRow = {
  id: 't-build',
  t: 'Server fails to build after merging workspace changes',
  d: 'Under 15 min',
  o: { c: 2.4, len: '22 min' },
  r: [],
}

/** Nov 26: three tasks from the flow in the mockup (Step 3). */
export const RUN_NOV26 = {
  models: results([
    [BASELINE, 3, null, 1.84],
    ['GLM-5.3', 2, 2, 0.58],
    ['GLM-5.3-Flash', 1, 1, 0.07],
  ]),
  rows: rows(
    [BASELINE, 'GLM-5.3', 'GLM-5.3-Flash'],
    [
      {
        ...ROUTER_TASK,
        r: [
          { s: 1, c: 0.92, tm: '6 min' },
          { s: 0, c: 0.31, tm: '4 min', why: 'Broke 3 existing tests' },
          { s: 0, c: 0.02, tm: '1 min', why: 'Gave up without editing code' },
        ],
      },
      {
        ...RECOVERY_TASK,
        r: [
          { s: 1, c: 0.41, tm: '3 min' },
          { s: 1, c: 0.12, tm: '2 min' },
          { s: 1, c: 0.03, tm: '1 min' },
        ],
      },
      {
        ...BUILD_TASK,
        r: [
          { s: 1, c: 0.51, tm: '4 min' },
          { s: 1, c: 0.15, tm: '3 min' },
          { s: 0, c: 0.02, tm: '1 min', why: 'Code no longer compiles' },
        ],
      },
    ],
  ),
  original: 6.41,
}

/** Nov 25: no baseline re-run; compared with the original session only. */
export const RUN_NOV25 = {
  models: results(
    [
      ['GLM-5.3', 1, null, 0.11],
      ['GPT-5.6-sol', 0, null, 0.02],
      ['Kimi-K3', 1, null, 0.52],
    ],
    BUILDER,
  ),
  rows: rows(
    ['GLM-5.3', 'GPT-5.6-sol', 'Kimi-K3'],
    [
      {
        id: 't-flow-id',
        t: 'Add required field flow_id in Recovery',
        d: 'Under 15 min',
        o: { c: 0.37, len: '12 min' },
        r: [
          { s: 1, c: 0.11, tm: '3 min' },
          { s: 0, c: 0.02, tm: '1 min', why: 'Gave up without editing code' },
          { s: 1, c: 0.52, tm: '5 min' },
        ],
      },
    ],
  ),
  original: 0.37,
}

const NOV24_ROWS: RawRow[] = [
  {
    ...ROUTER_TASK,
    r: [
      { s: 1, c: 0.92, tm: '6 min' },
      { s: 0, c: 0.31, tm: '4 min', why: 'Broke 3 existing tests' },
      { s: 0, c: 0.02, tm: '1 min', why: 'Gave up without editing code' },
      { s: 1, c: 1.21, tm: '7 min' },
    ],
  },
  {
    ...RECOVERY_TASK,
    r: [
      { s: 1, c: 0.41, tm: '3 min' },
      { s: 1, c: 0.12, tm: '2 min' },
      { s: 1, c: 0.03, tm: '1 min' },
      { s: 1, c: 0.52, tm: '3 min' },
    ],
  },
  {
    id: 't-compress',
    t: 'Compress history per agent instead of once per flow',
    d: '15 min – 1 hour',
    o: { c: 4.8, len: '41 min' },
    r: [
      { s: 1, c: 1.36, tm: '9 min' },
      { s: 1, c: 0.38, tm: '7 min' },
      { s: 0, c: 0.05, tm: '2 min', why: 'New tests still fail' },
      { s: 1, c: 1.62, tm: '10 min' },
    ],
  },
  {
    id: 't-flow-header',
    t: 'Reject router calls without a live flow header',
    d: 'Under 15 min',
    o: { c: 1.12, len: '9 min' },
    r: [
      { s: 1, c: 0.33, tm: '3 min' },
      { s: 1, c: 0.09, tm: '2 min' },
      { s: 1, c: 0.02, tm: '1 min' },
      { s: 1, c: 0.44, tm: '3 min' },
    ],
  },
  {
    id: 't-nebius-prices',
    t: 'Map Token Factory host to Nebius prices in price sync',
    d: 'Under 15 min',
    o: { c: 0.74, len: '7 min' },
    r: [
      { s: 1, c: 0.28, tm: '2 min' },
      { s: 1, c: 0.08, tm: '2 min' },
      { s: 0, c: 0.04, tm: '3 min', why: 'Ran out of steps' },
      { s: 1, c: 0.35, tm: '2 min' },
    ],
  },
]

/** Nov 24: 182 tasks, three runs in its history (the latest first). */
export const RUNS_NOV24 = [
  {
    ago: 2,
    models: results([
      [BASELINE, 171, null, 210.4],
      ['GLM-5.3', 154, 152, 61.2],
      ['GLM-5.3-Flash', 90, 88, 9.8],
      ['Kimi-K3', 166, 163, 246.1],
    ]),
    rows: rows([BASELINE, 'GLM-5.3', 'GLM-5.3-Flash', 'Kimi-K3'], NOV24_ROWS),
    original: 1486.3,
    byDifficulty: [
      {
        difficulty: 'under_15' as const,
        tasks: 90,
        solved: { 'claude-opus-5-5': 88, 'GLM-5.3': 87, 'GLM-5.3-Flash': 66, 'Kimi-K3': 88 },
      },
      {
        difficulty: '15_60' as const,
        tasks: 70,
        solved: { 'claude-opus-5-5': 65, 'GLM-5.3': 56, 'GLM-5.3-Flash': 21, 'Kimi-K3': 62 },
      },
      {
        difficulty: 'over_60' as const,
        tasks: 22,
        solved: { 'claude-opus-5-5': 18, 'GLM-5.3': 11, 'GLM-5.3-Flash': 3, 'Kimi-K3': 16 },
      },
    ],
  },
  {
    ago: 16,
    models: results([
      [BASELINE, 171, null, 210.4],
      ['GLM-5.2', 141, 139, 66.8],
    ]),
    rows: rows(
      [BASELINE, 'GLM-5.2'],
      NOV24_ROWS.map((r) => ({
        ...r,
        r: [r.r[0]!, { ...r.r[1]!, c: Math.round(r.r[1]!.c * 109) / 100 }],
      })),
    ),
    original: 1486.3,
    byDifficulty: [
      {
        difficulty: 'under_15' as const,
        tasks: 90,
        solved: { 'claude-opus-5-5': 88, 'GLM-5.2': 84 },
      },
      { difficulty: '15_60' as const, tasks: 70, solved: { 'claude-opus-5-5': 65, 'GLM-5.2': 48 } },
      {
        difficulty: 'over_60' as const,
        tasks: 22,
        solved: { 'claude-opus-5-5': 18, 'GLM-5.2': 9 },
      },
    ],
  },
  {
    ago: 29,
    models: results([
      [BASELINE, 171, null, 210.4],
      ['GLM-5.2', 141, 139, 66.8],
      ['GLM-5.2-Flash', 71, 69, 10.9],
    ]),
    rows: rows(
      [BASELINE, 'GLM-5.2', 'GLM-5.2-Flash'],
      NOV24_ROWS.map((r) => ({
        ...r,
        r: [
          r.r[0]!,
          { ...r.r[1]!, c: Math.round(r.r[1]!.c * 109) / 100 },
          { ...r.r[2]!, c: Math.round(r.r[2]!.c * 111) / 100 },
        ],
      })),
    ),
    original: 1486.3,
    byDifficulty: [
      {
        difficulty: 'under_15' as const,
        tasks: 90,
        solved: { 'claude-opus-5-5': 88, 'GLM-5.2': 84, 'GLM-5.2-Flash': 55 },
      },
      {
        difficulty: '15_60' as const,
        tasks: 70,
        solved: { 'claude-opus-5-5': 65, 'GLM-5.2': 48, 'GLM-5.2-Flash': 14 },
      },
      {
        difficulty: 'over_60' as const,
        tasks: 22,
        solved: { 'claude-opus-5-5': 18, 'GLM-5.2': 9, 'GLM-5.2-Flash': 2 },
      },
    ],
  },
]

/** payments-api, Nov 3: the costlier model. */
export const RUN_PAY = {
  models: results([
    [BASELINE, 20, null, 41.8],
    ['Kimi-K3', 19, 18, 48.9],
  ]),
  rows: rows(
    [BASELINE, 'Kimi-K3'],
    [
      {
        id: 't-webhooks',
        t: 'Retry failed webhooks with backoff',
        d: '15 min – 1 hour',
        o: { c: 5.2, len: '34 min' },
        r: [
          { s: 1, c: 2.1, tm: '8 min' },
          { s: 1, c: 2.55, tm: '9 min' },
        ],
      },
      {
        id: 't-rounding',
        t: 'Round currency amounts at settlement, not at display',
        d: 'Under 15 min',
        o: { c: 2.3, len: '14 min' },
        r: [
          { s: 1, c: 0.96, tm: '3 min' },
          { s: 1, c: 1.12, tm: '4 min' },
        ],
      },
      {
        id: 't-refunds',
        t: 'Reject refunds above the original charge',
        d: 'Under 15 min',
        o: { c: 1.85, len: '11 min' },
        r: [
          { s: 1, c: 0.74, tm: '3 min' },
          { s: 0, c: 0.81, tm: '4 min', why: 'Broke 2 existing tests' },
        ],
      },
    ],
  ),
  original: 96.4,
  byDifficulty: [
    {
      difficulty: 'under_15' as const,
      tasks: 13,
      solved: { 'claude-opus-5-5': 13, 'Kimi-K3': 12 },
    },
    { difficulty: '15_60' as const, tasks: 8, solved: { 'claude-opus-5-5': 6, 'Kimi-K3': 6 } },
    { difficulty: 'over_60' as const, tasks: 2, solved: { 'claude-opus-5-5': 1, 'Kimi-K3': 1 } },
  ],
}

/** The organisation sample (admin) and the Platform sample (team lead). */
export const RUN_ORG = {
  models: results([
    [BASELINE, 24, null, 29.1],
    ['GLM-5.3', 23, 22, 8.7],
  ]),
  rows: rows(
    [BASELINE, 'GLM-5.3'],
    [
      {
        ...RECOVERY_TASK,
        r: [
          { s: 1, c: 0.41, tm: '3 min' },
          { s: 1, c: 0.12, tm: '2 min' },
        ],
      },
      {
        id: 't-webhooks',
        t: 'Retry failed webhooks with backoff',
        d: '15 min – 1 hour',
        o: { c: 5.2, len: '34 min' },
        r: [
          { s: 1, c: 2.1, tm: '8 min' },
          { s: 1, c: 0.61, tm: '7 min' },
        ],
      },
      {
        id: 't-tray',
        t: 'Tray icon stays after the app quits',
        d: 'Under 15 min',
        o: { c: 1.4, len: '10 min' },
        r: [
          { s: 1, c: 0.38, tm: '3 min' },
          { s: 0, c: 0.1, tm: '2 min', why: 'New tests still fail' },
        ],
      },
      {
        id: 't-terraform',
        t: 'Terraform plan drifts on the node pool labels',
        d: 'Under 15 min',
        o: { c: 0.9, len: '8 min' },
        r: [
          { s: 1, c: 0.27, tm: '2 min' },
          { s: 1, c: 0.08, tm: '2 min' },
        ],
      },
      {
        id: 't-refunds',
        t: 'Reject refunds above the original charge',
        d: 'Under 15 min',
        o: { c: 1.85, len: '11 min' },
        r: [
          { s: 1, c: 0.74, tm: '3 min' },
          { s: 1, c: 0.22, tm: '3 min' },
        ],
      },
    ],
  ),
  original: 112.6,
  byDifficulty: [
    {
      difficulty: 'under_15' as const,
      tasks: 14,
      solved: { 'claude-opus-5-5': 14, 'GLM-5.3': 14 },
    },
    { difficulty: '15_60' as const, tasks: 9, solved: { 'claude-opus-5-5': 8, 'GLM-5.3': 7 } },
    { difficulty: 'over_60' as const, tasks: 3, solved: { 'claude-opus-5-5': 2, 'GLM-5.3': 2 } },
  ],
}
export const RUN_PLATFORM = {
  models: results([
    [BASELINE, 10, null, 11.8],
    ['GLM-5.3', 10, 10, 3.4],
  ]),
  rows: rows(
    [BASELINE, 'GLM-5.3'],
    [
      {
        ...RECOVERY_TASK,
        r: [
          { s: 1, c: 0.41, tm: '3 min' },
          { s: 1, c: 0.12, tm: '2 min' },
        ],
      },
      {
        id: 't-flow-header',
        t: 'Reject router calls without a live flow header',
        d: 'Under 15 min',
        o: { c: 1.12, len: '9 min' },
        r: [
          { s: 1, c: 0.33, tm: '3 min' },
          { s: 1, c: 0.09, tm: '2 min' },
        ],
      },
      {
        id: 't-nebius-prices',
        t: 'Map Token Factory host to Nebius prices in price sync',
        d: 'Under 15 min',
        o: { c: 0.74, len: '7 min' },
        r: [
          { s: 1, c: 0.28, tm: '2 min' },
          { s: 1, c: 0.08, tm: '2 min' },
        ],
      },
    ],
  ),
  original: 41.2,
  byDifficulty: [
    { difficulty: 'under_15' as const, tasks: 6, solved: { 'claude-opus-5-5': 6, 'GLM-5.3': 6 } },
    { difficulty: '15_60' as const, tasks: 3, solved: { 'claude-opus-5-5': 3, 'GLM-5.3': 3 } },
    { difficulty: 'over_60' as const, tasks: 1, solved: { 'claude-opus-5-5': 1, 'GLM-5.3': 1 } },
  ],
}

export const ORG_TEAMS: TeamRow[] = [
  {
    team: 'Platform',
    repo: 'Nasiko-Labs/nasiko-cloud-rs',
    tasks: 10,
    base_solved: 10,
    matched: 10,
    delta_pct: -71,
    spend: 3180,
    saving: 2260,
  },
  {
    team: 'Payments',
    repo: 'Nasiko-Labs/payments-api',
    tasks: 7,
    base_solved: 7,
    matched: 6,
    delta_pct: -68,
    spend: 2240,
    saving: 1310,
  },
  {
    team: 'Desktop',
    repo: 'Nasiko-Labs/nasiko-desktop',
    tasks: 5,
    base_solved: 4,
    matched: 3,
    delta_pct: -69,
    spend: 960,
    saving: 500,
  },
  {
    team: 'Infra',
    repo: 'Nasiko-Labs/nasiko-infra',
    tasks: 4,
    base_solved: 3,
    matched: 3,
    delta_pct: -72,
    spend: 640,
    saving: 460,
  },
]
export const CONNECTION_TEAMS = [
  { team: 'Platform', engineers: 14, connected: 7, router: 'coding-default' },
  { team: 'Payments', engineers: 12, connected: 3, router: 'coding-default' },
  { team: 'Desktop', engineers: 9, connected: 2, router: 'coding-default' },
  { team: 'Infra', engineers: 13, connected: 0, router: null },
]

// --- The task drawer --------------------------------------------------------------------------------------------------

export const REAL_FIX_ROUTER: DiffFile[] = [
  {
    file: 'oss/llm-router/src/usage.rs',
    lines: [
      { op: ' ', text: '  let cached = usage.cache_read_tokens;' },
      { op: '-', text: '  let input = usage.input_tokens;' },
      { op: '+', text: '  let input = usage.input_tokens - cached;' },
      { op: '+', text: '  cost += cached * price.cache_read;' },
      { op: ' ', text: '  cost += input * price.input;' },
    ],
  },
]
export const GLM_FIX_ROUTER: DiffFile[] = [
  {
    file: 'oss/llm-router/src/usage.rs · oss/pricing/src/engine.rs',
    lines: [
      { op: ' ', text: '  let cached = usage.cache_read_tokens;' },
      { op: '-', text: '  let input = usage.input_tokens;' },
      { op: '+', text: '  let input = usage.input_tokens - cached;' },
      { op: '+', text: '  cost += cached * price.cache_read;' },
      { op: '-', text: '  cost += write * price.cache_write;' },
      { op: '+', text: '  cost += write * price.input;' },
    ],
  },
]
export const GLM_STEPS = [
  { depth: 0, text: 'Agent run · GLM-5.3', time: '4 min 10 s', tokens: '191.7k', tone: null },
  { depth: 1, text: 'Read oss/llm-router/src/usage.rs', time: '3 s', tokens: '14.2k', tone: null },
  { depth: 1, text: 'Search the router for cache_read', time: '2 s', tokens: '16.0k', tone: null },
  {
    depth: 1,
    text: 'Edit usage.rs: subtract cached tokens from input',
    time: '6 s',
    tokens: '21.4k',
    tone: null,
  },
  {
    depth: 1,
    text: 'Edit engine.rs: price cache writes at the input rate',
    time: '5 s',
    tokens: '22.9k',
    tone: null,
  },
  {
    depth: 1,
    text: 'Run cargo test -p nasiko-llm-router',
    time: '1 min 52 s',
    tokens: '38.1k',
    tone: null,
  },
  { depth: 2, text: '3 new tests pass', time: null, tokens: null, tone: 'ok' },
  { depth: 2, text: 'Pricing package tests never run', time: null, tokens: null, tone: 'warn' },
  { depth: 1, text: 'Write the patch and submit', time: '4 s', tokens: '24.6k', tone: null },
] as const

export const NEW_TESTS_ROUTER = [
  'usage::cache_reads_counted_once',
  'usage::cache_read_rate_applied',
  'usage::totals_match_harness',
]
export const BROKE_ROUTER = [
  'usage::cache_write_priced',
  'pricing::nebius_cached_input',
  'pricing::anthropic_cache_tiers',
]

// --- Settings -----------------------------------------------------------------------------------------------------

export const SETTINGS: EvalSettings = {
  visibility: 'scoped',
  providers: [
    {
      repo: 'Nasiko-Labs/nasiko-cloud-rs',
      allowed: { anthropic: true, nebius: true, openai: true, local: true },
    },
    {
      repo: 'Nasiko-Labs/payments-api',
      allowed: { anthropic: true, nebius: true, openai: false, local: true },
    },
    {
      repo: 'Nasiko-Labs/nasiko-desktop',
      allowed: { anthropic: true, nebius: true, openai: true, local: false },
    },
    {
      repo: 'Nasiko-Labs/nasiko-infra',
      allowed: { anthropic: true, nebius: false, openai: false, local: true },
    },
  ],
  budget: 500,
  lead_limit: 20,
  over_limit: 'approval',
  used: 186,
  log: [],
  notify: true,
}

/** Tasks for a seeded eval's ready step (from its run rows), all usable. */
export function seededTasks(r: RunRow[], sessions: SeedSession[]): EvalTask[] {
  return r.map((row, i) => {
    const s = sessions[i % sessions.length]!
    return {
      id: row.task_id,
      title: row.title,
      title_from_session: false,
      session_id: s.id,
      session_title: s.title,
      difficulty: row.difficulty,
      request: `${row.title}.`,
      new_tests: 1 + (hash(row.task_id) % 3),
      keep_tests: 412,
      usable: true,
      reason: null,
      original_cost: row.original.cost,
    }
  })
}
