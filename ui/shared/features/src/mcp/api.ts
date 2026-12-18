/**
 * MCP queries and mutations (plans/feat-mcp.md). Every read and write is under `['mcp', …]`, and every write
 * invalidates it all: a connect changes the catalog, the server's page and each agent's MCP tab at once.
 * Key-bearing writes (credentials, register with secrets) have `gcTime: 0` so the key isn't kept in the cache.
 */
import {
  useMutation,
  useQueries,
  useQuery,
  useQueryClient,
  type QueryClient,
} from '@tanstack/react-query'
import { createLimiter } from '@nasiko/features/observability/limiter'
import { apiData, apiFetch, withQuery } from '@nasiko/data-access/client'
import { isAlwaysOn, isBuilding, rulesWith } from './logic'
import {
  agentConnectorsSchema,
  agentToolsSchema,
  authorizeSchema,
  buildLogsSchema,
  buildStatusSchema,
  callerConnectionsSchema,
  connectOutcomeSchema,
  connectorDetailSchema,
  connectorListSchema,
  managedConnectorsSchema,
  connectorDtoSchema,
  consumersSchema,
  credentialResultSchema,
  credentialStatusSchema,
  myUploadsSchema,
  oauthStatusSchema,
  probeSchema,
  shareTargetsSchema,
  sharesSchema,
  toolkitListSchema,
  uploadResultSchema,
  type AgentTool,
  type ConnectOutcome,
  type ConnectorDto,
  type AgentConnectors,
  type AgentTools,
  type Authorize,
  type BuildLogs,
  type BuildState,
  type CallerConnections,
  type ConnectorDetail,
  type ConnectorList,
  type ManagedConnectors,
  type Consumers,
  type CredentialResult,
  type CredentialStatus,
  type MyUploads,
  type OauthStatus,
  type Probe,
  type ShareTargets,
  type Shares,
  type ToolkitList,
  type UploadResult,
  type Stance,
} from './types'
import {
  BUILD_POLL_MS,
  LIST_STALE_MS,
  LOG_TAIL,
  SHARE_SEARCH_MIN,
  TOOL_READ_CONCURRENCY,
} from './tuning'

const enc = encodeURIComponent
const C = (id: string) => `/api/mcp/connectors/${enc(id)}`
const A = (agentId: string) => `/api/mcp/agents/${enc(agentId)}`

export const mcpKeys = {
  all: ['mcp'] as const,
  connectors: ['mcp', 'connectors'] as const,
  managed: ['mcp', 'connectors', 'managed'] as const,
  toolkits: ['mcp', 'toolkits'] as const,
  connector: (id: string) => ['mcp', 'connector', id] as const,
  myUploads: ['mcp', 'my-uploads'] as const,
  credential: (id: string) => ['mcp', 'connector', id, 'credential'] as const,
  oauth: (id: string) => ['mcp', 'connector', id, 'oauth'] as const,
  shares: (id: string) => ['mcp', 'connector', id, 'shares'] as const,
  consumers: (id: string) => ['mcp', 'connector', id, 'consumers'] as const,
  buildStatus: (id: string) => ['mcp', 'connector', id, 'build'] as const,
  logs: (id: string) => ['mcp', 'connector', id, 'logs'] as const,
  shareTargets: (q: string) => ['mcp', 'share-targets', q] as const,
  agent: (agentId: string) => ['mcp', 'agent', agentId] as const,
  agentTools: (agentId: string, connectorId: string) =>
    ['mcp', 'agent', agentId, 'tools', connectorId] as const,
}

const json = (method: string, body?: unknown): RequestInit => ({
  method,
  headers: { 'Content-Type': 'application/json' },
  body: body === undefined ? undefined : JSON.stringify(body),
})

export const connectorsQuery = {
  queryKey: mcpKeys.connectors,
  queryFn: ({ signal }: { signal: AbortSignal }) =>
    apiData<ConnectorList>('/api/mcp/connectors', { signal, schema: connectorListSchema }),
  staleTime: LIST_STALE_MS,
}

