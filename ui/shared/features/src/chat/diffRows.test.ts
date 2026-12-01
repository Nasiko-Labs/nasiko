import { describe, expect, it } from 'vitest'
import { splitRows, type DiffLine } from './diffRows'

const ctx = (s: string): DiffLine => ({ t: 'ctx', s })
const add = (s: string): DiffLine => ({ t: 'add', s })
const del = (s: string): DiffLine => ({ t: 'del', s })

describe('splitRows', () => {
  it('puts context on both sides', () => {
    expect(splitRows([ctx('a'), ctx('b')])).toEqual([
      { left: ctx('a'), right: ctx('a') },
      { left: ctx('b'), right: ctx('b') },
    ])
  })

  it('pairs a removed line with the line added in its place', () => {
    expect(splitRows([del('old'), add('new')])).toEqual([{ left: del('old'), right: add('new') }])
  })

  it('pairs a run of removals with the run of additions after it, row by row', () => {
    expect(splitRows([del('a'), del('b'), add('x'), add('y')])).toEqual([
      { left: del('a'), right: add('x') },
      { left: del('b'), right: add('y') },
    ])
  })

  it('leaves the other side empty where one run is longer', () => {
    expect(splitRows([del('a'), add('x'), add('y'), add('z')])).toEqual([
      { left: del('a'), right: add('x') },
      { left: undefined, right: add('y') },
      { left: undefined, right: add('z') },
    ])
    expect(splitRows([del('a'), del('b')])).toEqual([
      { left: del('a'), right: undefined },
      { left: del('b'), right: undefined },
    ])
  })

  it('does not pair changes that context separates', () => {
    expect(splitRows([del('a'), ctx('keep'), add('x')])).toEqual([
      { left: del('a'), right: undefined },
      { left: ctx('keep'), right: ctx('keep') },
      { left: undefined, right: add('x') },
    ])
  })

  it('starts a new change when a removal follows an addition', () => {
    expect(splitRows([add('x'), del('a')])).toEqual([
      { left: undefined, right: add('x') },
      { left: del('a'), right: undefined },
    ])
  })

  it('has no rows for no lines', () => {
    expect(splitRows([])).toEqual([])
  })
})
