// Exact TypeScript contracts matching Nasiko's backend:
// - server/src/evals/api.rs
// - server/src/evals/mod.rs
// - evals/src/report.rs
// - evals/src/cost.rs
// - server/src/github.rs
// - server/src/secrets/routes.rs
// - server/src/llm_configs.rs
// - server/src/llm_router/providers.rs
// - server/src/auth/login.rs

export interface ApiEnvelope<T> {
  data: T;
}

export interface ApiMessageEnvelope<T> {
  data: T;
  status_code: number;
  message: string;
}

export interface ApiErrorResponse {
  error: string;
  code?: string;
}

export interface Harness {
  id: string;
  name: string;
  session_count: number;
  last_synced_at?: string | null;
}

// GET /api/evals/harnesses
export interface HarnessList {
  harnesses: Harness[];
  github_connected: boolean;
  chat_history: boolean;
  runner_available: boolean;
}

// GET /api/auth/github/status
export interface GitHubStatus {
  configured: boolean;
}

// GET /api/github/user
export interface GitHubUserStatus {
  connected: boolean;
  valid?: boolean;
  login?: string | null;
}

// GET /api/github/repositories
export interface GitHubRepository {
  id?: number;
  name: string;
  full_name: string;
  private?: boolean;
  default_branch?: string;
  description?: string | null;
}

// GET /api/secrets
export interface SecretEntry {
  id: string;
  name: string;
  created_at: string;
  updated_at: string;
}

// GET /api/llm-configs
export interface LlmConfig {
  id: string;
  name: string;
  provider: string;
  model: string | null;
  fallback_models: string[];
  temperature: number | null;
  max_tokens: number | null;
  api_key_secret_name: string | null;
  pinned: boolean;
  pinned_model: string | null;
  tier1_model: string | null;
  tier2_model: string | null;
  tier3_model: string | null;
  is_default: boolean;
  created_at: string;
  updated_at: string;
}

// GET /api/llm-router/providers
export interface ProviderModelEntry {
  model: string;
  input_price_per_1m: number | null;
  output_price_per_1m: number | null;
  cache_creation_price_per_1m: number | null;
  cache_read_price_per_1m: number | null;
  currency: string | null;
  pricing_available: boolean;
}

export interface ProviderCatalog {
  provider: string;
  provider_id?: string;
  display_name?: string;
  models: ProviderModelEntry[];
}

// POST /api/auth/login
export interface AuthSessionUser {
  id: string;
  username: string;
  is_superuser?: boolean;
}

export interface Progress {
  done: number;
  total: number;
}

export interface OriginalView {
  model: string;
  cost_usd: number | null;
  latency_ms: number | null;
}

export interface TaskView {
  id: string;
  session_id: string;
  repo: string;
  title: string;
  status: 'candidate' | 'reproducible' | 'verified' | 'rejected';
  stage: 'rewrite' | 'build' | 'screen' | 'review' | 'done';
  difficulty: 'easy' | 'medium' | 'hard' | null;
  fail_to_pass: number;
  pass_to_pass: number;
  reject_reason: string | null;
  reviewable: boolean;
  original: OriginalView;
}

export interface ModelView {
  id: string;
  name: string;
  provider: string;
  model: string | null;
  used: boolean;
}

// GET /api/evals/datasets/{id}
export interface DatasetView {
  id: string;
  harness: string;
  status: 'harvesting' | 'preparing' | 'ready' | 'failed';
  repos: string[];
  progress: Progress;
  outcomes: Record<string, string>;
  error: string | null;
  created_at: string;
  tasks: TaskView[];
  models: ModelView[];
}

export interface DatasetSummary {
  id: string;
  harness: string;
  status: string;
  task_count: number;
  created_at: string;
}

export interface RunModel {
  id: string;
  name: string;
  provider: string;
  model: string | null;
  is_control?: boolean;
  builder: boolean;
}

// evals/src/report.rs -> Rate
export interface Rate {
  value: number; // 0.0 to 1.0
  low95: number;
  high95: number;
  n: number;
}

// evals/src/report.rs -> ModelSummary
export interface ModelSummary {
  model: string;
  is_control: boolean;
  attempts: number;
  resolved: Rate;
  match_rate: Rate | null;
  cost_usd: number;
  cost_per_resolved: number | null;
  saving_vs_control: number | null;
  saving_vs_original: number | null;
  by_level: Record<string, Rate>;
  failures: Record<string, number>;
  unpriced_attempts: number;
}

