/**
 * The Files panel's pure rules: workspace paths (what a new file may be named, the harness's `home` left alone), the
 * tree the panel draws from the directories it has read, and the two sides of a changed file's diff, rebuilt from the
 * turn's hunks and the file as it is now.
 */
import type { FileDiff } from '@nasiko/features/chat/coding/changes'
import { tuning } from './tuning'
import type { FileEntry, Listing } from './types'

/** The harness's own directory at the workspace's top (its settings and credentials): never listed, never named. */
const HARNESS_HOME = 'home'

/** `a/b/c.ts` → `c.ts`. */
export const baseName = (path: string) => path.slice(path.lastIndexOf('/') + 1)

/** `a/b/c.ts` → `a/b`; a top-level entry's parent is the workspace, `""`. */
export const parentOf = (path: string) => {
  const at = path.lastIndexOf('/')
  return at < 0 ? '' : path.slice(0, at)
}

/** `a/b/c.ts` → `['a', 'a/b']`: the directories that must be open for it to show. */
export function ancestorsOf(path: string): string[] {
  const parts = path.split('/').slice(0, -1)
  return parts.map((_, i) => parts.slice(0, i + 1).join('/'))
}

const joinPath = (dir: string, name: string) => (dir ? `${dir}/${name}` : name)

/** Whether `path` (workspace-relative, normalized) is the harness's home or inside it. */
const isHarnessHome = (path: string) => path === HARNESS_HOME || path.startsWith(`${HARNESS_HOME}/`)

export type PathProblem = 'empty' | 'folder' | 'escapes' | 'home' | 'tooLong'

/**
 * A new file's path as typed, made workspace-relative (`./`, `/workspace/` and doubled slashes dropped), or why it
 * can't be one: nothing named, a folder named (a trailing `/`), a path that climbs out (`..`) or starts elsewhere (`/`),
 * the harness's `home`, or longer than the server takes. The server checks the same and is the authority.
 */
export function newFilePath(input: string): { path: string } | { problem: PathProblem } {
  let raw = input.trim()
  if (!raw) return { problem: 'empty' }
  if (raw.endsWith('/')) return { problem: 'folder' }
  if (raw === '/workspace' || raw.startsWith('/workspace/')) raw = raw.slice('/workspace'.length)
  else if (raw.startsWith('/')) return { problem: 'escapes' }
  const parts = raw.split('/').filter((p) => p && p !== '.')
  if (!parts.length) return { problem: 'empty' }
  if (parts.includes('..')) return { problem: 'escapes' }
  const path = parts.join('/')
  if (isHarnessHome(path)) return { problem: 'home' }
  if (new TextEncoder().encode(path).length > tuning.MAX_PATH_BYTES) return { problem: 'tooLong' }
  return { path }
}

/** What an entry is to the panel: a folder, something it can open, or something it only lists. */
type EntryKind = 'dir' | 'file' | 'link' | 'outside' | 'other'

function entryKind(entry: FileEntry): EntryKind {
  switch (entry.kind) {
    case 'dir':
      return 'dir'
    case 'file':
      return 'file'
    case 'symlink':
      // A link a read follows opens like a file; one that leads out of the workspace is listed, never read.
      return entry.target_inside ? 'link' : 'outside'
    default:
      return 'other'
  }
}

/** A row the tree draws in place of a folder's entries, or after them. */
export type TreeNote = 'loading' | 'empty' | 'failed' | 'gone' | 'truncated'

export type TreeItem =
  | { id: string; name: string; path: string; kind: 'dir'; children: TreeItem[] }
  | {
      id: string
      name: string
      path: string
      kind: Exclude<EntryKind, 'dir'>
      size: number | null
      modified: number | null
    }
  | { id: string; name: string; path: string; kind: 'note'; note: TreeNote }

/** A directory as the panel has read it. */
export type DirRead =
  | { status: 'pending' }
  | { status: 'error'; gone: boolean }
  | { status: 'success'; listing: Listing }

/** A note row's id: its directory's path and the note, joined by a character no path holds. */
const noteId = (dir: string, note: TreeNote) => `${dir}\u0000${note}`

/**
 * The tree from the directories read so far: the workspace's entries (`""`, without the harness's `home`), each open
 * folder's own under it, and a note where a folder is loading, empty, failed, gone or cut at the server's 2000. A
 * folder not open yet has no children until it is opened (an empty array keeps it a folder).
 */
