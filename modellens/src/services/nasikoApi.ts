import type {
  ApiEnvelope,
  ApiMessageEnvelope,
  AuthSessionUser,
  CreateRunPayload,
  DatasetSummary,
  DatasetView,
  DataSourceMode,
  GitHubRepository,
  GitHubStatus,
  GitHubUserStatus,
  HarnessList,
  IntegrationHealth,
  LlmConfig,
  OpenAiProviderStatus,
  ProviderCatalog,
  RunSummary,
  RunView,
  SecretEntry,
} from '../types/nasiko';
import {
  MOCK_DATASET,
  MOCK_DATASET_SUMMARIES,
  MOCK_GITHUB_REPOS,
  MOCK_GITHUB_STATUS,
  MOCK_HARNESS_LIST,
  MOCK_LLM_CONFIGS,
  MOCK_OPENAI_MODELS,
  MOCK_RUN,
  MOCK_RUN_SUMMARIES,
  MOCK_SECRETS,
} from './mockData';

export interface NasikoDataBundle {
  dataset: DatasetView;
  datasets: DatasetSummary[];
  run: RunView;
  runs: RunSummary[];
  integration: IntegrationHealth;
}

const NASIKO_BASE_URL = 'http://localhost:8080';
const OPENAI_SECRET_NAME = 'OPENAI_API_KEY';

// In-memory demo state for mock mode only (never persists secrets to storage)
let mockSecretPresent = true;
let mockSecretUpdatedAt: string | null = MOCK_SECRETS[0].updated_at;
let mockSelectedOpenAiModel = MOCK_LLM_CONFIGS[0].model ?? 'gpt-4o-mini';
let mockConnectionTested = false;
let mockConnectionOk: boolean | null = null;
let mockConnectionMessage: string | null = null;

async function fetchJson<T>(path: string, init?: RequestInit): Promise<T> {
  const res = await fetch(path, {
    credentials: 'include',
    headers: {
      Accept: 'application/json',
      ...(init?.body ? { 'Content-Type': 'application/json' } : {}),
      ...init?.headers,
    },
    ...init,
  });

  if (!res.ok) {
    let detail = `HTTP ${res.status}`;
    try {
      const errBody = (await res.json()) as { error?: string; message?: string };
      detail = errBody.error || errBody.message || detail;
    } catch {
      const txt = await res.text().catch(() => '');
      if (txt) detail = txt;
    }
    throw new Error(`${detail} (${path})`);
  }
  if (res.status === 204) {
    return undefined as T;
  }
  return (await res.json()) as T;
}

export async function loginToNasiko(
  username: string,
  password: string
): Promise<AuthSessionUser> {
  const res = await fetchJson<{
    user_id: string;
    username: string;
    is_superuser?: boolean;
  }>('/api/auth/login', {
    method: 'POST',
    body: JSON.stringify({ username, password }),
  });
  return {
    id: res.user_id,
    username: res.username,
    is_superuser: res.is_superuser,
  };
}

const EMPTY_LIVE_DATASET: DatasetView = {
  id: 'no-dataset-yet',
  harness: 'claude',
  status: 'ready',
  repos: [],
  progress: { done: 0, total: 0 },
  outcomes: {},
  error: null,
  created_at: new Date().toISOString(),
  tasks: [],
  models: [],
};

const EMPTY_LIVE_RUN: RunView = {
  id: 'no-run-yet',
  dataset_id: 'no-dataset-yet',
  status: 'done',
  models: [],
  attempts: 0,
  progress: { done: 0, total: 0 },
  results: [],
  report: [],
  error: null,
  created_at: new Date().toISOString(),
  started_at: null,
  finished_at: null,
};

