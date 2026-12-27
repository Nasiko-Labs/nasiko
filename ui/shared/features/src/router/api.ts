/**
 * LLM router queries and mutations (plan §4, §7), keys under `['router']`.
 * - Per-agent routing reads fan out through the router's own limiter (eng #4): no server batch read exists (R-L13).
 *   They stay fresh for the router's cache window and don't refetch on focus; list queries do refetch on focus
 *   (the app default is off), so a config changed in another tab shows up here.
 * - Each multi-step routing write runs in ONE mutationFn (eng #2), so closing the sheet or remounting the page
 *   can't abandon step 2. Results are always re-read, never written into the cache optimistically.
 * - Key-bearing mutations keep nothing: gcTime 0 and reset after settle (eng #5).
 */
import { productEvent } from '@nasiko/app-core/analytics'
import {
  useMutation,
  useQueries,
  useQuery,
  useQueryClient,
  type Query,
  type QueryClient,
  type UseQueryResult,
} from '@tanstack/react-query'
import { useCallback, useEffect, useRef } from 'react'
import { createLimiter } from '@nasiko/features/observability/limiter'
import { providersQuery } from '@nasiko/features/tokenops/api'
import { apiData, apiFetch, ApiError, withQuery } from '@nasiko/data-access/client'
import { requestPlan, type RoutingState, type RowRead, type Step } from './routing'
import {
  LIST_STALE_MS,
  ROUTING_READ_CONCURRENCY,
  ROUTING_STALE_MS,
  SPEND_DAYS,
  SPEND_LIMIT,
  SPEND_STALE_MS,
} from './tuning'
import type {
  AgentRouting,
  AgentUsage,
  CreateConfigBody,
  CreateCustomProviderBody,
  CustomProvider,
  LlmConfig,
  ModelMapping,
  MyLlmConfig,
  SecretEntry,
  TestCustomProviderBody,
  TestCustomProviderResult,
  UpdateConfigBody,
  UpdateCustomProviderBody,
} from './types'

export const routerKeys = {
  configs: ['router', 'configs'] as const,
  agent: (id: string) => ['router', 'agent', id] as const,
  agents: ['router', 'agent'] as const,
  // Not under `agents`: those keys' predicates read their data as `AgentRouting`.
  mine: (id: string) => ['router', 'mine', id] as const,
  secrets: ['router', 'secrets'] as const,
  registry: ['router', 'registry'] as const,
  custom: ['router', 'custom'] as const,
  usage: ['router', 'usage'] as const,
}

// R-L13: one request per agent until a batch read exists; this page's own limiter, not observability's.
const routerLimiter = createLimiter(ROUTING_READ_CONCURRENCY)

const list = { staleTime: LIST_STALE_MS, refetchOnWindowFocus: true } as const

export const configsQuery = {
  queryKey: routerKeys.configs,
  queryFn: ({ signal }: { signal: AbortSignal }) =>
    apiData<LlmConfig[]>('/api/llm-configs', { signal }),
  ...list,
}

/** The route's preload prefetch: the configs list. */
export const prefetchRouter = (client: QueryClient) => void client.prefetchQuery(configsQuery)

export function useConfigs(enabled = true) {
  return useQuery({ ...configsQuery, enabled })
}

/**
 * Row reads don't refetch on focus, so when a focus refetch of the configs list shows a config changed elsewhere
 * (edited, or the default moved), re-read the rows it resolves for. The page's own writes already did.
 */
