/**
 * The composer's "/" menu for a coding session, pure: when it opens, which of the session's slash commands it lists, and
 * what picking one does to the draft. The menu only helps type a command: a draft starting with "/" is still sent as
 * typed (the harness reads its own commands), so nothing here ever holds Send.
 */
import type { AvailableCommand } from './coding/types'

/** Where the draft's first word ends: at its first whitespace, or the end of the text. */
const firstWordEnd = (draft: string) => {
  const at = draft.search(/\s/)
  return at === -1 ? draft.length : at
}

/**
 * The command name typed so far ("/rev" → "rev"), while the draft starts with "/" and the caret is still in that first
 * word; null otherwise (no menu). `caret` null means at the end.
 */
export function slashQuery(draft: string, caret: number | null): string | null {
  if (!draft.startsWith('/')) return null
  const end = firstWordEnd(draft)
  const at = caret ?? draft.length
  if (at < 1 || at > end) return null
  return draft.slice(1, end)
}

/**
 * The commands the menu lists for `query`: names that start with it first, then names that contain it, each in the
 * harness's order; case is ignored. A leading "/" in a name (a harness may send one) is not part of it.
 */
export function matchCommands(
  commands: readonly AvailableCommand[],
  query: string,
): AvailableCommand[] {
  const q = query.toLowerCase()
  const name = (c: AvailableCommand) => commandName(c).toLowerCase()
  const starts = commands.filter((c) => name(c).startsWith(q))
  const contains = commands.filter((c) => !name(c).startsWith(q) && name(c).includes(q))
  return [...starts, ...contains]
}

/** A command's name without the "/" the menu shows before it. */
export const commandName = (c: Pick<AvailableCommand, 'name'>) => c.name.replace(/^\/+/, '')

/**
 * The draft with its first word replaced by `/name ` and the caret just after that space. What followed the word is
 * kept as typed (a space it starts with stands in for the one added; a new line stays on its own line).
 */
export function insertCommand(draft: string, name: string): { value: string; caret: number } {
  const head = `/${name.replace(/^\/+/, '')}`
  const rest = draft.slice(firstWordEnd(draft))
  const value = /^[ \t]/.test(rest) ? head + rest : `${head} ${rest}`
  return { value, caret: head.length + 1 }
}
