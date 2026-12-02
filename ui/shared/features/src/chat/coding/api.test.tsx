/**
 * The coding-session reads and the open, through the `coding-sessions` mock: the wire types parse, a session someone
 * doesn't have is a 404 read once, and an off server lists no harness.
 */
import { QueryClientProvider } from '@tanstack/react-query'
import { renderHook, waitFor } from '@testing-library/react'
import { http, HttpResponse } from 'msw'
import type { ReactNode } from 'react'
import { afterEach, describe, expect, it } from 'vitest'
import { ApiError } from '@nasiko/data-access/client'
import { createQueryClient } from '@nasiko/app-core/queryClient'
import { configureMocks } from '@nasiko/mocks/handlers'
import { now, seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { recordRequestBodies, server } from '@nasiko/testing/setup'
import { codingSessionKeys, openCodingSession, useCodingSession, useHarnesses } from './api'
import { codingSessionSchema, harnessSchema } from './types'

setupPinnedSeed()
afterEach(() => configureMocks({ seed, now, loggedIn: true, chatVariants: [] }))

function wrapper() {
  // The app's own retry rule (5xx/408/429 only), so a 404 shows whether it is read again.
  const client = createQueryClient(() => undefined)
  return ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  )
}

describe('wire types', () => {
  it('keep fields a newer server adds, and refuse a reshaped one', () => {
    const view = {
      session_id: 's1',
      harness: 'codex',
      agent_id: 'a1',
      runtime_state: 'hibernating',
      sandbox_ref: null,
      last_turn_at: null,
      suspended_at: null,
      workspace_repo: null,
      desired_mode: null,
      running_turn_id: null,
      extra: 1,
    }
    expect(codingSessionSchema.parse(view)).toEqual(view)
    expect(codingSessionSchema.safeParse({ ...view, runtime_state: null }).success).toBe(false)
    expect(codingSessionSchema.safeParse({ ...view, agent_id: undefined }).success).toBe(false)
    expect(
      harnessSchema.safeParse({
        id: 'codex',
        name: 'Codex',
        image: 'x',
        protocol_version: '1',
        enabled: true,
      }).success,
    ).toBe(false)
  })

  it('keys never collide with the local coding-agent usage feature’s', () => {
    expect(codingSessionKeys.harnesses[0]).toBe('coding-sessions')
    expect(codingSessionKeys.session('x')).toEqual(['coding-sessions', 'session', 'x'])
  })
})

describe('useHarnesses', () => {
  it('lists the catalog', async () => {
    const { result } = renderHook(() => useHarnesses(), { wrapper: wrapper() })
    await waitFor(() => expect(result.current.isSuccess).toBe(true))
    expect(result.current.data!.map((h) => h.id)).toEqual(['claude-code', 'codex', 'opencode'])
  })

  it('is empty while sessions are off', async () => {
    configureMocks({ chatVariants: ['coding-off'] })
    const { result } = renderHook(() => useHarnesses(), { wrapper: wrapper() })
    await waitFor(() => expect(result.current.isSuccess).toBe(true))
    expect(result.current.data).toEqual([])
  })
})

describe('openCodingSession', () => {
  it('opens one and sends a repo only when there is one', async () => {
    const rec = recordRequestBodies()
    const a = await openCodingSession({ harness: 'codex', repo: '   ' })
    const b = await openCodingSession({ harness: 'codex', repo: ' https://github.com/acme/app ' })
    await rec.flush()
    rec.stop()
    expect(a).toMatchObject({ harness: 'codex', runtime_state: 'starting', workspace_repo: null })
    expect(b.workspace_repo).toBe('https://github.com/acme/app')
    expect(b.agent_id).toBe(a.agent_id)
    expect(
      rec.requests
        .filter((r) => r.method === 'POST' && r.url.pathname === '/api/sessions')
        .map((r) => r.body),
    ).toEqual([{ harness: 'codex' }, { harness: 'codex', repo: 'https://github.com/acme/app' }])
  })

  it('rejects with the server’s refusal', async () => {
    const err: unknown = await openCodingSession({ harness: 'cursor' }).catch((e: unknown) => e)
    expect(err).toBeInstanceOf(ApiError)
    expect([(err as ApiError).status, (err as ApiError).code]).toEqual([400, 'unknown_harness'])
  })
})

describe('useCodingSession', () => {
  it('reads an opened session', async () => {
    const opened = await openCodingSession({ harness: 'opencode' })
    const { result } = renderHook(() => useCodingSession(opened.session_id), { wrapper: wrapper() })
    await waitFor(() => expect(result.current.isSuccess).toBe(true))
    expect(result.current.data).toEqual(opened)
  })

  it('reads a 404 once, and asks nothing while disabled', async () => {
    let reads = 0
    server.use(
      http.get('/api/sessions/:id', () => {
        reads++
        return HttpResponse.json(
          { error: 'session not found', code: 'session_not_found' },
          { status: 404 },
        )
      }),
    )
    const { result } = renderHook(() => useCodingSession('5eed0022-0000-4000-8000-0000000000ff'), {
      wrapper: wrapper(),
    })
    await waitFor(() => expect(result.current.isError).toBe(true))
    expect((result.current.error as ApiError).code).toBe('session_not_found')
    expect(reads).toBe(1)
    renderHook(() => useCodingSession('other', false), { wrapper: wrapper() })
    expect(reads).toBe(1)
  })
})
