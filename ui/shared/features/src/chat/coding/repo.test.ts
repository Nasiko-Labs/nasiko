/** The repository check before a coding session opens, against the server's `valid_repo` (routes.rs). */
import { describe, expect, it } from 'vitest'
import { copy } from '../copy'
import { repoProblemText } from '../errors'
import { MAX_REPO_LEN, repoProblem } from './repo'

describe('repoProblem', () => {
  it.each([
    ['', null],
    ['   ', null],
    ['https://github.com/org/repo.git', null],
    ['  https://github.com/org/repo  ', null],
    ['ssh://git@github.com/org/repo.git', null],
    // The host list is the server's setting: only it refuses a host.
    ['https://example.com/org/repo.git', null],
  ])('%j is usable', (value, expected) => {
    expect(repoProblem(value)).toBe(expected)
  })

  it('refuses what the server refuses, in its order', () => {
    expect(repoProblem(`https://github.com/${'a'.repeat(MAX_REPO_LEN)}`)).toEqual({
      kind: 'tooLong',
    })
    expect(repoProblem('github.com/org/repo')).toEqual({ kind: 'notUrl' })
    expect(repoProblem('http://github.com/org/repo')).toEqual({ kind: 'scheme' })
    expect(repoProblem('git://github.com/org/repo')).toEqual({ kind: 'scheme' })
    expect(repoProblem('https://user:token@github.com/org/repo')).toEqual({
      kind: 'credentials',
    })
    expect(repoProblem('https://token@github.com/org/repo')).toEqual({ kind: 'credentials' })
    expect(repoProblem('ssh://git:secret@github.com/org/repo')).toEqual({ kind: 'credentials' })
  })

  it('offers the ssh URL for a scp-like repository', () => {
    expect(repoProblem('git@github.com:org/repo.git')).toEqual({
      kind: 'scpLike',
      fix: 'ssh://git@github.com/org/repo.git',
    })
    expect(repoProblem('git@gitlab.com:/group/sub/repo')).toEqual({
      kind: 'scpLike',
      fix: 'ssh://git@gitlab.com/group/sub/repo',
    })
    // The fix itself passes.
    expect(repoProblem('ssh://git@github.com/org/repo.git')).toBeNull()
  })

  it('words every problem', () => {
    expect(repoProblemText({ kind: 'scpLike', fix: 'x' })).toBe(copy.repo.scpLike)
    expect(repoProblemText({ kind: 'credentials' })).toBe(copy.repo.credentials)
    expect(repoProblemText({ kind: 'tooLong' })).toBe(copy.repo.tooLong)
  })
})
