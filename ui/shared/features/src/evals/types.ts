/**
 * Evals wire types (docs/superpowers/specs/2026-11-27-evals-redesign.md), as the server answers them
 * (nasiko-cloud-rs `oss/server/src/evals/`); the mocks answer the same. Loose objects, so a server that adds fields
 * doesn't break the page.
 */
import { z } from 'zod'

export const ROLES = ['engineer', 'team_lead', 'admin'] as const
export type Role = (typeof ROLES)[number]

/** "Can it become a task?" before building. */
export const LABELS = ['ready', 'no_tests', 'no_code', 'no_commit'] as const
export type Label = (typeof LABELS)[number]

/** A session's build status (PRD decision 15). */
export const BUILD_STATUSES = ['not_tried', 'building', 'in_eval', 'cant_use'] as const
export type BuildStatus = (typeof BUILD_STATUSES)[number]

export const WORK_TYPES = ['bug_fix', 'feature', 'review', 'refactor', 'tests', 'unknown'] as const
export type WorkType = (typeof WORK_TYPES)[number]

export const DIFFICULTIES = ['under_15', '15_60', 'over_60'] as const
export type Difficulty = (typeof DIFFICULTIES)[number]

/** Why a session or task can't be used (PRD "Why a task can't be used"). */
export const CANT_REASONS = [
  'gold_does_not_build',
  'fetch_failed',
  'needs_services',
  'tests_already_pass',
  'unfair_tests',
  'no_tests',
  'no_code',
  'no_commit',
  'flaky_tests',
  'unclear_request',
  'needs_review',
  'unsupported',
] as const
export type CantReason = (typeof CANT_REASONS)[number]

/** Why a model didn't solve a task (the grader's result). */
export const OUTCOMES = [
  'no_patch',
  'budget',
  'agent_crashed',
  'patch_failed',
  'build_failed',
  'regression',
  'tests_failed',
  'infra_error',
] as const
export type Outcome = (typeof OUTCOMES)[number]

export const EVAL_STATUSES = ['building', 'ready', 'done'] as const
export type EvalStatus = (typeof EVAL_STATUSES)[number]

export const scheduleSchema = z.looseObject({
  id: z.string(),
  name: z.string(),
  active: z.boolean(),
  every: z.string(),
  max_sessions: z.number(),
  cap_usd: z.number(),
  models: z.array(z.string()),
  baseline: z.string(),
  last_added: z.number(),
  last_became: z.number(),
  next_run: z.string(),
})
export type Schedule = z.infer<typeof scheduleSchema>

export const contextSchema = z.looseObject({
  role: z.enum(ROLES),
  team: z.string().nullable(),
  email: z.string(),
  teams: z.array(z.string()),
  repos: z.array(z.string()),
  coverage: z
    .looseObject({
      sessions: z.number(),
      teams: z.number(),
      built: z.number(),
      evals: z.number(),
      scheduled: z.number(),
      connected: z.number(),
      engineers: z.number(),
    })
    .nullable(),
  schedules: z.array(scheduleSchema),
  /** Whether the viewer's GitHub is connected: tasks are built from their repositories through it. */
  github_connected: z.boolean().optional(),
  /** Whether this server builds and runs evals. */
  runner_available: z.boolean().optional(),
  /** Whether the viewer may see everyone's eval results (`/api/evals/team`): admins. */
  can_view_team: z.boolean().optional(),
})
export type EvalsContext = z.infer<typeof contextSchema>

/** One model's totals in a run. */
export const modelResultSchema = z.looseObject({
  name: z.string(),
  provider: z.string(),
  baseline: z.boolean(),
  solved: z.number(),
  /** Of the tasks the baseline solved, how many this model also solved; null for the baseline. */
  matched: z.number().nullable(),
  cost: z.number(),
  /** This model wrote or checked the tasks, so its score may be inflated. */
  builder: z.boolean(),
})
export type ModelResult = z.infer<typeof modelResultSchema>