export function useRowsFollowConfigs(configs: LlmConfig[] | undefined) {
  const qc = useQueryClient()
  const last = useRef<Map<string, string> | null>(null)
  useEffect(() => {
    if (!configs) return
    const now = new Map(configs.map((c) => [c.id, `${c.updated_at}:${c.is_default}`]))
    const prev = last.current
    last.current = now
    if (!prev) return
    const changed = new Set(
      [...now.keys(), ...prev.keys()].filter((id) => now.get(id) !== prev.get(id)),
    )
    if (!changed.size) return
    const defaultMoved = [...changed].some(
      (id) => now.get(id)?.endsWith(':true') || prev.get(id)?.endsWith(':true'),
    )
    void qc.invalidateQueries({
      queryKey: routerKeys.agents,
      predicate: (q) => {
        const r = q.state.data as AgentRouting | undefined
        return (
          !r ||
          changed.has(r.llm_config?.id ?? '') ||
          changed.has(r.llm_config_id ?? '') ||
          (defaultMoved && r.source !== 'attached')
        )
      },
    })
  }, [configs, qc])
}

export function useSecrets() {
  return useQuery({
    queryKey: routerKeys.secrets,
    queryFn: ({ signal }) => apiData<SecretEntry[]>('/api/secrets', { signal }),
    ...list,
  })
}

export function useRegistry() {
  return useQuery({
    queryKey: routerKeys.registry,
    queryFn: ({ signal }) => apiData<ModelMapping[]>('/api/model-registry', { signal }),
    ...list,
  })
}

export function useCustomProviders() {
  return useQuery({
    queryKey: routerKeys.custom,
    queryFn: ({ signal }) => apiData<CustomProvider[]>('/api/custom-providers', { signal }),
    ...list,
  })
}

/**
 * `GET /api/custom-providers?scope=managed`: every provider the caller manages, for the Providers page's All providers
 * view (workspace managers only, 403 otherwise). Configs keep the default list: no one routes through a member's provider.
 */
export function useManagedCustomProviders(enabled: boolean) {
  return useQuery({
    queryKey: [...routerKeys.custom, 'managed'],
    queryFn: ({ signal }) =>
      apiData<CustomProvider[]>('/api/custom-providers?scope=managed', { signal }),
    ...list,
    enabled,
  })
}

/** The provider catalog, shared with TokenOps (same key and type), refetched on focus here. */
export function useCatalog(enabled = true) {
  return useQuery({ ...providersQuery, enabled, refetchOnWindowFocus: true })
}

/** Router-metered spend per agent for the last 30 days (E1): one request, never offset paging. */
export function useUsageByAgent(enabled: boolean) {
  const path = withQuery('/api/usage/by-agent', { days: SPEND_DAYS, limit: SPEND_LIMIT })
  return useQuery({
    queryKey: routerKeys.usage,
    queryFn: async ({ signal }) => {
      const body = await apiFetch<{ data?: AgentUsage[] }>(path, { signal })
      if (!body || !Array.isArray(body.data))
        throw new ApiError(200, body, path, `GET ${path} → unexpected response (no data array)`)
      return body.data
    },
    enabled,
    staleTime: SPEND_STALE_MS,
    refetchOnWindowFocus: false,
  })
}

/** One agent's routing read, as query options (the budget levers read it fresh before a pin, eng D4). */
export const routingQuery = (id: string) => ({
  queryKey: routerKeys.agent(id),
  queryFn: ({ signal }: { signal: AbortSignal }) =>
    routerLimiter(signal, () => apiData<AgentRouting>(`/api/agents/${id}/llm-config`, { signal })),
  staleTime: ROUTING_STALE_MS,
  refetchOnWindowFocus: false,
})

/** The viewer's own config choice on an agent they do not own (the owner gets 400). */
export const mineQuery = (id: string) => ({
  queryKey: routerKeys.mine(id),
  queryFn: ({ signal }: { signal: AbortSignal }) =>
    routerLimiter(signal, () =>
      apiData<MyLlmConfig>(`/api/agents/${id}/my-llm-config`, { signal }),
    ),
  staleTime: ROUTING_STALE_MS,
  refetchOnWindowFocus: false,
})

