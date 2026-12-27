// Bundle budgets (plan §2, §8 Phase 4), from the Vite manifest, gzipped: the shell (the entry and its static
// imports, what every page loads first) ≤ 200 KB JS and ≤ 40 KB CSS; every lazily loaded chunk ≤ 120 KB.
// The mock worker (MSW + seed) only loads in mock mode and is reported, not budgeted; in a live build (the
// dist/nasiko-spa.json the build writes says `"apiMode": "live"`) it must not be there at all.
// The code editor (Monaco, `shared/features/src/code/files/editor/`) has a budget of its own: it loads only when a
// coding session's Files panel opens a text file, and its core is one module graph that can't be split under 120 KB.
// What opening the first file downloads (its entry and the chunks only it and Monaco import) counts against `editor`.
// An edition may raise its own limits in `<app>/budgets.json` ({"shellJs": 205}, KB), next to its dist/.
// Usage: node scripts/check-budgets.ts [dist…]   (default: every edition's dist/, scripts/editions.ts)
import { existsSync, readdirSync, readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { findEditions } from './editions.ts'
import { gzipSync } from 'node:zlib'

// Run as a script, not imported: compare URLs, because `file://${argv[1]}` never matches on Windows (D:\… paths).
const isMain = () => !!process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href

type Chunk = { file: string; src?: string; isEntry?: boolean; imports?: string[]; css?: string[] }

const KB = 1024
// Shared 200 KB for every edition (EE's 205 KB override went with the zod/mini route schemas, 2026-10-06).
// `editor`: Monaco 0.58's core plus the panel's editors measured 1007 KB gz (2026-12-09); a ratchet with ~4% headroom.
export const BUDGET = { shellJs: 200 * KB, shellCss: 40 * KB, lazy: 120 * KB, editor: 1050 * KB }
/** The code editor's lazy entry (`../editor.tsx` imports it on a file's first open). */
const EDITOR_ENTRY = /shared\/features\/src\/code\/files\/editor\/CodeEditor\.tsx$/
/** Monaco's own modules: their chunks (a language's highlighting, JSON's service) may share the editor's core. */
const MONACO = /node_modules\/(monaco-editor|@monaco-editor)\//
/**
 * Chunks that never load in a live build (mock mode only). Manifest keys are relative to the app's own `src/`, so an
 * app's own `mocks/` has no `src/` prefix.
 */
const MOCK_ONLY = /(^|\/)mocks\/|node_modules\/msw\//
const SINGLETONS = [
  ['react', '__CLIENT_INTERNALS_DO_NOT_USE_OR_WARN_USERS_THEY_CANNOT_UPGRADE='],
  ['react-dom', '__DOM_INTERNALS_DO_NOT_USE_OR_WARN_USERS_THEY_CANNOT_UPGRADE='],
] as const

export function check(dist: string, log: (line: string) => void = console.log): boolean {
  const manifest = JSON.parse(readFileSync(join(dist, '.vite/manifest.json'), 'utf8')) as Record<
    string,
    Chunk
  >
  const gz = (file: string) => gzipSync(readFileSync(join(dist, file))).length
  const own = join(dist, '../budgets.json')
  const budget = { ...BUDGET }
  const { builds = {}, ...limits } = existsSync(own)
    ? (JSON.parse(readFileSync(own, 'utf8')) as Record<string, number> & {
        builds?: Record<string, number>
      })
    : {}
  for (const [k, kb] of Object.entries(limits))
    if (k in budget) budget[k as keyof typeof BUDGET] = kb * KB
  const spaFile = join(dist, 'nasiko-spa.json')
  const live =
    existsSync(spaFile) &&
    (JSON.parse(readFileSync(spaFile, 'utf8')) as { apiMode?: string }).apiMode === 'live'
  let ok = true
  const report = (label: string, size: number, max: number | null) => {
    const over = max !== null && size > max
    ok &&= !over
    log(
      `${over ? 'FAIL' : max === null ? 'mock' : 'ok  '} ${label}: ${(size / KB).toFixed(1)}${max === null ? '' : ` / ${max / KB}`} KB gz`,
    )
  }
  const shell = new Set<string>()
  const walk = (key: string) => {
    if (shell.has(key)) return
    shell.add(key)
    manifest[key]?.imports?.forEach(walk)
  }
  for (const [key, c] of Object.entries(manifest)) if (c.isEntry) walk(key)
  const chunks = [...shell].map((k) => manifest[k]!)
  report(
    'shell JS',
    chunks.reduce((n, c) => n + gz(c.file), 0),
    budget.shellJs,
  )
  const css = [...new Set(chunks.flatMap((c) => c.css ?? []))]
  report(
    'shell CSS',
    css.reduce((n, f) => n + gz(f), 0),
    budget.shellCss,
  )
  // The editor's first load: its entry and the chunks it imports that nothing but it and Monaco's chunks import.
  const editor = editorLoad(manifest, shell)
  if (editor.size)
    report(
      'code editor JS (on its first file)',
      [...editor].reduce((n, k) => n + gz(manifest[k]!.file), 0),
      budget.editor,
    )
  // Every other lazy chunk is checked; the output lists the largest few and anything over budget.
  const lazy = Object.entries(manifest)
    .filter(([key, c]) => !shell.has(key) && !editor.has(key) && c.file.endsWith('.js'))
    .map(([key, c]) => ({
      file: c.file,
      size: gz(c.file),
      max: MOCK_ONLY.test(key) ? null : budget.lazy,
    }))
    .sort((a, b) => b.size - a.size)
  lazy.forEach((c, i) => {
    if (i < 8 || (c.max !== null && c.size > c.max)) report(c.file, c.size, c.max)
  })
  log(`     ${lazy.length} lazy chunks checked`)
  // A live build never starts the mocks, so their chunks only add download size: the loader must sit behind the
  // build-time literal (app-core/env.ts MOCKS_COMPILED_IN), as app-shell's mount.tsx does.
  if (live) {
    const mockChunks = Object.entries(manifest).filter(([key]) => MOCK_ONLY.test(key))
    for (const [key, c] of mockChunks) {
      ok = false
      log(`FAIL mock code in a live build: ${c.file} (${key})`)
    }
  }
  // Two chunks that import each other evaluate one before the other's bindings exist: a CommonJS dep that rolldown
  // parks in a route chunk which imports `charts` broke every page ("m is not a function"). Any static cycle fails.
  const cycle = findCycle(manifest)
  if (cycle) {
    ok = false
    log(`FAIL chunk import cycle: ${cycle.map((k) => manifest[k]?.file ?? k).join(' → ')}`)
  }
  const files = [...new Set(Object.values(manifest).map((c) => c.file))].filter((f) =>
    f.endsWith('.js'),
  )
  for (const [name, marker] of SINGLETONS) {
    const copies = files.filter((f) => readFileSync(join(dist, f), 'utf8').includes(marker)).length
    if (copies > 1) {
      ok = false
      log(`FAIL ${copies} copies of ${name} in the bundle`)
    }
  }
  // A build an app's config left out on purpose (it writes .vite/omitted-builds.json) has no budget to meet.
  const omittedFile = join(dist, '.vite/omitted-builds.json')
  const omitted = new Set<string>(
    existsSync(omittedFile) ? (JSON.parse(readFileSync(omittedFile, 'utf8')) as string[]) : [],
  )
  for (const [dir, kb] of Object.entries(builds)) {
    if (omitted.has(dir)) {
      log(`skip ${dir}: not in this build`)
      continue
    }
    const files = existsSync(join(dist, dir))
      ? readdirSync(join(dist, dir), { recursive: true, encoding: 'utf8' }).filter((f) =>
          f.endsWith('.js'),
        )
      : []
    if (!files.length) {
      ok = false
      log(`FAIL ${dir}: no JS build found`)
    } else
      report(
        `${dir} JS`,
        files.reduce((n, f) => n + gz(join(dir, f)), 0),
        kb * KB,
      )
  }
  return ok
}

/**
 * The chunks opening the code editor downloads beyond the page: its entry, and what it imports statically (outside the
 * shell) that no chunk imports but the editor's own and Monaco's. Empty in a build without the editor.
 */
export function editorLoad(
  manifest: Record<string, Pick<Chunk, 'imports'>>,
  shell: ReadonlySet<string>,
): Set<string> {
  const entry = Object.keys(manifest).find((k) => EDITOR_ENTRY.test(k))
  if (!entry) return new Set()
  const reach = new Set<string>()
  const walk = (key: string) => {
    if (reach.has(key) || shell.has(key)) return
    reach.add(key)
    manifest[key]?.imports?.forEach(walk)
  }
  walk(entry)
  const importers = (key: string) =>
    Object.entries(manifest)
      .filter(([, c]) => c.imports?.includes(key))
      .map(([k]) => k)
  return new Set(
    [...reach].filter(
      (key) => key === entry || importers(key).every((by) => reach.has(by) || MONACO.test(by)),
    ),
  )
}

/** The first static-import cycle among the manifest's chunks, as the keys along it (first key repeated last). */
export function findCycle(manifest: Record<string, Pick<Chunk, 'imports'>>): string[] | null {
  const done = new Set<string>()
  const path: string[] = []
  const visit = (key: string): string[] | null => {
    const at = path.indexOf(key)
    if (at >= 0) return [...path.slice(at), key]
    if (done.has(key)) return null
    path.push(key)
    for (const next of manifest[key]?.imports ?? []) {
      const found = visit(next)
      if (found) return found
    }
    path.pop()
    done.add(key)
    return null
  }
  for (const key of Object.keys(manifest)) {
    const found = visit(key)
    if (found) return found
  }
  return null
}

if (isMain()) {
  const root = join(dirname(fileURLToPath(import.meta.url)), '..')
  const dists =
    process.argv.length > 2
      ? process.argv.slice(2)
      : findEditions(root).map((e) => join(root, e.dir, 'dist'))
  let ok = true
  for (const dist of dists) {
    console.log(`== ${dist}`)
    ok = check(dist) && ok
  }
  if (!ok) process.exit(1)
}