// server/src/evals/api.rs -> ResultView
export interface ResultView {
  attempt_id: string;
  task_id: string;
  model_id: string;
  attempt: number;
  status: 'pending' | 'running' | 'done' | 'failed' | 'cancelled';
  score: number | null;
  resolved: boolean | null;
  cost_usd: number | null;
  latency_ms: number | null;
  failure: string | null;
  builder: boolean;
  error: string | null;
}

// GET /api/evals/runs/{id}
export interface RunView {
  id: string;
  dataset_id: string;
  status: 'queued' | 'running' | 'finalizing' | 'done' | 'failed' | 'cancelled';
  models: RunModel[];
  attempts: number;
  progress: Progress;
  results: ResultView[];
  report: ModelSummary[] | null;
  error: string | null;
  created_at: string;
  started_at: string | null;
  finished_at: string | null;
}

export interface RunSummary {
  id: string;
  dataset_id: string;
  harness: string;
  status: string;
  models: RunModel[];
  created_at: string;
  finished_at: string | null;
}

export interface CreateRunPayload {
  task_ids: string[];
  model_ids: string[];
  attempts?: number;
}

// ─── ModelLens Derived Analytics & State Types ───────────────────────────────

export type DataSourceMode = 'mock' | 'live';

export interface ModelComparisonRow {
  modelId: string;
  modelName: string;
  provider: string;
  isControl: boolean;
  attempts: number;
  resolvedCount: number;
  failedCount: number;
  resolvedRate: number; // 0..1
  low95: number;
  high95: number;
  confidenceLabel: 'high' | 'moderate' | 'low';
  totalCostUsd: number;
  costPerTaskUsd: number;
  costPerResolvedUsd: number | null;
  avgExecutionTimeSec: number;
  savingVsControlPct: number | null;
  matchRate: number | null;
  failures: Record<string, number>;
  insufficientData: boolean;
}

export interface ExplorerRow {
  attemptId: string;
  taskId: string;
  taskName: string;
  repository: string;
  difficulty: string;
  modelName: string;
  provider: string;
  status: string;
  resolved: boolean | null;
  score: number | null;
  failToPass: number;
  passToPass: number;
  failureReason: string | null;
  actualRouterCostUsd: number | null;
  latencySec: number | null;
  isControl: boolean;
}

export type SafetyGateStatus = 'approved' | 'blocked' | 'insufficient_evidence';

export interface SafetyGateEvaluation {
  status: SafetyGateStatus;
  controlModel: string;
  candidateModel: string;
  controlResolvedRate: number;
  candidateResolvedRate: number;
  degradationPct: number;
  maxAllowedDegradationPct: number;
  costSavingsPct: number | null;
  sampleSize: number;
  minRequiredSamples: number;
  confidenceWidth: number;
  reasons: string[];
}

export interface RecommendationResult {
  recommendedModel: ModelComparisonRow | null;
  controlModel: ModelComparisonRow | null;
  confidenceLevel: 'high' | 'moderate' | 'low';
  confidenceScorePct: number;
  projectedMonthlySavingsUsd: number;
  warnings: string[];
  summaryText: string;
  candidates: Array<{
    model: ModelComparisonRow;
    score: number;
    confidenceLabel: 'high' | 'moderate' | 'low';
    insufficientData: boolean;
    warning: string | null;
  }>;
}

export interface OpenAiProviderStatus {
  secretStored: boolean;
  secretName: string;
  secretUpdatedAt: string | null;
  activeConfig: LlmConfig | null;
  selectedModel: string;
  availableModels: ProviderModelEntry[];
  connectionTested: boolean;
  connectionOk: boolean | null;
  connectionMessage: string | null;
}

export interface IntegrationHealth {
  nasikoServerConnected: boolean;
  nasikoServerUrl: string;
  nasikoLatencyMs: number | null;
  authenticated: boolean;
  username: string | null;
  githubConfigured: boolean;
  githubConnected: boolean;
  githubLogin: string | null;
  chatHistoryEnabled: boolean;
  runnerAvailable: boolean;
  harnesses: Harness[];
  lastSyncAt: string;
  sourceMode: DataSourceMode;
}