/** PUT a config for a shared agent, or DELETE with `null`; pending until the row's re-read lands (no flicker back). */
export function useSetMyConfig(agentId: string) {
  const qc = useQueryClient()
  const path = `/api/agents/${agentId}/my-llm-config`
  return useMutation({
    mutationFn: (configId: string | null) =>
      configId
        ? apiData<MyLlmConfig>(path, {
            method: 'PUT',
            headers: json,
            body: JSON.stringify({ llm_config_id: configId }),
          })
        : // DELETE answers `data: null`, which apiData rejects: read it with apiFetch.
          apiFetch<unknown>(path, { method: 'DELETE' }),
    onSettled: () => qc.invalidateQueries({ queryKey: routerKeys.mine(agentId) }),
  })
}

/**
 * The routing sheet's read: always re-fetched when the sheet opens, since row reads don't refetch on focus and a
 * plan built on a stale `current` could undo a change made in another tab or the CLI.
 */
export function useFreshAgentRouting(id: string) {
  return useQuery({ ...routingQuery(id), refetchOnMount: 'always' })
}

/** One agent's configured routing (the agent card). `enabled` must already hold the owner/superuser gate (eng #9). */
export function useAgentRouting(id: string, enabled: boolean) {
  return useQuery({ ...routingQuery(id), enabled })
}

const toRowReads = (results: UseQueryResult<AgentRouting>[]): RowRead[] =>
  results.map((q) =>
    q.data
      ? { state: 'ok', routing: q.data }
      : q.isError
        ? { state: 'error' }
        : { state: 'pending' },
  )

/** Every owned agent's routing, as row reads (pending / error / ok), in the ids' order. */
export function useRowReads(ids: readonly string[]) {
  const qc = useQueryClient()
  // A module-level `combine` re-runs only when a query's result changes (an inline one runs every render).
  const reads = useQueries({ queries: ids.map((id) => routingQuery(id)), combine: toRowReads })
  const retry = useCallback(
    (id: string) => void qc.refetchQueries({ queryKey: routerKeys.agent(id), exact: true }),
    [qc],
  )
  return { reads, retry }
}

// ─── config mutations ───────────────────────────────────────────────────────

/** Agent rows whose resolved config is this one (or the default, whose agents change with it). */
const touchesConfig = (configId: string, includeDefault: boolean) => (q: Query) => {
  const r = q.state.data as AgentRouting | undefined
  return (
    !r ||
    r.llm_config?.id === configId ||
    r.llm_config_id === configId ||
    (includeDefault && r.source !== 'attached')
  )
}

function afterConfigWrite(qc: QueryClient, configId: string | undefined, includeDefault: boolean) {
  void qc.invalidateQueries({ queryKey: routerKeys.configs })
  void qc.invalidateQueries({
    queryKey: routerKeys.agents,
    predicate: configId ? touchesConfig(configId, includeDefault) : undefined,
  })
}

export type SaveConfig =
  | { mode: 'create'; body: CreateConfigBody }
  | { mode: 'update'; id: string; body: UpdateConfigBody; wasDefault: boolean }

/** Create or update a config. It may carry a key, so the mutation keeps no variables around (eng #5). */
export function useSaveConfig() {
  const qc = useQueryClient()
  return useMutation({
    mutationFn: (v: SaveConfig) =>
      v.mode === 'create'
        ? apiData<LlmConfig>('/api/llm-configs', {
            method: 'POST',
            headers: json,
            body: JSON.stringify(v.body),
          })
        : apiData<LlmConfig>(`/api/llm-configs/${v.id}`, {
            method: 'PATCH',
            headers: json,
            body: JSON.stringify(v.body),
          }),
    gcTime: 0,
    onSuccess: (_data, v) => {
      if (v.body.secret_value) productEvent('llm_key_saved', { mode: v.mode, kind: 'config' })
    },
    onSettled: (data, _err, v) => {
      const hadKey = !!v.body.secret_value
      afterConfigWrite(
        qc,
        data?.id ?? (v.mode === 'update' ? v.id : undefined),
        v.mode === 'create' ? !!v.body.is_default : v.wasDefault,
      )
      // ensure_secret runs before the config write, so a failed save may still have stored the key (eng #6).
      if (hadKey) void qc.invalidateQueries({ queryKey: routerKeys.secrets })
    },
  })
}

