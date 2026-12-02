// @vitest-environment node
import { describe, expect, it } from 'vitest'
import type { CodingSession, Harness } from '@nasiko/features/chat/coding/api'
import { copy } from './copy'
import { harnessLabel, lastActivity, pickHarness, runningCount, shortRepo } from './logic'

const harness = (id: string, name: string): Harness => ({
  id,
  name,
  image: `nasiko/harness-${id}:latest`,
  protocol_version: 1,
  enabled: true,
})
const CATALOG = [harness('claude-code', 'Claude Code'), harness('codex', 'Codex')]
const session = (over: Partial<CodingSession>): CodingSession => ({
  session_id: 's',
  harness: 'codex',
  agent_id: 'a',
  runtime_state: 'parked',
  sandbox_ref: null,
  last_turn_at: null,
  suspended_at: null,
  workspace_repo: null,
  desired_mode: null,
  running_turn_id: null,
  ...over,
})

describe('the launcher’s harness', () => {
  it('is ?harness= when listed, else the remembered one, else the first; none without a catalog', () => {
    expect(pickHarness(CATALOG, 'codex', 'claude-code')?.id).toBe('codex')
    expect(pickHarness(CATALOG, 'cursor', 'codex')?.id).toBe('codex')
    expect(pickHarness(CATALOG, undefined, 'gone')?.id).toBe('claude-code')
    expect(pickHarness([], 'codex', 'codex')).toBeNull()
  })
})

describe('a session in the list', () => {
  it('reads its repository as org/repo, its harness from the catalog, its last activity', () => {
    expect(shortRepo('https://github.com/nasiko-labs/date-utils.git')).toBe(
      'nasiko-labs/date-utils',
    )
    expect(shortRepo('ssh://git@github.com/org/repo.git')).toBe('org/repo')
    expect(shortRepo(null)).toBeNull()
    expect(harnessLabel(session({ harness: 'codex' }), CATALOG)).toBe('Codex')
    expect(harnessLabel(session({ harness: 'opencode' }))).toBe('Opencode')
    expect(harnessLabel(session({ harness: null }))).toBeNull()
    expect(lastActivity(session({ last_turn_at: 't1', created_at: 't0' }))).toBe('t1')
    expect(lastActivity(session({ created_at: 't0' }))).toBe('t0')
    expect(lastActivity(session({}))).toBeNull()
  })

  it('counts loaded sessions and the running ones', () => {
    const rows = [
      session({ runtime_state: 'running' }),
      session({}),
      session({ runtime_state: 'x' }),
    ]
    expect(runningCount(rows)).toBe(1)
    expect(copy.list.count(1, false, 0)).toBe('1 session')
    expect(copy.list.count(4, false, 1)).toBe('4 sessions · 1 running')
    expect(copy.list.count(50, true, 0)).toBe('50+ sessions')
  })
})