export async function loadNasikoData(mode: DataSourceMode): Promise<NasikoDataBundle> {
  if (mode === 'mock') {
    await new Promise((resolve) => setTimeout(resolve, 100));
    return {
      dataset: MOCK_DATASET,
      datasets: MOCK_DATASET_SUMMARIES,
      run: MOCK_RUN,
      runs: MOCK_RUN_SUMMARIES,
      integration: {
        nasikoServerConnected: false,
        nasikoServerUrl: NASIKO_BASE_URL,
        nasikoLatencyMs: null,
        authenticated: false,
        username: null,
        githubConfigured: MOCK_GITHUB_STATUS.configured,
        githubConnected: MOCK_HARNESS_LIST.github_connected,
        githubLogin: 'nasiko-demo',
        chatHistoryEnabled: MOCK_HARNESS_LIST.chat_history,
        runnerAvailable: MOCK_HARNESS_LIST.runner_available,
        harnesses: MOCK_HARNESS_LIST.harnesses,
        lastSyncAt: MOCK_HARNESS_LIST.harnesses[0]?.last_synced_at ?? new Date().toISOString(),
        sourceMode: 'mock',
      },
    };
  }

  const health = await checkLiveIntegrationHealth();
  if (!health.nasikoServerConnected) {
    throw new Error(
      `Nasiko server at ${NASIKO_BASE_URL} is currently offline or still building. Try again once Docker finishes or switch to Demo Mode.`
    );
  }
  if (!health.authenticated) {
    return {
      dataset: EMPTY_LIVE_DATASET,
      datasets: [],
      run: EMPTY_LIVE_RUN,
      runs: [],
      integration: health,
    };
  }

  const [datasetsEnv, runsEnv] = await Promise.all([
    fetchJson<ApiEnvelope<DatasetSummary[]>>('/api/evals/datasets'),
    fetchJson<ApiEnvelope<RunSummary[]>>('/api/evals/runs'),
  ]);

  const datasets = datasetsEnv.data;
  const runs = runsEnv.data;

  if (datasets.length === 0 || runs.length === 0) {
    let loadedDataset = EMPTY_LIVE_DATASET;
    if (datasets.length > 0) {
      const dsEnv = await fetchJson<ApiEnvelope<DatasetView>>(
        `/api/evals/datasets/${datasets[0].id}`
      ).catch(() => null);
      if (dsEnv) loadedDataset = dsEnv.data;
    }
    return {
      dataset: loadedDataset,
      datasets,
      run: EMPTY_LIVE_RUN,
      runs,
      integration: health,
    };
  }

  const latestRunSummary = runs[0];
  const [datasetEnv, runEnv] = await Promise.all([
    fetchJson<ApiEnvelope<DatasetView>>(`/api/evals/datasets/${latestRunSummary.dataset_id}`),
    fetchJson<ApiEnvelope<RunView>>(`/api/evals/runs/${latestRunSummary.id}`),
  ]);

  return {
    dataset: datasetEnv.data,
    datasets,
    run: runEnv.data,
    runs,
    integration: health,
  };
}

