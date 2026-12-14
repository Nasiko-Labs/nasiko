/**
 * A coding session's background phases and agent map, in words: the map (`components/AgentMap.tsx`,
 * `AgentMapPanel.tsx`, `SubagentTranscript.tsx`), the agent's own messages (`components/CycleMessage.tsx`), the
 * header's "Agents working", and the refusals of the map's own calls. Apart from Chat's `copy.ts` and `errors.ts`, which
 * the app's shell loads: nothing here is needed before a coding session's page opens.
 */
import { ApiError } from '@nasiko/data-access/client'

export const agentCopy = {
  /**
   * A coding session's agent map (`components/AgentMap.tsx`, `AgentMapPanel.tsx`): every subagent its turns launched,
   * from a chip beside the composer; each one's task, calls and report, Stop while it works, and its transcript.
   */
  agentMap: {
    agents: (n: number) => `${n} ${n === 1 ? 'agent' : 'agents'}`,
    /** Commands an agent left running in the background (Claude Code's background shells, Codex's terminals). */
    commands: (n: number) => `${n} ${n === 1 ? 'command' : 'commands'}`,
    commandsTitle: 'Background commands',
    /** A background command's name when it has neither name nor description. */
    command: 'Background command',
    /** A background command the agent paused: neither running nor ended. */
    paused: 'Paused',
    /** A port listening in an OpenCode session's sandbox, shown as a background command. */
    listeningOn: (port: number) => `Listening on :${port}`,
    running: (n: number) => `${n} running`,
    asking: (n: number) => `${n} ${n === 1 ? 'needs' : 'need'} approval`,
    /** The chip's name: what it says, and what it opens. */
    chipLabel: (said: string) => `${said}. Show the agents`,
    title: 'Agents',
    /** The anchored map's own close button (the phone sheet has its own). */
    close: 'Close the agent map',
    /** The overlay an agent opens in, to and from the whole window. */
    fullScreen: 'Full screen',
    exitFullScreen: 'Exit full screen',
    description: 'The subagents this session started, and what each did.',
    /** An entry's turn, when several turns started agents. */
    fromTurn: (label: string) => `From “${label}”`,
    startedBy: (title: string) => `Started by ${title}`,
    back: 'All agents',
    backTo: (title: string) => `Back to ${title}`,
    calls: 'Tool calls',
    noCalls: 'No tool calls yet.',
    /** A saved subagent keeps its first calls only. */
    someCalls: (shown: number, total: number) => `The first ${shown} of ${total} tool calls.`,
    report: 'Report',
    stop: 'Stop',
    stopping: 'Stopping…',
    stopAsked: (title: string) => `Asked ${title} to stop.`,
    /** 404 `subagent_not_found`: the session never knew an agent by that id. */
    stopGone: "This session doesn't know this agent.",
    /** 409 `subagent_not_running`: it had ended. */
    stopNotRunning: 'It had already stopped.',
    /** 409 `subagent_unreachable`: recorded at work, but nothing follows it now. */
    stopUnreachable: "It can't be reached until the session's next turn.",
    stopFailed: "Couldn't stop it. Try again.",
    stopAll: 'Stop all',
    stopAllAsked: 'Asked every agent still working to stop.',
    stopAllOver: 'Nothing was left to stop.',
    stopAllFailed: "Couldn't stop the agents. Try again.",
    openTranscript: 'Open transcript',
    transcriptOf: (title: string) => `${title}: transcript`,
    transcriptLoading: 'Reading the transcript…',
    transcriptEmpty: 'Nothing in its transcript yet.',
    /** 409 `sandbox_not_running`. */
    transcriptAsleep:
      "The session is asleep, so its transcript can't be read. Wake it; its files are kept.",
    transcriptWaking: 'Waking the session…',
    /** The same 409 while the sandbox is starting: it is waited for, with nothing to press. */
    transcriptStarting: 'The session is starting. Its transcript shows once it runs.',
    /** Woken, or found starting, and still not running after `TRANSCRIPT_WAIT_MAX_MS`. */
    transcriptNotYet: "The session still isn't running. Try again in a moment.",
    wake: 'Wake session',
    wakeFailed: "Couldn't wake the session. Try again.",
    /** 404 `transcript_not_found`. */
    transcriptMissing: "Its transcript isn't in the session's sandbox.",
    /** 404 `transcript_unavailable`: the harness keeps none that can be read (the action is hidden for OpenCode). */
    transcriptUnavailable: 'This coding agent keeps no transcript Open Runtime can read.',
    /** 413 `transcript_too_large`. */
    transcriptTooLarge: 'Its transcript is too large to show here.',
    transcriptFailed: "Couldn't read the transcript.",
    transcriptTruncated: 'The transcript goes on past this; the rest was cut.',
    retry: 'Try again',
    /** A transcript entry the subagent was sent (its task, a later message). */
    sentToIt: 'Sent to it',
    callStatus: {
      completed: 'Done',
      failed: 'Failed',
      pending: 'Not answered',
    } as Record<string, string>,
    callInput: 'Input',
    callOutput: 'Output',
    /** Why the session's background phase ended (`background_ended.reason`), said once and kept in the map. */
    ended: {
      done: 'Every agent finished.',
      handed_over: 'Your new message took over; its turn carries the agents still working.',
      timed_out: 'Stopped following the agents after the time limit. They may still be working.',
      idle: 'Stopped following the agents after a long quiet. They may still be working.',
      stopped: 'The agents were stopped.',
      ended: 'The agents stopped reporting.',
    },
    /** The workspace header's chip while a background phase runs. */
    working: 'Agents working',
  },
  /** A message the agent wrote on its own while its subagents worked (`components/CycleMessage.tsx`). */
  cycle: {
    byItself: (harness: string) => `${harness}, on its own`,
    /** What started it (`metadata.coding_agent.background.origin`); another origin says nothing more. */
    origin: {
      'task-notification': 'after a subagent finished',
      backlog: 'while the session was closed',
    } as Record<string, string>,
  },
  /** A message sent while a turn worked (`POST …/steer`), shown in that turn (`components/TurnView.tsx`). */
  sentWhileWorking: 'Sent while working',
  /** One the turn didn't take as it ended (409 `turn_not_running`): a new message once it has ended. */
  sendsAfterTurn: 'Sends when this turn ends',
} as const