export const evalSummarySchema = z.looseObject({
  id: z.string(),
  name: z.string(),
  /** The name it was saved under before (a model setup's name), kept as a hint. */
  was: z.string().nullable(),
  repo: z.string(),
  team: z.string().nullable(),
  created_at: z.string(),
  status: z.enum(EVAL_STATUSES),
  kind: z.enum(['sessions', 'sample']),
  tasks: z.number(),
  sessions: z.number(),
  build: z
    .looseObject({ done: z.number(), total: z.number(), minutes_left: z.number() })
    .nullable(),
  /** The latest run's totals, baseline first; empty until a run. */
  models: z.array(modelResultSchema),
  original_cost: z.number().nullable(),
  /** Organisation samples: the teams covered, how many repositories, and the projected monthly saving. */
  teams: z.array(z.string()),
  repos: z.number(),
  projection: z.number().nullable(),
})
export type EvalSummary = z.infer<typeof evalSummarySchema>
export const evalListSchema = z.looseObject({ evals: z.array(evalSummarySchema) })
/** Someone else's eval as an admin sees it: its results and whose it is, never its content. */
export const teamEvalSchema = evalSummarySchema.extend({ owner: z.string() })
export type TeamEval = z.infer<typeof teamEvalSchema>
export const teamListSchema = z.looseObject({ evals: z.array(teamEvalSchema) })

export const buildRowSchema = z.looseObject({
  session_id: z.string(),
  session_title: z.string(),
  /** The task this row builds: a long session can give several. */
  task_id: z.string().nullish(),
  /** Stages done, 0–5: find the commit, write the request, build the code, check the tests, check fairness. */
  stage: z.number(),
  state: z.enum(['queued', 'building', 'ready', 'cant_use']),
  task_title: z.string().nullable(),
  reason: z.enum(CANT_REASONS).nullable(),
  minutes_left: z.number().nullable(),
})
export type BuildRow = z.infer<typeof buildRowSchema>

export const taskSchema = z.looseObject({
  id: z.string(),
  title: z.string(),
  /** No rewritten title: the session's own is shown, marked. */
  title_from_session: z.boolean(),
  session_id: z.string(),
  session_title: z.string(),
  /** Null until the task was judged. */
  difficulty: z.enum(DIFFICULTIES).nullable(),
  request: z.string(),
  new_tests: z.number(),
  keep_tests: z.number(),
  usable: z.boolean(),
  reason: z.enum(CANT_REASONS).nullable(),
  /** What the original session that did this work cost, when priced: what every model is compared with. */
  original_cost: z.number().nullish(),
})
export type EvalTask = z.infer<typeof taskSchema>

export const cellSchema = z.looseObject({
  model: z.string(),
  solved: z.boolean(),
  cost: z.number(),
  minutes: z.number(),
  outcome: z.enum(OUTCOMES).nullable(),
  /** Existing tests a regression broke. */
  broke: z.number().nullable(),
  /** `pending` or `running` while the run is still going; absent or `done` once graded. */
  status: z.enum(['pending', 'running', 'done']).optional(),
})
export type Cell = z.infer<typeof cellSchema>

export const runRowSchema = z.looseObject({
  task_id: z.string(),
  title: z.string(),
  difficulty: z.enum(DIFFICULTIES),
  original: z.looseObject({ cost: z.number(), minutes: z.number() }),
  cells: z.array(cellSchema),
})
export type RunRow = z.infer<typeof runRowSchema>

