// @vitest-environment node
/**
 * The design system's tokens (nasiko-ds.css): every text colour the `Nds*` primitives set on one of its fills meets
 * WCAG AA (4.5:1), and the focus ring 3:1, in every app theme × mode (its neutral roles are the app's own tokens from
 * index.css); index.css imports the file; and its names never take one of the app's own.
 */
import { readFileSync } from 'node:fs'
import { describe, expect, it } from 'vitest'

const read = (name: string) =>
  readFileSync(new URL(`./${name}`, import.meta.url), 'utf8').replace(/\/\*[\s\S]*?\*\//g, '')
const css = read('nasiko-ds.css')
const app = read('index.css')

/** The declarations of every top-level block with this selector (`@theme`: the light values), later ones winning. */
function block(source: string, selector: string): Record<string, string> {
  const out: Record<string, string> = {}
  for (const m of source.matchAll(/(^|\n)([^{}]*?)\{([^{}]*)\}/g)) {
    if (m[2]!.trim().split('\n').pop()!.trim() !== selector) continue
    for (const d of m[3]!.matchAll(/(--[a-z0-9-]+):\s*([^;]+);/g)) out[d[1]!] = d[2]!.trim()
  }
  return out
}

const THEMES = [...app.matchAll(/:root\[data-theme="([a-z]+)"\]/g)].map((m) => m[1]!)

/** The cascade for one theme × mode: the app's tokens (as its contrast test builds them), then the design system's. */
function tokens(theme: string, dark: boolean): Record<string, string> {
  return {
    ...block(app, ':root'),
    ...(dark ? block(app, '.dark') : {}),
    ...(dark
      ? block(app, `.dark[data-theme="${theme}"]`)
      : block(app, `:root[data-theme="${theme}"]`)),
    ...block(css, '@theme'),
    ...(dark ? block(css, '.dark') : {}),
  }
}

/** Linear-light sRGB channels (hex or the app's `oklch(L C H)`), clamped to the gamut. */
function rgb(value: string, t: Record<string, string>): [number, number, number] {
  const v = /^var\((--[a-z0-9-]+)\)$/.exec(value)
  if (v) return rgb(t[v[1]!] ?? '', t)
  const hex = /^#([0-9a-f]{6})$/i.exec(value)
  if (hex) {
    const n = Number.parseInt(hex[1]!, 16)
    const lin = (c: number) => (c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4)
    return [lin(((n >> 16) & 255) / 255), lin(((n >> 8) & 255) / 255), lin((n & 255) / 255)]
  }
  const ok = /^oklch\(([\d.]+)\s+([\d.]+)\s+([\d.]+)\)$/.exec(value)
  if (!ok) throw new Error(`unsupported color: ${value}`)
  const [L, C, H] = [Number(ok[1]), Number(ok[2]), (Number(ok[3]) * Math.PI) / 180]
  const a = C * Math.cos(H)
  const b = C * Math.sin(H)
  const l = (L + 0.3963377774 * a + 0.2158037573 * b) ** 3
  const m = (L - 0.1055613458 * a - 0.0638541728 * b) ** 3
  const s = (L - 0.0894841775 * a - 1.291485548 * b) ** 3
  const clamp = (x: number) => Math.min(1, Math.max(0, x))
  return [
    clamp(4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s),
    clamp(-1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s),
    clamp(-0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s),
  ]
}
const luminance = ([r, g, b]: [number, number, number]) => 0.2126 * r + 0.7152 * g + 0.0722 * b
function contrast(fg: string, bg: string, t: Record<string, string>) {
  const [a, b] = [luminance(rgb(t[fg]!, t)), luminance(rgb(t[bg]!, t))]
  return (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05)
}

/** [text, fill]: what the primitives draw (the utilities' tokens, nasiko-ds.css `@theme inline`). */
const TEXT_PAIRS: [string, string][] = [
  ...[
    '--nds-bg-base',
    '--nds-bg-group',
    '--nds-bg-surface',
    '--nds-bg-chip',
    '--nds-bg-secondary-brand',
    '--nds-bg-secondary-brand-hover',
  ].map((bg): [string, string] => ['--nds-fg-primary', bg]),
  ['--nds-fg-secondary', '--nds-bg-base'],
  ['--nds-fg-secondary', '--nds-bg-group'],
  ['--nds-text-brand', '--nds-bg-base'],
  ['--nds-text-brand', '--nds-bg-group'],
  ['--nds-text-brand-hover', '--nds-bg-base'],
  ['--nds-text-error', '--nds-bg-base'],
  ['--nds-text-error', '--nds-bg-group'],
  ['--nds-text-success', '--nds-bg-success'],
  ['--nds-text-warning', '--nds-bg-warning'],
  ['--nds-text-error', '--nds-bg-error'],
  ['--nds-text-information', '--nds-bg-information'],
  ['--nds-fg-on-action', '--nds-bg-action'],
  ['--nds-fg-on-action', '--nds-bg-action-hover'],
  ['--nds-fg-constant-white', '--nds-bg-destructive'],
  ['--nds-fg-constant-white', '--nds-bg-destructive-hover'],
]

const CASES = THEMES.flatMap((theme) =>
  [false, true].map(
    (dark) => [`${theme} ${dark ? 'dark' : 'light'}`, tokens(theme, dark)] as const,
  ),
)

describe('nasiko-ds.css', () => {
  it('reads every app theme', () => {
    expect(THEMES).toEqual(expect.arrayContaining(['carbon', 'teal', 'indigo', 'plum']))
  })

  it.each(CASES)('text on its fills meets AA in %s', (_case, t) => {
    const fails = TEXT_PAIRS.map(([fg, bg]) => [fg, bg, contrast(fg, bg, t)] as const).filter(
      ([, , ratio]) => ratio < 4.5,
    )
    expect(fails).toEqual([])
  })

  it.each(CASES)('the focus ring stands out 3:1 on the base and group fills in %s', (_case, t) => {
    expect(contrast('--nds-focus', '--nds-bg-base', t)).toBeGreaterThanOrEqual(3)
    expect(contrast('--nds-focus', '--nds-bg-group', t)).toBeGreaterThanOrEqual(3)
  })

  it('keeps the design system’s own brand and feedback values (the AA shades are separate tokens)', () => {
    const light = block(css, '@theme')
    expect(light['--nds-bg-brand']).toBe('var(--nds-yellow-600)')
    expect(light['--nds-fg-brand-link']).toBe('var(--nds-yellow-600)')
    expect(light['--nds-fg-success']).toBe('var(--nds-green-600)')
  })

  it('takes its neutrals from the app’s tokens, so dark mode never draws the slate ramp', () => {
    const light = block(css, '@theme')
    expect(light['--nds-bg-base']).toBe('var(--card)')
    expect(light['--nds-bg-group']).toBe('var(--card)')
    expect(light['--nds-fg-primary']).toBe('var(--foreground)')
    expect(light['--nds-border-primary']).toBe('var(--border)')
    const dark = block(css, '.dark')
    // The roles the utilities draw; `--nds-fg-constant-*` are the design system's named constants, which none does.
    const roles = Object.entries({ ...light, ...dark }).filter(
      ([name]) => /^--nds-(bg|fg|border)-/.test(name) && !name.startsWith('--nds-fg-constant-'),
    )
    expect(roles.filter(([, value]) => value.includes('--nds-neutral-'))).toEqual([])
  })

  it('is imported by index.css, and declares only `--nds-*` custom properties outside its utilities', () => {
    expect(app).toMatch(/@import "\.\/nasiko-ds\.css";/)
    const outside = css.replace(/@theme inline \{[\s\S]*?\n\}/, '')
    const names = [...outside.matchAll(/(--[a-z0-9-]+):/g)].map((m) => m[1]!)
    expect(names.length).toBeGreaterThan(100)
    expect(names.filter((n) => !n.startsWith('--nds-'))).toEqual([])
  })
})
