/**
 * The Files panel's routes on a mock coding session's workspace, as nasiko-cloud-rs
 * `oss/server/src/sessions/routes/workspace.rs` answers them (`list_files`, `read_file`, `save_file`, `download_file`;
 * `workspace_path` and `file_path` decide what a path may name, `browse_error` and `FilesError` the refusals): `{data}`
 * envelopes, `{error, code}` refusals, `409 sandbox_not_running` with the session's `runtime_state` while its sandbox
 * isn't running (the routes never wake it), `409 file_changed` with `current_version` (`""` gone, null a folder).
 *
 * A session opened on a repository starts with a small project (`seedWorkspace`: text, JSON, a nested folder, an
 * image, a file over 1 MiB, a link inside the workspace and one leading out, and the harness's `home`, which the top
 * listing leaves out and every route refuses); one without a repository starts with `home` alone. A file's version is a
 * hash of its text (the server's is SHA-256: opaque either way). Tests reach the files with `codingFilesMockState()`.
 */
import { http, HttpResponse, type HttpHandler } from 'msw'

type MockNode =
  | { kind: 'dir'; modified: number }
  | { kind: 'file'; text: string | null; size: number; modified: number }
  | { kind: 'symlink'; target: string | null; modified: number }
  | { kind: 'other'; modified: number }

/** What the files mock needs of a session: its sandbox's state and its repository. */
interface FilesSession {
  runtimeState(): string
  repo: string | null
}

const ROOT = '/workspace'
const HOME = 'home'
/** The shim's limits: text over 1 MiB isn't shown, a save over 8 MiB isn't written. */
const MAX_TEXT = 1024 * 1024
const MAX_SAVE = 8 * 1024 * 1024
const MAX_PATH = 4096
const MAX_ENTRIES = 2000

let workspaces = new Map<string, Map<string, MockNode>>()
let listingLimit = MAX_ENTRIES

export const resetCodingFilesMock = () => {
  workspaces = new Map()
  listingLimit = MAX_ENTRIES
}

/** FNV-1a over the text, as 64 hex characters: opaque, stable, and changed by any edit. */
export function mockVersion(text: string): string {
  let h = 0x811c9dc5
  for (let i = 0; i < text.length; i++) {
    h ^= text.charCodeAt(i)
    h = Math.imul(h, 0x01000193) >>> 0
  }
  return h.toString(16).padStart(8, '0').repeat(8)
}

const bytes = (text: string) => new TextEncoder().encode(text).length

/** The seeded session's repository (`SEEDED_CODING_REPO`, a date helper): what a session with a repo starts with. */
export const SEED_FILES = {
  readme: '# date-utils\n\nSmall helpers for dates and time zones.\n',
  date: [
    'export function toUtc(date: Date): string {',
    '  return date.toISOString()',
    '}',
    '',
    'export function offsetMinutes(zone: string, at = new Date()): number {',
    "  const local = new Date(at.toLocaleString('en-US', { timeZone: zone }))",
    '  return Math.round((local.getTime() - at.getTime()) / 60_000)',
    '}',
    '',
  ].join('\n'),
  dateTest: [
    "import { describe, expect, it } from 'vitest'",
    "import { offsetMinutes, toUtc } from './date'",
    '',
    "describe('toUtc', () => {",
    "  it('formats UTC', () => expect(toUtc(new Date(0))).toBe('1970-01-01T00:00:00.000Z'))",
    '})',
    '',
  ].join('\n'),
  pkg: '{\n  "name": "date-utils",\n  "version": "1.0.0",\n  "type": "module"\n}\n',
}

function seedWorkspace(repo: string | null, at: number): Map<string, MockNode> {
  const files = new Map<string, MockNode>()
  const dir = (path: string) => files.set(path, { kind: 'dir', modified: at })
  const file = (path: string, text: string) =>
    files.set(path, { kind: 'file', text, size: bytes(text), modified: at })
  dir(HOME)
  dir(`${HOME}/.codex`)
  file(`${HOME}/.codex/auth.json`, '{"token": "mock-secret"}\n')
  if (!repo) return files
  file('README.md', SEED_FILES.readme)
  file('package.json', SEED_FILES.pkg)
  file('.gitignore', 'node_modules\ndist\n')
  dir('src')
  file('src/date.ts', SEED_FILES.date)
  file('src/date.test.ts', SEED_FILES.dateTest)
  file('src/index.ts', "export * from './date'\n")
  dir('docs')
  file('docs/guide.md', '# Guide\n\nCall `toUtc` with a Date.\n')
  dir('docs/api')
  file('docs/api/reference.md', '# Reference\n')
  dir('assets')
  files.set('assets/logo.png', { kind: 'file', text: null, size: 2048, modified: at })
  dir('data')
  files.set('data/events.log', { kind: 'file', text: null, size: 3 * MAX_TEXT, modified: at })
  files.set('latest.ts', { kind: 'symlink', target: 'src/date.ts', modified: at })
  files.set('outside', { kind: 'symlink', target: null, modified: at })
  return files
}

