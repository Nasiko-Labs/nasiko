/** A coding session as its chat shows it: the state chip's state and the repository link (`session.ts`). */
import { describe, expect, it } from 'vitest'
import { emptyTurn } from '../a2aReducer'
import type { LiveTurn } from '../turnMachine'
import { repoLink, sessionState } from './session'

const turn = (over: Partial<LiveTurn>) =>
  ({ coding: true, phase: 'waiting', startedAt: 100, state: emptyTurn(), ...over }) as LiveTurn

describe('sessionState', () => {
  it('is the stored state with no turn of this tab, and nothing for a state this client does not know', () => {
    expect(sessionState('parked', 50, undefined)).toBe('parked')
    expect(sessionState('stopping', 50, undefined)).toBe('stopping')
    expect(sessionState('hibernating', 50, undefined)).toBeNull()
    expect(sessionState(null, 50, undefined)).toBeNull()
  })

  it('follows this tab’s running turn: its sandbox frame is starting, any later frame running', () => {
    const sandbox = { ...emptyTurn(), sandbox: 'starting' as const }
    expect(sessionState('parked', 200, turn({ phase: 'streaming', state: sandbox }))).toBe(
      'starting',
    )
    expect(sessionState('parked', 200, turn({ phase: 'streaming' }))).toBe('running')
    // Sent, no frame yet: what was stored, when it was read after the turn started.
    expect(sessionState('running', 200, turn({ phase: 'waiting' }))).toBe('running')
  })

  it('shows nothing from a read older than this tab’s turn until it is read again', () => {
    expect(sessionState('parked', 50, turn({ phase: 'waiting' }))).toBeNull()
    expect(sessionState('parked', 50, turn({ phase: 'done' }))).toBeNull()
    expect(sessionState('running', 150, turn({ phase: 'done' }))).toBe('running')
    // Another chat's kind of turn never counts.
    expect(sessionState('parked', 50, turn({ coding: undefined, phase: 'streaming' }))).toBe(
      'parked',
    )
  })
})

describe('repoLink', () => {
  it('names org/repo and links it on its host, over https', () => {
    expect(repoLink('https://github.com/org/repo.git')).toEqual({
      label: 'org/repo',
      href: 'https://github.com/org/repo',
    })
    expect(repoLink('https://gitlab.com/group/sub/repo/')).toEqual({
      label: 'group/sub/repo',
      href: 'https://gitlab.com/group/sub/repo',
    })
    expect(repoLink('ssh://git@github.com:2222/org/repo.git')).toEqual({
      label: 'org/repo',
      href: 'https://github.com/org/repo',
    })
  })

  it('an https URL keeps its port; an ssh one is browsed on its host without its ssh port', () => {
    expect(repoLink('https://git.corp:8443/org/repo')).toEqual({
      label: 'org/repo',
      href: 'https://git.corp:8443/org/repo',
    })
    expect(repoLink('https://git.corp:443/org/repo.git').href).toBe('https://git.corp/org/repo')
    expect(repoLink('ssh://git@git.corp:7999/org/repo.git').href).toBe('https://git.corp/org/repo')
  })

  it('anything else is plain text', () => {
    expect(repoLink('git@github.com:org/repo.git')).toEqual({
      label: 'git@github.com:org/repo.git',
      href: null,
    })
    expect(repoLink('http://github.com/org/repo')).toEqual({
      label: 'http://github.com/org/repo',
      href: null,
    })
    expect(repoLink('https://github.com/')).toEqual({ label: 'https://github.com/', href: null })
  })
})
