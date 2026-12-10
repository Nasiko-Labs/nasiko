/**
 * Pure pieces of one chat turn (plan §6.1; v1b §5.2). The registry does the IO; these decide.
 *
 *   direct: dispatch body ─► stream ─► TurnState ─► outcomeOf ─► save once (§3.3) | pause | note
 *   routed: dispatch body ─► stream ─► TurnState ─► stepRouted ─► the server saves at Done; never the client
 */
import { replyText, type TurnState } from './a2aReducer'
import { ChatError } from './errors'
import { RECEIVING_STOPPED_MARKER } from './normalize'
import { tuning } from './tuning'
import type { SaveMessageBody, TranscriptOwnership } from './types'

/**
 * A message too long to send (`MESSAGE_MAX_CHARS`), refused before anything is dispatched; null when it fits. Checked
 * by the registry's send, and by New chat before it opens a coding session, which an unsent message would leave empty.
 */
export const tooLongToSend = (text: string): ChatError | null =>
  text.trim().length > tuning.MESSAGE_MAX_CHARS
    ? new ChatError({ phase: 'save-user', key: 'tooLong', certainty: 'not-dispatched' })
    : null

export type ChatTargetMode = { chatMode: 'direct'; agentId: string } | { chatMode: 'routed' }

/**
 * JSON-RPC `message/stream`; contextId must equal the session id on both paths (plan §6.1.5,
 * v1b §2.2). A routed dispatch sends no `agent_id`, so the server runs the orchestrator.
 */
export function dispatchBody(
  opts: {
    rpcId: string
    messageId: string
    sessionId: string
    text: string
    /**
     * Attachments, by the id their upload returned (§7.7). Named rather than inlined: the server
     * reads the bytes from storage (`a2a_dispatch.rs::inbound_file_parts`), which is what keeps a
     * 50 MB file out of a JSON-RPC body axum caps at 2 MiB.
     */
    fileIds?: readonly string[]
  } & ChatTargetMode,
) {
  const target =
    opts.chatMode === 'direct'
      ? { agent_id: opts.agentId, session_id: opts.sessionId }
      : { session_id: opts.sessionId }
  return {
    jsonrpc: '2.0',
    id: opts.rpcId,
    method: 'message/stream',
    params: {
      message: {
        messageId: opts.messageId,
        contextId: opts.sessionId,
        role: 'ROLE_USER',
        parts: [{ text: opts.text }],
      },
      // Omitted entirely when there are none: an unattached turn's body is byte-identical to
      // what it was before attachments existed.
      metadata: opts.fileIds?.length ? { ...target, file_ids: [...opts.fileIds] } : target,
    },
  }
}

/** Reconnect after a request is answered (a2a_dispatch.rs:147-161): no text, no agent, no session metadata. */
export function resumeBody(opts: {
  rpcId: string
  messageId: string
  sessionId: string
  requestId: string
}) {
  return {
    jsonrpc: '2.0',
    id: opts.rpcId,
    method: 'message/stream',
    params: {
      message: {
        messageId: opts.messageId,
        contextId: opts.sessionId,
        role: 'ROLE_USER',
        parts: [],
      },
      metadata: { reconnect_after_hitl_id: opts.requestId },
    },
  }
}

/** The usage subset the server accepts on an assistant row (`MessageUsage`). */
function usageBody(s: TurnState): SaveMessageBody['usage'] | undefined {
  const u = s.usage
  const traceId = s.traceId ?? u?.trace_id
  if (!u && !traceId) return undefined
  const out: NonNullable<SaveMessageBody['usage']> = {}
  if (u?.input_tokens !== undefined) out.input_tokens = u.input_tokens
  if (u?.output_tokens !== undefined) out.output_tokens = u.output_tokens
  // Saved so a reloaded reply counts its cached prompt tokens, as the live stream does.
  if (u?.cache_read_tokens !== undefined) out.cache_read_tokens = u.cache_read_tokens
  if (u?.cache_creation_tokens !== undefined) out.cache_creation_tokens = u.cache_creation_tokens
  if (u?.model) out.model = u.model
  if (u?.duration_ms !== undefined) out.duration_ms = Math.round(u.duration_ms)
  if (u?.cost_usd !== undefined) out.cost_usd = u.cost_usd
  if (u?.estimated !== undefined) out.estimated = u.estimated
  if (traceId) out.trace_id = traceId
  return out
}

/** Which side writes each row. Absent (every server at cb3aaf0c): the client writes both on a direct chat. */
// quirk: §10.2 — absent `transcript` (every server at cb3aaf0c) means the §3.3 rules apply.
export const clientWrites = (t: TranscriptOwnership | undefined, role: 'user' | 'assistant') =>
  t ? t[role] !== 'server' : true

export type Outcome =
  | { kind: 'paused' }
  | { kind: 'save'; body: SaveMessageBody }
  | { kind: 'agent-failed' }
  | { kind: 'no-reply' }

/**
 * What to do when the stream has ended (EOF) or the user stopped receiving. Called once per turn.
 * A pause saves nothing, stopped or not: the server saves the resumed reply (§3.3), so a saved
 * partial would be a second assistant row for the same turn. A subagent's question still open as a turn that named a
 * background phase ends is the phase's (it carries it on): no pause of the turn, which is over.
 */
export function outcomeOf(s: TurnState, stopped: boolean): Outcome {
  // A subagent's (`question.subagent` names who asked), carried on by the phase.
  if (s.request && !(s.backgroundTaskId && s.request.question?.subagent)) return { kind: 'paused' }
  const text = replyText(s)
  if (stopped)
    return text.trim()
      ? { kind: 'save', body: { role: 'assistant', content: text + RECEIVING_STOPPED_MARKER } }
      : { kind: 'no-reply' }
  if (s.error && !text.trim()) return { kind: 'agent-failed' }
  if (!text.trim()) return { kind: 'no-reply' }
  return { kind: 'save', body: { role: 'assistant', content: text, usage: usageBody(s) } }
}
