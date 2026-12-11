// One runner for every edition (docs/lab-vs-react-migration-review.md §10.6):
//   node scripts/app.ts dev [edition] [-- vite args]   (default: oss)
//   node scripts/app.ts build [edition]                (default: every edition found, through Turbo)
//   node scripts/app.ts preview [edition]
//   node scripts/app.ts typecheck                      (one tsc program per edition, plus tooling and e2e)
// Editions are found by folder (scripts/editions.ts), so this file names none but the core's own.
import { spawnSync } from 'node:child_process'
import { existsSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { findEditions } from './editions.ts'

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..')
const editions = findEditions(ROOT)
const [cmd, name, ...rest] = process.argv.slice(2)

// On Windows `npx`/`pnpm` are `.cmd` shims, which Node only starts through a shell (since 20.12, CVE-2024-27980).
// None of the arguments passed here contain spaces, so going through the shell does not change them.
const SHELL = process.platform === 'win32'
function run(bin: string, args: string[], env: NodeJS.ProcessEnv = process.env) {
  const r = spawnSync(bin, args, { cwd: ROOT, stdio: 'inherit', env, shell: SHELL })
  if (r.error) console.error(`${bin} ${args.join(' ')}: ${r.error.message}`)
  if (r.status !== 0) process.exit(r.status ?? 1)
}
// Vite by its own JS entry, run by this Node: no `npx`, no `.cmd` shim in between. On Windows a shim found through
// PATH can take the working directory for its own folder; the 0.22.2 release's Windows build then looked for
// ui/../vite/bin/vite.js and stopped. The workspace installs flat (pnpm-workspace.yaml), so the path is fixed.
const VITE = join(ROOT, 'node_modules', 'vite', 'bin', 'vite.js')
function vite(args: string[]) {
  const r = spawnSync(process.execPath, [VITE, ...args], { cwd: ROOT, stdio: 'inherit' })
  if (r.error) console.error(`vite ${args.join(' ')}: ${r.error.message}`)
  if (r.status !== 0) process.exit(r.status ?? 1)
}
function hasPnpm() {
  return spawnSync('pnpm', ['--version'], { stdio: 'ignore', shell: SHELL }).status === 0
}
function pick(fallback: 'oss' | 'all') {
  if (name && !name.startsWith('-')) {
    const e = editions.find((x) => x.id === name)
    if (!e) {
      console.error(
        `No edition "${name}" in this checkout (found: ${editions.map((x) => x.id).join(', ')})`,
      )
      process.exit(2)
    }
    return [e]
  }
  return fallback === 'all' ? editions : editions.filter((e) => e.id === 'oss')
}
const extra = [...(name?.startsWith('-') ? [name] : []), ...rest].filter((a) => a !== '--')

switch (cmd) {
  case 'dev':
  case 'preview': {
    const [e] = pick('oss')
    vite([
      ...(cmd === 'preview' ? ['preview'] : []),
      '--config',
      `${e!.dir}/vite.config.ts`,
      ...extra,
    ])
    break
  }
  case 'build':
    // Every edition, no extra Vite arguments: Turbo (turbo.json), which rebuilds only an app whose inputs changed.
    // Filtered to the edition apps (a desktop packager's `build` builds the desktop app). Turbo runs each app's
    // script through `pnpm`, which `corepack enable` puts on PATH; without it, the editions build one by one.
    if ((!name || name.startsWith('-')) && extra.length === 0 && hasPnpm()) {
      run('npx', ['turbo', 'run', 'build', ...editions.map((e) => `--filter=./${e.dir}`)], {
        ...process.env,
        TURBO_TELEMETRY_DISABLED: '1',
      })
      break
    }
    for (const e of pick('all')) vite(['build', '--config', `${e.dir}/vite.config.ts`, ...extra])
    break
  case 'typecheck':
    run('npx', [
      'tsc',
      '-b',
      ...editions.map((e) => `${e.dir}/tsconfig.json`),
      // An edition's own browser specs (`<app>/e2e`), when it has them.
      ...editions.map((e) => `${e.dir}/e2e/tsconfig.json`).filter((p) => existsSync(join(ROOT, p))),
      'tsconfig.node.json',
      'e2e/tsconfig.json',
    ])
    break
  default:
    console.error('usage: node scripts/app.ts dev|build|preview|typecheck [edition]')
    process.exit(2)
}