/** Every custom server the caller manages (the catalog's All servers view, workspace managers only). */
export const useManagedConnectors = (enabled: boolean) =>
  useQuery({
    queryKey: mcpKeys.managed,
    queryFn: ({ signal }) =>
      apiData<ManagedConnectors>('/api/mcp/connectors?scope=managed', {
        signal,
        schema: managedConnectorsSchema,
      }),
    staleTime: LIST_STALE_MS,
    enabled,
  })

/** The catalog's servers; refetched every 5 s while an upload of theirs builds. */
export const useConnectors = () =>
  useQuery({
    ...connectorsQuery,
    refetchInterval: (q) => (isBuilding(q.state.data) ? BUILD_POLL_MS : false),
  })

export const myUploadsQuery = {
  queryKey: mcpKeys.myUploads,
  queryFn: ({ signal }: { signal: AbortSignal }) =>
    apiData<MyUploads>('/api/mcp/connectors/my-uploads', { signal, schema: myUploadsSchema }),
  staleTime: LIST_STALE_MS,
}

/**
 * Every upload attempt the caller made, from `mcp_upload_status` — unlike `useConnectors`, still
 * answers for one whose connector was deleted after a first-time build failure. The catalog page's
 * "Recent uploads" panel reads this so a failed/building upload stays trackable without the
 * one-shot toast (`oss/migrations/0101_mcp_upload_status.sql`). Polls while anything isn't settled.
 */
export const useMyUploads = () =>
  useQuery({
    ...myUploadsQuery,
    refetchInterval: (q) =>
      q.state.data?.some((u) => u.upload_info.upload_status === 'Deploying')
        ? BUILD_POLL_MS
        : false,
  })

export const toolkitsQuery = {
  queryKey: mcpKeys.toolkits,
  queryFn: ({ signal }: { signal: AbortSignal }) =>
    apiData<ToolkitList>('/api/mcp/composio/toolkits', { signal, schema: toolkitListSchema }),
  staleTime: LIST_STALE_MS,
}
export const useToolkits = () => useQuery(toolkitsQuery)

export const connectorQuery = (id: string) => ({
  queryKey: mcpKeys.connector(id),
  queryFn: ({ signal }: { signal: AbortSignal }) =>
    apiData<ConnectorDetail>(C(id), { signal, schema: connectorDetailSchema }),
})

/** A server's page; polled while its build runs. A 404 is "not found or not yours to see", never retried. */
export const useConnector = (id: string) =>
  useQuery({
    ...connectorQuery(id),
    refetchInterval: (q) => {
      const s = q.state.data?.build_status
      return s === 'pending' || s === 'building' ? BUILD_POLL_MS : false
    },
  })

export const useCredentialStatus = (id: string, enabled: boolean) =>
  useQuery({
    queryKey: mcpKeys.credential(id),
    queryFn: ({ signal }) =>
      apiData<CredentialStatus>(`${C(id)}/credential/status`, {
        signal,
        schema: credentialStatusSchema,
      }),
    enabled,
  })

export const useOauthStatus = (id: string, enabled: boolean) =>
  useQuery({
    queryKey: mcpKeys.oauth(id),
    queryFn: ({ signal }) =>
      apiData<OauthStatus>(`${C(id)}/oauth/status`, { signal, schema: oauthStatusSchema }),
    enabled,
  })

export const useShares = (id: string, enabled: boolean) =>
  useQuery({
    queryKey: mcpKeys.shares(id),
    queryFn: ({ signal }) => apiData<Shares>(`${C(id)}/grants`, { signal, schema: sharesSchema }),
    enabled,
  })

export const useConsumers = (id: string, enabled: boolean) =>
  useQuery({
    queryKey: mcpKeys.consumers(id),
    queryFn: ({ signal }) =>
      apiData<Consumers>(`${C(id)}/consumers`, { signal, schema: consumersSchema }),
    enabled,
  })

