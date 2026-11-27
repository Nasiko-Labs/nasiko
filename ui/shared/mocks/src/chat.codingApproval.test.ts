/**
 * The chat mock answers a coding agent's approval like nasiko-server (`router/hitl.rs`
 * `tool_approval_scope`): it is answered once per call, so `session` is stored as `once`, while an
 * MCP tool's approval keeps `session`; any other scope is a 400 for both.
 */
import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import type { HitlDto } from '@nasiko/features/chat/types'
import { chatMockRequests, resetChatMock } from './chatStore'
import { configureMocks } from './handlers'

const url = (p: string) => new URL(p, globalThis.location.origin)
const post = (p: string, body: unknown) =>
  fetch(url(p), {
    method: 'POST',
    body: JSON.stringify(body),
    headers: { 'Content-Type': 'application/json' },
  })
let n = 0

/** A new chat holding one pending tool approval from `origin`. */
async function chatWithApproval(origin: 'coding_agent' | 'mcp_tool') {
  const sid = `5eedc000-0000-4000-8000-${String(900 + ++n).padStart(12, '0')}`
  expect((await post('/api/chat/sessions', { session_id: sid, first_prompt: 'go' })).status).toBe(
    201,
  )
  const row: HitlDto = {
    id: `5eed0012-0000-4000-8000-${String(900 + n).padStart(12, '0')}`,
    kind: 'tool_approval',
    status: 'pending',
    resume_status: 'not_started',
    question:
      origin === 'coding_agent'
        ? { kind: 'acp_tool_permission', tool_name: 'bash' }
        : { tool_name: 'github.merge', connector_id: 'github' },
    human_response: null,
    execution: {
      origin,
      agent_id: null,
      task_id: null,
      context_id: sid,
      chat_session_id: sid,
      maf_execution_id: null,
      maf_step_index: null,
    },
    allowed_actions: ['approve', 'reject', 'cancel'],
    expires_at: '2026-12-01T00:00:00Z',
    created_at: '2026-11-27T00:00:00Z',
    resolved_at: null,
  }
  // The array the "server" holds for the chat: the resolve handler looks rows up in it.
  chatMockRequests(sid).push(row)
  return row
}

beforeEach(() => configureMocks({ loggedIn: true }))
afterEach(() => resetChatMock())

describe('resolving a tool approval (router/hitl.rs tool_approval_scope)', () => {
  it('a coding agent approval given for the session is stored as once', async () => {
    const row = await chatWithApproval('coding_agent')
    const res = await post(`/api/hitl/${row.id}/resolve`, { decision: 'approve', scope: 'session' })
    expect(res.status).toBe(200)
    expect(row.status).toBe('resolved')
    expect(row.human_response).toMatchObject({ decision: 'approve', scope: 'once' })
  })

  it('an MCP tool approval given for the session keeps session', async () => {
    const row = await chatWithApproval('mcp_tool')
    const res = await post(`/api/hitl/${row.id}/resolve`, { decision: 'approve', scope: 'session' })
    expect(res.status).toBe(200)
    expect(row.human_response).toMatchObject({ decision: 'approve', scope: 'session' })
  })

  it('a turn scope is a 400 for both, and leaves the request pending', async () => {
    for (const origin of ['coding_agent', 'mcp_tool'] as const) {
      const row = await chatWithApproval(origin)
      const res = await post(`/api/hitl/${row.id}/resolve`, { decision: 'approve', scope: 'turn' })
      expect(res.status, origin).toBe(400)
      expect(await res.text()).toBe('scope must be "once" or "session"')
      expect(row.status, origin).toBe('pending')
    }
  })
})
