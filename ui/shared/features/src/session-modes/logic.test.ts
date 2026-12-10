import { describe, expect, it } from 'vitest'
import { ApiError } from '@nasiko/data-access/client'
import { copy } from './copy'
import {
  agentKey,
  firstSessionModes,
  hasModes,
  isAgentKey,
  modeRows,
  nameOfKey,
  nextTurnNote,
  pickFailedText,
  selectedKey,
  triggerText,
  warningTexts,
  withPick,
} from './logic'
import { choicesUnder, claudeCodeModes, freshModes as fresh, modesView as view } from './testing'
import { SESSION_MODES, sessionModesSchema, type HarnessMode } from './types'

/** Codex's modes (`coding/modes/harness_modes.rs`). */
const codexModes: HarnessMode[] = [
  {
    id: 'read-only',
    name: 'Read-only',
    description: 'Asks to edit',
    level: 'plan',
    default: false,
  },
  {
    id: 'workspace-write',
    name: 'Workspace access',
    description: 'Edits the workspace',
    level: 'auto_edit',
    default: true,
  },
  {
    id: 'agent-full-access',
    name: 'Full access',
    description: 'Asks nothing',
    level: 'auto',
    default: false,
  },
]

/** A harness whose default mode is itself named "Default". */
const namedDefaultModes: HarnessMode[] = [
  { id: 'careful', name: 'Careful', description: 'Asks first', level: 'plan', default: false },
  { id: 'auto', name: 'Default', description: 'Edits', level: 'auto_edit', default: true },
]

describe('which row is chosen', () => {
  it('is the harness mode in force, as the server names it', () => {
    expect(selectedKey(fresh)).toBe('agent:default')
    // Picked Bypass permissions, held to Manual by the ceiling: Manual is what runs, so Manual is what shows.
    expect(
      selectedKey(
        view({ desired: 'agent:bypassPermissions', ceiling: 'ask', modes: choicesUnder('ask') }),
      ),
    ).toBe('agent:default')
  })

  it('is none on a harness without modes of its own', () => {
    expect(selectedKey(view({ modes: [], current_mode_id: null }))).toBeNull()
  })

  it('names modes the way a pick sends them', () => {
    expect(agentKey('acceptEdits')).toBe('agent:acceptEdits')
    expect(isAgentKey('agent:plan')).toBe(true)
    for (const mode of SESSION_MODES) expect(isAgentKey(mode)).toBe(false)
  })
})

describe('what the trigger says', () => {
  it("names the mode in force by the harness's own name", () => {
    expect(triggerText(fresh)).toBe('Manual')
    expect(triggerText(view({ current_mode_id: 'acceptEdits', effective: 'auto_edit' }))).toBe(
      'Accept edits',
    )
  })

  it('falls back to the level when the harness has no mode named', () => {
    expect(triggerText(view({ modes: [], current_mode_id: null, effective: 'auto' }))).toBe('Auto')
  })

  it("names a pick by the harness's name, a level pick by its mode at that level, else the bare id", () => {
    expect(nameOfKey('agent:plan', fresh)).toBe('Plan')
    expect(nameOfKey('auto_edit', fresh)).toBe('Accept edits')
    expect(nameOfKey('agent:gone', fresh)).toBe('gone')
    expect(nameOfKey('auto', view({ modes: [] }))).toBe('Auto')
  })
})

describe('the rows', () => {
  it("are the harness's modes in its order, each picked as `agent:<id>`", () => {
    expect(modeRows(fresh).map((r) => [r.key, r.name, r.level])).toEqual([
      ['agent:plan', 'Plan', 'plan'],
      ['agent:default', 'Manual', 'ask'],
      ['agent:acceptEdits', 'Accept edits', 'auto_edit'],
      ['agent:bypassPermissions', 'Bypass permissions', 'auto'],
    ])
  })

  it('carry the description and the level each counts as, by its Nasiko name', () => {
    const accept = modeRows(fresh)[2]!
    expect(accept.description).toBe('Automatically accept all file edits')
    expect(accept.countsAs).toBe('Auto-edit')
  })

  it("tag the harness's default, unless its own name already says Default", () => {
    expect(modeRows(fresh).map((r) => r.isDefault)).toEqual([false, true, false, false])
    expect(modeRows(firstSessionModes(codexModes)).map((r) => r.isDefault)).toEqual([
      false,
      true,
      false,
    ])
    const named = firstSessionModes(namedDefaultModes)
    expect(modeRows(named).map((r) => r.isDefault)).toEqual([false, false])
  })

  it('above the ceiling cannot be picked, and say why', () => {
    const rows = modeRows(view({ ceiling: 'ask', modes: choicesUnder('ask') }))
    expect(rows.map((r) => r.unavailable)).toEqual([
      null,
      null,
      'Above what this agent allows',
      'Above what this agent allows',
    ])
  })

  it('an unknown reason still reads as unavailable', () => {
    expect(copy.unavailable('something_new')).toBe('Not available')
    expect(copy.unavailable(null)).toBe('Not available')
  })

  it('are none from a server that sends no harness modes', () => {
    const older = { ...fresh, modes: undefined, current_mode_id: undefined }
    expect(hasModes(older)).toBe(false)
    expect(modeRows(older)).toEqual([])
    expect(hasModes(fresh)).toBe(true)
  })
})

