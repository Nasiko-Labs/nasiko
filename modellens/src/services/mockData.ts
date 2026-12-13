import type {
  DatasetSummary,
  DatasetView,
  GitHubRepository,
  GitHubStatus,
  HarnessList,
  LlmConfig,
  ModelSummary,
  ProviderModelEntry,
  ResultView,
  RunModel,
  RunSummary,
  RunView,
  SecretEntry,
  TaskView,
} from '../types/nasiko';

export const MOCK_HARNESS_LIST: HarnessList = {
  harnesses: [
    {
      id: 'claude',
      name: 'Claude Code',
      session_count: 42,
      last_synced_at: '2026-11-28T10:12:00Z',
    },
    {
      id: 'codex',
      name: 'Codex CLI',
      session_count: 11,
      last_synced_at: '2026-11-28T08:40:00Z',
    },
  ],
  github_connected: true,
  chat_history: true,
  runner_available: true,
};

export const MOCK_GITHUB_STATUS: GitHubStatus = {
  configured: true,
};

export const MOCK_GITHUB_REPOS: GitHubRepository[] = [
  {
    id: 1,
    name: 'nasiko',
    full_name: 'Nasiko-Labs/nasiko',
    private: false,
    default_branch: 'main',
    description: 'Nasiko control plane, LLM router, and replay evaluation engine',
  },
  {
    id: 2,
    name: 'nasiko-router',
    full_name: 'Nasiko-Labs/nasiko-router',
    private: false,
    default_branch: 'main',
    description: 'Token attribution and multi-provider routing proxy',
  },
  {
    id: 3,
    name: 'nasiko-mcp',
    full_name: 'Nasiko-Labs/nasiko-mcp',
    private: false,
    default_branch: 'main',
    description: 'MCP Gateway and OAuth connector runtime',
  },
  {
    id: 4,
    name: 'nasiko-evals',
    full_name: 'Nasiko-Labs/nasiko-evals',
    private: false,
    default_branch: 'main',
    description: 'SWE-bench style task harvesting and container grading library',
  },
];

export const MOCK_OPENAI_MODELS: ProviderModelEntry[] = [
  {
    model: 'gpt-4o',
    input_price_per_1m: 2.5,
    output_price_per_1m: 10.0,
    cache_creation_price_per_1m: null,
    cache_read_price_per_1m: 1.25,
    currency: 'USD',
    pricing_available: true,
  },
  {
    model: 'gpt-4o-mini',
    input_price_per_1m: 0.15,
    output_price_per_1m: 0.6,
    cache_creation_price_per_1m: null,
    cache_read_price_per_1m: 0.075,
    currency: 'USD',
    pricing_available: true,
  },
  {
    model: 'gpt-4.1',
    input_price_per_1m: 2.0,
    output_price_per_1m: 8.0,
    cache_creation_price_per_1m: null,
    cache_read_price_per_1m: 0.5,
    currency: 'USD',
    pricing_available: true,
  },
  {
    model: 'gpt-4.1-mini',
    input_price_per_1m: 0.4,
    output_price_per_1m: 1.6,
    cache_creation_price_per_1m: null,
    cache_read_price_per_1m: 0.1,
    currency: 'USD',
    pricing_available: true,
  },
  {
    model: 'o3-mini',
    input_price_per_1m: 1.1,
    output_price_per_1m: 4.4,
    cache_creation_price_per_1m: null,
    cache_read_price_per_1m: 0.55,
    currency: 'USD',
    pricing_available: true,
  },
];

export const MOCK_SECRETS: SecretEntry[] = [
  {
    id: 'sec-openai-demo',
    name: 'OPENAI_API_KEY',
    created_at: '2026-11-28T09:00:00Z',
    updated_at: '2026-11-28T10:10:00Z',
  },
];

export const MOCK_LLM_CONFIGS: LlmConfig[] = [
  {
    id: 'cfg-gpt4o-mini',
    name: 'gpt-4o-mini',
    provider: 'openai',
    model: 'gpt-4o-mini',
    fallback_models: [],
    temperature: 0.2,
    max_tokens: 4096,
    api_key_secret_name: 'OPENAI_API_KEY',
    pinned: true,
    pinned_model: 'gpt-4o-mini',
    tier1_model: null,
    tier2_model: null,
    tier3_model: null,
    is_default: true,
    created_at: '2026-11-28T09:00:00Z',
    updated_at: '2026-11-28T10:10:00Z',
  },
];