export function useShareTargets(q: string) {
  const term = q.trim()
  return useQuery({
    queryKey: mcpKeys.shareTargets(term),
    queryFn: ({ signal }) =>
      apiData<ShareTargets>(withQuery('/api/mcp/share-targets', { q: term }), {
        signal,
        schema: shareTargetsSchema,
      }),
    enabled: term.length >= SHARE_SEARCH_MIN,
    select: (r) => r.users,
  })
}

export const useBuildStatus = (id: string, enabled: boolean, poll: boolean) =>
  useQuery({
    queryKey: mcpKeys.buildStatus(id),
    queryFn: ({ signal }) =>
      apiData<BuildState>(`${C(id)}/build-status`, { signal, schema: buildStatusSchema }),
    enabled,
    refetchInterval: poll ? BUILD_POLL_MS : false,
  })

export const useBuildLogs = (id: string, enabled: boolean, poll: boolean) =>
  useQuery({
    queryKey: mcpKeys.logs(id),
    queryFn: ({ signal }) =>
      apiFetch<BuildLogs>(withQuery(`${C(id)}/build-logs`, { tail: LOG_TAIL }), {
        signal,
        schema: buildLogsSchema,
      }),
    enabled,
    refetchInterval: poll ? BUILD_POLL_MS : false,
    select: (r) => r.data,
  })

// Every reader (the MCP tab, the server's Agents tab, the hub's Tools card) sees an always-on server as enabled.
const withAlwaysOn = (r: AgentConnectors) =>
  r.connectors.map((c) => ({ ...c, enabled: c.enabled || isAlwaysOn(c), alwaysOn: isAlwaysOn(c) }))

export const useAgentConnectors = (agentId: string, enabled: boolean) =>
  useQuery({
    queryKey: mcpKeys.agent(agentId),
    queryFn: ({ signal }) =>
      apiData<AgentConnectors>(`${A(agentId)}/connectors`, {
        signal,
        schema: agentConnectorsSchema,
      }),
    enabled,
    select: withAlwaysOn,
  })

/** The agent's servers with where the viewer stands — for someone the agent is shared with. */
export const useMyConnections = (agentId: string, enabled: boolean) =>
  useQuery({
    queryKey: [...mcpKeys.agent(agentId), 'mine'] as const,
    queryFn: ({ signal }) =>
      apiData<CallerConnections>(`${A(agentId)}/my-connections`, {
        signal,
        schema: callerConnectionsSchema,
      }),
    enabled,
    select: (r) => r.connectors,
  })

// One read per connector until a batch read exists (M-5); this tab's own limiter.
const toolsLimiter = createLimiter(TOOL_READ_CONCURRENCY)

/** One connector's tools for an agent: the MCP tab's and the hub's Tools card's read (same key, limiter and parse). */
const agentToolsQuery = (agentId: string, connectorId: string) => ({
  queryKey: mcpKeys.agentTools(agentId, connectorId),
  queryFn: ({ signal }: { signal: AbortSignal }) =>
    toolsLimiter(signal, () =>
      apiData<AgentTools>(`${A(agentId)}/connectors/${enc(connectorId)}/tools`, {
        signal,
        schema: agentToolsSchema,
      }),
    ),
})

export const useAgentTools = (agentId: string, connectorId: string, enabled: boolean) =>
  useQuery({
    ...agentToolsQuery(agentId, connectorId),
    enabled,
    select: (r) => r.tools,
  })

/**
 * Tools set to Block across some of an agent's connectors (the agent hub's Tools card, plans/feat-agent-centric.md
 * PR1c): configured rules, not observed blocks. The same reads, keys and limiter as the MCP tab's, so they share cache.
 */
export function useAgentBlockedTools(
  agentId: string,
  connectorIds: readonly string[],
  enabled: boolean,
) {
  return useQueries({
    queries: connectorIds.map((cid) => ({
      ...agentToolsQuery(agentId, cid),
      enabled,
    })),
    combine: (rs) => ({
      blocked: rs.reduce(
        (n, r) => n + (r.data?.tools.filter((t) => t.stance === 'block').length ?? 0),
        0,
      ),
      pending: rs.some((r) => r.isPending && enabled),
      failed: rs.some((r) => r.isError),
    }),
  })
}

