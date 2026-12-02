import { afterEach, describe, expect, it, vi } from 'vitest'
import { cn, uuid } from './utils'

describe('uuid', () => {
  afterEach(() => vi.unstubAllGlobals())

  it('is a v4 UUID with or without crypto.randomUUID (plain HTTP has none)', () => {
    const v4 = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/
    expect(uuid()).toMatch(v4)
    const real = globalThis.crypto
    vi.stubGlobal('crypto', {
      getRandomValues: (a: Uint8Array<ArrayBuffer>) => real.getRandomValues(a),
    })
    expect(crypto.randomUUID).toBeUndefined()
    const ids = new Set(Array.from({ length: 50 }, uuid))
    expect(ids.size).toBe(50)
    for (const id of ids) expect(id).toMatch(v4)
  })
})

describe('cn', () => {
  it('knows the theme’s own sizes (index.css @theme)', () => {
    expect(cn('w-3/4 sm:max-w-sm', 'sm:max-w-sheet-lg')).toBe('w-3/4 sm:max-w-sheet-lg')
    expect(cn('text-code', 'text-muted-foreground')).toBe('text-code text-muted-foreground')
    expect(cn('text-sm', 'text-lead')).toBe('text-lead')
  })
})

describe('cn and the design system (nasiko-ds.css)', () => {
  it('knows its sizes, radii, shadows and families, so they replace the app’s and keep its colors', () => {
    expect(cn('rounded-md', 'rounded-nds-8')).toBe('rounded-nds-8')
    expect(cn('shadow-xs', 'shadow-nds-menu')).toBe('shadow-nds-menu')
    expect(cn('text-sm', 'text-nds-body-secondary')).toBe('text-nds-body-secondary')
    expect(cn('text-nds-body-secondary', 'text-nds-primary')).toBe(
      'text-nds-body-secondary text-nds-primary',
    )
    expect(cn('font-sans', 'font-nds-display')).toBe('font-nds-display')
    expect(cn('font-medium', 'font-nds-body')).toBe('font-medium font-nds-body')
  })
})
