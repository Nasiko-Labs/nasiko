import { describe, expect, it } from 'vitest'
import type { ErrorEvent } from '@sentry/react'
import { isBrowserNoise, noiseExamples } from './noise'
import { scrubEvent } from './scrub'

type Example = { type: string; value: string; frames?: string[] }

const event = ({ type, value, frames }: Example) =>
  ({
    exception: {
      values: [
        { type, value, stacktrace: frames && { frames: frames.map((filename) => ({ filename })) } },
      ],
    },
  }) as unknown as ErrorEvent

const label = (e: Example) => `${e.type}: ${e.value}${e.frames ? ` [${e.frames.join(', ')}]` : ''}`

describe('browser noise (noise.json, shared with nasiko-website)', () => {
  it.each((noiseExamples.drop as Example[]).map((e) => [label(e), e] as const))(
    'drops %s',
    (_, e) => {
      expect(isBrowserNoise(event(e))).toBe(true)
    },
  )

  it.each((noiseExamples.keep as Example[]).map((e) => [label(e), e] as const))(
    'keeps %s',
    (_, e) => {
      expect(isBrowserNoise(event(e))).toBe(false)
    },
  )

  it('matches a plain message event too', () => {
    expect(isBrowserNoise({ message: 'Extension context invalidated.' })).toBe(true)
    expect(isBrowserNoise({ message: 'Something of ours broke' })).toBe(false)
  })

  it('is the first thing beforeSend checks', () => {
    const noisy = event({
      type: 'Error',
      value: 'Invalid call to runtime.sendMessage(). Tab not found.',
    })
    expect(scrubEvent(noisy, { originalException: new Error('x') })).toBeNull()
    const ours = event({ type: 'TypeError', value: 'x is undefined' })
    expect(scrubEvent(ours, { originalException: new TypeError('x is undefined') })).not.toBeNull()
  })
})
