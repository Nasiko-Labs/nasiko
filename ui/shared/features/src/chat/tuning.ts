/**
 * Every Chat timing and size limit (plan §8.4). Dev and mock builds may override values through
 * `localStorage['ui-lab:chat-tuning']` (a JSON object) or `?tune=<key>:<ms>` so /qa can shorten
 * the slow paths.
 */

import { DRAIN_CEILING_MS } from './serverContract'

const DEFAULTS = {
  /** Follow new output while the transcript is within this many px of the bottom. */
  FOLLOW_PX: 80,
  /** Add an elapsed timer to the waiting line after this long without a reply. */
  SLOW_MS: 8_000,
  /** Add "Still working…" after this long. */
  LONG_MS: 30_000,
  /** Show the "no update" notice after this long without a frame. The read continues. */
  STREAM_IDLE_MS: 90_000,
  /** Give up waiting for create + title (the server titles synchronously with an LLM call). */
  CREATE_TIMEOUT_MS: 20_000,
  /**
   * An unanswered user message younger than this is "checking", older is "unconfirmed".
   * Must exceed the server's FLOW_TIMEOUT_SECS and ROUTER_AGENT_TIMEOUT_SECS.
   */
  LOST_REPLY_AFTER_MS: 600_000,
  /**
   * How long an answered routed request whose delivery hasn't started (`resume_status: not_started`)
   * may still produce a reply: 5 delivery attempts × the 300 s agent timeout (hitl/mod.rs,
   * cb3aaf0c), plus the orchestrator's turn. Drift-prone: server constants.
   */
  RESUME_DELIVERY_MS: 30 * 60_000,
  /** A reply this young may still be arriving in Tempo. */
  TRACE_FRESH_MS: 60_000,
  /** Agent status refresh while the not-running banner shows. */
  STATUS_POLL_MS: 15_000,
  /** History refresh while a chat is waiting on a request (expiry unlocks it). */
  PENDING_POLL_MS: 30_000,
  /** The coding harness catalog (`GET /api/harnesses`) is read again after this long; it changes with a server restart. */
  HARNESSES_STALE_MS: 5 * 60_000,
  /** Unreadable `data:` lines skipped before the turn fails. */
  MAX_BAD_FRAMES: 20,
  /** One SSE event, in characters. */
  MAX_EVENT_CHARS: 1024 * 1024,
  /** One turn's stream, in bytes. */
  MAX_TURN_BYTES: 5 * 1024 * 1024,
  /** Raw frames kept for `?debug=turn`. */
  DEBUG_FRAMES: 200,
  DEBUG_FRAME_CHARS: 4096,
  /** How long "Replaced your saved draft · Undo" is offered after a target choice (v1c DS-T1). */
  UNDO_DRAFT_MS: 10_000,
  /** A direct reply whose save hasn't settled by then still ends, as a reply (v1c §5.8). */
  DIRECT_END_SAVE_CAP_MS: 20_000,
  /** How long "Reply ready in <title>" stays, counted while the tab is visible (v1c §5.8, DS4). */
  REPLY_READY_MS: 60_000,
  /** The rail re-reads the clock this often, so date groups and "3 min ago" move (midnight included). */
  RAIL_CLOCK_MS: 60_000,
  /** A recorded chat's relative call times re-read the clock this often. */
  RECORDED_CLOCK_MS: 15_000,
  /** Characters of one saved step's tool result, or one recorded call's detail section, before it is cut. */
  SAVED_DETAIL_MAX: 2000,
  /** Largest draft kept in localStorage. */
  DRAFT_MAX_CHARS: 20_000,
  /** Largest message a user can send. */
  MESSAGE_MAX_CHARS: 100_000,
  /** Files one message may carry (`chat/routes.rs::MAX_FILES_PER_UPLOAD`). */
  MAX_ATTACHMENTS: 10,
  ATTACHMENT_LIMITS: {
    image: 25 * 1024 * 1024,
    pdf: 25 * 1024 * 1024,
    text: 1024 * 1024,
    other: 10 * 1024 * 1024,
  },
  /** Every attachment on one message, together (`a2a_dispatch.rs::MAX_ATTACHED_BYTES`). */
  ATTACHMENTS_MAX_TOTAL_BYTES: 30 * 1024 * 1024,
  /**
   * Dictation stops by itself after this long. At DICTATION_BITS_PER_SECOND that is about 1.2 MB, under
   * `/api/transcribe`'s 2 MiB body limit (axum's default; over it the route answers 400 "failed to read file").
   */
  DICTATION_MAX_MS: 5 * 60_000,
  /** The recorder's target bitrate: plenty for speech, and what keeps DICTATION_MAX_MS under the body limit. */
  DICTATION_BITS_PER_SECOND: 32_000,
  /** Live turns per tab before a new routed send is refused (HTTP/1.1: 6 connections per origin, G-10). */
  MAX_LIVE_TURNS: 3,
  /** Characters of an agent's excerpt in expanded Activity (NC-4). */
  ACTIVITY_EXCERPT_CHARS: 280,
  /** See serverContract.ts; here so /qa can shorten it. */
  DRAIN_CEILING_MS,
  /** After a routed turn ends, history re-checks for its saved reply: this many, backing off from ROUTED_RECHECK_MS. */
  ROUTED_RECHECKS: 3,
  ROUTED_RECHECK_MS: 1_500,
  /**
   * After a coding turn ends, history re-checks for the reply the server saves as the turn winds down (just after its
   * last frame): this many, backing off from CODING_RECHECK_MS.
   */
  CODING_RECHECKS: 3,
  CODING_RECHECK_MS: 500,
  /** A routed resume whose chat lock is held (release in flight, or another tab) retries this often, this many times. */
  RESUME_LOCK_RETRIES: 60,
  RESUME_LOCK_RETRY_MS: 500,
  /** A routed reconnect with no frame by then is an expired buffer (the server keeps it open, silent, for ~1 h). */
  RESUME_FIRST_FRAME_MS: 90_000,
  /** Steps kept per turn; a stream with more is flooding (tool-call pairing is per step). */
  MAX_STEPS: 500,
  /** A harness session's tool calls tracked per turn (their approval cards read them), and plan entries shown. */
  MAX_CODING_TOOLS: 200,
  MAX_PLAN_ENTRIES: 100,
  /** A harness session's turn warnings kept (the server sends one or two). */
  MAX_CODING_WARNINGS: 20,
  /**
   * Stop on a coding turn waits this long for `tasks/cancel` before it stops reading anyway. The server answers once
   * the turn winds down, within about 12 s (sessions/tasks.rs).
   */
  CANCEL_TASK_TIMEOUT_MS: 15_000,
  /**
   * A coding turn's stop that hasn't landed by then offers Force stop (stop reading here). Under CANCEL_TASK_TIMEOUT_MS:
   * a turn that hadn't named its task can take that wait twice over before its stream closes.
   */
  FORCE_STOP_AFTER_MS: 10_000,
  /** A second Stop (click or Esc) this soon after the first is the same press. */
  STOP_DEBOUNCE_MS: 500,
  /**
   * Picking up a coding turn already running (`tasks/resubscribe`): the server answers "not streamable yet; retry" while
   * the turn is still being set up on its replica, so ask again this many times, this far apart.
   */
  REATTACH_RETRIES: 3,
  REATTACH_RETRY_MS: 1_000,
  /**
   * An open of a coding session that got no clear answer is looked for in the chat list: a coding session of that
   * harness the list didn't hold before the click, created no earlier than this before it (the server's clock, not
   * this one, stamps `created_at`).
   */
  OPEN_SESSION_CLOCK_SLACK_MS: 10 * 60_000,
  /** Changed files (the server sends up to 200 per event), mode notices and characters of thoughts kept per turn. */
  MAX_CHANGED_FILES: 200,
  MAX_CODING_NOTICES: 50,
  MAX_THOUGHT_CHARS: 8_000,
  /**
   * Things a turn's log keeps in order (its calls, the pieces of its reply and thinking between them, its notices):
   * enough for every call it tracks with text and a thought around each, and a flood of pieces stops here.
   */
  MAX_CODING_LOG: 1_000,
  /**
   * A coding turn's subagents tracked (the server reports 50 and still streams the activity of those past it), and the
   * characters kept of a delegating call's output, its card's report (the server cuts a subagent's task and report at
   * 8 KB).
   */
  MAX_SUBAGENTS: 100,
  /** A coding session's background commands tracked per turn (`task` events, a saved reply's `tasks`). */
  MAX_CODING_TASKS: 100,
  MAX_SUBAGENT_TEXT_CHARS: 8_000,
  /** A subagent's task longer than this (characters, or lines) shows folded, with Show all. */
  SUBAGENT_PROMPT_FOLD_CHARS: 280,
  SUBAGENT_PROMPT_FOLD_LINES: 4,
  /** Turns whose tool calls, plan and changed files stay shown after the turn ends (in memory, never stored). */
  CODING_MEMORY_MAX: 50,
  // A coding turn's view (components/TurnView.tsx, LiveActivity.tsx; codingLog.ts).
  /** The running turn's activity row shows the end of the agent's thinking above it: this many lines, these characters. */
  THOUGHT_TAIL_LINES: 4,
  THOUGHT_TAIL_CHARS: 400,
  /** How often a coding turn's timer row and activity row re-read the clock. */
  TURN_CLOCK_MS: 1_000,
  /** Turn ends kept per registry (NE-4); oldest first out. */
  TURN_ENDS_MAX: 200,
  /** Request ids the Waiting index keeps (v1c EN10); oldest first out. */
  HITL_INDEX_MAX: 2_000,
  /** Activity lines kept per turn (sub-agent text is chunked). */
  MAX_ACTIVITY: 200,
  /** Characters of an agent's streamed sub_content kept per turn, and of its one-line sub_status. */
  AGENT_NOTE_MAX_CHARS: 4_000,
  ACTIVITY_NOTE_CHARS: 200,
  /** Flows requests in flight, and flows kept in the cache (routed attribution, E-A6, NE-14). */
  FLOWS_IN_FLIGHT: 4,
  FLOWS_CACHE_MAX: 500,
  /** Chat lookup past the rail (EN-6): pages and page size. */
  LOOKUP_PAGES: 20,
  LOOKUP_PAGE_SIZE: 100,
}

