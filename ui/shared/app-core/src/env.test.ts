import { readFileSync } from 'node:fs'
import { describe, expect, it, vi } from 'vitest'
import { isPreview, MOCKABLE, readClient, readEnv } from './env'

describe('env', () => {
  it('waitlist: an http(s) URL gets ref=oss-app (its own query and hash kept); the Nasiko waitlist page by default', () => {
    const url = (raw: Record<string, string | boolean>) => readEnv(raw).waitlistUrl
    expect(
      url({ VITE_NASIKO_WAITLIST_URL: 'https://example.com/join?form=a#top', PROD: true }),
    ).toBe('https://example.com/join?form=a&ref=oss-app#top')
    expect(url({ VITE_NASIKO_WAITLIST_URL: 'https://example.com/?ref=x', PROD: true })).toBe(
      'https://example.com/?ref=oss-app',
    )
    expect(url({ PROD: true })).toBe('https://nasiko-waitlist.vercel.app/?ref=oss-app')
    expect(url({ DEV: true })).toBe('https://nasiko-waitlist.vercel.app/?ref=oss-app')
    // `off` is how the desktop app's build hides the links (ui/desktop-tauri/web-build.env).
    for (const bad of ['off', 'javascript:alert(1)', '//example.com', 'example.com', 'https://'])
      expect(url({ VITE_NASIKO_WAITLIST_URL: bad, DEV: true }), bad).toBeNull()
  })

  it('.env.example lists exactly the partial-mock keys (auth is never partially mocked)', () => {
    const example = readFileSync('.env.example', 'utf8')
    const line = example.split('\n').find((l) => l.startsWith('# Keys:'))!
    const keys = line
      .replace('# Keys:', '')
      .split('(')[0]
      .split(',')
      .map((k) => k.trim())
      .filter(Boolean)
    expect(keys.sort()).toEqual(MOCKABLE.filter((k) => k !== 'auth').sort())
  })

  it('observability can be partially mocked in live mode', () => {
    expect(
      readEnv({ VITE_NASIKO_API_MODE: 'live', VITE_NASIKO_MOCK: 'observability,auth', DEV: true })
        .partialMocks,
    ).toEqual(['observability'])
  })

  it('harnesses is one key: an edition brings its own identity routes with it, so there is no org key', () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    warn.mockClear()
    const live = (mock: string) =>
      readEnv({ VITE_NASIKO_API_MODE: 'live', VITE_NASIKO_MOCK: mock, DEV: true }).partialMocks
    expect(live('harnesses,top-traces')).toEqual(['harnesses', 'top-traces'])
    expect(live('harnesses,org')).toEqual(['harnesses'])
    expect(live('org')).toEqual([])
    expect(MOCKABLE).not.toContain('org')
    expect(warn).not.toHaveBeenCalled()
  })

  it('coding-sessions needs chat (which needs agents and observability); alone it is dropped', () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    warn.mockClear()
    const live = (mock: string) =>
      readEnv({ VITE_NASIKO_API_MODE: 'live', VITE_NASIKO_MOCK: mock, DEV: true }).partialMocks
    expect(live('coding-sessions,chat,agents,observability').sort()).toEqual([
      'agents',
      'chat',
      'coding-sessions',
      'observability',
    ])
    expect(warn).not.toHaveBeenCalled()
    expect(live('coding-sessions')).toEqual([])
    // chat without its own needs is dropped first, so coding-sessions goes with it.
    expect(live('coding-sessions,chat,top-traces')).toEqual(['top-traces'])
    expect(warn).toHaveBeenCalledWith(expect.stringContaining('"coding-sessions" needs "chat"'))
  })

  it('router needs agents and providers; alone, only router is dropped, with the working value', () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    warn.mockClear()
    const live = (mock: string) =>
      readEnv({ VITE_NASIKO_API_MODE: 'live', VITE_NASIKO_MOCK: mock, DEV: true }).partialMocks
    // router brings budgets along (plans/feat-budget-burn.md eng D2).
    expect(live('router,agents,providers').sort()).toEqual([
      'agents',
      'budgets',
      'providers',
      'router',
    ])
    expect(warn).not.toHaveBeenCalled()
    expect(live('router')).toEqual([])
    // providers survives for TokenOps (eng #13); agents survives too.
    expect(live('router,providers')).toEqual(['providers'])
    expect(live('router,agents')).toEqual(['agents'])
    expect(warn).toHaveBeenCalledTimes(3)
    expect(warn).toHaveBeenCalledWith(
      expect.stringContaining('use VITE_NASIKO_MOCK=router,agents,providers'),
    )
  })

  it('budgets needs agents; router implies budgets, by readEnv and by isPreview (eng D2)', () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    warn.mockClear()
    const live = (mock: string) =>
      readEnv({ VITE_NASIKO_API_MODE: 'live', VITE_NASIKO_MOCK: mock, DEV: true }).partialMocks
    expect(live('budgets,agents').sort()).toEqual(['agents', 'budgets'])
    expect(warn).not.toHaveBeenCalled()
    expect(live('budgets')).toEqual([])
    expect(warn).toHaveBeenCalledWith(
      expect.stringContaining('use VITE_NASIKO_MOCK=budgets,agents'),
    )
    expect(isPreview('budgets', { mode: 'live', partialMocks: ['router'] })).toBe(true)
    expect(isPreview('budgets', { mode: 'live', partialMocks: ['agents'] })).toBe(false)
    expect(isPreview('router', { mode: 'live', partialMocks: ['budgets'] })).toBe(false)
  })

  it('budgets-fill replaces budgets (also when router would add it) and previews budgets', () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    warn.mockClear()
    const live = (mock: string) =>
      readEnv({ VITE_NASIKO_API_MODE: 'live', VITE_NASIKO_MOCK: mock, DEV: true }).partialMocks
    expect(live('budgets-fill')).toEqual(['budgets-fill'])
    expect(live('budgets-fill,budgets,agents').sort()).toEqual(['agents', 'budgets-fill'])
    expect(warn).toHaveBeenCalledWith(
      expect.stringContaining('"budgets-fill" already answers budgets'),
    )
    expect(live('router,agents,providers,budgets-fill')).not.toContain('budgets')
    expect(isPreview('budgets', { mode: 'live', partialMocks: ['budgets-fill'] })).toBe(true)
  })

  it('chat is mocked only with agents and observability', () => {
    vi.spyOn(console, 'warn').mockImplementation(() => {})
    expect(
      readEnv({
        VITE_NASIKO_API_MODE: 'live',
        VITE_NASIKO_MOCK: 'chat,agents,observability',
        DEV: true,
      }).partialMocks.sort(),
    ).toEqual(['agents', 'chat', 'observability'])
    expect(
      readEnv({ VITE_NASIKO_API_MODE: 'live', VITE_NASIKO_MOCK: 'chat', DEV: true }).partialMocks,
    ).toEqual([])
    expect(
      readEnv({ VITE_NASIKO_API_MODE: 'live', VITE_NASIKO_MOCK: 'chat,agents', DEV: true })
        .partialMocks,
    ).not.toContain('chat')
  })
  it('the events mock needs the agents mock (its markers sit on seed agents)', () => {
    vi.spyOn(console, 'warn').mockImplementation(() => {})
    const mocks = (list: string) =>
      readEnv({
        VITE_NASIKO_API_MODE: 'live',
        VITE_NASIKO_MOCK: list,
        DEV: true,
      }).partialMocks.sort()
    expect(mocks('events')).toEqual([])
    expect(mocks('events,agents')).toEqual(['agents', 'events'])
  })
  it('isPreview: full mock mode, or that group partially mocked; never pure live', () => {
    expect(isPreview('events', { mode: 'mock', partialMocks: [] })).toBe(true)
    expect(isPreview('events', { mode: 'live', partialMocks: ['events', 'agents'] })).toBe(true)
    expect(isPreview('events', { mode: 'live', partialMocks: ['agents'] })).toBe(false)
    expect(isPreview('optimization', { mode: 'live', partialMocks: [] })).toBe(false)
  })
  it('the flows mock needs the agents mock (its lanes and links name seed agents)', () => {
    vi.spyOn(console, 'warn').mockImplementation(() => {})
    expect(
      readEnv({ VITE_NASIKO_API_MODE: 'live', VITE_NASIKO_MOCK: 'flows', DEV: true }).partialMocks,
    ).toEqual([])
    expect(
      readEnv({
        VITE_NASIKO_API_MODE: 'live',
        VITE_NASIKO_MOCK: 'flows,agents',
        DEV: true,
      }).partialMocks.sort(),
    ).toEqual(['agents', 'flows'])
  })
  it('the optimization mock needs the agents mock (its savings describe seed agents)', () => {
    vi.spyOn(console, 'warn').mockImplementation(() => {})
    expect(
      readEnv({ VITE_NASIKO_API_MODE: 'live', VITE_NASIKO_MOCK: 'optimization', DEV: true })
        .partialMocks,
    ).toEqual([])
    expect(
      readEnv({
        VITE_NASIKO_API_MODE: 'live',
        VITE_NASIKO_MOCK: 'optimization,agents',
        DEV: true,
      }).partialMocks.sort(),
    ).toEqual(['agents', 'optimization'])
  })
})

describe('readClient', () => {
  it('is desktop only when the desktop build says so', () => {
    expect(readClient({ VITE_NASIKO_CLIENT: 'desktop' })).toBe('desktop')
    expect(readClient({ VITE_NASIKO_CLIENT: ' desktop ' })).toBe('desktop')
    expect(readClient({})).toBe('web')
    expect(readClient({ VITE_NASIKO_CLIENT: 'tauri' })).toBe('web')
  })
})