const refusal = (status: number, code: string, error: string, extra: object = {}) =>
  HttpResponse.json({ error, code, ...extra }, { status })
const badPath = (message: string) => refusal(400, 'bad_path', message)

/** `workspace_path`: the workspace-relative path, or the refusal. */
function workspacePath(raw: string): { path: string } | { refused: Response } {
  if (bytes(raw) > MAX_PATH || raw.includes('\0')) return { refused: badPath('that is not a path') }
  let relative = raw
  if (raw === ROOT || raw.startsWith(`${ROOT}/`)) relative = raw.slice(ROOT.length)
  else if (raw.startsWith('/'))
    return { refused: badPath('only paths in the workspace can be named') }
  const parts: string[] = []
  for (const part of relative.split('/')) {
    if (part === '' || part === '.') continue
    if (part === '..') return { refused: badPath('a path may not climb out with ..') }
    parts.push(part)
  }
  if (parts[0] === HOME)
    return {
      refused: refusal(
        403,
        'path_forbidden',
        "the harness's home folder holds its settings and credentials and is not shown",
      ),
    }
  return { path: parts.join('/') }
}

function filePath(raw: string): { path: string } | { refused: Response } {
  const r = workspacePath(raw)
  if ('path' in r && !r.path) return { refused: badPath('name a file in the workspace') }
  return r
}

const notFound = () => refusal(404, 'not_found', 'nothing is there')

export interface FilesMockDeps {
  loggedIn(): boolean
  unauthorized(): Response
  now(): number
  /** The caller's own session by id, or undefined (someone else's, or none: a 404). */
  session(id: string): FilesSession | undefined
}

