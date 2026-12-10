/**
 * The "/" menu's rules (commands.ts): when it opens, what it lists for what is typed, and what a pick does to the
 * draft.
 */
import { describe, expect, it } from 'vitest'
import { commandName, insertCommand, matchCommands, slashQuery } from './commands'

const cmd = (name: string, description = '') => ({ name, description, hint: null })
const COMMANDS = [cmd('compact'), cmd('init'), cmd('review'), cmd('pre-commit')]

describe('slashQuery', () => {
  it('is the typed name while the draft starts with "/" and the caret is in its first word', () => {
    expect(slashQuery('/', null)).toBe('')
    expect(slashQuery('/rev', null)).toBe('rev')
    expect(slashQuery('/rev', 4)).toBe('rev')
    // The caret inside the word still reads the whole word.
    expect(slashQuery('/review the diff', 3)).toBe('review')
    expect(slashQuery('/review the diff', 7)).toBe('review')
  })

  it('is null without a leading "/", once the caret has left the first word, or before the "/"', () => {
    expect(slashQuery('rev', null)).toBeNull()
    expect(slashQuery(' /rev', null)).toBeNull()
    expect(slashQuery('/review the diff', null)).toBeNull()
    expect(slashQuery('/review the diff', 8)).toBeNull()
    expect(slashQuery('/review', 0)).toBeNull()
    expect(slashQuery('/review\nmore', null)).toBeNull()
  })
})

describe('matchCommands', () => {
  it('lists prefix matches first, then names containing the text, each in the harness’s order', () => {
    expect(matchCommands(COMMANDS, '').map((c) => c.name)).toEqual([
      'compact',
      'init',
      'review',
      'pre-commit',
    ])
    expect(matchCommands(COMMANDS, 'i').map((c) => c.name)).toEqual([
      'init',
      'review',
      'pre-commit',
    ])
    expect(matchCommands(COMMANDS, 'CO').map((c) => c.name)).toEqual(['compact', 'pre-commit'])
    expect(matchCommands(COMMANDS, 'zzz')).toEqual([])
  })

  it('reads a name the harness sent with its own "/" without it', () => {
    expect(matchCommands([cmd('/compact')], 'comp')).toHaveLength(1)
    expect(commandName(cmd('/compact'))).toBe('compact')
  })
})

describe('insertCommand', () => {
  it('puts "/name " in place of the typed word, the caret after the space', () => {
    expect(insertCommand('/rev', 'review')).toEqual({ value: '/review ', caret: 8 })
    expect(insertCommand('/', 'init')).toEqual({ value: '/init ', caret: 6 })
  })

  it('keeps what followed the word, its own space standing in for the added one', () => {
    expect(insertCommand('/rev the diff', 'review')).toEqual({
      value: '/review the diff',
      caret: 8,
    })
    expect(insertCommand('/c\nnext line', 'compact')).toEqual({
      value: '/compact \nnext line',
      caret: 9,
    })
  })
})