export function buildTree(
  reads: ReadonlyMap<string, DirRead>,
  notes: Record<TreeNote, string>,
): TreeItem[] {
  const level = (dir: string): TreeItem[] => {
    const read = reads.get(dir)
    const note = (n: TreeNote): TreeItem => ({
      id: noteId(dir, n),
      name: notes[n],
      path: dir,
      kind: 'note',
      note: n,
    })
    if (!read) return []
    if (read.status === 'pending') return [note('loading')]
    if (read.status === 'error') return [note(read.gone ? 'gone' : 'failed')]
    const entries = read.listing.entries.filter(
      (e) => !(dir === '' && e.name === HARNESS_HOME) && e.name !== '' && !e.name.includes('/'),
    )
    const items = entries.map((e): TreeItem => {
      const path = joinPath(dir, e.name)
      const kind = entryKind(e)
      return kind === 'dir'
        ? { id: path, name: e.name, path, kind, children: level(path) }
        : {
            id: path,
            name: e.name,
            path,
            kind,
            size: e.size ?? null,
            modified: e.modified ?? null,
          }
    })
    if (!items.length && dir !== '') return [note('empty')]
    return read.listing.truncated ? [...items, note('truncated')] : items
  }
  return level('')
}

/** The two sides the diff editor compares for a changed file. */
export type DiffSides =
  /** The file at `HEAD`, rebuilt: compare it with the editor's text. */
  | { kind: 'whole'; original: string }
  /** Only the hunks, old and new, between `⋯` lines: the file moved on since, or the diff was cut. */
  | { kind: 'excerpt'; original: string; modified: string }

const stripCr = (s: string) => (s.endsWith('\r') ? s.slice(0, -1) : s)

/** Where `block` sits in `lines` at or after `from`, the place nearest `hint` when it sits in several; -1 if nowhere. */
function findBlock(lines: string[], block: string[], from: number, hint: number): number {
  let best = -1
  for (let i = from; i + block.length <= lines.length; i++) {
    if (block.every((line, j) => lines[i + j] === line)) {
      if (best < 0 || Math.abs(i - hint) < Math.abs(best - hint)) best = i
      else if (i > hint) break
    }
  }
  return best
}

/**
 * The file as `HEAD` has it, from the file as it is now (`current`) and the turn's diff of it: each hunk's new lines
 * are found in the file (near where the hunk says) and replaced by its old ones. A file the agent added was empty at
 * `HEAD`. When a hunk's lines are not in the file any more (it changed since), or the diff was cut, only the hunks are
 * compared.
 */
export function diffSides(current: string, diff: FileDiff): DiffSides {
  if (diff.op === 'add') return { kind: 'whole', original: '' }
  const excerpt = (): DiffSides => {
    const side = (leave: 'add' | 'del') =>
      diff.hunks
        .map((h) =>
          h.lines
            .filter((l) => l.t !== leave)
            .map((l) => stripCr(l.s))
            .join('\n'),
        )
        .join('\n⋯\n')
    return { kind: 'excerpt', original: side('add'), modified: side('del') }
  }
  if (diff.truncated) return excerpt()
  const eol = current.includes('\r\n') ? '\r\n' : '\n'
  const lines = current.split(/\r?\n/)
  const out: string[] = []
  let at = 0
  for (const hunk of diff.hunks) {
    const newSide = hunk.lines.filter((l) => l.t !== 'del').map((l) => stripCr(l.s))
    const oldSide = hunk.lines.filter((l) => l.t !== 'add').map((l) => stripCr(l.s))
    let start: number
    if (!newSide.length) {
      // Lines only removed: git's `+N,0` means after line N, the only place the hunk can say.
      if (hunk.new_start == null || hunk.new_start < at || hunk.new_start > lines.length)
        return excerpt()
      start = hunk.new_start
    } else {
      start = findBlock(lines, newSide, at, hunk.new_start != null ? hunk.new_start - 1 : at)
      if (start < 0) return excerpt()
    }
    out.push(...lines.slice(at, start), ...oldSide)
    at = start + newSide.length
  }
  out.push(...lines.slice(at))
  return { kind: 'whole', original: out.join(eol) }
}

/** The turn's diff of `path`, if a turn this tab saw changed it (a moved file is found under its new path). */
export const changeOf = (files: readonly FileDiff[], path: string | null) =>
  path === null ? undefined : files.find((f) => f.path === path && f.op !== 'delete')