export function codingFilesHandlers(deps: FilesMockDeps): HttpHandler[] {
  const workspaceOf = (id: string, s: FilesSession) => {
    let files = workspaces.get(id)
    if (!files) {
      files = seedWorkspace(s.repo, deps.now() - 3_600_000)
      workspaces.set(id, files)
    }
    return files
  }
  /** The caller's session's workspace while its sandbox runs, or the refusal. */
  const running = (id: unknown): { files: Map<string, MockNode> } | { refused: Response } => {
    if (!deps.loggedIn()) return { refused: deps.unauthorized() }
    const s = deps.session(String(id))
    if (!s) return { refused: refusal(404, 'session_not_found', 'session not found') }
    const state = s.runtimeState()
    if (state !== 'running')
      return {
        refused: refusal(
          409,
          'sandbox_not_running',
          "the session's sandbox is not running; wake it to browse its files",
          { runtime_state: state },
        ),
      }
    return { files: workspaceOf(String(id), s) }
  }
  /** A link's target, followed while it stays in the workspace. */
  const resolve = (files: Map<string, MockNode>, path: string) => {
    const node = files.get(path)
    if (node?.kind !== 'symlink') return { path, node }
    if (!node.target) return { path, node, outside: true }
    return { path: node.target, node: files.get(node.target) }
  }
  return [
    http.get('/api/sessions/:id/files', ({ params, request }) => {
      const ws = running(params.id)
      if ('refused' in ws) return ws.refused
      const p = workspacePath(new URL(request.url).searchParams.get('path') ?? '')
      if ('refused' in p) return p.refused
      const { node } = resolve(ws.files, p.path)
      if (p.path && !node) return notFound()
      if (p.path && node?.kind !== 'dir')
        return refusal(409, 'not_a_directory', 'that is not a directory')
      const prefix = p.path ? `${p.path}/` : ''
      const entries = [...ws.files.entries()]
        .filter(([path]) => path.startsWith(prefix) && !path.slice(prefix.length).includes('/'))
        .filter(([path]) => p.path || path !== HOME)
        .map(([path, n]) => ({
          name: path.slice(prefix.length),
          kind: n.kind,
          ...(n.kind === 'file' ? { size: n.size } : {}),
          modified: n.modified,
          ...(n.kind === 'symlink' ? { target_inside: n.target !== null } : {}),
        }))
        .sort((a, b) =>
          a.kind === 'dir' && b.kind !== 'dir'
            ? -1
            : b.kind === 'dir' && a.kind !== 'dir'
              ? 1
              : a.name.localeCompare(b.name),
        )
      return HttpResponse.json({
        data: {
          path: p.path,
          entries: entries.slice(0, listingLimit),
          truncated: entries.length > listingLimit,
        },
      })
    }),
    http.get('/api/sessions/:id/files/content', ({ params, request }) => {
      const ws = running(params.id)
      if ('refused' in ws) return ws.refused
      const p = filePath(new URL(request.url).searchParams.get('path') ?? '')
      if ('refused' in p) return p.refused
      const target = resolve(ws.files, p.path)
      if (target.outside) return badPath('the link leads out of the workspace')
      const node = target.node
      if (!node) return notFound()
      if (node.kind !== 'file') return refusal(409, 'not_a_file', 'that is not a file')
      if (node.text === null) {
        return HttpResponse.json({
          data:
            node.size > MAX_TEXT
              ? { kind: 'too_large', size: node.size }
              : { kind: 'binary', size: node.size },
        })
      }
      if (node.size > MAX_TEXT)
        return HttpResponse.json({ data: { kind: 'too_large', size: node.size } })
      return HttpResponse.json({
        data: { kind: 'text', content: node.text, version: mockVersion(node.text) },
      })
    }),
    http.put('/api/sessions/:id/files/content', async ({ params, request }) => {
      const ws = running(params.id)
      if ('refused' in ws) return ws.refused
      const body = (await request.json().catch(() => null)) as Record<string, unknown> | null
      if (
        !body ||
        typeof body.path !== 'string' ||
        typeof body.content !== 'string' ||
        typeof body.version !== 'string'
      )
        return refusal(400, 'invalid_body', 'the body must be {path, content, version}')
      const p = filePath(body.path)
      if ('refused' in p) return p.refused
      if (bytes(body.content) > MAX_SAVE)
        return refusal(413, 'file_too_large', 'the file is over 8 MiB')
      const target = resolve(ws.files, p.path)
      if (target.outside) return badPath('the link leads out of the workspace')
      const node = target.node
      const changed = (current: string | null) =>
        refusal(409, 'file_changed', 'the file changed since it was read', {
          current_version: current,
        })
      if (node && node.kind !== 'file') return changed(null)
      const current = node ? mockVersion(node.text ?? `${node.size}`) : ''
      if (body.version !== current) return changed(current)
      // Its folders come with it, as the shim's write creates them.
      const parts = target.path.split('/')
      for (let i = 1; i < parts.length; i++) {
        const dir = parts.slice(0, i).join('/')
        if (!ws.files.has(dir)) ws.files.set(dir, { kind: 'dir', modified: deps.now() })
      }
      ws.files.set(target.path, {
        kind: 'file',
        text: body.content,
        size: bytes(body.content),
        modified: deps.now(),
      })
      return HttpResponse.json({ data: { version: mockVersion(body.content) } })
    }),
    http.get('/api/sessions/:id/files/download', ({ params, request }) => {
      const ws = running(params.id)
      if ('refused' in ws) return ws.refused
      const p = filePath(new URL(request.url).searchParams.get('path') ?? '')
      if ('refused' in p) return p.refused
      const target = resolve(ws.files, p.path)
      if (target.outside) return badPath('the link leads out of the workspace')
      const node = target.node
      if (!node) return notFound()
      if (node.kind !== 'file') return refusal(409, 'not_a_file', 'that is not a file')
      const name = p.path.slice(p.path.lastIndexOf('/') + 1)
      return new HttpResponse(node.text ?? new Uint8Array(node.size), {
        headers: {
          'Content-Type': 'application/octet-stream',
          'Content-Disposition': `attachment; filename*=UTF-8''${encodeURIComponent(name)}`,
          'X-Content-Type-Options': 'nosniff',
          'Cache-Control': 'no-store',
        },
      })
    }),
  ]
}

/** Tests: a session's files (seeded on first use), to change one as the agent would, and the listing's cap. */
export const codingFilesMockState = () => ({
  /** Writes `text` at `path` in the session's workspace (as the agent's edit), creating it. */
  write: (sessionId: string, path: string, text: string, at = Date.now()) => {
    const files = workspaces.get(sessionId)
    if (!files) throw new Error(`no mock workspace for ${sessionId}: list its files first`)
    files.set(path, { kind: 'file', text, size: bytes(text), modified: at })
  },
  /** The text at `path`, or undefined. */
  read: (sessionId: string, path: string) => {
    const node = workspaces.get(sessionId)?.get(path)
    return node?.kind === 'file' ? (node.text ?? undefined) : undefined
  },
  remove: (sessionId: string, path: string) => void workspaces.get(sessionId)?.delete(path),
  /** The most entries a listing returns (the shim's 2000), lowered to see `truncated`. */
  setListingLimit: (n: number) => {
    listingLimit = n
  },
})
