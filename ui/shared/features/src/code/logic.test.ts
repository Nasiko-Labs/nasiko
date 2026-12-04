// @vitest-environment node
import { describe, expect, it } from 'vitest'
import type { Agent } from '@nasiko/features/agents/types'
import type { CodingSession, Harness } from '@nasiko/features/chat/coding/api'
import { copy } from './copy'
import {
  harnessLabel,
  lastActivity,
  ownHarnessAgent,
  pickHarness,
  repoInTask,
  runningCount,
  shortRepo,
} from './logic'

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

describe('ownHarnessAgent', () => {
  const agent = (id: string, harness: string | null, kind = 'harness') =>
    ({ id, harness_id: harness, workload_kind: kind }) as unknown as Agent

  it('finds the caller’s harness agent of that harness in the directory first', () => {
    const directory = [agent('a1', 'codex', 'agent'), agent('h1', 'codex'), agent('h2', 'opencode')]
    expect(ownHarnessAgent('codex', directory, [{ harness: 'codex', agent_id: 'old' }])).toBe('h1')
    expect(ownHarnessAgent('opencode', directory, [])).toBe('h2')
  })

  it('falls back to a listed session of that harness, and is null for a first session', () => {
    expect(ownHarnessAgent('codex', undefined, [{ harness: 'codex', agent_id: 's1' }])).toBe('s1')
    expect(ownHarnessAgent('codex', [], [{ harness: 'codex', agent_id: null }])).toBeNull()
    expect(ownHarnessAgent('claude-code', [agent('h1', 'codex')], [])).toBeNull()
  })
})

describe('repoInTask', () => {
  it.each([
    ['Add tests in https://github.com/acme/web please', 'https://github.com/acme/web'],
    ['Fix https://github.com/acme/web.', 'https://github.com/acme/web'],
    ['Fix https://github.com/acme/web/ now', 'https://github.com/acme/web/'],
    ['Look at https://gitlab.example.com/acme/web.git', 'https://gitlab.example.com/acme/web.git'],
    ['Clone git@github.com:org/repo.git and fix it', 'git@github.com:org/repo.git'],
    ['Clone ssh://git@github.com/org/repo.git', 'ssh://git@github.com/org/repo.git'],
    // Its own words are checked afterwards (repoWords): found as written.
    ['http://github.com/org/repo', 'http://github.com/org/repo'],
    ['https://me:token@github.com/org/repo', 'https://me:token@github.com/org/repo'],
    // The first that reads as a repository, past a docs link.
    [
      'See https://docs.example.com/guide then fix (https://github.com/a/b)',
      'https://github.com/a/b',
    ],
  ])('%s → %s', (task, repo) => {
    expect(repoInTask(task)).toBe(repo)
  })

  it.each([
    'Add tests for the date helper',
    'See https://github.com/acme/web/issues/12',
    'Read https://docs.example.com/guide',
    'https://github.com/acme',
  ])('%s names none', (task) => {
    expect(repoInTask(task)).toBeNull()
  })
})