const TASKS: TaskView[] = [
  {
    id: 'task-01',
    session_id: 'sess-101',
    repo: 'Nasiko-Labs/nasiko',
    title: 'Fix HMAC state replay window in GitHub OAuth callback',
    status: 'verified',
    stage: 'done',
    difficulty: 'medium',
    fail_to_pass: 3,
    pass_to_pass: 14,
    reject_reason: null,
    reviewable: true,
    original: { model: 'claude-sonnet-4-5', cost_usd: 0.44, latency_ms: 48200 },
  },
  {
    id: 'task-02',
    session_id: 'sess-102',
    repo: 'Nasiko-Labs/nasiko',
    title: 'Add cursor pagination to /api/evals/runs list endpoint',
    status: 'verified',
    stage: 'done',
    difficulty: 'easy',
    fail_to_pass: 2,
    pass_to_pass: 18,
    reject_reason: null,
    reviewable: true,
    original: { model: 'claude-sonnet-4-5', cost_usd: 0.31, latency_ms: 34100 },
  },
  {
    id: 'task-03',
    session_id: 'sess-103',
    repo: 'Nasiko-Labs/nasiko-router',
    title: 'Handle unpriced custom providers gracefully during eval preflight',
    status: 'verified',
    stage: 'done',
    difficulty: 'medium',
    fail_to_pass: 4,
    pass_to_pass: 22,
    reject_reason: null,
    reviewable: true,
    original: { model: 'claude-sonnet-4-5', cost_usd: 0.52, latency_ms: 61500 },
  },
  {
    id: 'task-04',
    session_id: 'sess-104',
    repo: 'Nasiko-Labs/nasiko-mcp',
    title: 'Enforce 8 MiB request body cap on /api/mcp gateway routes',
    status: 'verified',
    stage: 'done',
    difficulty: 'easy',
    fail_to_pass: 2,
    pass_to_pass: 11,
    reject_reason: null,
    reviewable: true,
    original: { model: 'claude-sonnet-4-5', cost_usd: 0.28, latency_ms: 29400 },
  },
  {
    id: 'task-05',
    session_id: 'sess-105',
    repo: 'Nasiko-Labs/nasiko',
    title: 'Fix SQLx pool saturation under concurrent trace_usage ingestion',
    status: 'verified',
    stage: 'done',
    difficulty: 'hard',
    fail_to_pass: 5,
    pass_to_pass: 29,
    reject_reason: null,
    reviewable: true,
    original: { model: 'claude-sonnet-4-5', cost_usd: 0.79, latency_ms: 94000 },
  },
  {
    id: 'task-06',
    session_id: 'sess-106',
    repo: 'Nasiko-Labs/nasiko-evals',
    title: 'Drop flaky integration tests during gate verification stage',
    status: 'verified',
    stage: 'done',
    difficulty: 'hard',
    fail_to_pass: 3,
    pass_to_pass: 19,
    reject_reason: null,
    reviewable: true,
    original: { model: 'claude-sonnet-4-5', cost_usd: 0.68, latency_ms: 82300 },
  },
  {
    id: 'task-07',
    session_id: 'sess-107',
    repo: 'Nasiko-Labs/nasiko-router',
    title: 'Redact bearer credentials in TraceLayer HTTP span URI',
    status: 'verified',
    stage: 'done',
    difficulty: 'medium',
    fail_to_pass: 3,
    pass_to_pass: 16,
    reject_reason: null,
    reviewable: true,
    original: { model: 'claude-sonnet-4-5', cost_usd: 0.39, latency_ms: 41000 },
  },
  {
    id: 'task-08',
    session_id: 'sess-108',
    repo: 'Nasiko-Labs/nasiko-mcp',
    title: 'Add Redis TTL fallback for expired MCP toolcount cache',
    status: 'verified',
    stage: 'done',
    difficulty: 'easy',
    fail_to_pass: 2,
    pass_to_pass: 9,
    reject_reason: null,
    reviewable: true,
    original: { model: 'claude-sonnet-4-5', cost_usd: 0.25, latency_ms: 26800 },
  },
  {
    id: 'task-09',
    session_id: 'sess-109',
    repo: 'Nasiko-Labs/nasiko',
    title: 'Support inline #[cfg(test)] split in gold vs test patch extractor',
    status: 'verified',
    stage: 'done',
    difficulty: 'hard',
    fail_to_pass: 4,
    pass_to_pass: 24,
    reject_reason: null,
    reviewable: true,
    original: { model: 'claude-sonnet-4-5', cost_usd: 0.74, latency_ms: 88200 },
  },
  {
    id: 'task-10',
    session_id: 'sess-110',
    repo: 'Nasiko-Labs/nasiko-evals',
    title: 'Compute 95% bootstrap confidence intervals for ModelSummary',
    status: 'verified',
    stage: 'done',
    difficulty: 'medium',
    fail_to_pass: 3,
    pass_to_pass: 12,
    reject_reason: null,
    reviewable: true,
    original: { model: 'claude-sonnet-4-5', cost_usd: 0.41, latency_ms: 45600 },
  },
  {
    id: 'task-11',
    session_id: 'sess-111',
    repo: 'Nasiko-Labs/nasiko-router',
    title: 'Pin attempt model config so tier fallback never substitutes',
    status: 'verified',
    stage: 'done',
    difficulty: 'medium',
    fail_to_pass: 2,
    pass_to_pass: 15,
    reject_reason: null,
    reviewable: true,
    original: { model: 'claude-sonnet-4-5', cost_usd: 0.36, latency_ms: 39100 },
  },
  {
    id: 'task-12',
    session_id: 'sess-112',
    repo: 'Nasiko-Labs/nasiko',
    title: 'Enforce single-user ownership check on /api/evals/datasets/{id}',
    status: 'verified',
    stage: 'done',
    difficulty: 'easy',
    fail_to_pass: 2,
    pass_to_pass: 13,
    reject_reason: null,
    reviewable: true,
    original: { model: 'claude-sonnet-4-5', cost_usd: 0.27, latency_ms: 28000 },
  },
];