export async function checkLiveIntegrationHealth(): Promise<IntegrationHealth> {
  const t0 = performance.now();
  let nasikoServerConnected = false;
  let nasikoLatencyMs: number | null = null;

  try {
    const res = await fetch('/health', { credentials: 'include' });
    nasikoServerConnected = res.ok;
    nasikoLatencyMs = Math.round(performance.now() - t0);
  } catch {
    nasikoServerConnected = false;
  }

  let githubConfigured = false;
  if (nasikoServerConnected) {
    try {
      const gh = await fetchJson<GitHubStatus>('/api/auth/github/status');
      githubConfigured = gh.configured;
    } catch {
      githubConfigured = false;
    }
  }

  let authenticated = false;
  let username: string | null = null;
  if (nasikoServerConnected) {
    try {
      const me = await fetchJson<AuthSessionUser>('/api/users/me');
      authenticated = true;
      username = me.username;
    } catch {
      authenticated = false;
    }
  }

  let harnesses: HarnessList | null = null;
  let githubUser: GitHubUserStatus | null = null;
  if (nasikoServerConnected && authenticated) {
    const [hRes, ghUserRes] = await Promise.all([
      fetchJson<ApiEnvelope<HarnessList>>('/api/evals/harnesses').catch(() => null),
      fetchJson<GitHubUserStatus>('/api/github/user').catch(() => null),
    ]);
    harnesses = hRes?.data ?? null;
    githubUser = ghUserRes;
  }

  return {
    nasikoServerConnected,
    nasikoServerUrl: NASIKO_BASE_URL,
    nasikoLatencyMs,
    authenticated,
    username,
    githubConfigured,
    githubConnected: githubUser?.connected ?? harnesses?.github_connected ?? false,
    githubLogin: githubUser?.login ?? null,
    chatHistoryEnabled: harnesses?.chat_history ?? false,
    runnerAvailable: harnesses?.runner_available ?? false,
    harnesses: harnesses?.harnesses ?? [],
    lastSyncAt: harnesses?.harnesses[0]?.last_synced_at ?? new Date().toISOString(),
    sourceMode: nasikoServerConnected ? 'live' : 'mock',
  };
}

export async function getOpenAiProviderStatus(
  mode: DataSourceMode
): Promise<OpenAiProviderStatus> {
  if (mode === 'mock') {
    return {
      secretStored: mockSecretPresent,
      secretName: OPENAI_SECRET_NAME,
      secretUpdatedAt: mockSecretUpdatedAt,
      activeConfig: mockSecretPresent
        ? { ...MOCK_LLM_CONFIGS[0], model: mockSelectedOpenAiModel, pinned_model: mockSelectedOpenAiModel }
        : null,
      selectedModel: mockSelectedOpenAiModel,
      availableModels: MOCK_OPENAI_MODELS,
      connectionTested: mockConnectionTested,
      connectionOk: mockConnectionOk,
      connectionMessage: mockConnectionMessage,
    };
  }

  const [secretsEnv, configsEnv, providersEnv] = await Promise.all([
    fetchJson<ApiMessageEnvelope<SecretEntry[]>>('/api/secrets'),
    fetchJson<ApiMessageEnvelope<LlmConfig[]>>('/api/llm-configs'),
    fetchJson<ApiMessageEnvelope<ProviderCatalog[]>>('/api/llm-router/providers'),
  ]);

  const openaiSecret = secretsEnv.data.find((s) => s.name === OPENAI_SECRET_NAME) ?? null;
  const openaiConfig =
    configsEnv.data.find((c) => c.provider === 'openai' && c.is_default) ??
    configsEnv.data.find((c) => c.provider === 'openai') ??
    null;
  const openaiCatalog = providersEnv.data.find((p) => p.provider === 'openai');

  return {
    secretStored: openaiSecret !== null,
    secretName: OPENAI_SECRET_NAME,
    secretUpdatedAt: openaiSecret?.updated_at ?? null,
    activeConfig: openaiConfig,
    selectedModel: openaiConfig?.model ?? 'gpt-4o-mini',
    availableModels: openaiCatalog?.models ?? MOCK_OPENAI_MODELS,
    connectionTested: false,
    connectionOk: openaiSecret !== null || openaiConfig !== null ? true : null,
    connectionMessage:
      openaiSecret !== null
        ? 'Encrypted OpenAI secret stored in Nasiko user_secrets.'
        : 'No per-user OpenAI secret stored (platform fallback may still be configured in backend .env).',
  };
}

