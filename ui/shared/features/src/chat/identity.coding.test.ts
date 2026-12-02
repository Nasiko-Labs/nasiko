/**
 * A coding session's chat (a row with `harness`): its own kind, named for its harness, otherwise a direct chat.
 */
import { describe, expect, it } from 'vitest'
import type { Agent } from '@nasiko/features/agents/types'
import { chatKind } from './format'
import { chatIdentity, harnessName } from './identity'
import { resolveChatTarget } from './target'
import type { ChatSessionRow } from './types'

const harnessAgent = {
  id: 'h1',
  name: 'harness-codex',
  display_name: 'Codex sessions',
  status: 'parked',
  skills: [],
  tags: [],
  metadata: {},
} as unknown as Agent
const row = (over: Partial<ChatSessionRow>): ChatSessionRow => ({
  session_id: 's',
  agent_id: 'h1',
  agent_url: null,
  title: 'Coding session',
  created_at: '2026-03-20T10:00:00Z',
  agent_name: 'harness-codex',
  is_coding_agent: false,
  harness: 'codex',
  runtime_state: 'starting',
  ...over,
})
const catalog = [
  { id: 'codex', name: 'Codex' },
  { id: 'claude-code', name: 'Claude Code' },
]

describe('chatKind', () => {
  it('is coding whenever the row names a harness, before the recorded rule', () => {
    expect(chatKind(row({}))).toBe('coding')
    expect(chatKind(row({ is_coding_agent: true }))).toBe('coding')
    expect(chatKind(row({ agent_id: null, agent_url: null }))).toBe('coding')
  })

  it('reads a null or absent harness (an older server) as any other chat', () => {
    expect(chatKind(row({ harness: null }))).toBe('direct')
    const { harness: _h, runtime_state: _r, ...older } = row({})
    expect(chatKind(older)).toBe('direct')
    expect(chatKind({ ...older, is_coding_agent: true })).toBe('recorded')
  })
})

describe('harnessName', () => {
  it('takes the catalog’s name, else makes the id readable', () => {
    expect(harnessName('codex', catalog)).toBe('Codex')
    expect(harnessName('claude-code', catalog)).toBe('Claude Code')
    expect(harnessName('claude-code')).toBe('Claude Code')
    expect(harnessName('opencode', catalog)).toBe('Opencode')
    expect(harnessName('my_harness.v2')).toBe('My Harness V2')
  })
})

describe('chatIdentity for a coding session', () => {
  const dir = new Map([['h1', harnessAgent]])

  it('is named for its harness, with the harness agent’s id and status', () => {
    expect(chatIdentity(row({}), dir, 'admin', catalog)).toEqual({
      kind: 'coding',
      name: 'Codex',
      railLabel: 'Codex',
      subline: 'Coding session',
      agentId: 'h1',
      status: 'parked',
    })
  })

  it('falls back to the readable id without a catalog, and to no status outside the directory', () => {
    expect(chatIdentity(row({ harness: 'claude-code' }), undefined)).toMatchObject({
      kind: 'coding',
      name: 'Claude Code',
      status: undefined,
    })
  })

  it('targets its agent as a direct chat does', () => {
    const target = resolveChatTarget(row({}), [], true, {
      loaded: true,
      byId: dir,
      byNameAll: new Map(),
    })
    expect(target).toEqual({ kind: 'direct', agent: harnessAgent })
  })
})