const RUN_MODELS: RunModel[] = [
  {
    id: 'cfg-sonnet-45',
    name: 'claude-sonnet-4-5',
    provider: 'anthropic',
    model: 'claude-sonnet-4-5',
    is_control: true,
    builder: true,
  },
  {
    id: 'cfg-haiku-45',
    name: 'claude-haiku-4-5',
    provider: 'anthropic',
    model: 'claude-haiku-4-5',
    is_control: false,
    builder: false,
  },
  {
    id: 'cfg-gpt4o-mini',
    name: 'gpt-4o-mini',
    provider: 'openai',
    model: 'gpt-4o-mini',
    is_control: false,
    builder: false,
  },
  {
    id: 'cfg-llama-local',
    name: 'llama-3.3-70b-local',
    provider: 'llamacpp',
    model: 'llama-3.3-70b-instruct',
    is_control: false,
    builder: false,
  },
];

export const MOCK_DATASET: DatasetView = {
  id: 'ds-2026-1128-01',
  harness: 'claude',
  status: 'ready',
  repos: [
    'Nasiko-Labs/nasiko',
    'Nasiko-Labs/nasiko-router',
    'Nasiko-Labs/nasiko-mcp',
    'Nasiko-Labs/nasiko-evals',
  ],
  progress: { done: 12, total: 12 },
  outcomes: {
    'sess-101': 'task',
    'sess-102': 'task',
    'sess-103': 'task',
    'sess-104': 'task',
    'sess-105': 'task',
    'sess-106': 'task',
    'sess-107': 'task',
    'sess-108': 'task',
    'sess-109': 'task',
    'sess-110': 'task',
    'sess-111': 'task',
    'sess-112': 'task',
  },
  error: null,
  created_at: '2026-11-28T09:00:00Z',
  tasks: TASKS,
  models: RUN_MODELS.map((m) => ({
    id: m.id,
    name: m.name,
    provider: m.provider,
    model: m.model,
    used: m.is_control ?? false,
  })),
};

export const MOCK_DATASET_SUMMARIES: DatasetSummary[] = [
  {
    id: MOCK_DATASET.id,
    harness: MOCK_DATASET.harness,
    status: MOCK_DATASET.status,
    task_count: MOCK_DATASET.tasks.length,
    created_at: MOCK_DATASET.created_at,
  },
];

