import { ApiError } from '@nasiko/data-access/client'
import { describe, expect, it } from 'vitest'
import type { FileDiff } from '@nasiko/features/chat/coding/changes'
import { saveProblem, wakeProblem, workspaceIssue } from './errors'
import { ancestorsOf, buildTree, diffSides, newFilePath, type DirRead } from './logic'
import { readPanelPrefs, writePanelPrefs, DEFAULT_PREFS } from './prefs'
import { createFilesStore, filesActions, isDirty } from './store'

const notes = { loading: 'L', empty: 'E', failed: 'F', gone: 'G', truncated: 'T' }
const listing = (path: string, names: [string, string][], truncated = false): DirRead => ({
  status: 'success',
  listing: { path, truncated, entries: names.map(([name, kind]) => ({ name, kind })) },
})

describe('newFilePath', () => {
  it('makes the path workspace-relative', () => {
    expect(newFilePath(' src//a.ts ')).toEqual({ path: 'src/a.ts' })
    expect(newFilePath('./src/./a.ts')).toEqual({ path: 'src/a.ts' })
    expect(newFilePath('/workspace/src/a.ts')).toEqual({ path: 'src/a.ts' })
  })
  it('refuses what the server would, before asking', () => {
    expect(newFilePath('')).toEqual({ problem: 'empty' })
    expect(newFilePath('src/')).toEqual({ problem: 'folder' })
    expect(newFilePath('../etc/passwd')).toEqual({ problem: 'escapes' })
    expect(newFilePath('/etc/passwd')).toEqual({ problem: 'escapes' })
    expect(newFilePath('home/.codex/auth.json')).toEqual({ problem: 'home' })
    expect(newFilePath('/workspace/home')).toEqual({ problem: 'home' })
    expect(newFilePath('homework.md')).toEqual({ path: 'homework.md' })
    expect(newFilePath(`a/${'x'.repeat(5000)}`)).toEqual({ problem: 'tooLong' })
  })
})

describe('buildTree', () => {
  it('nests open folders, hides the harness home at the top, and notes what is loading or cut', () => {
    const reads = new Map<string, DirRead>([
      [
        '',
        listing(
          '',
          [
            ['home', 'dir'],
            ['src', 'dir'],
            ['docs', 'dir'],
            ['a.md', 'file'],
          ],
          true,
        ),
      ],
      ['src', listing('src', [['home', 'file']])],
      ['docs', { status: 'pending' }],
    ])
    const tree = buildTree(reads, notes)
    expect(tree.map((t) => t.name)).toEqual(['src', 'docs', 'a.md', 'T'])
    const [src, docs] = tree
    // A file named home below the top is an ordinary file.
    expect(src?.kind === 'dir' && src.children.map((c) => c.path)).toEqual(['src/home'])
    expect(docs?.kind === 'dir' && docs.children.map((c) => c.name)).toEqual(['L'])
    expect(ancestorsOf('a/b/c.ts')).toEqual(['a', 'a/b'])
  })
  it('says when an open folder is empty, failed or gone', () => {
    const tree = buildTree(
      new Map<string, DirRead>([
        [
          '',
          listing('', [
            ['a', 'dir'],
            ['b', 'dir'],
            ['c', 'dir'],
          ]),
        ],
        ['a', listing('a', [])],
        ['b', { status: 'error', gone: false }],
        ['c', { status: 'error', gone: true }],
      ]),
      notes,
    )
    expect(tree.map((t) => (t.kind === 'dir' ? t.children[0]?.name : null))).toEqual([
      'E',
      'F',
      'G',
    ])
  })
})