const refreshAll = (qc: QueryClient) => qc.invalidateQueries({ queryKey: mcpKeys.all })

/** `POST /api/mcp/connect`: the caller decides what an OAuth outcome opens (`oauth.ts`). */
export function useConnect() {
  const qc = useQueryClient()
  return useMutation({
    gcTime: 0,
    mutationFn: (v: { id: string; value?: string }): Promise<ConnectOutcome> =>
      apiData<ConnectOutcome>('/api/mcp/connect', {
        ...json('POST', {
          connector_id: v.id,
          ...(v.value ? { credentials: { value: v.value } } : {}),
        }),
        schema: connectOutcomeSchema,
      }),
    onSuccess: () => refreshAll(qc),
  })
}

export function useDisconnect() {
  const qc = useQueryClient()
  return useMutation({
    mutationFn: (id: string) => apiFetch(`/api/mcp/connections/${enc(id)}`, { method: 'DELETE' }),
    onSuccess: () => refreshAll(qc),
  })
}

export function useProbe() {
  return useMutation({
    mutationFn: (url: string) =>
      apiData<Probe>('/api/mcp/connectors/probe', {
        ...json('POST', { url }),
        schema: probeSchema,
      }),
  })
}

/** 201 with the new server's view; it may carry a basic password or OAuth secret, so it isn't kept. */
export function useRegister() {
  const qc = useQueryClient()
  return useMutation({
    gcTime: 0,
    mutationFn: (body: Record<string, string | boolean>) =>
      apiData<ConnectorDto>('/api/mcp/connectors', {
        ...json('POST', body),
        schema: connectorDtoSchema,
      }),
    onSuccess: () => refreshAll(qc),
  })
}

/** Uploads can be large: no 30 s deadline (the zip streams to the server's temp file). */
export function useUpload() {
  const qc = useQueryClient()
  return useMutation({
    mutationFn: (
      v:
        | { kind: 'zip'; name: string; version: string; file: File }
        | { kind: 'github'; name: string; version: string; url: string },
    ) => {
      if (v.kind === 'github')
        return apiData<UploadResult>('/api/mcp/connectors/upload-github', {
          ...json('POST', { name: v.name, version_tag: v.version, github_url: v.url }),
          schema: uploadResultSchema,
        })
      const fd = new FormData()
      fd.append('name', v.name)
      fd.append('version_tag', v.version)
      fd.append('file', v.file)
      return apiData<UploadResult>('/api/mcp/connectors/upload', {
        method: 'POST',
        body: fd,
        timeout: 0,
        schema: uploadResultSchema,
      })
    },
    onSuccess: () => refreshAll(qc),
  })
}

export function useUpdateConnector(id: string) {
  const qc = useQueryClient()
  return useMutation({
    mutationFn: (patch: Record<string, string | boolean | null>) =>
      apiData<ConnectorDto>(C(id), { ...json('PATCH', patch), schema: connectorDtoSchema }),
    onSuccess: () => refreshAll(qc),
  })
}

export function useDeleteConnector(id: string) {
  const qc = useQueryClient()
  return useMutation({
    mutationFn: () => apiFetch(C(id), { method: 'DELETE' }),
    onSuccess: () => {
      qc.removeQueries({ queryKey: mcpKeys.connector(id) })
      return qc.invalidateQueries({ queryKey: mcpKeys.connectors })
    },
  })
}

export function useCredentialWrites(id: string) {
  const qc = useQueryClient()
  const refresh = () => refreshAll(qc)
  return {
    save: useMutation({
      gcTime: 0,
      mutationFn: (value: string) =>
        apiData<CredentialResult>(`${C(id)}/credential`, {
          ...json('POST', { value }),
          schema: credentialResultSchema,
        }),
      onSuccess: refresh,
    }),
    remove: useMutation({
      mutationFn: () => apiFetch(`${C(id)}/credential`, { method: 'DELETE' }),
      onSuccess: refresh,
    }),
  }
}