function buildResults(): ResultView[] {
  const results: ResultView[] = [];
  const sonnetResolved = [true, true, true, true, false, true, true, true, false, true, true, true];
  const sonnetCosts = [0.42, 0.29, 0.51, 0.27, 0.78, 0.65, 0.38, 0.24, 0.71, 0.4, 0.35, 0.26];
  const haikuCosts = [0.09, 0.06, 0.11, 0.05, 0.18, 0.14, 0.08, 0.05, 0.16, 0.09, 0.07, 0.05];
  const gptMiniCosts = [0.04, 0.03, 0.05, 0.02, 0.08, 0.07, 0.04, 0.02, 0.07, 0.04, 0.03, 0.02];

  const sonnetLat = [44, 31, 56, 25, 89, 75, 38, 22, 82, 41, 35, 24];
  const haikuLat = [21, 16, 26, 13, 42, 37, 19, 12, 39, 20, 18, 13];
  const gptMiniLat = [18, 14, 22, 11, 35, 31, 17, 10, 33, 18, 15, 11];

  const sonnetFail: (string | null)[] = [null, null, null, null, 'tests_failed', null, null, null, 'timeout', null, null, null];
  const haikuFail: (string | null)[] = [null, null, null, null, 'tests_failed', 'regression', null, null, 'tests_failed', null, null, null];
  const gptMiniResolved = [true, true, false, true, false, false, true, true, false, false, true, true];
  const gptMiniFail: (string | null)[] = [null, null, 'tests_failed', null, 'no_patch', 'regression', null, null, 'tests_failed', 'tests_failed', null, null];

  TASKS.forEach((task, idx) => {
    for (let attempt = 1; attempt <= 2; attempt++) {
      const sRes = attempt === 1 ? sonnetResolved[idx] : idx !== 4 && idx !== 8;
      results.push({
        attempt_id: `att-sonnet-${idx + 1}-a${attempt}`,
        task_id: task.id,
        model_id: 'cfg-sonnet-45',
        attempt,
        status: 'done',
        score: sRes ? 100 : 33,
        resolved: sRes,
        cost_usd: sonnetCosts[idx],
        latency_ms: sonnetLat[idx] * 1000,
        failure: sRes ? null : sonnetFail[idx] ?? 'tests_failed',
        builder: true,
        error: null,
      });

      const hRes =
        attempt === 1 ? idx !== 4 && idx !== 5 && idx !== 8 : idx !== 4 && idx !== 8;
      results.push({
        attempt_id: `att-haiku-${idx + 1}-a${attempt}`,
        task_id: task.id,
        model_id: 'cfg-haiku-45',
        attempt,
        status: 'done',
        score: hRes ? 100 : idx === 5 ? 50 : 25,
        resolved: hRes,
        cost_usd: haikuCosts[idx],
        latency_ms: haikuLat[idx] * 1000,
        failure: hRes ? null : haikuFail[idx] ?? 'tests_failed',
        builder: false,
        error: null,
      });

      const gRes = gptMiniResolved[idx];
      results.push({
        attempt_id: `att-gptmini-${idx + 1}-a${attempt}`,
        task_id: task.id,
        model_id: 'cfg-gpt4o-mini',
        attempt,
        status: 'done',
        score: gRes ? 100 : 20,
        resolved: gRes,
        cost_usd: gptMiniCosts[idx],
        latency_ms: gptMiniLat[idx] * 1000,
        failure: gRes ? null : gptMiniFail[idx],
        builder: false,
        error: null,
      });
    }
  });

  for (let idx = 0; idx < 5; idx++) {
    const lRes = idx < 4;
    results.push({
      attempt_id: `att-llama-${idx + 1}-a1`,
      task_id: TASKS[idx].id,
      model_id: 'cfg-llama-local',
      attempt: 1,
      status: 'done',
      score: lRes ? 100 : 0,
      resolved: lRes,
      cost_usd: 0.0,
      latency_ms: 68000,
      failure: lRes ? null : 'gold_does_not_build',
      builder: false,
      error: null,
    });
  }

  return results;
}

const MOCK_RESULTS = buildResults();

