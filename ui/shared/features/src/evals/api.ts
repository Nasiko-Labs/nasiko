/** Evals reads and writes (docs/superpowers/specs/2026-11-27-evals-redesign.md). Every key starts with ['evals']. */
import { keepPreviousData, useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { apiData } from '@nasiko/data-access/client'
import {
  contextSchema,
  eligibilitySchema,
  evalDetailSchema,
  evalListSchema,
  modelsSchema,
  monitorHintSchema,
  routingSchema,
  scheduleSchema,
  scopeSchema,
  sessionsSchema,
  settingsSchema,
  taskDetailSchema,
  teamListSchema,
  type EvalDetail,
  type EvalSettings,
} from './types'

export const evalsKeys = {
  all: ['evals'] as const,
  context: ['evals', 'context'] as const,
  list: ['evals', 'list'] as const,
  team: ['evals', 'team'] as const,
  sessions: (include: string) => ['evals', 'sessions', include] as const,
  eligibility: (ids: string) => ['evals', 'eligibility', ids] as const,
  scope: (q: string) => ['evals', 'scope', q] as const,
  detail: (id: string) => ['evals', 'detail', id] as const,
  task: (id: string, task: string, run: string) => ['evals', 'task', id, task, run] as const,
  models: (evalId: string) => ['evals', 'models', evalId] as const,
  routing: ['evals', 'routing'] as const,
  hint: ['evals', 'monitor-hint'] as const,
  settings: ['evals', 'settings'] as const,
}

const json = (method: string, body: unknown): RequestInit => ({
  method,
  headers: { 'Content-Type': 'application/json' },
  body: JSON.stringify(body),
})
const enc = encodeURIComponent

/** Who's looking: the role decides the flow (engineer: three steps; admin and team lead: scope first). */
export function useEvalsContext() {
  return useQuery({
    queryKey: evalsKeys.context,
    queryFn: ({ signal }) => apiData('/api/evals/context', { signal, schema: contextSchema }),
    staleTime: 60_000,
  })
}

/** Every eval the viewer may see. Polls while one is building, so "Building now" moves. */
export function useEvalList() {
  return useQuery({
    queryKey: evalsKeys.list,
    queryFn: ({ signal }) => apiData('/api/evals', { signal, schema: evalListSchema }),
    select: (d) => d.evals,
    refetchInterval: (q) =>
      q.state.data?.evals.some((e) => e.status === 'building') ? 1_000 : false,
  })
}

/** Everyone else's evals as results only, for admins (`enabled` = the context's `can_view_team`). */
export function useTeamEvals(enabled: boolean) {
  return useQuery({
    queryKey: evalsKeys.team,
    queryFn: ({ signal }) => apiData('/api/evals/team', { signal, schema: teamListSchema }),
    select: (d) => d.evals,
    enabled,
  })
}

export function useEvalSessions(include: readonly string[]) {
  const key = include.join(',')
  return useQuery({
    queryKey: evalsKeys.sessions(key),
    queryFn: ({ signal }) =>
      apiData(`/api/evals/sessions${key ? `?include=${enc(key)}` : ''}`, {
        signal,
        schema: sessionsSchema,
      }),
  })
}

/** "Can it become a task?" for Observe › Sessions rows. */
export function useEligibility(ids: readonly string[]) {
  const key = [...ids].sort().join(',')
  return useQuery({
    queryKey: evalsKeys.eligibility(key),
    queryFn: ({ signal }) =>
      apiData(`/api/evals/eligibility?ids=${enc(key)}`, { signal, schema: eligibilitySchema }),
    select: (d) => d.labels,
    enabled: ids.length > 0,
    placeholderData: keepPreviousData,
  })
}

export function useScope(teams: readonly string[], repos: readonly string[], days: string) {
  const q = `teams=${enc(teams.join(','))}&repos=${enc(repos.join(','))}&days=${days}`
  return useQuery({
    queryKey: evalsKeys.scope(q),
    queryFn: ({ signal }) => apiData(`/api/evals/scope?${q}`, { signal, schema: scopeSchema }),
    placeholderData: keepPreviousData,
  })
}

/**
 * One eval. Polls each second while it builds, so the stages move and the page learns when tasks are ready, and every
 * few seconds while its latest run is still going.
 */
export function useEval(id: string) {
  return useQuery({
    queryKey: evalsKeys.detail(id),
    queryFn: ({ signal }) => apiData(`/api/evals/${enc(id)}`, { signal, schema: evalDetailSchema }),
    refetchInterval: (q) =>
      q.state.data?.status === 'building'
        ? 1_000
        : q.state.data?.runs[0]?.status === 'running'
          ? 3_000
          : false,
  })
}

export function useTaskDetail(id: string, task: string | null, run: string) {
  return useQuery({
    queryKey: evalsKeys.task(id, task ?? '', run),
    queryFn: ({ signal }) =>
      apiData(`/api/evals/${enc(id)}/tasks/${enc(task ?? '')}?run=${enc(run)}`, {
        signal,
        schema: taskDetailSchema,
      }),
    enabled: !!task,
  })
}

/** The models to test on `evalId`, its sessions' model as the baseline (off for someone else's eval). */
export function useModels(evalId: string, enabled = true) {
  return useQuery({
    queryKey: evalsKeys.models(evalId),
    queryFn: ({ signal }) =>
      apiData(`/api/evals/models?eval=${enc(evalId)}`, { signal, schema: modelsSchema }),
    enabled,
  })
}

export function useRouting() {
  return useQuery({
    queryKey: evalsKeys.routing,
    queryFn: ({ signal }) => apiData('/api/evals/routing', { signal, schema: routingSchema }),
  })
}

/** Monitor's entry card: this month's Claude Code spend. */
export function useMonitorHint() {
  return useQuery({
    queryKey: evalsKeys.hint,
    queryFn: ({ signal }) =>
      apiData('/api/evals/monitor-hint', { signal, schema: monitorHintSchema }),
    retry: false,
  })
}

export function useEvalSettings() {
  return useQuery({
    queryKey: evalsKeys.settings,
    queryFn: ({ signal }) => apiData('/api/evals/settings', { signal, schema: settingsSchema }),
  })
}

/** Start building: picked sessions, or a sample of a scope (admins and leads). */
export interface NewEval {
  name?: string
  email_me?: boolean
  session_ids?: string[]
  sample?: { size: number; teams: string[]; repos: string[] }
}

export function useCreateEval() {
  const qc = useQueryClient()
  return useMutation({
    mutationFn: (v: NewEval) => apiData<{ id: string }>('/api/evals', json('POST', v)),
    onSuccess: () => qc.invalidateQueries({ queryKey: evalsKeys.list }),
  })
}

/** Writes that answer with the eval: rename, email me, run, retry. They update its cache in place. */
function useEvalWrite<V>(id: string, request: (v: V) => [string, RequestInit]) {
  const qc = useQueryClient()
  return useMutation({
    mutationFn: (v: V) => {
      const [path, init] = request(v)
      return apiData<EvalDetail>(path, { ...init, schema: evalDetailSchema })
    },
    onSuccess: (d) => {
      qc.setQueryData(evalsKeys.detail(id), d)
      void qc.invalidateQueries({ queryKey: evalsKeys.list })
    },
  })
}

export const useUpdateEval = (id: string) =>
  useEvalWrite(id, (v: { name?: string; email_me?: boolean }) => [
    `/api/evals/${enc(id)}`,
    json('PATCH', v),
  ])

export const useRetryTask = (id: string) =>
  useEvalWrite(id, (task: string) => [
    `/api/evals/${enc(id)}/tasks/${enc(task)}/retry`,
    { method: 'POST' },
  ])

export const useRunEval = (id: string) =>
  useEvalWrite(id, (v: { task_ids: string[]; models: string[]; attempts: number }) => [
    `/api/evals/${enc(id)}/runs`,
    json('POST', v),
  ])

export function useSaveSettings() {
  const qc = useQueryClient()
  return useMutation({
    mutationFn: (v: Partial<EvalSettings>) =>
      apiData('/api/evals/settings', { ...json('PUT', v), schema: settingsSchema }),
    onSuccess: (d) => qc.setQueryData(evalsKeys.settings, d),
  })
}

export function usePauseSchedule() {
  const qc = useQueryClient()
  return useMutation({
    mutationFn: (id: string) =>
      apiData(`/api/evals/schedules/${enc(id)}/pause`, { method: 'POST', schema: scheduleSchema }),
    onSuccess: () => qc.invalidateQueries({ queryKey: evalsKeys.context }),
  })
}
