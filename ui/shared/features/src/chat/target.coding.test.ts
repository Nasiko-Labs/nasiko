/**
 * Coding sessions and Chat's target rules: a user's own harness agent is never an agent New chat offers, an existing
 * coding chat still talks to it, and New chat keeps no coding target (sessions start in Code: `features/code`).
 */
import { describe, expect, it } from 'vitest'
import type { Agent } from '@nasiko/features/agents/types'
import { CODE_DRAFT_KEY, newChatDraftKey } from './drafts'
import { targetIdentity } from './identity'
import { readRememberedTarget, rememberedTargetKey } from './rememberTarget'
import {
  chooserAgents,
  isCodingChat,
  pickerAgents,
  preselectTarget,
  resolveAgentParam,
  resolveChatTarget,
} from './target'

const CODEX = { id: 'codex', name: 'Codex' }
const agent = (over: Partial<Agent>): Agent =>
  ({
    id: '5eed0000-0000-4000-8000-000000000001',
    name: 'qa',
    status: 'running',
    tags: [],
    metadata: {},
    skills: [],
    ...over,
  }) as Agent
const ORDINARY = agent({})
const HARNESS_AGENT = agent({
  id: '5eed0023-0000-4000-8000-000000000001',
  name: 'harness-codex',
  display_name: 'Codex sessions',
  status: 'parked',
  workload_kind: 'harness',
  harness_id: 'codex',
})
const dir = (agents: Agent[]) => ({
  loaded: true,
  byId: new Map(agents.map((a) => [a.id, a])),
  byNameAll: new Map(agents.map((a) => [a.name, [a]])),
})

describe("a user's own harness agent", () => {
  it('is no agent New chat offers, by list, picker, name or id', () => {
    const rows = [ORDINARY, HARNESS_AGENT]
    expect(chooserAgents(rows)).toEqual([ORDINARY])
    expect(pickerAgents(rows)).toEqual({ running: [ORDINARY], stopped: [] })
    expect(resolveAgentParam(HARNESS_AGENT.id, dir(rows))).toEqual({
      kind: 'invalid',
      value: HARNESS_AGENT.id,
    })
    expect(resolveAgentParam('harness-codex', dir(rows))).toEqual({
      kind: 'invalid',
      value: 'harness-codex',
    })
    // The only running agent besides it is the preselect.
    expect(preselectTarget({ remembered: null, agents: rows, typed: false })).toEqual({
      kind: 'agent',
      id: ORDINARY.id,
    })
  })
})

describe('an existing coding chat', () => {
  const row = {
    session_id: 's-1',
    agent_id: HARNESS_AGENT.id,
    agent_url: null,
    title: 'Fix it',
    created_at: '2026-11-01T00:00:00Z',
    agent_name: 'harness-codex',
    harness: 'codex',
  }

  it('talks to the harness agent the directory lists', () => {
    expect(resolveChatTarget(row, [], true, dir([ORDINARY, HARNESS_AGENT]))).toEqual({
      kind: 'direct',
      agent: HARNESS_AGENT,
    })
  })

  it('is never "Agent removed" because the directory lacks its agent (opened elsewhere after it was read)', () => {
    for (const d of [dir([ORDINARY]), { ...dir([]), loaded: false }]) {
      const target = resolveChatTarget(row, [], true, d)
      expect(target).toMatchObject({
        kind: 'direct',
        agent: { id: HARNESS_AGENT.id, workload_kind: 'harness', harness_id: 'codex' },
      })
    }
  })

  it('sends coding turns, as does a chat whose row has not loaded but whose target is a harness agent', () => {
    expect(isCodingChat(row, { kind: 'direct', agent: HARNESS_AGENT })).toBe(true)
    // No row yet: a pending request's agent decided the target.
    expect(isCodingChat(undefined, { kind: 'direct', agent: HARNESS_AGENT })).toBe(true)
    expect(isCodingChat(undefined, { kind: 'direct', agent: ORDINARY })).toBe(false)
    expect(isCodingChat(undefined, { kind: 'loading' })).toBe(false)
    expect(
      isCodingChat(
        { ...row, harness: null, agent_id: ORDINARY.id },
        { kind: 'direct', agent: ORDINARY },
      ),
    ).toBe(false)
  })

  it('without an agent at all is still removed, as any chat is', () => {
    expect(resolveChatTarget({ ...row, agent_id: null }, [], true, dir([]))).toEqual({
      kind: 'readonly',
      why: 'removed',
    })
  })
})

describe('New chat keeps no coding target', () => {
  it('remembers only the Orchestrator or an agent: a stored harness reads as an agent id no one has', () => {
    localStorage.setItem(rememberedTargetKey('u1'), 'coding:codex')
    expect(readRememberedTarget('u1')).toEqual({ kind: 'agent', id: 'coding:codex' })
    expect(
      preselectTarget({ remembered: readRememberedTarget('u1'), agents: [], typed: false }),
    ).toBeNull()
    localStorage.removeItem(rememberedTargetKey('u1'))
  })

  it("keys a typed draft per agent; Code's launcher has one key of its own", () => {
    expect(newChatDraftKey({ agentId: 'a1' })).toBe('new:a1')
    expect(newChatDraftKey({ routed: true })).toBe('new:routed')
    expect(CODE_DRAFT_KEY).toBe('new:code')
  })
})

it("a coding session's identity is its harness", () => {
  expect(targetIdentity({ kind: 'coding', harness: CODEX })).toMatchObject({
    kind: 'coding',
    name: 'Codex',
  })
  expect(targetIdentity({ kind: 'coding', harness: { id: 'claude-code', name: ' ' } }).name).toBe(
    'Claude Code',
  )
})