export function useDeleteConfig() {
  const qc = useQueryClient()
  return useMutation({
    // DELETE answers `data: null`, which apiData rejects: read it with apiFetch.
    mutationFn: (c: LlmConfig) =>
      apiFetch<unknown>(`/api/llm-configs/${c.id}`, { method: 'DELETE' }),
    onSettled: (_d, _e, c) => afterConfigWrite(qc, c.id, c.is_default),
  })
}

export function useSetDefault() {
  const qc = useQueryClient()
  return useMutation({
    mutationFn: ({ config, on }: { config: LlmConfig; on: boolean }) =>
      apiData<LlmConfig>(`/api/llm-configs/${config.id}/default`, {
        method: on ? 'POST' : 'DELETE',
      }),
    // Every row on a default (old or new) changes.
    onSettled: () => afterConfigWrite(qc, undefined, true),
  })
}

// ─── agent routing: one mutationFn per plan (eng #2) ───────────────────────

export interface PlanOutcome {
  saved: Step[]
  failed?: { step: Step; error: unknown }
  /** The PATCH response: `LlmConfigUpdateResponse` has no `inbound_format`. */
  after?: Omit<AgentRouting, 'inbound_format'>
}

/**
 * Run `requestPlan(current, desired)` as sequential PATCHes. A step that fails stops the plan and is reported with
 * what was saved before it; a 401 is rethrown so the app's session handler still runs. The agent's row is re-read
 * afterwards either way (a failed step may have written part of the change: the server isn't atomic, R-L9).
 */
export function useRoutingPlan(agentId: string, onOutcome?: (out: PlanOutcome) => void) {
  const qc = useQueryClient()
  return useMutation({
    mutationFn: async ({
      current,
      desired,
    }: {
      current: RoutingState
      desired: RoutingState
    }): Promise<PlanOutcome> => {
      const steps = requestPlan(current, desired)
      const saved: Step[] = []
      let after: PlanOutcome['after']
      for (const step of steps) {
        try {
          after = await apiData<NonNullable<PlanOutcome['after']>>(
            `/api/agents/${agentId}/llm-config`,
            { method: 'PATCH', headers: json, body: JSON.stringify(step.body) },
          )
          saved.push(step)
        } catch (error) {
          if (error instanceof ApiError && error.status === 401) throw error
          return { saved, failed: { step, error }, after }
        }
      }
      return { saved, after }
    },
    // Hook-level, so it still runs when the sheet closes mid-plan (a per-call callback would die with it).
    onSuccess: (out) => onOutcome?.(out),
    onSettled: () => {
      void qc.invalidateQueries({ queryKey: routerKeys.agent(agentId) })
      void qc.invalidateQueries({ queryKey: routerKeys.configs })
    },
  })
}

/**
 * One config for several agents (`PATCH /api/agents/llm-config`): one write, so every agent changes or none does.
 * An agent of the viewer's own gets the config attached (which removes its override, like the single-agent attach);
 * one shared with them gets it as the viewer's own choice. `configId: null` clears both: their agent follows their
 * default, and their choice for a shared one is dropped.
 */
export function useBatchAttach() {
  const qc = useQueryClient()
  return useMutation({
    mutationFn: ({
      agentIds,
      configId,
    }: {
      agentIds: readonly string[]
      configId: string | null
    }) =>
      apiData<{ agent_ids: string[]; shared_agent_ids: string[]; llm_config_id: string | null }>(
        '/api/agents/llm-config',
        {
          method: 'PATCH',
          headers: json,
          body: JSON.stringify({ agent_ids: agentIds, llm_config_id: configId }),
        },
      ),
    onSettled: (_data, _error, { agentIds }) => {
      // An id is one or the other; the key that isn't its own matches no query.
      for (const id of agentIds) {
        void qc.invalidateQueries({ queryKey: routerKeys.agent(id) })
        void qc.invalidateQueries({ queryKey: routerKeys.mine(id) })
      }
      void qc.invalidateQueries({ queryKey: routerKeys.configs })
    },
  })
}