describe('a first session, before its harness agent exists', () => {
  it("offers the catalog's modes, every one pickable, the harness's default in force", () => {
    const modes = firstSessionModes(claudeCodeModes)
    expect(modes).toMatchObject({
      current_mode_id: 'default',
      desired: null,
      effective: 'ask',
      ceiling: 'auto',
    })
    expect(modeRows(modes).every((r) => r.unavailable === null)).toBe(true)
    expect(selectedKey(firstSessionModes(codexModes))).toBe('agent:workspace-write')
  })

  it('offers nothing for a harness the catalog lists no modes for', () => {
    expect(hasModes(firstSessionModes([]))).toBe(false)
  })
})

describe('a pick shown while it is saved', () => {
  it('runs the picked mode at its own level', () => {
    const next = withPick(fresh, 'agent:acceptEdits')
    expect(next).toMatchObject({
      desired: 'agent:acceptEdits',
      current_mode_id: 'acceptEdits',
      effective: 'auto_edit',
    })
    expect(selectedKey(next)).toBe('agent:acceptEdits')
  })

  it('keeps the mode in force for a mode it does not know', () => {
    expect(withPick(fresh, 'agent:unknown')).toMatchObject({
      current_mode_id: 'default',
      effective: 'ask',
    })
  })

  it('leaves the view it started from alone', () => {
    withPick(fresh, 'agent:plan')
    expect(fresh.desired).toBeNull()
    expect(fresh.current_mode_id).toBe('default')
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
  it('parses the server’s view, with the fields kept for the CLI and any an edition adds', () => {
    const parsed = sessionModesSchema.parse({
      ...fresh,
      canonical: [{ mode: 'plan', enabled: true }],
      agent_modes: [],
      current_agent_mode_id: null,
      an_edition_field: 1,
    })
    expect(parsed.modes).toHaveLength(4)
  })

  it('reads a view from a server older than harness modes', () => {
    const older: Record<string, unknown> = { ...fresh }
    delete older.modes
    delete older.current_mode_id
    expect(() => sessionModesSchema.parse(older)).not.toThrow()
  })

  it('rejects a level it has no copy for rather than showing a blank row', () => {
    expect(() => sessionModesSchema.parse({ ...fresh, effective: 'yolo' })).toThrow()
  })
})

describe('the note while a turn runs', () => {
  it("says a pick made during the turn waits for the next message, in the harness's names", () => {
    const picked = withPick(fresh, 'agent:acceptEdits')
    expect(nextTurnNote(picked, 'ask')).toBe(copy.nextTurn('Accept edits', 'Manual'))
  })

  it('names a running level the harness has no mode at by its Nasiko name', () => {
    const opencode = view({
      modes: choicesUnder('auto', [
        { id: 'plan', name: 'plan', level: 'plan', default: false },
        { id: 'auto-edit', name: 'auto-edit', level: 'auto_edit', default: true },
      ]),
      current_mode_id: 'auto-edit',
      effective: 'auto_edit',
    })
    expect(nextTurnNote(opencode, 'ask')).toBe(copy.nextTurn('auto-edit', 'Ask'))
  })

  it('says nothing when no turn runs, its level is not known, or the turn already runs in it', () => {
    expect(nextTurnNote(fresh, undefined)).toBeNull()
    expect(nextTurnNote(fresh, null)).toBeNull()
    expect(nextTurnNote(fresh, 'ask')).toBeNull()
    expect(nextTurnNote(fresh, 'sideways')).toBeNull()
  })
})
