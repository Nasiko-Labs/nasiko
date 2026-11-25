import { describe, expect, it } from 'vitest'
import { ApiError } from '@nasiko/data-access/client'
import { copy, MODE_COPY } from './copy'
import {
  agentKey,
  agentRows,
  canonicalRows,
  isAgentKey,
  nameOfKey,
  pickFailedText,
  selectedKey,
  triggerText,
  warningTexts,
  withPick,
} from './logic'
import {
  agentModes as claudeModes,
  cappedAt,
  freshModes as fresh,
  modesView as view,
} from './testing'
import { SESSION_MODES, sessionModesSchema } from './types'

describe('which row is chosen', () => {
  it('is the mode in force: the legacy level before any pick, the pick held under the ceiling after it', () => {
    expect(selectedKey(fresh)).toBe('auto')
    expect(selectedKey(view({ desired: 'plan', effective: 'plan', managed: true }))).toBe('plan')
    // Picked auto, held to ask by the ceiling: ask is what runs, so ask is what shows.
    expect(selectedKey(view({ desired: 'auto', effective: 'ask', ceiling: 'ask' }))).toBe('ask')
  })

  it("is the agent's own mode when that is what was picked", () => {
    const picked = view({ desired: 'agent:plan', effective: 'plan', agent_modes: claudeModes })
    expect(selectedKey(picked)).toBe('agent:plan')
  })

  it('names modes the way the server keys them', () => {
    expect(agentKey('plan')).toBe('agent:plan')
    expect(isAgentKey('agent:plan')).toBe(true)
    for (const mode of SESSION_MODES) expect(isAgentKey(mode)).toBe(false)
  })
})

describe('what the trigger says', () => {
  it('names the mode, and says default while nothing was picked', () => {
    expect(triggerText(fresh)).toBe(`${MODE_COPY.auto.name} (${copy.defaultSuffix})`)
    expect(triggerText(view({ desired: 'auto_edit', effective: 'auto_edit' }))).toBe('Auto-edit')
  })

  it("uses the agent's name for its own mode, and the bare id if the agent stopped offering it", () => {
    const picked = view({ desired: 'agent:plan', effective: 'plan', agent_modes: claudeModes })
    expect(triggerText(picked)).toBe('Plan Mode')
    expect(nameOfKey('agent:gone', picked)).toBe('gone')
  })
})

describe('the four modes', () => {
  it('come in order, from the least an agent may do to the most', () => {
    expect(canonicalRows(fresh).map((r) => r.mode)).toEqual(['plan', 'ask', 'auto_edit', 'auto'])
  })

  it('mark the default only while nothing was picked', () => {
    expect(
      canonicalRows(fresh)
        .filter((r) => r.isDefault)
        .map((r) => r.mode),
    ).toEqual(['auto'])
    const picked = view({ desired: 'auto', effective: 'auto', managed: true })
    expect(canonicalRows(picked).some((r) => r.isDefault)).toBe(false)
  })

  it("cannot be picked above the agent's ceiling, and say why", () => {
    const capped = view({ effective: 'ask', ceiling: 'ask', canonical: cappedAt('ask') })
    const rows = canonicalRows(capped)
    expect(rows.map((r) => r.unavailable)).toEqual([
      null,
      null,
      copy.unavailable('above_ceiling'),
      copy.unavailable('above_ceiling'),
    ])
    expect(copy.unavailable('above_ceiling')).toBe('Above what this agent allows')
  })

  it('say what each mode does', () => {
    for (const row of canonicalRows(fresh)) expect(row.summary).toBe(MODE_COPY[row.mode].summary)
  })

  it('skip a mode the server did not list rather than invent a row for it', () => {
    const partial = view({ canonical: fresh.canonical.filter((c) => c.mode !== 'auto_edit') })
    expect(canonicalRows(partial).map((r) => r.mode)).toEqual(['plan', 'ask', 'auto'])
  })
})

describe("the agent's own modes", () => {
  it('keep the agent’s order and say which Nasiko mode each is held to', () => {
    const rows = agentRows(view({ agent_modes: claudeModes }))
    expect(rows.map((r) => [r.key, r.countsAs])).toEqual([
      ['agent:plan', 'Plan'],
      ['agent:bypassPermissions', 'Auto'],
      ['agent:read-only', 'Auto'],
    ])
    expect(rows[0]!.description).toBe('Plans without making changes')
    expect(rows[1]!.description).toBeNull()
  })

  it('cannot be picked when the server says so, with its reason', () => {
    const rows = agentRows(view({ agent_modes: claudeModes }))
    expect(rows.map((r) => r.unavailable)).toEqual([
      null,
      'Above what this agent allows',
      "Can't be picked here",
    ])
  })

  it('are none until a turn has opened the session', () => {
    expect(agentRows(fresh)).toEqual([])
  })

  it('an unknown reason still reads as unavailable', () => {
    expect(copy.unavailable('something_new')).toBe('Not available')
    expect(copy.unavailable(null)).toBe('Not available')
  })
})

describe('a pick shown while it is saved', () => {
  it('runs a canonical mode as itself', () => {
    expect(withPick(fresh, 'plan')).toMatchObject({
      desired: 'plan',
      effective: 'plan',
      managed: true,
    })
  })

  it('runs an agent mode as the Nasiko mode it counts as', () => {
    const next = withPick(view({ agent_modes: claudeModes }), 'agent:plan')
    expect(next).toMatchObject({ desired: 'agent:plan', effective: 'plan' })
    expect(selectedKey(next)).toBe('agent:plan')
  })

  it('keeps the level in force for an agent mode it does not know', () => {
    expect(withPick(fresh, 'agent:unknown').effective).toBe('auto')
  })

  it('leaves the view it started from alone', () => {
    withPick(fresh, 'plan')
    expect(fresh.desired).toBeNull()
  })
})

describe('notes and failures', () => {
  it('lists each warning once', () => {
    expect(warningTexts(['a', 'b'], ['b', 'c'])).toEqual(['a', 'b', 'c'])
    expect(warningTexts([])).toEqual([])
  })

  it('says why a pick failed, by the server’s code', () => {
    const refused = new ApiError(
      403,
      { error: 'that mode is above what this agent allows', code: 'mode_above_ceiling' },
      '/api/sessions/s/mode',
      'that mode is above what this agent allows',
    )
    expect(pickFailedText(refused)).toBe(
      "Couldn't change the mode. This agent does not allow that mode.",
    )
  })

  it('falls back to the server’s own words, then to the error’s', () => {
    const odd = new ApiError(
      500,
      { error: 'internal error', code: 'internal_error' },
      '/api/sessions/s/mode',
      'HTTP 500',
    )
    expect(pickFailedText(odd)).toBe("Couldn't change the mode. internal error")
    expect(pickFailedText(new Error('network down'))).toBe("Couldn't change the mode. network down")
    expect(pickFailedText('???')).toBe("Couldn't change the mode. Try again.")
  })
})

describe('the wire contract', () => {
  it('parses the server’s view, with the extra fields an edition may add', () => {
    const parsed = sessionModesSchema.parse({
      ...fresh,
      agent_modes: claudeModes,
      an_edition_field: 1,
    })
    expect(parsed.agent_modes).toHaveLength(3)
  })

  it('rejects a mode it has no copy for rather than showing a blank row', () => {
    expect(() => sessionModesSchema.parse({ ...fresh, effective: 'yolo' })).toThrow()
  })
})
