import { afterEach, describe, expect, it } from 'vitest'
import { applyCoding, emptyCoding, type CodingState } from './codingEvents'
import { clearCodingMemory, recallCoding, rememberCoding } from './codingMemory'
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
