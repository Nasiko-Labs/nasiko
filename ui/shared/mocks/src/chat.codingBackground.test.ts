/**
 * The chat mock's background phase (`coding-background`; the "Wire contract for live delivery", revision 2): a turn whose
 * subagents work on after its answer names the phase as it starts and on its terminal frame; the phase is a task of its
 * own, replaying its latest frames to a new reader, read through
 * `tasks/resubscribe` from then on, saved into the launching reply and as the agent's own cycle messages, reported by
 * the session's `background`, stopped one subagent at a time or all at once (`tasks/cancel`), and handed over to a new
 * message; a subagent's transcript is read from the session's sandbox.
 */
import { afterEach, describe, expect, it } from 'vitest'
import { readSse, type SseEvent } from '@nasiko/data-access/sse'
import { emptyTurn, reduceSseEvent } from '@nasiko/features/chat/a2aReducer'
import {
  backgroundOver,
  cycleTag,
  emptyBackground,
  foldBackground,
  launchedBackground,
} from '@nasiko/features/chat/coding/background'
import { codingSessionSchema } from '@nasiko/features/chat/coding/types'
import { dispatchBody } from '@nasiko/features/chat/send'
import { now, seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import {
  CODING_BG_CYCLES,
  CODING_BG_MAPPER_REPORT,
  CODING_BG_REPLY,
  CODING_BG_WRITER_REPORT,
} from './chat'
import {
  chatMockBackgroundTasks,
  chatMockMessages,
  chatMockRequests,
  configureChatMock,
} from './chatStore'
import { configureMocks } from './handlers'

setupPinnedSeed()
afterEach(() => configureMocks({ seed, now, loggedIn: true, chatVariants: [] }))

const url = (p: string) => new URL(p, globalThis.location.origin).toString()
const post = (p: string, body?: unknown) =>
  fetch(url(p), {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Accept: 'text/event-stream' },
    body: body === undefined ? undefined : JSON.stringify(body),
  })
const rpc = (method: string, id: string) => ({ jsonrpc: '2.0', id: 'r', method, params: { id } })

async function readSession(sessionId: string) {
  const res = await fetch(url(`/api/sessions/${sessionId}`))
  return codingSessionSchema.parse(((await res.json()) as { data: unknown }).data)
}

/**
 * Open a session and run `coding-background`'s turn to its end: the phase it names, and the session. `stretchMs` slows
 * the phase, so a test can act while its subagents work.
 */
async function launch(
  harness = 'claude-code',
  stretchMs = 0,
  scenario:
    | 'coding-background'
    | 'coding-background-approval'
    | 'coding-background-carried' = 'coding-background',
) {
  configureChatMock({ scenario, backgroundStretchMs: stretchMs })
  const res = await post('/api/sessions', { harness })
  const session = codingSessionSchema.parse(((await res.json()) as { data: unknown }).data)
  const turn = await post(
    '/api/orchestrator/a2a',
    dispatchBody({
      rpcId: 'r1',
      messageId: 'm1',
      sessionId: session.session_id,
      chatMode: 'direct',
      agentId: session.agent_id ?? '',
      text: 'map the routes and write the migration',
    }),
  )
  const events: SseEvent[] = []
  await readSse(turn, (batch) => events.push(...batch))
  const state = events.reduce((s, e) => reduceSseEvent(s, e).state, emptyTurn())
  return { session, taskId: state.backgroundTaskId ?? '', state, events }
}

/** Follow the phase from now to its end, as the page does. */
async function follow(agentId: string, taskId: string, frames: unknown[] = []) {
  const res = await post(`/api/agents/${agentId}`, rpc('tasks/resubscribe', taskId))
  expect(res.headers.get('content-type')).toContain('text/event-stream')
  let state = emptyBackground()
  await readSse(res, (batch) => {
    frames.push(...batch.map((e) => JSON.parse(e.data) as unknown))
    state = batch.reduce(foldBackground, state)
  })
  return state
}

type Frame = {
  statusUpdate?: {
    metadata?: Record<string, { cycle_id?: string; message_id?: string } | undefined>
    status?: { message?: { parts?: { data?: { seq?: number } }[] } }
  }
}
/** Each frame's `metadata[key]`, where it has one. */
const marks = (frames: unknown[], key: string) =>
  frames.flatMap((f) => {
    const mark = (f as Frame).statusUpdate?.metadata?.[key]
    return mark ? [mark] : []
  })