export const runSchema = z.looseObject({
  id: z.string(),
  at: z.string(),
  tasks: z.number(),
  attempts: z.number(),
  /** A run takes minutes to hours: `running` until every attempt is graded. Absent means done. */
  status: z.enum(['running', 'done', 'failed', 'cancelled']).optional(),
  progress: z.looseObject({ done: z.number(), total: z.number() }).optional(),
  /** Baseline first when there is one. */
  models: z.array(modelResultSchema),
  original_cost: z.number(),
  /** The rows the server sends: an eval with many tasks sends a page, and says so ("Showing 5 of 182"). */
  rows: z.array(runRowSchema),
  /**
   * Tasks solved per difficulty band over the whole run, when the rows are only a page of it; absent, the page counts
   * them from the rows.
   */
  by_difficulty: z
    .array(
      z.looseObject({
        difficulty: z.enum(DIFFICULTIES),
        tasks: z.number(),
        solved: z.record(z.string(), z.number()),
      }),
    )
    .nullish(),
})
export type DifficultyBand = NonNullable<z.infer<typeof runSchema>['by_difficulty']>[number]
export type Run = z.infer<typeof runSchema>

export const teamRowSchema = z.looseObject({
  team: z.string(),
  repo: z.string(),
  tasks: z.number(),
  base_solved: z.number(),
  matched: z.number(),
  delta_pct: z.number(),
  spend: z.number(),
  saving: z.number(),
})
export type TeamRow = z.infer<typeof teamRowSchema>

export const connectionsSchema = z.looseObject({
  connected: z.number(),
  engineers: z.number(),
  teams: z.array(
    z.looseObject({
      team: z.string(),
      engineers: z.number(),
      connected: z.number(),
      router: z.string().nullable(),
    }),
  ),
  default_router: z.string(),
  routers: z.array(z.string()),
})
export type Connections = z.infer<typeof connectionsSchema>

export const evalDetailSchema = evalSummarySchema.extend({
  email_me: z.boolean(),
  funnel: z.looseObject({ sessions: z.number(), became: z.number(), ready: z.number() }),
  build_rows: z.array(buildRowSchema),
  tasks_list: z.array(taskSchema),
  runs: z.array(runSchema),
  /** Models that wrote or checked these tasks: their scores may be inflated. */
  builders: z.array(z.string()),
  by_team: z.array(teamRowSchema).nullable(),
  connections: connectionsSchema.nullable(),
  /** Whose eval it is, when an admin opens someone else's. */
  owner: z.string().optional(),
  /** Someone else's eval: the viewer reads it but can't change or run it. */
  read_only: z.boolean().optional(),
})
export type EvalDetail = z.infer<typeof evalDetailSchema>

export const evalSessionSchema = z.looseObject({
  id: z.string(),
  title: z.string(),
  repo: z.string(),
  started_at: z.string(),
  turns: z.number(),
  cost: z.number(),
  label: z.enum(LABELS),
  status: z.enum(BUILD_STATUSES),
  eval_name: z.string().nullable(),
  /** Can't use: why. Building and Can't use rows can't be ticked. */
  reason: z.enum(CANT_REASONS).nullable(),
  person: z.string(),
  team: z.string(),
  work_type: z.enum(WORK_TYPES),
})
export type EvalSession = z.infer<typeof evalSessionSchema>
export const sessionGroupSchema = z.looseObject({
  repo: z.string(),
  team: z.string(),
  sessions: z.number(),
  spend: z.number(),
  built: z.number(),
})
export type SessionGroup = z.infer<typeof sessionGroupSchema>
export const sessionsSchema = z.looseObject({
  sessions: z.array(evalSessionSchema),
  /** Totals per repository for the grouped pick list (admins and leads). */
  groups: z.array(sessionGroupSchema),
})

export const ELIGIBILITY = [...LABELS, 'agent', 'codex'] as const
export type Eligibility = (typeof ELIGIBILITY)[number]
export const eligibilitySchema = z.looseObject({
  labels: z.record(z.string(), z.enum(ELIGIBILITY)),
})

