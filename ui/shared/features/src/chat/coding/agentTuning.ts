/**
 * A coding session's background phases and agent map, in numbers: following a phase (`follow.ts`, `background.ts`), the
 * map (`agentMap.ts`) and a subagent's transcript (`components/SubagentTranscript.tsx`). Apart from Chat's `tuning.ts`,
 * which the app's shell loads: nothing here is needed before a coding session's page opens.
 */
export const agentTuning = {
  /**
   * A background phase whose read was lost (cut, refused) is read again while a turn or the session names it: after
   * this long, doubling with each failure in a row, up to the cap. A read open this long is no flap.
   */
  BACKGROUND_RETRY_MS: 2_000,
  BACKGROUND_RETRY_MAX_MS: 30_000,
  /**
   * Reads of a phase the server answers with no such task (`-32001`) while the session or a turn still names it, at
   * most: then it is left ended.
   */
  BACKGROUND_GONE_READS: 3,
  /** A background phase's cycles of the agent's own kept while it is followed (each is saved as a message anyway). */
  MAX_BACKGROUND_CYCLES: 50,
  /** An agent map entry's turn is named by the start of its message, cut at this many characters. */
  AGENT_TURN_LABEL_CHARS: 48,
  /** A subagent's transcript, after Wake (or found starting): read again this often until the session's sandbox runs, */
  TRANSCRIPT_WAKE_POLL_MS: 1_500,
  /** for this long at most (the server's own startup budget, `AGENT_STARTUP_BUDGET_SECS`); then Try again. */
  TRANSCRIPT_WAIT_MAX_MS: 120_000,
  /** A message queued behind a turn, refused as busy (the server lets go of the session just after): sent once more. */
  STEER_BUSY_RETRY_MS: 1_000,
} as const
