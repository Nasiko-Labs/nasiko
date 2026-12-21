import type { ErrorEvent } from '@sentry/react'
import noise from './noise.json'

/**
 * Errors from the visitor's browser rather than from our code (extensions, link scanners, injected scripts), dropped
 * before they are sent. The rules live in `noise.json`, the one list every surface uses: nasiko-website keeps a copy
 * and runs the same examples, so a rule added here filters the same error on the website too.
 */

type MessageRule = { contains?: string; regex?: string }

const MATCHERS = (noise.messages as MessageRule[]).map((rule) => {
  if (rule.regex !== undefined) {
    const pattern = new RegExp(rule.regex)
    return (text: string) => pattern.test(text)
  }
  const part = rule.contains ?? ''
  return (text: string) => part !== '' && text.includes(part)
})
const INJECTED = new Set(noise.injectedFilenames)

/** True when a message matches one of the rules, as the value alone or as Sentry shows it ("Type: value"). */
export function isNoiseMessage(type: string | undefined, value: string | undefined): boolean {
  const texts = [value ?? '', type && value ? `${type}: ${value}` : ''].filter(Boolean)
  return texts.some((text) => MATCHERS.some((matches) => matches(text)))
}

/** True when every frame is injected code. No frames means we can't tell, so the error is kept. */
export function isInjected(filenames: (string | undefined)[]): boolean {
  return filenames.length > 0 && filenames.every((name) => name !== undefined && INJECTED.has(name))
}

/** `beforeSend`'s first check: is this event the browser's noise rather than our bug? */
export function isBrowserNoise(event: Pick<ErrorEvent, 'exception' | 'message'>): boolean {
  const values = event.exception?.values ?? []
  if (values.some((v) => isNoiseMessage(v.type, v.value))) return true
  if (!values.length && isNoiseMessage(undefined, event.message)) return true
  return isInjected(values.flatMap((v) => (v.stacktrace?.frames ?? []).map((f) => f.filename)))
}

/** The shared examples, for this package's tests. */
export const noiseExamples = noise.examples
