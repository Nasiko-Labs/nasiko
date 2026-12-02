// @vitest-environment node
/**
 * The design system's tokens (nasiko-ds.css): every text colour the `Nds*` primitives set on one of its fills meets
 * WCAG AA (4.5:1), and the focus ring 3:1, in light and dark; index.css imports the file; and its names never take one
 * of the app's own.
 */
import { readFileSync } from 'node:fs'
import { describe, expect, it } from 'vitest'

const read = (name: string) =>
  readFileSync(new URL(`./${name}`, import.meta.url), 'utf8').replace(/\/\*[\s\S]*?\*\//g, '')
const css = read('nasiko-ds.css')

/** The declarations of every top-level block with this selector (`@theme`: the light values), later ones winning. */
function block(selector: string): Record<string, string> {
  const out: Record<string, string> = {}
  for (const m of css.matchAll(/(^|\n)([^{}\n][^{}]*?)\{([^{}]*)\}/g)) {
    if (m[2]!.trim() !== selector) continue
    for (const d of m[3]!.matchAll(/(--[a-z0-9-]+):\s*([^;]+);/g)) out[d[1]!] = d[2]!.trim()
  }
  return out
}

const light = block('@theme')
const dark = { ...light, ...block('.dark') }

function rgb(value: string, t: Record<string, string>): [number, number, number] {
  const v = /^var\((--[a-z0-9-]+)\)$/.exec(value)
  if (v) return rgb(t[v[1]!] ?? '', t)
  const hex = /^#([0-9a-f]{6})$/i.exec(value)
  if (!hex) throw new Error(`unsupported color: ${value}`)
  const n = Number.parseInt(hex[1]!, 16)
  const lin = (c: number) => (c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4)
  return [lin(((n >> 16) & 255) / 255), lin(((n >> 8) & 255) / 255), lin((n & 255) / 255)]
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

describe('nasiko-ds.css', () => {
  it.each([
    ['light', light],
    ['dark', dark],
  ] as const)('text on its fills meets AA in %s mode', (_mode, t) => {
    const fails = TEXT_PAIRS.map(([fg, bg]) => [fg, bg, contrast(fg, bg, t)] as const).filter(
      ([, , ratio]) => ratio < 4.5,
    )
    expect(fails).toEqual([])
  })

  it.each([
    ['light', light],
    ['dark', dark],
  ] as const)(
    'the focus ring stands out 3:1 on the base and group fills in %s mode',
    (_mode, t) => {
      expect(contrast('--nds-focus', '--nds-bg-base', t)).toBeGreaterThanOrEqual(3)
      expect(contrast('--nds-focus', '--nds-bg-group', t)).toBeGreaterThanOrEqual(3)
    },
  )

  it('keeps the design system’s own values under its own names (the AA shades are separate tokens)', () => {
    expect(light['--nds-bg-brand']).toBe('var(--nds-yellow-600)')
    expect(light['--nds-fg-brand-link']).toBe('var(--nds-yellow-600)')
    expect(light['--nds-fg-success']).toBe('var(--nds-green-600)')
    expect(dark['--nds-bg-base']).toBe('var(--nds-black)')
  })

  it('is imported by index.css, and declares only `--nds-*` custom properties outside its utilities', () => {
    expect(read('index.css')).toMatch(/@import "\.\/nasiko-ds\.css";/)
    const outside = css.replace(/@theme inline \{[\s\S]*?\n\}/, '')
    const names = [...outside.matchAll(/(--[a-z0-9-]+):/g)].map((m) => m[1]!)
    expect(names.length).toBeGreaterThan(100)
    expect(names.filter((n) => !n.startsWith('--nds-'))).toEqual([])
  })
})