describe('a turn whose subagents work on (coding-background)', () => {
  it('answers at once and names its background phase; the reply keeps its subagents and the phase', async () => {
    const { session, taskId, state } = await launch()
    expect(taskId).not.toBe('')
    expect(state.coding.subagentOrder).toHaveLength(2)
    const [reply] = chatMockMessages(session.session_id)
    expect(reply!.content).toBe(CODING_BG_REPLY)
    expect(launchedBackground([reply!])).toEqual({ taskId, ended: null })
    // While it runs, the session says so, with its subagents.
    const running = await readSession(session.session_id)
    expect(running.background).toMatchObject({ task_id: taskId })
    expect(running.background?.subagents.map((s) => s.state)).toEqual(['running', 'running'])
  })

  it('streams the phase to its end: subagents report, the agent writes cycles of its own, then it ends done', async () => {
    const { session, taskId } = await launch()
    const state = await follow(session.agent_id ?? '', taskId)
    expect(backgroundOver(state)).toBe(true)
    expect(state.turn.backgroundEnded).toEqual({ reason: 'done' })
    const subs = Object.values(state.subagents.subagents)
    expect(subs.map((s) => [s.state, s.report])).toEqual([
      ['idle', CODING_BG_MAPPER_REPORT],
      ['idle', CODING_BG_WRITER_REPORT],
    ])
    // Root work after a subagent ended is a cycle of its own.
    expect(state.cycles.map((c) => c.coding.reply)).toEqual(CODING_BG_CYCLES)
    expect(state.marked).toBe(true)
    // What started each is said when it is saved (its start says `origin: null`, as the real server's).
    expect(state.cycles.map((c) => c.origin)).toEqual(['task-notification', 'task-notification'])
    // Saved: each cycle as a message of its own, and the launching reply with how its subagents stand and why it ended.
    const messages = chatMockMessages(session.session_id)
    const cycles = messages.filter((m) => cycleTag(m))
    expect(cycles.map((m) => m.content)).toEqual(CODING_BG_CYCLES)
    expect(cycleTag(cycles[0]!)).toEqual({ taskId, origin: 'task-notification' })
    expect(launchedBackground(messages)).toEqual({ taskId, ended: 'done' })
    expect((await readSession(session.session_id)).background).toBeNull()
    // Over: nothing to join any more.
    const late = await post(`/api/agents/${session.agent_id}`, rpc('tasks/resubscribe', taskId))
    expect(await late.json()).toMatchObject({ error: { code: -32001 } })
  })

  it('marks each cycle as it starts and as it is saved, and numbers its own frames from 1', async () => {
    const { session, taskId } = await launch()
    const frames: unknown[] = []
    const state = await follow(session.agent_id ?? '', taskId, frames)
    const started = marks(frames, 'background_cycle')
    const saved = marks(frames, 'background_cycle_ended')
    expect(started.map((m) => (m as { origin?: unknown }).origin)).toEqual([null, null])
    expect(started.map((m) => m.cycle_id)).toEqual(saved.map((m) => m.cycle_id))
    expect(started).toHaveLength(2)
    // Each saved cycle names the message it was saved as: the page replaces its live cycle with that row.
    const messages = chatMockMessages(session.session_id).filter((m) => cycleTag(m))
    expect(saved.map((m) => m.message_id)).toEqual(messages.map((m) => m.id))
    expect(state.cycles.map((c) => c.messageId)).toEqual(messages.map((m) => m.id))
    const seqs = frames.flatMap(
      (f) => (f as Frame).statusUpdate?.status?.message?.parts?.map((p) => p.data?.seq) ?? [],
    )
    const numbered = seqs.filter((n): n is number => typeof n === 'number')
    expect(numbered[0]).toBe(1)
    expect(numbered).toEqual([...numbered].sort((a, b) => a - b))
  })

  it('stops one subagent on request (its id encoded), refuses one already stopped, and asks for one not in the snapshot yet', async () => {
    const { session, taskId } = await launch('claude-code', 200)
    const [mapper] = (await readSession(session.session_id)).background!.subagents
    const stop = (id: string) =>
      post(`/api/sessions/${session.session_id}/subagents/${encodeURIComponent(id)}/stop`)
    const following = follow(session.agent_id ?? '', taskId)
    const asked = await stop(mapper!.id)
    expect(asked.status).toBe(202)
    expect(await asked.json()).toEqual({ data: { subagent_id: mapper!.id, state: 'stopping' } })
    const again = await stop(mapper!.id)
    expect(again.status).toBe(409)
    expect(await again.json()).toMatchObject({ code: 'subagent_not_running' })
    // Contract revision 2: during a phase, an id not in its snapshot yet is still asked.
    expect((await stop('nobody')).status).toBe(202)
    const state = await following
    // Once the phase is over, one the session never knew is not found.
    expect(await (await stop('nobody')).json()).toMatchObject({ code: 'subagent_not_found' })
    expect(state.subagents.subagents[mapper!.id]).toMatchObject({
      state: 'idle',
      stopReason: 'cancelled',
    })
  })

  it('tasks/cancel stops every subagent still at work and ends the phase stopped', async () => {
    const { session, taskId } = await launch('claude-code', 200)
    const following = follow(session.agent_id ?? '', taskId)
    const cancel = await post(`/api/agents/${session.agent_id}`, rpc('tasks/cancel', taskId))
    expect(await cancel.json()).toMatchObject({ result: { id: taskId } })
    const state = await following
    expect(state.turn.backgroundEnded).toEqual({ reason: 'stopped' })
    expect(Object.values(state.subagents.subagents).map((s) => s.stopReason)).toEqual([
      'cancelled',
      'cancelled',
    ])
  })

  it('a new message takes the session over: the phase ends handed_over and the turn runs', async () => {
    const { session, taskId } = await launch('claude-code', 300)
    configureChatMock({ scenario: 'coding-plain' })
    const following = follow(session.agent_id ?? '', taskId)
    const next = await post(
      '/api/orchestrator/a2a',
      dispatchBody({
        rpcId: 'r2',
        messageId: 'm2',
        sessionId: session.session_id,
        chatMode: 'direct',
        agentId: session.agent_id ?? '',
        text: 'and one more thing',
      }),
    )
    expect(next.status).toBe(200)
    void next.body?.cancel()
    expect((await following).turn.backgroundEnded).toEqual({ reason: 'handed_over' })
    expect(chatMockBackgroundTasks().every((t) => !t.live)).toBe(true)
  })

  it('reads a subagent’s transcript from a running sandbox; asleep it is 409, OpenCode’s 404', async () => {
    const { session, taskId } = await launch()
    await follow(session.agent_id ?? '', taskId)
    // Codex-style ids hold a `:`, which the path encodes.
    const id = `${session.session_id}:subagent:1`
    const path = `/api/sessions/${session.session_id}/subagents/${encodeURIComponent(id)}/transcript`
    const read = await (await fetch(url(path))).json()
    expect(read).toMatchObject({ data: { subagent_id: id } })
    const entries = (read as { data: { entries: { role: string; text?: string }[] } }).data.entries
    expect(entries[0]).toMatchObject({ role: 'user' })
    expect(entries.at(-1)).toMatchObject({ role: 'assistant', text: CODING_BG_MAPPER_REPORT })
    await post(`/api/sessions/${session.session_id}/suspend`)
    const asleep = await fetch(url(path))
    expect(asleep.status).toBe(409)
    expect(await asleep.json()).toMatchObject({
      code: 'sandbox_not_running',
      runtime_state: 'parked',
    })
    const other = await launch('opencode')
    const none = await fetch(
      url(`/api/sessions/${other.session.session_id}/subagents/x/transcript`),
    )
    expect(await none.json()).toMatchObject({ code: 'transcript_unavailable' })
  })

  it('a subagent’s approval asked while the phase runs is stored under the phase, which waits for it and goes on', async () => {
    const { session, taskId } = await launch('claude-code', 0, 'coding-background-approval')
    const following = follow(session.agent_id ?? '', taskId)
    await expect.poll(() => chatMockRequests(session.session_id).length, { timeout: 5000 }).toBe(1)
    const [request] = chatMockRequests(session.session_id)
    expect(request).toMatchObject({
      status: 'pending',
      // The real server keeps a coding approval's task id null (contract revision 2).
      execution: { origin: 'coding_agent', task_id: null },
      question: { kind: 'acp_tool_permission', subagent: { title: 'Write the migration' } },
    })
    // It waits: the phase is still live while the request is open.
    expect(chatMockBackgroundTasks().find((t) => t.taskId === taskId)?.live).toBe(true)
    const answered = await post(`/api/hitl/${request!.id}/resolve`, { decision: 'approve' })
    expect(answered.status).toBe(200)
    const state = await following
    const writer = state.subagents.subagents[`${session.session_id}:subagent:2`]!
    expect(writer.coding.tools[`${session.session_id}:subagent:2:call-2`]).toMatchObject({
      status: 'completed',
    })
    expect(state.subagents.approvals[request!.id]).toMatchObject({ status: 'approved' })
    expect(writer).toMatchObject({ state: 'idle' })
    expect(state.turn.backgroundEnded).toEqual({ reason: 'done' })
  })

  it('names its phase on a working frame before its terminal one, and a new reader gets its latest frames again', async () => {
    const { session, taskId, events } = await launch('claude-code', 150)
    const named = events.findIndex((e) => e.data.includes('"background_task_id"'))
    const terminal = events.findIndex((e) => e.data.includes('TASK_STATE_COMPLETED'))
    expect(named).toBeGreaterThanOrEqual(0)
    expect(named).toBeLessThan(terminal)
    const first: unknown[] = []
    const reading = follow(session.agent_id ?? '', taskId, first)
    await expect.poll(() => first.length, { timeout: 5000 }).toBeGreaterThan(3)
    // A second reader, as a page reconnecting: the phase's frames so far again, with their own seq, then the rest.
    const again: unknown[] = []
    const replayed = await follow(session.agent_id ?? '', taskId, again)
    const whole = await reading
    const seqsOf = (frames: unknown[]) =>
      frames.flatMap(
        (f) => (f as Frame).statusUpdate?.status?.message?.parts?.map((p) => p.data?.seq) ?? [],
      )
    expect(seqsOf(again)[0]).toBe(1)
    expect(seqsOf(again)).toEqual(seqsOf(first))
    // Folded on top of what the first reader had, the replay doubles nothing.
    const both = again
      .map((f) => ({ event: 'message', data: JSON.stringify(f) }))
      .reduce(foldBackground, whole)
    expect(both.cycles.map((c) => c.coding.reply)).toEqual(CODING_BG_CYCLES)
    expect(replayed.cycles.map((c) => c.coding.reply)).toEqual(CODING_BG_CYCLES)
  })

  it('a request the turn asked and left pending is carried into the phase, which waits for it and closes it as its own', async () => {
    const { session, taskId } = await launch('claude-code', 0, 'coding-background-carried')
    const [request] = chatMockRequests(session.session_id)
    // Asked by the turn; the real server keeps a coding approval's task id null.
    expect(request).toMatchObject({
      status: 'pending',
      execution: { origin: 'coding_agent', task_id: null },
    })
    const following = follow(session.agent_id ?? '', taskId)
    await expect
      .poll(() => chatMockBackgroundTasks().find((t) => t.taskId === taskId)?.live)
      .toBe(true)
    // A coding approval is never reconnected to: answered where it waits.
    const answered = await post(`/api/hitl/${request!.id}/resolve`, { decision: 'approve' })
    expect(answered.status).toBe(200)
    const body = dispatchBody({
      rpcId: 'r2',
      messageId: 'm2',
      sessionId: session.session_id,
      chatMode: 'direct',
      agentId: session.agent_id ?? '',
      text: '',
    }) as { params: { metadata?: Record<string, unknown> } }
    const reconnect = await post('/api/orchestrator/a2a', {
      ...body,
      params: {
        ...body.params,
        metadata: { ...body.params.metadata, reconnect_after_hitl_id: request!.id },
      },
    })
    expect(reconnect.status).toBe(400)
    const state = await following
    const writer = state.subagents.subagents[`${session.session_id}:subagent:2`]!
    expect(writer.coding.tools[`${session.session_id}:subagent:2:call-2`]).toMatchObject({
      status: 'completed',
    })
    expect(state.turn.backgroundEnded).toEqual({ reason: 'done' })
    expect(chatMockRequests(session.session_id)[0]).toMatchObject({ status: 'resolved' })
  })

  it('a hand-over keeps a carried request open: the next turn asks it again under the same id and waits for its answer', async () => {
    configureChatMock({ backgroundHeld: true })
    const { session } = await launch('claude-code', 0, 'coding-background-carried')
    const [request] = chatMockRequests(session.session_id)
    configureChatMock({ scenario: 'coding-plain' })
    const turn = await post(
      '/api/orchestrator/a2a',
      dispatchBody({
        rpcId: 'r2',
        messageId: 'm2',
        sessionId: session.session_id,
        chatMode: 'direct',
        agentId: session.agent_id ?? '',
        text: 'leave the tests for later',
      }),
    )
    const frames: string[] = []
    const reading = readSse(turn, (batch) => frames.push(...batch.map((e) => e.data)))
    // The phase it took over ended `handed_over`, and its open request is still open, under the same id.
    const asking = () => frames.find((f) => f.includes('"type":"hitl"'))
    await expect.poll(asking, { timeout: 5000 }).toBeTruthy()
    expect(asking()).toContain(request!.id)
    expect(chatMockBackgroundTasks().every((t) => !t.live)).toBe(true)
    expect(chatMockRequests(session.session_id).map((r) => [r.id, r.status])).toEqual([
      [request!.id, 'pending'],
    ])
    // Answered once, it is delivered where the new turn waits: the writer's call runs and the turn ends.
    expect((await post(`/api/hitl/${request!.id}/resolve`, { decision: 'approve' })).status).toBe(
      200,
    )
    await reading
    const after = frames.join('\n')
    expect(after).toContain('"status":"approved"')
    expect(after).toContain('TASK_STATE_COMPLETED')
    expect(chatMockRequests(session.session_id)).toEqual([
      expect.objectContaining({ id: request!.id, status: 'resolved' }),
    ])
  })
})
