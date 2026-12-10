import { afterEach, describe, expect, it } from 'vitest'
import { applyCoding, emptyCoding, type CodingState } from './codingEvents'
import { act, renderHook } from '@testing-library/react'
import {
  clearCodingMemory,
  recallCoding,
  rememberClock,
  rememberCoding,
  useRecalledClock,
} from './codingMemory'
import { tuning } from './tuning'

const withTool = (id: string): CodingState =>
  applyCoding(emptyCoding(), { kind: 'tool', seq: 1, tool: { id } })

afterEach(() => clearCodingMemory())

describe('what a turn did, kept after it ends', () => {
  it('is recalled by the turn’s user message', () => {
    const coding = withTool('c1')
    rememberCoding('m1', coding)
    expect(recallCoding('m1')).toBe(coding)
    expect(recallCoding('m2')).toBeUndefined()
    expect(recallCoding(undefined)).toBeUndefined()
  })

  it('takes the latest of a turn that is still going', () => {
    rememberCoding('m1', withTool('first'))
    const later = withTool('later')
    rememberCoding('m1', later)
    expect(recallCoding('m1')).toBe(later)
  })

  it('forgets the oldest turns past its cap, keeping the newest', () => {
    for (let i = 0; i < tuning.CODING_MEMORY_MAX + 3; i++)
      rememberCoding(`m${i}`, withTool(`c${i}`))
    expect(recallCoding('m0')).toBeUndefined()
    expect(recallCoding('m2')).toBeUndefined()
    expect(recallCoding('m3')).toBeDefined()
    expect(recallCoding(`m${tuning.CODING_MEMORY_MAX + 2}`)).toBeDefined()
  })

  it('updating a turn does not push another out', () => {
    for (let i = 0; i < tuning.CODING_MEMORY_MAX; i++) rememberCoding(`m${i}`, withTool(`c${i}`))
    rememberCoding('m0', withTool('again'))
    expect(recallCoding('m0')).toBeDefined()
    expect(recallCoding(`m${tuning.CODING_MEMORY_MAX - 1}`)).toBeDefined()
  })

  it('is empty after sign-out', () => {
    rememberCoding('m1', withTool('c1'))
    clearCodingMemory()
    expect(recallCoding('m1')).toBeUndefined()
  })

  it('does not answer for a name an object has of its own', () => {
    expect(recallCoding('constructor')).toBeUndefined()
    expect(recallCoding('__proto__')).toBeUndefined()
  })
})

describe('when a turn ran, kept beside what it did', () => {
  const clockOf = (id: string) => renderHook(() => useRecalledClock(id)).result

  it('keeps the end it first saw for the same start, and a new start replaces it', () => {
    const clock = clockOf('m1')
    act(() => rememberClock('m1', { startedAt: 10 }))
    expect(clock.current).toEqual({ startedAt: 10 })
    act(() => rememberClock('m1', { startedAt: 10, endedAt: 50, outcome: 'done' }))
    act(() => rememberClock('m1', { startedAt: 10, endedAt: 90, outcome: 'done' }))
    act(() => rememberClock('m1', { startedAt: 10 }))
    expect(clock.current).toEqual({ startedAt: 10, endedAt: 50, outcome: 'done' })
    act(() => rememberClock('m1', { startedAt: 70 }))
    expect(clock.current).toEqual({ startedAt: 70 })
  })

  it('is forgotten with the turn past the cap, and at sign-out', () => {
    rememberClock('m0', { startedAt: 1, endedAt: 2 })
    for (let i = 1; i <= tuning.CODING_MEMORY_MAX; i++) rememberCoding(`m${i}`, withTool(`c${i}`))
    expect(clockOf('m0').current).toBeUndefined()
    rememberClock('m1', { startedAt: 1, endedAt: 2 })
    expect(recallCoding('m1')).toBeDefined()
    clearCodingMemory()
    expect(clockOf('m1').current).toBeUndefined()
  })
})