describe('diffSides', () => {
  const diff = (hunks: FileDiff['hunks'], extra: Partial<FileDiff> = {}): FileDiff => ({
    op: 'modify',
    path: 'a.ts',
    added: 0,
    removed: 0,
    exact: true,
    hunks,
    ...extra,
  })
  it('rebuilds the file at HEAD from the file now and the hunks', () => {
    const now = 'one\nTWO\nthree\nfour\n'
    const sides = diffSides(
      now,
      diff([
        {
          old_start: 1,
          new_start: 1,
          lines: [
            { t: 'ctx', s: 'one' },
            { t: 'del', s: 'two' },
            { t: 'add', s: 'TWO' },
            { t: 'ctx', s: 'three' },
          ],
        },
      ]),
    )
    expect(sides).toEqual({ kind: 'whole', original: 'one\ntwo\nthree\nfour\n' })
  })
  it('puts back lines that were only removed, and finds a hunk whose numbers are a guess', () => {
    const now = 'a\nb\nc\n'
    expect(
      diffSides(now, diff([{ old_start: 2, new_start: 1, lines: [{ t: 'del', s: 'x' }] }])),
    ).toEqual({ kind: 'whole', original: 'a\nx\nb\nc\n' })
    expect(
      diffSides(
        now,
        diff([
          {
            old_start: 40,
            new_start: 40,
            lines: [
              { t: 'ctx', s: 'b' },
              { t: 'add', s: 'c' },
            ],
          },
        ]),
      ),
    ).toEqual({ kind: 'whole', original: 'a\nb\n' })
  })
  it('compares only the hunks when the file moved on, or the diff was cut', () => {
    const hunks = [
      {
        old_start: 1,
        new_start: 1,
        lines: [
          { t: 'del' as const, s: 'old' },
          { t: 'add' as const, s: 'new' },
        ],
      },
    ]
    expect(diffSides('something else\n', diff(hunks))).toEqual({
      kind: 'excerpt',
      original: 'old',
      modified: 'new',
    })
    expect(diffSides('new\n', diff(hunks, { truncated: true })).kind).toBe('excerpt')
    expect(diffSides('anything', diff([], { op: 'add' }))).toEqual({ kind: 'whole', original: '' })
  })
})

describe('errors', () => {
  const err = (status: number, body: object) => new ApiError(status, body, '/x', 'm')
  it('tells the workspace’s state from one path’s refusal', () => {
    expect(workspaceIssue(err(409, { code: 'sandbox_not_running', runtime_state: 'parked' }))).toBe(
      'asleep',
    )
    expect(
      workspaceIssue(err(409, { code: 'sandbox_not_running', runtime_state: 'starting' })),
    ).toBe('starting')
    expect(workspaceIssue(err(502, { code: 'sandbox_error' }))).toBe('unreachable')
    expect(workspaceIssue(err(404, { code: 'not_found' }))).toBeNull()
  })
  it('reads a save’s conflict and a wake’s refusal', () => {
    expect(saveProblem(err(409, { code: 'file_changed', current_version: 'abc' }))).toEqual({
      kind: 'conflict',
      currentVersion: 'abc',
    })
    expect(saveProblem(err(409, { code: 'file_changed', current_version: null }))).toEqual({
      kind: 'conflict',
      currentVersion: null,
    })
    expect(saveProblem(err(413, { code: 'file_too_large' }))).toEqual({ kind: 'tooLarge' })
    expect(wakeProblem(err(409, { code: 'session_busy', runtime_state: 'stopping' }))).toBe(
      'stopping',
    )
    expect(wakeProblem(err(403, { code: 'harness_sessions_disabled' }))).toBe('disabled')
  })
})

describe('store', () => {
  it('keeps an unsaved edit over a newer read, and asks before dropping it', () => {
    const store = createFilesStore()
    const a = filesActions(store)
    a.open('a.ts')
    a.loaded('a.ts', 'v1', 'h1')
    a.edit('mine')
    expect(isDirty(store.getState())).toBe(true)
    a.loaded('a.ts', 'theirs', 'h2')
    expect(store.getState().buffer).toMatchObject({ draft: 'mine', version: 'h1' })
    a.open('b.ts')
    expect(store.getState()).toMatchObject({ openPath: 'a.ts', pending: { kind: 'open' } })
    a.answerPending(false)
    expect(store.getState()).toMatchObject({ openPath: 'a.ts', pending: null })
    a.saved('a.ts', 'mine', 'h3')
    expect(isDirty(store.getState())).toBe(false)
    a.open('b.ts')
    expect(store.getState()).toMatchObject({ openPath: 'b.ts', buffer: null })
  })
})

describe('prefs', () => {
  it('remembers the panel per viewer and survives blocked or corrupt storage', () => {
    expect(readPanelPrefs('u1')).toEqual(DEFAULT_PREFS)
    writePanelPrefs('u1', { open: false, width: 512 })
    expect(readPanelPrefs('u1')).toEqual({ open: false, width: 512 })
    expect(readPanelPrefs('u2')).toEqual(DEFAULT_PREFS)
    localStorage.setItem('ui-lab:chat-draft:u3:meta:files-panel', '{nope')
    expect(readPanelPrefs('u3')).toEqual(DEFAULT_PREFS)
  })
})