export async function saveOpenAiApiKey(
  mode: DataSourceMode,
  apiKey: string,
  selectedModel: string,
  existingConfigId?: string | null
): Promise<OpenAiProviderStatus> {
  const trimmed = apiKey.trim();
  if (!trimmed.startsWith('sk-')) {
    throw new Error('OpenAI API keys must start with "sk-".');
  }

  if (mode === 'mock') {
    await new Promise((resolve) => setTimeout(resolve, 250));
    mockSecretPresent = true;
    mockSecretUpdatedAt = new Date().toISOString();
    mockSelectedOpenAiModel = selectedModel;
    mockConnectionTested = true;
    mockConnectionOk = true;
    mockConnectionMessage =
      '[Demo Mode] Simulated encrypted save to /api/secrets (OPENAI_API_KEY) and /api/llm-configs. Switch to Live Mode when Nasiko backend is online.';
    return getOpenAiProviderStatus('mock');
  }

  // 1. Store key encrypted server-side via Nasiko's AES-256-GCM secret store
  await fetchJson<ApiMessageEnvelope<SecretEntry>>('/api/secrets', {
    method: 'POST',
    body: JSON.stringify({
      name: OPENAI_SECRET_NAME,
      value: trimmed,
    }),
  });

  // 2. Bind or create an OpenAI LLM config referencing OPENAI_API_KEY (without exposing key)
  if (existingConfigId) {
    await fetchJson<ApiMessageEnvelope<LlmConfig>>(`/api/llm-configs/${existingConfigId}`, {
      method: 'PATCH',
      body: JSON.stringify({
        model: selectedModel,
        pinned: true,
        pinned_model: selectedModel,
        api_key_secret_name: OPENAI_SECRET_NAME,
      }),
    });
  } else {
    await fetchJson<ApiMessageEnvelope<LlmConfig>>('/api/llm-configs', {
      method: 'POST',
      body: JSON.stringify({
        name: `openai-${selectedModel}`,
        provider: 'openai',
        model: selectedModel,
        api_key_secret_name: OPENAI_SECRET_NAME,
        pinned: true,
        pinned_model: selectedModel,
        is_default: true,
      }),
    });
  }

  return getOpenAiProviderStatus('live');
}

export async function testOpenAiConnection(
  mode: DataSourceMode,
  selectedModel: string,
  unsavedKeyInput?: string
): Promise<{ ok: boolean; message: string; models?: string[] }> {
  if (mode === 'mock') {
    await new Promise((resolve) => setTimeout(resolve, 350));
    if (unsavedKeyInput && !unsavedKeyInput.trim().startsWith('sk-')) {
      mockConnectionTested = true;
      mockConnectionOk = false;
      mockConnectionMessage = '[Demo Mode] Invalid key format: expected key starting with "sk-".';
      return { ok: false, message: mockConnectionMessage };
    }
    mockConnectionTested = true;
    mockConnectionOk = true;
    mockConnectionMessage = `[Demo Mode] Simulated verification through Nasiko LLM Router for model ${selectedModel}.`;
    return {
      ok: true,
      message: mockConnectionMessage,
      models: MOCK_OPENAI_MODELS.map((m) => m.model),
    };
  }

  // All model verification goes through Nasiko's backend — NEVER directly from browser to OpenAI!
  if (unsavedKeyInput && unsavedKeyInput.trim().length > 0) {
    const res = await fetchJson<
      ApiMessageEnvelope<{ chat_ok: boolean; chat_error?: string; models: string[] }>
    >('/api/custom-providers/test', {
      method: 'POST',
      body: JSON.stringify({
        base_url: 'https://api.openai.com/v1',
        api_key: unsavedKeyInput.trim(),
        kind: 'openai',
        model: selectedModel,
      }),
    });
    if (res.data.chat_ok) {
      return {
        ok: true,
        message: `Verified via Nasiko backend for ${selectedModel} (${res.data.models.length} models served).`,
        models: res.data.models,
      };
    }
    return {
      ok: false,
      message: res.data.chat_error || 'Nasiko backend verification failed for this key.',
      models: res.data.models,
    };
  }

  // Key is already encrypted server-side: verify secret + LLM router provider catalog
  const status = await getOpenAiProviderStatus('live');
  if (!status.secretStored && !status.activeConfig) {
    return {
      ok: false,
      message: 'No OpenAI key stored in user_secrets and no OpenAI LLM config exists.',
    };
  }
  const hasModel = status.availableModels.some((m) => m.model === selectedModel);
  return {
    ok: true,
    message: hasModel
      ? `Encrypted key present in Nasiko and model ${selectedModel} is active in LLM Router.`
      : `Encrypted key present in Nasiko (${status.availableModels.length} OpenAI models cataloged).`,
    models: status.availableModels.map((m) => m.model),
  };
}