// ─── custom providers (superuser) ───────────────────────────────────────────

/** A custom-provider write changes both the provider list and the catalog it feeds. */
function afterCustomWrite(qc: QueryClient) {
  void qc.invalidateQueries({ queryKey: routerKeys.custom })
  void qc.invalidateQueries({ queryKey: providersQuery.queryKey })
}

/**
 * `CreateRequest` has no `default_model` (nasiko-cloud-rs 4d57453c; serde drops it), so a default model is set by a
 * follow-up PATCH. If that fails the provider still exists, so the save succeeds (a retry would register it twice)
 * and reports `defaultModelSet: false`.
 */
async function createCustomProvider({ default_model, ...body }: CreateCustomProviderBody) {
  const out = await apiData<{ id: string; label: string }>('/api/custom-providers', {
    method: 'POST',
    headers: json,
    body: JSON.stringify(body),
  })
  if (!default_model) return { ...out, defaultModelSet: true }
  const set = await apiData(`/api/custom-providers/${out.id}`, {
    method: 'PATCH',
    headers: json,
    body: JSON.stringify({ default_model }),
  }).then(
    () => true,
    () => false,
  )
  return { ...out, defaultModelSet: set }
}

export function useSaveCustomProvider() {
  const qc = useQueryClient()
  return useMutation({
    mutationFn: (
      v:
        | { mode: 'create'; body: CreateCustomProviderBody }
        | { mode: 'update'; id: string; body: UpdateCustomProviderBody },
    ) =>
      v.mode === 'create'
        ? createCustomProvider(v.body)
        : apiData<{ id: string }>(`/api/custom-providers/${v.id}`, {
            method: 'PATCH',
            headers: json,
            body: JSON.stringify(v.body),
          }),
    gcTime: 0,
    // A custom provider carries its own key: count it like a key saved on a config (the Model providers page).
    onSuccess: (_data, v) => {
      if (v.body.api_key) productEvent('llm_key_saved', { mode: v.mode, kind: 'custom_provider' })
    },
    onSettled: () => afterCustomWrite(qc),
  })
}

export function useTestCustomProvider() {
  return useMutation({
    mutationFn: (body: TestCustomProviderBody) =>
      apiData<TestCustomProviderResult>('/api/custom-providers/test', {
        method: 'POST',
        headers: json,
        body: JSON.stringify(body),
      }),
    gcTime: 0,
  })
}

export function useSyncCustomProvider() {
  const qc = useQueryClient()
  return useMutation({
    mutationFn: (id: string) =>
      apiData<{ discovered_models: number }>(`/api/custom-providers/${id}/sync`, {
        method: 'POST',
      }),
    onSettled: () => afterCustomWrite(qc),
  })
}

export function useDeleteCustomProvider() {
  const qc = useQueryClient()
  return useMutation({
    mutationFn: (id: string) =>
      apiData<{ id: string }>(`/api/custom-providers/${id}`, { method: 'DELETE' }),
    onSettled: () => afterCustomWrite(qc),
  })
}

/** The JSON 409 of a custom-provider delete: the configs that still point at it. */
export function referencingConfigs(err: unknown): string[] | null {
  if (!(err instanceof ApiError) || err.status !== 409) return null
  const b = err.body as { referencing_configs?: unknown } | null
  return Array.isArray(b?.referencing_configs)
    ? b.referencing_configs.filter((x): x is string => typeof x === 'string')
    : null
}

const json = { 'Content-Type': 'application/json' }
