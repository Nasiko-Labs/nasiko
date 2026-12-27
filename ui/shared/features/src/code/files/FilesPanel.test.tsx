/**
 * A coding session's side panel on `/code/<id>`: the Files tab's tree, opening, editing and saving a file, a save that
 * meets the agent's edit, files with no text, a sleeping sandbox, New file, the turn's changes, and the phone's sheet.
 * Monaco can't run under jsdom, so the editor chunk is a plain text box here (the chunk itself is the build's to check).
 */
import { cleanup, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { http, HttpResponse } from 'msw'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { copy as chatCopy } from '@nasiko/features/chat/copy'
import { clearDrafts } from '@nasiko/features/chat/drafts'
import { sessionLimitWords } from '@nasiko/features/chat/coding/session'
import { emptyCoding } from '@nasiko/features/chat/codingEvents'
import { rememberCoding } from '@nasiko/features/chat/codingMemory'
import { clearChatRegistry } from '@nasiko/features/chat/registry'
import { codingFilesMockState, mockVersion, SEED_FILES } from '@nasiko/mocks/codingFiles'
import { codingSessionsMockState, SEEDED_CODING_SESSION } from '@nasiko/mocks/codingSessions'
import { configureMocks } from '@nasiko/mocks/handlers'
import { FIXED, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { recordRequestBodies, recordRequests, server } from '@nasiko/testing/setup'
import { copy } from './copy'

vi.mock('./editor/CodeEditor', () => ({
  TextEditor: (p: { value: string; label: string; onChange(v: string): void; onSave(): void }) => (
    <textarea
      aria-label={p.label}
      value={p.value}
      onChange={(e) => p.onChange(e.target.value)}
      onKeyDown={(e) => {
        if ((e.metaKey || e.ctrlKey) && e.key === 's') {
          e.preventDefault()
          p.onSave()
        }
      }}
    />
  ),
  DiffView: (p: { original: string; modified: string; label: string }) => (
    <div role="region" aria-label={p.label} data-original={p.original} data-modified={p.modified} />
  ),
}))

setupPinnedSeed()

beforeEach(() => {
  configureMocks({ chatVariants: ['coding-session'] })
})

afterEach(() => {
  server.events.removeAllListeners()
  clearChatRegistry()
  clearDrafts()
  vi.unstubAllGlobals()
})

const ID = SEEDED_CODING_SESSION

/** The seeded session, awake, so its files can be read. */
async function awake() {
  await fetch(new URL('/api/sessions', globalThis.location.origin))
  codingSessionsMockState().setRuntimeState(ID, 'running')
}

const panel = () => screen.findByRole('complementary', { name: copy.label })
const tree = async () => within(await panel()).findByRole('tree', { name: copy.workspace.tree })
const row = async (name: RegExp | string) => within(await tree()).findByRole('treeitem', { name })

it('lists the workspace without the harness home, and opens folders as asked', async () => {
  await awake()
  const recorded = recordRequests()
  renderApp(`/code/${ID}`)
  await row(/README\.md/)
  const items = within(await tree()).getAllByRole('treeitem')
  expect(items.map((i) => i.textContent)).toEqual(
    expect.arrayContaining(['src', 'docs', 'README.md', 'package.json']),
  )
  expect(items.some((i) => /^home/.test(i.textContent ?? ''))).toBe(false)
  expect(await row(/^outside/)).toHaveTextContent(copy.entry.outside)
  // A folder opens on a click, its entries read then; ← and → close and open it from the keyboard.
  await userEvent.click(await row('src'))
  expect(await row(/date\.test\.ts/)).toBeInTheDocument()
  expect((await row('src')).getAttribute('aria-expanded')).toBe('true')
  expect((await row(/README\.md/)).hasAttribute('aria-expanded')).toBe(false)
  await userEvent.keyboard('{ArrowLeft}')
  await waitFor(async () => expect((await row('src')).getAttribute('aria-expanded')).toBe('false'))
  await userEvent.keyboard('{ArrowRight}')
  await waitFor(async () => expect((await row('src')).getAttribute('aria-expanded')).toBe('true'))
  await userEvent.click(await row('docs'))
  expect(await row(/guide\.md/)).toBeInTheDocument()
  const asked = recorded.urls
    .filter((u) => u.pathname.endsWith('/files'))
    .map((u) => u.searchParams.get('path') ?? '')
  recorded.stop()
  expect(asked).toEqual(expect.arrayContaining(['src', 'docs']))
  // The harness's home is never asked for, at any level.
  expect(asked.some((p) => p === 'home' || p.startsWith('home/'))).toBe(false)
})

it('marks the reads the panel makes by itself, and not the ones the person asks for', async () => {
  await awake()
  const recorded = recordRequests()
  renderApp(`/code/${ID}`)
  await userEvent.click(await row('src'))
  await row(/date\.test\.ts/)
  await userEvent.click(await row(/README\.md/))
  await screen.findByRole('textbox', { name: copy.file.editorLabel('README.md') })
  const autoOf = (end: string, path: string | null) =>
    recorded.urls
      .filter((u) => u.pathname.endsWith(end) && u.searchParams.get('path') === path)
      .map((u) => u.searchParams.get('auto'))
  recorded.stop()
  expect(autoOf('/files', null)).toEqual(['1'])
  expect(autoOf('/files', 'src')).toEqual([null])
  expect(autoOf('/files/content', 'README.md')).toEqual([null])
})

it('tells the server the person is typing, at most once a minute', async () => {
  await awake()
  renderApp(`/code/${ID}`)
  await userEvent.click(await row(/README\.md/))
  const box = await screen.findByRole('textbox', { name: copy.file.editorLabel('README.md') })
  // Past any typing an earlier test reported for this session.
  const later = vi.spyOn(Date, 'now').mockReturnValue(Date.now() + 3_600_000)
  const recorded = recordRequests()
  await userEvent.type(box, 'a')
  await waitFor(() => expect(recorded.urls).toHaveLength(1))
  await userEvent.type(box, 'b')
  await settle()
  expect(recorded.urls.map((u) => `${u.pathname}${u.search}`)).toEqual([
    `/api/sessions/${ID}/files`,
  ])
  recorded.stop()
  later.mockRestore()
})

it('opens a text file, marks an edit unsaved, and saves it against the version it read', async () => {
  await awake()
  const bodies = recordRequestBodies()
  renderApp(`/code/${ID}`)
  await userEvent.click(await row(/README\.md/))
  const box = await screen.findByRole('textbox', { name: copy.file.editorLabel('README.md') })
  expect(box).toHaveValue(SEED_FILES.readme)
  expect(screen.queryByTestId('file-unsaved')).toBeNull()
  await userEvent.type(box, 'More.')
  expect(screen.getByTestId('file-unsaved')).toBeInTheDocument()
  await userEvent.click(screen.getByRole('button', { name: copy.file.save }))
  await waitFor(() => expect(screen.queryByTestId('file-unsaved')).toBeNull())
  await bodies.flush()
  const put = bodies.requests.find((r) => r.method === 'PUT')
  expect(put?.body).toEqual({
    path: 'README.md',
    content: `${SEED_FILES.readme}More.`,
    version: mockVersion(SEED_FILES.readme),
  })
  bodies.stop()
  expect(codingFilesMockState().read(ID, 'README.md')).toBe(`${SEED_FILES.readme}More.`)
  // ⌘S saves too, now against the version the first save answered.
  await userEvent.type(box, '!')
  await userEvent.keyboard('{Meta>}s{/Meta}')
  await waitFor(() =>
    expect(codingFilesMockState().read(ID, 'README.md')).toBe(`${SEED_FILES.readme}More.!`),
  )
})

it('a save that meets the agent’s edit offers compare, reload and overwrite', async () => {
  await awake()
  renderApp(`/code/${ID}`)
  await userEvent.click(await row('src'))
  await userEvent.click(await row(/^date\.ts/))
  const box = await screen.findByRole('textbox', { name: copy.file.editorLabel('date.ts') })
  codingFilesMockState().write(ID, 'src/date.ts', 'agent text\n')
  await userEvent.type(box, '// mine')
  await userEvent.click(screen.getByRole('button', { name: copy.file.save }))
  const bar = await screen.findByTestId('file-conflict')
  expect(bar).toHaveTextContent(copy.conflict.title)
  expect(within(bar).getByRole('button', { name: copy.conflict.reload })).toBeInTheDocument()
  expect(within(bar).getByRole('button', { name: copy.conflict.overwrite })).toBeInTheDocument()
  // Compare: theirs on the left, mine on the right; Save mine writes over theirs.
  await userEvent.click(within(bar).getByRole('button', { name: copy.conflict.compare }))
  const diff = await screen.findByRole('region', { name: copy.conflict.compareLabel('date.ts') })
  expect(diff).toHaveAttribute('data-original', 'agent text\n')
  expect(diff).toHaveAttribute('data-modified', `${SEED_FILES.date}// mine`)
  await userEvent.click(screen.getByRole('button', { name: copy.conflict.saveMine }))
  await waitFor(() => expect(screen.queryByTestId('file-conflict')).toBeNull())
  expect(codingFilesMockState().read(ID, 'src/date.ts')).toBe(`${SEED_FILES.date}// mine`)
})

it('Reload theirs drops the edit for the file as the agent left it', async () => {
  await awake()
  renderApp(`/code/${ID}`)
  await userEvent.click(await row(/README\.md/))
  const box = await screen.findByRole('textbox', { name: copy.file.editorLabel('README.md') })
  codingFilesMockState().write(ID, 'README.md', '# theirs\n')
  await userEvent.type(box, 'x')
  await userEvent.click(screen.getByRole('button', { name: copy.file.save }))
  const bar = await screen.findByTestId('file-conflict')
  await userEvent.click(within(bar).getByRole('button', { name: copy.conflict.reload }))
  await waitFor(() => expect(box).toHaveValue('# theirs\n'))
  expect(screen.queryByTestId('file-conflict')).toBeNull()
  expect(screen.queryByTestId('file-unsaved')).toBeNull()
})

it('a file with no text shows its size and a download, never its content', async () => {
  await awake()
  renderApp(`/code/${ID}`)
  await userEvent.click(await row('assets'))
  await userEvent.click(await row(/logo\.png/))
  expect(await screen.findByText(copy.file.binary)).toBeInTheDocument()
  expect(screen.getByText(copy.file.binaryBody(2048))).toBeInTheDocument()
  const links = screen.getAllByRole('link', { name: /download/i })
  const link = links.find((l) => l.textContent === copy.file.download)!
  expect(link).toHaveAttribute('download', 'logo.png')
  expect(link.getAttribute('href')).toContain(
    `/api/sessions/${ID}/files/download?path=assets%2Flogo.png`,
  )
  expect(screen.queryByRole('textbox', { name: /logo/ })).toBeNull()
})

it('a sleeping session says so; Wake starts it and the files load', async () => {
  renderApp(`/code/${ID}`)
  const state = await screen.findByTestId('files-workspace-state')
  expect(state).toHaveTextContent(copy.workspace.asleep)
  await userEvent.click(within(state).getByRole('button', { name: copy.workspace.wake }))
  expect(await row(/README\.md/)).toBeInTheDocument()
})

it('Suspend puts the panel to sleep without a click in it, and the edit survives', async () => {
  await awake()
  renderApp(`/code/${ID}`)
  await userEvent.click(await row(/README\.md/))
  const box = await screen.findByRole('textbox', { name: copy.file.editorLabel('README.md') })
  await userEvent.type(box, 'More.')
  const recorded = recordRequests()
  await userEvent.click(screen.getByRole('button', { name: chatCopy.sessionActions.suspend }))
  const state = await screen.findByTestId('files-workspace-state')
  expect(state).toHaveTextContent(copy.workspace.asleepBody)
  // The panel's own reads, not the person's.
  const reads = recorded.urls.filter((u) => /\/files(\/content)?$/.test(u.pathname))
  recorded.stop()
  expect(reads.length).toBeGreaterThan(0)
  expect(reads.every((u) => u.searchParams.get('auto') === '1')).toBe(true)
  await userEvent.click(within(state).getByRole('button', { name: copy.workspace.wake }))
  expect(
    await screen.findByRole('textbox', { name: copy.file.editorLabel('README.md') }),
  ).toHaveValue(`${SEED_FILES.readme}More.`)
})

it('a slow start shows the sandbox starting, then the files once it runs', async () => {
  await fetch(new URL('/api/sessions', globalThis.location.origin))
  codingSessionsMockState().setSlowWake(true)
  renderApp(`/code/${ID}`)
  const state = await screen.findByTestId('files-workspace-state')
  await userEvent.click(within(state).getByRole('button', { name: copy.workspace.wake }))
  expect(await screen.findByText(copy.workspace.starting)).toBeInTheDocument()
  codingSessionsMockState().setRuntimeState(ID, 'running')
  expect(await row(/README\.md/)).toBeInTheDocument()
})

it.each(['parked', 'starting'])('a failed wake says why, the session left %s', async (left) => {
  await fetch(new URL('/api/sessions', globalThis.location.origin))
  codingSessionsMockState().setSlowWake(true)
  renderApp(`/code/${ID}`)
  const state = await screen.findByTestId('files-workspace-state')
  await userEvent.click(within(state).getByRole('button', { name: copy.workspace.wake }))
  expect(await screen.findByText(copy.workspace.starting)).toBeInTheDocument()
  // The clock is pinned: a read counts as made after the Wake only once time has moved.
  vi.setSystemTime(FIXED.getTime() + 1_000)
  codingSessionsMockState().failStart(ID, 'session_limit')
  codingSessionsMockState().setRuntimeState(ID, left)
  const problem = await screen.findByTestId('files-wake-problem', {}, { timeout: 4_000 })
  expect(problem).toHaveTextContent(sessionLimitWords)
  expect(screen.getByRole('button', { name: copy.workspace.wake })).toBeEnabled()
  vi.setSystemTime(FIXED)
})

/** Every Files read the page makes of the seeded session (listings and file reads). */
function filesReads() {
  const recorded = recordRequests()
  const prefix = `/api/sessions/${ID}/files`
  return {
    count: () => recorded.urls.filter((u) => u.pathname.startsWith(prefix)).length,
    stop: recorded.stop,
  }
}

/** Long enough for a read loop to show itself: hundreds of reads, where there should be none. */
const settle = () => new Promise((resolve) => setTimeout(resolve, 600))

it('an unreachable sandbox is read again only when asked, never in a loop', async () => {
  await awake()
  server.use(
    http.get('/api/sessions/:id/files', () =>
      HttpResponse.json(
        { error: "the session's sandbox could not do that", code: 'sandbox_error' },
        { status: 502 },
      ),
    ),
  )
  const reads = filesReads()
  const recorded = recordRequests()
  try {
    renderApp(`/code/${ID}`)
    const state = await screen.findByTestId('files-workspace-state')
    expect(state).toHaveAttribute('data-issue', 'unreachable')
    const first = reads.count()
    await settle()
    expect(reads.count()).toBe(first)
    await userEvent.click(within(state).getByRole('button', { name: copy.workspace.tryAgain }))
    await waitFor(() => expect(reads.count()).toBeGreaterThan(first))
    const second = reads.count()
    await settle()
    expect(reads.count()).toBe(second)
    expect(screen.getByTestId('files-workspace-state')).toHaveAttribute('data-issue', 'unreachable')
    const asked = recorded.urls.filter((u) => u.pathname.endsWith('/files'))
    expect(asked.at(-1)?.searchParams.get('auto')).toBeNull()
  } finally {
    recorded.stop()
    reads.stop()
  }
})

it('a sandbox started before the Files panel says so and is not read again', async () => {
  await awake()
  server.use(
    http.get('/api/sessions/:id/files', () =>
      HttpResponse.json(
        {
          error: "the session's sandbox was started from an image without the Files panel",
          code: 'shim_outdated',
        },
        { status: 409 },
      ),
    ),
  )
  const reads = filesReads()
  try {
    renderApp(`/code/${ID}`)
    const state = await screen.findByTestId('files-workspace-state')
    expect(state).toHaveTextContent(copy.workspace.outdated)
    expect(within(state).queryByRole('button')).toBeNull()
    const first = reads.count()
    await settle()
    expect(reads.count()).toBe(first)
  } finally {
    reads.stop()
  }
})

it('New file creates an empty file (never over one) and opens it; home/ is refused before asking', async () => {
  await awake()
  const bodies = recordRequestBodies()
  renderApp(`/code/${ID}`)
  await row(/README\.md/)
  await userEvent.click(screen.getByRole('button', { name: copy.workspace.newFile }))
  const field = screen.getByLabelText(copy.newFile.label)
  await userEvent.type(field, 'home/x.md{Enter}')
  expect(await screen.findByTestId('files-new-problem')).toHaveTextContent(
    copy.newFile.problem.home,
  )
  await userEvent.clear(field)
  await userEvent.type(field, 'notes/todo.md{Enter}')
  expect(
    await screen.findByRole('textbox', { name: copy.file.editorLabel('todo.md') }),
  ).toHaveValue('')
  await bodies.flush()
  const puts = bodies.requests.filter((r) => r.method === 'PUT')
  bodies.stop()
  expect(puts.map((r) => r.body)).toEqual([{ path: 'notes/todo.md', content: '', version: '' }])
  expect(await row('notes')).toBeInTheDocument()
})

it('View changes compares the file at HEAD with the editor, from the turn’s changes', async () => {
  await awake()
  const history = (await (
    await fetch(new URL(`/api/chat/sessions/${ID}/messages`, globalThis.location.origin))
  ).json()) as { data: { id: string; role: string }[] }
  const user = history.data.find((m) => m.role === 'user')!
  rememberCoding(user.id, {
    ...emptyCoding(),
    changes: {
      'src/index.ts': {
        op: 'modify',
        path: 'src/index.ts',
        added: 1,
        removed: 1,
        exact: true,
        hunks: [
          {
            old_start: 1,
            new_start: 1,
            lines: [
              { t: 'del', s: "export * from './old'" },
              { t: 'add', s: "export * from './date'" },
            ],
          },
        ],
      },
    },
    changeOrder: ['src/index.ts'],
  })
  renderApp(`/code/${ID}`)
  await userEvent.click(await row('src'))
  expect(await row(/index\.ts/)).toHaveTextContent('Changed by the agent')
  await userEvent.click(await row(/index\.ts/))
  await screen.findByRole('textbox', { name: copy.file.editorLabel('index.ts') })
  await userEvent.click(screen.getByRole('button', { name: copy.file.viewChanges }))
  const diff = await screen.findByRole('region', { name: copy.file.changesLabel('index.ts') })
  expect(diff).toHaveAttribute('data-original', "export * from './old'\n")
  expect(diff).toHaveAttribute('data-modified', "export * from './date'\n")
})

it('switching files with an unsaved edit asks first', async () => {
  await awake()
  renderApp(`/code/${ID}`)
  await userEvent.click(await row(/README\.md/))
  const box = await screen.findByRole('textbox', { name: copy.file.editorLabel('README.md') })
  await userEvent.type(box, 'x')
  await userEvent.click(await row(/package\.json/))
  const dialog = await screen.findByRole('alertdialog', { name: copy.discard.title })
  await userEvent.click(within(dialog).getByRole('button', { name: copy.discard.keep }))
  expect(box).toHaveValue(`${SEED_FILES.readme}x`)
  await userEvent.click(await row(/package\.json/))
  await userEvent.click(
    within(await screen.findByRole('alertdialog')).getByRole('button', {
      name: copy.discard.discard,
    }),
  )
  expect(
    await screen.findByRole('textbox', { name: copy.file.editorLabel('package.json') }),
  ).toHaveValue(SEED_FILES.pkg)
})

it('the header button hides the panel and the choice is remembered', async () => {
  await awake()
  renderApp(`/code/${ID}`)
  await panel()
  await userEvent.click(screen.getByTestId('files-panel-toggle'))
  await waitFor(() => expect(screen.queryByRole('complementary', { name: copy.label })).toBeNull())
  cleanup()
  renderApp(`/code/${ID}`)
  await screen.findByTestId('files-panel-toggle')
  expect(screen.queryByRole('complementary', { name: copy.label })).toBeNull()
  await userEvent.click(screen.getByTestId('files-panel-toggle'))
  expect(await panel()).toBeInTheDocument()
})

it('on a narrow screen the panel is a sheet the header button opens', async () => {
  await awake()
  vi.stubGlobal(
    'matchMedia',
    (query: string) =>
      ({
        matches: !query.includes('1280px') && !query.includes('pointer: coarse'),
        media: query,
        addEventListener: () => {},
        removeEventListener: () => {},
      }) as unknown as MediaQueryList,
  )
  renderApp(`/code/${ID}`)
  const toggle = await screen.findByTestId('files-panel-toggle')
  expect(screen.queryByRole('complementary', { name: copy.label })).toBeNull()
  await userEvent.click(toggle)
  const sheet = await screen.findByRole('dialog', { name: copy.label })
  expect(await within(sheet).findByRole('tab', { name: copy.tabs.files })).toBeInTheDocument()
  expect(await within(sheet).findByRole('treeitem', { name: /README\.md/ })).toBeInTheDocument()
  await userEvent.click(within(sheet).getByRole('tab', { name: copy.tabs.preview }))
  expect(within(sheet).getByText(copy.preview.title)).toBeInTheDocument()
})