export const scopeSchema = z.looseObject({
  sessions: z.number(),
  spend: z.number(),
  changed_code: z.number(),
  built: z.number(),
  /** Percent of sessions per estimated work type. */
  work_types: z.record(z.enum(WORK_TYPES), z.number()),
  by_repo: z.array(z.looseObject({ repo: z.string(), sessions: z.number() })),
})
export type Scope = z.infer<typeof scopeSchema>

export const modelOptionSchema = z.looseObject({
  id: z.string(),
  name: z.string(),
  provider: z.string(),
  setup: z.string().nullable(),
  /** Per million tokens; null when no price is set (it can't be compared, so it can't be picked). */
  input: z.number().nullable(),
  output: z.number().nullable(),
  /** Rough cost per task per attempt, for the Run button's estimate. */
  per_task: z.number(),
  /** Ticked for a first run (the cheapest priced models). */
  suggested: z.boolean().optional(),
})
export type ModelOption = z.infer<typeof modelOptionSchema>
export const modelsSchema = z.looseObject({
  baseline: modelOptionSchema,
  baseline_connected: z.boolean(),
  models: z.array(modelOptionSchema),
})
export type ModelsList = z.infer<typeof modelsSchema>

export const routingSchema = z.looseObject({
  state: z.enum(['not_connected', 'connected', 'model_in_router']),
  router: z.string().nullable(),
  router_models: z.array(z.string()),
  since: z.string().nullable(),
  requests: z.number(),
  saved: z.number(),
  fell_back_pct: z.number(),
})
export type Routing = z.infer<typeof routingSchema>

export const diffFileSchema = z.looseObject({
  file: z.string(),
  lines: z.array(z.looseObject({ op: z.enum([' ', '+', '-']), text: z.string() })),
})
export type DiffFile = z.infer<typeof diffFileSchema>

export const attemptSchema = z.looseObject({
  model: z.string(),
  solved: z.boolean(),
  outcome: z.enum(OUTCOMES).nullable(),
  broke: z.number().nullable(),
  new_tests: z.looseObject({ passed: z.number(), total: z.number(), names: z.array(z.string()) }),
  existing: z.looseObject({ passed: z.number(), total: z.number(), broke: z.array(z.string()) }),
  diff: z.array(diffFileSchema),
  steps: z.array(
    z.looseObject({
      depth: z.number(),
      text: z.string(),
      time: z.string().nullable(),
      tokens: z.string().nullable(),
      tone: z.enum(['ok', 'warn']).nullable(),
    }),
  ),
  input_tokens: z.number(),
  output_tokens: z.number(),
  cost: z.number(),
  time: z.string(),
})
export type Attempt = z.infer<typeof attemptSchema>

export const taskDetailSchema = z.looseObject({
  id: z.string(),
  title: z.string(),
  difficulty: z.enum(DIFFICULTIES),
  session_title: z.string(),
  request: z.string(),
  real_fix: z.array(diffFileSchema),
  attempts: z.array(attemptSchema),
})
export type TaskDetail = z.infer<typeof taskDetailSchema>

export const monitorHintSchema = z.looseObject({
  spend: z.number(),
  sessions: z.number(),
  show: z.boolean(),
})
export type MonitorHint = z.infer<typeof monitorHintSchema>

export const PROVIDERS = ['anthropic', 'nebius', 'openai', 'local'] as const
export type Provider = (typeof PROVIDERS)[number]

export const settingsSchema = z.looseObject({
  visibility: z.enum(['scoped', 'leads_all', 'own']),
  providers: z.array(
    z.looseObject({ repo: z.string(), allowed: z.record(z.enum(PROVIDERS), z.boolean()) }),
  ),
  budget: z.number(),
  lead_limit: z.number(),
  over_limit: z.enum(['approval', 'blocked']),
  used: z.number(),
  log: z.array(
    z.looseObject({
      date: z.string(),
      eval: z.string(),
      repo: z.string(),
      providers: z.array(z.string()),
    }),
  ),
  notify: z.boolean(),
})
export type EvalSettings = z.infer<typeof settingsSchema>
