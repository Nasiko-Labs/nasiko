/**
 * What a coding turn's work log shows, the one rule its card (`TurnView`) and the session's agent map (`agentMap.ts`)
 * both read, so they always agree:
 *
 * 1. What this tab saw of the turn (`stream`: live, or remembered once the registry forgot it), unless it picked the
 *    turn up mid-way (`partial`) and history now holds all of it in order; else what its replies were saved with
 *    (`codingLog.ts` `savedCoding`).
 * 2. Over what this tab saw, the saved reply's later word on the turn's subagents: a background phase rewrites it as
 *    they change, after the turn's own stream ended.
 *    A call this tab last saw still going takes the saved reply's final status (the phase saved its end there).
 * 3. Without the subagents an earlier turn first had (`news.hide`): one carried into a later turn shows once, there.
 *    Then its background phase's word on the calls it left open (`news.calls`: Codex's commands still running).
 * 4. Over that, the later word on the subagents this turn owns (`news.overlay`): its background phase as it runs (the
 *    session's own word and the phase's frames), and what later turns and their phases say of the ones carried on.
 *
 * Pure: no DOM, no fetch, no clock. What the saved replies say is read once per set of them (history's own message
 * objects), so a background frame that redraws every turn's card and the map reads no saved reply again.
 */
import { emptyCoding, hasCodingContent, type CodingState } from './codingEvents'
import { savedCoding, turnLog } from './codingLog'
import {
  laterCalls,
  overlaySubagentFacts,
  overlaySubagents,
  withoutSubagents,
} from './coding/background'
import type { ChatMessage } from './types'

/**
 * What the page knows of a turn's subagents beyond the turn itself (`useBackground.ts` `newsByTurn`): its background
 * phase, what later turns say of the subagents it carried on, and which subagents an earlier turn shows instead.
 */
export interface BackgroundNews {
  /** The background phase this turn launched, if any. */
  taskId: string | null
  /**
   * The later word on the subagents this turn owns (the session's own and its phase's frames, then later turns' and
   * their phases'), laid over the turn's.
   */
  overlay: CodingState | null
  /** That word still comes (a phase or a later turn runs): a subagent it says is at work is shown at work. */
  live: boolean
  /** Subagents an earlier turn first had: shown there, never here. */
  hide?: readonly string[]
  /** Its background phase's word on the calls this turn left open (`turn_call`), laid over its own rows. */
  calls?: CodingState | null
}

export interface TurnCodingInput {
  /** What this tab saw: the live turn's state, or the one remembered for its user message. */
  stream: CodingState | undefined
  saved: readonly ChatMessage[]
  /** A coding session's turn, whose saved replies keep their calls (not a routed or recorded chat's). */
  fromHistory: boolean
  /** Picked up already running: this tab saw only its end. */
  partial: boolean
  news?: BackgroundNews | null
}

/** Each set of replies' `savedCoding`, by its last message, with the set it was read from. */
const savedRead = new WeakMap<
  ChatMessage,
  { replies: readonly ChatMessage[]; coding: CodingState | null }
>()

/** `savedCoding(replies)`, read once for the same messages: the same objects say the same, as history never edits one. */
function savedOnce(replies: readonly ChatMessage[]): CodingState | null {
  const last = replies.at(-1)
  if (!last) return null
  const known = savedRead.get(last)
  if (
    known &&
    known.replies.length === replies.length &&
    known.replies.every((m, i) => m === replies[i])
  )
    return known.coding
  const coding = savedCoding(replies)
  savedRead.set(last, { replies: [...replies], coding })
  return coding
}

/** The turn's work as its log shows it; undefined for a turn with none. */
export function turnCoding({
  stream,
  saved,
  fromHistory,
  partial,
  news,
}: TurnCodingInput): CodingState | undefined {
  const history = fromHistory ? savedOnce(saved) : null
  const seen = stream && hasCodingContent(stream) ? stream : undefined
  const base =
    seen && !(partial && history && turnLog(history).placed)
      ? history
        ? laterCalls(overlaySubagentFacts(seen, history), history, true)
        : seen
      : (history ?? undefined)
  const kept = base && news?.hide?.length ? withoutSubagents(base, news.hide) : base
  const own = kept && news?.calls?.order.length ? laterCalls(kept, news.calls) : kept
  if (!news?.overlay?.subagentOrder.length && !news?.overlay?.taskOrder.length) return own
  return overlaySubagents(own ?? emptyCoding(), news.overlay)
}
