/**
 * The chat mock's coding turn with subagents (`coding-subagents`; coding/events.rs, coding/subagents.rs): the agent
 * hands work to a subagent that starts one of its own, every subagent's events tagged `subagent`; the subagent's
 * approval is a stored request naming who asked, and the turn waits on it until it is answered; the saved reply keeps
 * only the agent's own text, with its subagents (`coding_agent.subagents`, `reply_offset`) for a reload.
 */
import { afterEach, describe, expect, it } from 'vitest'
import { readSse, type SseEvent } from '@nasiko/data-access/sse'
import { emptyTurn, reduceSseEvent, replyText } from '@nasiko/features/chat/a2aReducer'
import { codingApprovalFor } from '@nasiko/features/chat/codingEvents'
import { savedCoding, subagentLog, turnLog } from '@nasiko/features/chat/codingLog'
import { codingSessionSchema } from '@nasiko/features/chat/coding/types'
import { dispatchBody } from '@nasiko/features/chat/send'
import { now, seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { CODING_DEPS, CODING_SCOUT, CODING_SUBAGENTS_REPLY } from './chat'
import { chatMockMessages, chatMockRequests, configureChatMock } from './chatStore'
import { configureMocks } from './handlers'

setupPinnedSeed()
afterEach(() => configureMocks({ seed, now, loggedIn: true, chatVariants: [] }))

const url = (p: string) => new URL(p, globalThis.location.origin).toString()
const post = (p: string, body: unknown) =>
  fetch(url(p), {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Accept: 'text/event-stream' },
    body: JSON.stringify(body),
  })

async function openSession() {
  const res = await post('/api/sessions', { harness: 'claude-code' })
  expect(res.status).toBe(201)
  return codingSessionSchema.parse(((await res.json()) as { data: unknown }).data)
}

/** Send a message and read the turn to its end, answering its approval with `decision` once it is asked. */
async function turnAnswering(decision: 'approve' | 'reject') {
  configureChatMock({ scenario: 'coding-subagents' })
  const session = await openSession()
  const res = await post(
    '/api/orchestrator/a2a',
    dispatchBody({
      rpcId: 'r1',
      messageId: 'm1',
      sessionId: session.session_id,
      chatMode: 'direct',
      agentId: session.agent_id ?? '',
      text: 'check the host',
    }),
  )
  const events: SseEvent[] = []
  const reading = readSse(res, (batch) => events.push(...batch))
  await expect.poll(() => chatMockRequests(session.session_id).length, { timeout: 5000 }).toBe(1)
  const [request] = chatMockRequests(session.session_id)
  const answered = await post(`/api/hitl/${request!.id}/resolve`, { decision })
  expect(answered.status).toBe(200)
  await reading
  return {
    session,
    request: request!,
    state: events.reduce((s, e) => reduceSseEvent(s, e).state, emptyTurn()),
  }
}

describe('a coding turn with subagents (coding-subagents)', () => {
  it('waits on the subagent’s approval, stored as a coding request naming who asked, then goes on', async () => {
    const { request, state } = await turnAnswering('approve')
    expect(request).toMatchObject({
      kind: 'tool_approval',
      status: 'resolved',
      execution: { origin: 'coding_agent' },
      question: { kind: 'acp_tool_permission', subagent: { id: CODING_SCOUT } },
    })
    const coding = state.coding
    expect(codingApprovalFor(coding, request.id)).toMatchObject({
      tool: { id: `${CODING_SCOUT}:call-2`, status: 'completed' },
      askedBy: { id: CODING_SCOUT, title: 'Scout the host' },
    })
    // Only the agent's own text is the reply; the subagents' is their own.
    expect(replyText(state)).toBe(CODING_SUBAGENTS_REPLY)
    expect(coding.reply).toBe(CODING_SUBAGENTS_REPLY)
    expect(coding.mode).toMatchObject({ canonical: 'ask', modeName: 'Manual' })
    expect(coding.log.map((i) => i.kind)).toEqual(['text', 'subagent', 'text'])
    const scout = coding.subagents[CODING_SCOUT]!
    expect(scout).toMatchObject({ state: 'idle', stopReason: 'end_turn', title: 'Scout the host' })
    expect(scout.prompt).toMatch(/operating system/)
    expect(scout.report).toMatch(/Node 22/)
    expect(scout.coding.log.map((i) => i.kind)).toEqual([
      'thought',
      'tool',
      'subagent',
      'tool',
      'text',
    ])
    expect(coding.subagents[CODING_DEPS]).toMatchObject({ parentId: CODING_SCOUT, state: 'idle' })
  })

  it('a declined approval leaves the subagent’s call declined', async () => {
    const { request, state } = await turnAnswering('reject')
    expect(request.status).toBe('rejected')
    expect(
      state.coding.subagents[CODING_SCOUT]!.coding.tools[`${CODING_SCOUT}:call-2`],
    ).toMatchObject({
      status: 'rejected',
    })
  })

  it('saves the agent’s text with its subagents, which a reload places back in order', async () => {
    const { session } = await turnAnswering('approve')
    const [reply] = chatMockMessages(session.session_id)
    expect(reply!.content).toBe(CODING_SUBAGENTS_REPLY)
    const saved = savedCoding([reply!])!
    expect(turnLog(saved).entries.map((e) => e.kind)).toEqual(['text', 'subagent'])
    expect(turnLog(saved).answer).toMatch(/^The scout found/)
    const scout = saved.subagents[CODING_SCOUT]!
    expect(scout).toMatchObject({ title: 'Scout the host', toolCalls: 2 })
    // Its saved calls, grouped, then the subagent it started (its log keeps no text to place it by).
    expect(subagentLog(scout).map((e) => e.kind)).toEqual(['group', 'subagent'])
    expect(saved.subagents[CODING_DEPS]).toMatchObject({ report: 'Every dependency resolves.' })
  })
})