export type ChatTuning = typeof DEFAULTS

const valid = (k: string, v: unknown): v is number =>
  k in DEFAULTS && typeof v === 'number' && Number.isFinite(v) && v >= 0

/** `?tune=<key>:<ms>` (repeatable), e.g. `?tune=LOST_REPLY_AFTER_MS:5000` (v1b NX-8). */
export function tuneParams(search: string): Partial<ChatTuning> {
  const out: Partial<ChatTuning> = {}
  for (const pair of new URLSearchParams(search).getAll('tune')) {
    const [k = '', v = ''] = pair.split(':')
    const n = Number(v)
    if (v.trim() && valid(k, n)) (out as Record<string, number>)[k] = n
  }
  return out
}

/** Dev and mock builds only: `import.meta.env.DEV` is false in production, so the build drops this. */
function overrides(): Partial<ChatTuning> {
  if (!import.meta.env.DEV) return {}
  const out: Partial<ChatTuning> = {}
  try {
    const raw = globalThis.localStorage?.getItem('ui-lab:chat-tuning')
    const parsed: unknown = raw ? JSON.parse(raw) : null
    if (parsed && typeof parsed === 'object')
      for (const [k, v] of Object.entries(parsed))
        if (valid(k, v)) (out as Record<string, number>)[k] = v
  } catch {
    // Blocked storage or bad JSON: no stored overrides.
  }
  return { ...out, ...tuneParams(globalThis.location?.search ?? '') }
}

export const tuning: ChatTuning = { ...DEFAULTS, ...overrides() }
