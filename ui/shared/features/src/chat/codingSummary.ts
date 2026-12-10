/**
 * What a harness turn did, in numbers and short lists: the files it changed and the commands it ran. The turn-end
 * summary of `auto` mode draws it, where nobody was asked about each step. Pure.
 */
import { changedFiles, codingTools, type CodingState, type CodingTool } from './codingEvents'

export interface TurnSummaryData {
  files: { path: string; added: number; removed: number }[]
  added: number
  removed: number
  /** Calls the agent made that run a command (kind `execute`). */
  commands: { id: string; text: string; failed: boolean }[]
  failedCommands: number
  calls: number
  failedCalls: number
}

const FAILED = new Set(['failed', 'rejected', 'expired', 'canceled'])

/** A command call's text: the command's first line when its view says it, else the call's title. */
function commandText(tool: CodingTool): string {
  const view = tool.args
  const cmd = view?.view === 'command' ? view.cmd.split('\n')[0] : undefined
  return cmd?.trim() || tool.title || tool.name || tool.id
}

export function summarize(coding: CodingState): TurnSummaryData {
  const files = changedFiles(coding).map(({ path, added, removed }) => ({ path, added, removed }))
  const tools = codingTools(coding)
  const commands = tools
    .filter((tool) => tool.kind === 'execute')
    .map((tool) => ({
      id: tool.id,
      text: commandText(tool),
      failed: FAILED.has(tool.status ?? ''),
    }))
  return {
    files,
    added: files.reduce((sum, file) => sum + file.added, 0),
    removed: files.reduce((sum, file) => sum + file.removed, 0),
    commands,
    failedCommands: commands.filter((command) => command.failed).length,
    calls: tools.length,
    failedCalls: tools.filter((tool) => FAILED.has(tool.status ?? '')).length,
  }
}
