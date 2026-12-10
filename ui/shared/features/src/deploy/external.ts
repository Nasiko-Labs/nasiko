/**
 * External agents (nasiko-cloud-rs `oss/server/src/catalog/external*.rs`): A2A agents that run somewhere else, added
 * by the URL of their card or of the agent. The routes aren't in the generated schema yet, so their bodies are zod
 * schemas here. Every success is `{ "data": … }` and every refusal `{ "error", "code" }`.
 */
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { useEffect } from 'react'
import { z } from 'zod'
import { ApiError, apiData } from '@nasiko/data-access/client'

/** `external_auth.rs` `AuthScheme`: the header the card asks callers to authenticate with. */
export const authSchemeSchema = z.object({
  scheme: z.string(),
  kind: z.enum(['api_key', 'bearer']),
  header: z.string(),
})
export type AuthScheme = z.infer<typeof authSchemeSchema>

/** `external.rs` `ExternalAgentResponse`: what registering or syncing leaves. */
export const externalAgentSchema = z.looseObject({
  agent_id: z.string().nullable(),
  name: z.string().nullable(),
  created: z.boolean(),
  status: z.enum(['running', 'unreachable']),
  endpoint: z.string(),
  card_url: z.string(),
  card_changed: z.boolean(),
  auth: authSchemeSchema.nullable(),
  auth_unsupported: z.array(z.string()),
  credential_set: z.boolean(),
  card: z.looseObject({
    name: z.string(),
    description: z.string().nullish(),
    version: z.string().nullish(),
    skills: z
      .array(z.looseObject({ name: z.string().nullish(), id: z.string().nullish() }))
      .nullish(),
  }),
})
export type ExternalAgent = z.infer<typeof externalAgentSchema>

const credentialSchema = z.looseObject({ credential_set: z.boolean(), auth: authSchemeSchema })

/** `external_connect.rs` `ConnectResponse`: the variables to set on the agent, shown once. */
const connectSchema = z.looseObject({
  agent_id: z.string(),
  env: z.record(z.string(), z.string()),
  env_file: z.string(),
})
export type ConnectSettings = z.infer<typeof connectSchema>

const post = (body?: unknown) => ({
  method: 'POST',
  headers: { 'Content-Type': 'application/json' },
  body: body === undefined ? undefined : JSON.stringify(body),
})

/** The refusal's own sentence (the server's `error`), else the generic message. */
export function refusalText(error: unknown): string {
  if (error instanceof ApiError) return error.serverMessage ?? error.message
  return error instanceof Error ? error.message : String(error)
}

/** The refusal's stable `code` (`private_address`, `card_unreachable`, …), when there is one. */
export const refusalCode = (error: unknown): string | null =>
  error instanceof ApiError ? error.code : null

/** Every agent read: an added, synced or renamed agent changes the lists and its own page. */
function useRefreshAgents() {
  const qc = useQueryClient()
  return () => void qc.invalidateQueries({ queryKey: ['agents'] })
}

/** Reads and checks the card, and says which agent it would be, writing nothing (`dry_run`). */
export function useCheckExternal() {
  return useMutation({
    mutationFn: (url: string) =>
      apiData('/api/agents/external', {
        ...post({ url, dry_run: true }),
        schema: externalAgentSchema,
      }),
  })
}

export function useAddExternal() {
  const refresh = useRefreshAgents()
  return useMutation({
    mutationFn: (url: string) =>
      apiData('/api/agents/external', {
        ...post({ url }),
        schema: externalAgentSchema,
      }),
    onSuccess: refresh,
  })
}

/** Reads the card again, from `url` when the agent moved, else from where it was read last. */
export function useSyncExternal(agentId: string) {
  const refresh = useRefreshAgents()
  const path = `/api/agents/${agentId}/sync`
  return useMutation({
    mutationFn: (url?: string) =>
      apiData(path, { ...post(url ? { url } : {}), schema: externalAgentSchema }),
    onSuccess: refresh,
  })
}

/**
 * Stores (a value) or removes (null) the credential Open Runtime sends the agent. The value is never read back;
 * the mutation keeps nothing once settled (`gcTime: 0`).
 */
export function useCredential(agentId: string) {
  const path = `/api/agents/${agentId}/credential`
  return useMutation({
    mutationFn: (value: string | null) =>
      apiData(path, {
        ...(value === null
          ? { method: 'DELETE' }
          : {
              method: 'PUT',
              headers: { 'Content-Type': 'application/json' },
              body: JSON.stringify({ value }),
            }),
        schema: credentialSchema,
      }),
    gcTime: 0,
  })
}

/**
 * Issues the agent's connection settings. Each call mints new keys and shows them once, so the result is dropped
 * when the component that asked for it goes away.
 */
export function useConnectExternal(agentId: string) {
  const path = `/api/agents/${agentId}/connect`
  const m = useMutation({
    mutationFn: () => apiData(path, { ...post(), schema: connectSchema }),
    gcTime: 0,
  })
  const { reset } = m
  useEffect(() => reset, [reset])
  return m
}