const MOCK_REPORT: ModelSummary[] = [
  {
    model: 'claude-sonnet-4-5',
    is_control: true,
    attempts: 24,
    resolved: { value: 20 / 24, low95: 0.642, high95: 0.933, n: 24 },
    match_rate: null,
    cost_usd: 10.52,
    cost_per_resolved: 10.52 / 20,
    saving_vs_control: null,
    saving_vs_original: 0.04,
    by_level: {
      easy: { value: 1.0, low95: 0.676, high95: 1.0, n: 8 },
      medium: { value: 0.9, low95: 0.596, high95: 0.982, n: 10 },
      hard: { value: 0.5, low95: 0.188, high95: 0.812, n: 6 },
    },
    failures: { tests_failed: 2, timeout: 2 },
    unpriced_attempts: 0,
  },
  {
    model: 'claude-haiku-4-5',
    is_control: false,
    attempts: 24,
    resolved: { value: 19 / 24, low95: 0.595, high95: 0.908, n: 24 },
    match_rate: { value: 0.95, low95: 0.764, high95: 0.991, n: 20 },
    cost_usd: 2.26,
    cost_per_resolved: 2.26 / 19,
    saving_vs_control: 1 - 2.26 / 10.52,
    saving_vs_original: 0.79,
    by_level: {
      easy: { value: 1.0, low95: 0.676, high95: 1.0, n: 8 },
      medium: { value: 0.9, low95: 0.596, high95: 0.982, n: 10 },
      hard: { value: 0.333, low95: 0.097, high95: 0.7, n: 6 },
    },
    failures: { tests_failed: 4, regression: 1 },
    unpriced_attempts: 0,
  },
  {
    model: 'gpt-4o-mini',
    is_control: false,
    attempts: 24,
    resolved: { value: 14 / 24, low95: 0.388, high95: 0.755, n: 24 },
    match_rate: { value: 0.7, low95: 0.481, high95: 0.855, n: 20 },
    cost_usd: 1.02,
    cost_per_resolved: 1.02 / 14,
    saving_vs_control: 1 - 1.02 / 10.52,
    saving_vs_original: 0.9,
    by_level: {
      easy: { value: 1.0, low95: 0.676, high95: 1.0, n: 8 },
      medium: { value: 0.6, low95: 0.313, high95: 0.832, n: 10 },
      hard: { value: 0.0, low95: 0.0, high95: 0.39, n: 6 },
    },
    failures: { tests_failed: 6, regression: 2, no_patch: 2 },
    unpriced_attempts: 0,
  },
  {
    model: 'llama-3.3-70b-local',
    is_control: false,
    attempts: 5,
    resolved: { value: 4 / 5, low95: 0.376, high95: 0.964, n: 5 },
    match_rate: { value: 0.8, low95: 0.376, high95: 0.964, n: 5 },
    cost_usd: 0.0,
    cost_per_resolved: 0.0,
    saving_vs_control: 1.0,
    saving_vs_original: 1.0,
    by_level: {
      easy: { value: 1.0, low95: 0.342, high95: 1.0, n: 2 },
      medium: { value: 1.0, low95: 0.342, high95: 1.0, n: 2 },
      hard: { value: 0.0, low95: 0.0, high95: 0.793, n: 1 },
    },
    failures: { gold_does_not_build: 1 },
    unpriced_attempts: 0,
  },
];

export const MOCK_RUN: RunView = {
  id: 'run-2026-1128-alpha',
  dataset_id: MOCK_DATASET.id,
  status: 'done',
  models: RUN_MODELS,
  attempts: 77,
  progress: { done: 77, total: 77 },
  results: MOCK_RESULTS,
  report: MOCK_REPORT,
  error: null,
  created_at: '2026-11-28T09:15:00Z',
  started_at: '2026-11-28T09:15:12Z',
  finished_at: '2026-11-28T09:58:40Z',
};

export const MOCK_RUN_SUMMARIES: RunSummary[] = [
  {
    id: MOCK_RUN.id,
    dataset_id: MOCK_RUN.dataset_id,
    harness: 'claude',
    status: MOCK_RUN.status,
    models: RUN_MODELS,
    created_at: MOCK_RUN.created_at,
    finished_at: MOCK_RUN.finished_at,
  },
];