/**
 * `POST /api/sessions/{id}/subagents/{subagent_id}/stop` refused, in words: `404 subagent_not_found` (the session never
 * knew that id), `409 subagent_not_running` (it had ended), `409 subagent_unreachable` (recorded at work, but no phase or
 * turn follows it until the session's next turn); anything else may pass on a later try.
 */
export function stopSubagentFailure(err: unknown): string {
  const t = agentCopy.agentMap
  if (err instanceof ApiError && err.code === 'subagent_not_running') return t.stopNotRunning
  if (err instanceof ApiError && err.code === 'subagent_unreachable') return t.stopUnreachable
  if (err instanceof ApiError && (err.code === 'subagent_not_found' || err.status === 404))
    return t.stopGone
  return t.stopFailed
}

/** Why a subagent's transcript isn't shown (sessions/routes/transcript.rs). */
export type TranscriptIssue =
  /** `409 sandbox_not_running`: the session's sandbox is asleep (or going to sleep): Wake it. */
  | 'asleep'
  /** The same 409 while the sandbox is starting: wait for it. */
  | 'starting'
  /** `404 transcript_unavailable`: this harness keeps none that can be read (OpenCode). */
  | 'unavailable'
  /** `404 transcript_not_found`: the sandbox holds none under that id. */
  | 'missing'
  /** `413 transcript_too_large`. */
  | 'tooLarge'
  /** Anything else: a 5xx, `400 bad_subagent_id`, no answer. */
  | 'failed'

export function transcriptIssue(err: unknown): TranscriptIssue {
  if (!(err instanceof ApiError)) return 'failed'
  if (err.code === 'sandbox_not_running') {
    const state =
      err.body && typeof err.body === 'object'
        ? (err.body as { runtime_state?: unknown }).runtime_state
        : undefined
    return state === 'starting' ? 'starting' : 'asleep'
  }
  if (err.code === 'transcript_unavailable') return 'unavailable'
  if (err.code === 'transcript_not_found') return 'missing'
  if (err.code === 'transcript_too_large' || err.status === 413) return 'tooLarge'
  return 'failed'
}