export function useOauthWrites(id: string) {
  const qc = useQueryClient()
  return {
    authorize: useMutation({
      mutationFn: () =>
        apiData<Authorize>(`${C(id)}/oauth/authorize`, { method: 'POST', schema: authorizeSchema }),
    }),
    revoke: useMutation({
      mutationFn: () => apiFetch(`${C(id)}/oauth/token`, { method: 'DELETE' }),
      onSuccess: () => refreshAll(qc),
    }),
  }
}

/** Grant paths are `…/grants/{public|users/{id}|units/{id}}` (EE adds units, `mcp_sharing.rs`). */
export function useGrantWrites(id: string) {
  const qc = useQueryClient()
  const refresh = () => refreshAll(qc)
  const at = (path: string, method: 'POST' | 'DELETE') =>
    apiFetch(`${C(id)}/grants/${path}`, { method })
  return {
    setPublic: useMutation({
      mutationFn: (on: boolean) => at('public', on ? 'POST' : 'DELETE'),
      onSuccess: refresh,
    }),
    add: useMutation({
      mutationFn: (v: { kind: 'users' | 'units'; granteeId: string }) =>
        at(`${v.kind}/${enc(v.granteeId)}`, 'POST'),
      onSuccess: refresh,
    }),
    revoke: useMutation({
      mutationFn: (v: { kind: 'users' | 'units'; granteeId: string }) =>
        at(`${v.kind}/${enc(v.granteeId)}`, 'DELETE'),
      onSuccess: refresh,
    }),
  }
}

/** The Enabled switch: shown at once in the agent's cached list, rolled back on failure. */
export function useSetAccess(agentId: string) {
  const qc = useQueryClient()
  const key = mcpKeys.agent(agentId)
  return useMutation({
    mutationFn: (v: { connectorId: string; enabled: boolean }) =>
      apiData(
        `${A(agentId)}/connectors/${enc(v.connectorId)}`,
        json('PUT', { enabled: v.enabled }),
      ),
    onMutate: async (v) => {
      await qc.cancelQueries({ queryKey: key })
      const before = qc.getQueryData<AgentConnectors>(key)
      qc.setQueryData<AgentConnectors>(key, (old) =>
        old
          ? {
              ...old,
              connectors: old.connectors.map((c) =>
                c.connector_id === v.connectorId ? { ...c, enabled: v.enabled } : c,
              ),
            }
          : old,
      )
      return { before }
    },
    onError: (_e, _v, ctx) => {
      if (ctx?.before) qc.setQueryData(key, ctx.before)
    },
    onSettled: () => refreshAll(qc),
  })
}

/**
 * One stance click, saved at once and shown at once (legacy agent page): the tools cache is patched first and rolled
 * back on failure. The body re-sends the connector's whole rule set (`rulesWith`).
 */
export function useSetStance(agentId: string, connectorId: string) {
  const qc = useQueryClient()
  const key = mcpKeys.agentTools(agentId, connectorId)
  type Cached = { tools: AgentTool[] }
  return useMutation({
    mutationFn: (v: { tool: string; stance: Stance; tools: readonly AgentTool[] }) =>
      apiData(`${A(agentId)}/tools`, {
        ...json('PUT', { rules: rulesWith(connectorId, v.tools, v.tool, v.stance) }),
      }),
    onMutate: async (v) => {
      await qc.cancelQueries({ queryKey: key })
      const before = qc.getQueryData<Cached>(key)
      qc.setQueryData<Cached>(key, (old) =>
        old
          ? {
              ...old,
              tools: old.tools.map((t) => (t.name === v.tool ? { ...t, stance: v.stance } : t)),
            }
          : old,
      )
      return { before }
    },
    onError: (_e, _v, ctx) => {
      if (ctx?.before) qc.setQueryData(key, ctx.before)
    },
    onSettled: () => qc.invalidateQueries({ queryKey: mcpKeys.consumers(connectorId) }),
  })
}