export async function removeOpenAiApiKey(
  mode: DataSourceMode,
  existingConfigId?: string | null
): Promise<OpenAiProviderStatus> {
  if (mode === 'mock') {
    await new Promise((resolve) => setTimeout(resolve, 200));
    mockSecretPresent = false;
    mockSecretUpdatedAt = null;
    mockConnectionTested = false;
    mockConnectionOk = null;
    mockConnectionMessage = '[Demo Mode] Removed encrypted OPENAI_API_KEY.';
    return getOpenAiProviderStatus('mock');
  }

  await fetchJson<unknown>(`/api/secrets/${OPENAI_SECRET_NAME}`, {
    method: 'DELETE',
  }).catch(() => undefined);

  if (existingConfigId) {
    await fetchJson<unknown>(`/api/llm-configs/${existingConfigId}`, {
      method: 'DELETE',
    }).catch(() => undefined);
  }

  return getOpenAiProviderStatus('live');
}

export async function updateOpenAiSelectedModel(
  mode: DataSourceMode,
  configId: string,
  model: string
): Promise<OpenAiProviderStatus> {
  if (mode === 'mock') {
    mockSelectedOpenAiModel = model;
    return getOpenAiProviderStatus('mock');
  }

  await fetchJson<ApiMessageEnvelope<LlmConfig>>(`/api/llm-configs/${configId}`, {
    method: 'PATCH',
    body: JSON.stringify({
      model,
      pinned: true,
      pinned_model: model,
    }),
  });
  return getOpenAiProviderStatus('live');
}

export async function fetchGitHubRepositories(
  mode: DataSourceMode
): Promise<GitHubRepository[]> {
  if (mode === 'mock') {
    return MOCK_GITHUB_REPOS;
  }
  const res = await fetchJson<{ repositories: GitHubRepository[]; total: number }>(
    '/api/github/repositories'
  );
  return res.repositories;
}

export async function startGitHubOAuthLogin(): Promise<string> {
  const res = await fetchJson<{ auth_url: string }>('/api/github/login');
  return res.auth_url;
}

export async function startEvaluationRun(
  mode: DataSourceMode,
  datasetId: string,
  payload: CreateRunPayload
): Promise<RunView> {
  if (mode === 'mock') {
    const models = MOCK_RUN.models.filter((m) => payload.model_ids.includes(m.id));
    const totalAttempts = payload.task_ids.length * models.length * (payload.attempts ?? 1);
    return {
      id: `run-demo-${Date.now()}`,
      dataset_id: datasetId,
      status: 'running',
      models,
      attempts: totalAttempts,
      progress: { done: 0, total: totalAttempts },
      results: [],
      report: null,
      error: null,
      created_at: new Date().toISOString(),
      started_at: new Date().toISOString(),
      finished_at: null,
    };
  }

  const env = await fetchJson<ApiEnvelope<RunView>>(
    `/api/evals/datasets/${datasetId}/runs`,
    {
      method: 'POST',
      body: JSON.stringify(payload),
    }
  );
  return env.data;
}

export async function pollEvaluationRun(
  mode: DataSourceMode,
  runId: string
): Promise<RunView> {
  if (mode === 'mock') {
    return MOCK_RUN;
  }
  const env = await fetchJson<ApiEnvelope<RunView>>(`/api/evals/runs/${runId}`);
  return env.data;
}
