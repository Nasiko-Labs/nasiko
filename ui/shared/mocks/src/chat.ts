/**
 * Chat mock building blocks (plan §11, DX-M3). The streams mirror what nasiko-server sends at
 * cb3aaf0c, frame for frame; they never model proposed contracts.
 * - `mockStream(frames, opts)`: an SSE body with per-frame delays, arbitrary byte splits
 *   (inside a UTF-8 code point or between CR and LF) and an optional abrupt error.
 * - `CHAT_SCENARIOS`: named frame scripts, reused by the MSW handlers and the tests.
 */

export interface MockFrame {
  /** JSON payload for a `data:` line. */
  data?: unknown
  /** Raw `data:` text instead of JSON (for garbage frames). */
  raw?: string
  /** SSE event name (`error` for the HITL persist-failure frame). */
  event?: string
  /** Delay before this frame, in ms (fake-timer friendly). */
  delayMs?: number
}

export interface MockStreamOptions {
  /** Enqueue the byte stream in chunks of this size (1 splits everything, code points included). */
  chunkBytes?: number
  /** Line ending between fields: CRLF exercises the split-CR path. */
  lineEnding?: '\n' | '\r\n'
  /** Error the stream instead of closing it after the last frame (a dropped connection). */
  failAtEnd?: boolean
  /** Called when the stream finished normally, so a mock server can persist at "Done". */
  onDone?(): void
}

const enc = new TextEncoder()

export function encodeFrame(f: MockFrame, eol: '\n' | '\r\n' = '\n'): string {
  const lines: string[] = []
  if (f.event) lines.push(`event: ${f.event}`)
  lines.push(`data: ${f.raw ?? JSON.stringify(f.data)}`)
  return lines.join(eol) + eol + eol
}

export function mockStream(
  frames: readonly MockFrame[],
  opts: MockStreamOptions = {},
): ReadableStream<Uint8Array> {
  const eol = opts.lineEnding ?? '\n'
  let i = 0
  let cancelled = false
  return new ReadableStream<Uint8Array>({
    async pull(controller) {
      if (cancelled) return
      if (i >= frames.length) {
        if (opts.failAtEnd) controller.error(new TypeError('network error'))
        else {
          opts.onDone?.()
          controller.close()
        }
        return
      }
      const f = frames[i++]
      if (f.delayMs) await new Promise((r) => setTimeout(r, f.delayMs))
      if (cancelled) return
      const bytes = enc.encode(encodeFrame(f, eol))
      const size = opts.chunkBytes ?? bytes.length
      for (let at = 0; at < bytes.length; at += size) controller.enqueue(bytes.slice(at, at + size))
    },
    cancel() {
      cancelled = true
    },
  })
}

export const sseResponse = (frames: readonly MockFrame[], opts?: MockStreamOptions) =>
  new Response(mockStream(frames, opts), {
    status: 200,
    headers: { 'Content-Type': 'text/event-stream' },
  })

/**
 * A turn that runs on the server whoever reads it (a coding session's, sessions/turn.rs): the script plays on its own
 * clock, each frame going to `onFrame` and, while the response is still read, to the response; then `onDone`. Its
 * reader leaving changes nothing; only `interrupt` cuts it short, at once, with `ending` in place of what is left.
 */
export function serverTurnResponse(
  frames: readonly MockFrame[],
  opts: {
    /** Each frame as the turn reaches it, read or not (a coding turn's mock follows its own progress). */
    onFrame?(frame: MockFrame): void
    /** The turn ended: what it said can be saved. */
    onDone?(): void
    /** Once `signal` aborts, the frames left are dropped and `ending` is sent instead (a cancelled task's terminal). */
    interrupt?: { signal: AbortSignal; ending: readonly MockFrame[] }
    /**
     * A frame the turn waits on (a coding approval's `hitl`): the promise settles when it may go on, with the frames
     * to send next (what the answer led to). The interrupt cuts the wait short.
     */
    holdAfter?(frame: MockFrame): Promise<readonly MockFrame[]> | undefined
    /** Hands over a way to send a frame now, between the script's own (a message steered into the turn). */
    inject?(push: (frame: MockFrame) => void): void
  },
): Response {
  let script = frames
  let interrupted = false
  const signal = opts.interrupt?.signal
  /** A frame's delay, cut short by the interrupt. */
  const wait = (ms: number) =>
    new Promise<void>((resolve) => {
      const t = setTimeout(done, ms)
      function done() {
        clearTimeout(t)
        signal?.removeEventListener('abort', done)
        resolve()
      }
      signal?.addEventListener('abort', done, { once: true })
    })
  let reading = true
  const body = new ReadableStream<Uint8Array>({
    start(controller) {
      const send = (f: MockFrame) => {
        if (!reading) return
        try {
          controller.enqueue(enc.encode(encodeFrame(f)))
        } catch {
          reading = false
        }
      }
      opts.inject?.((f) => {
        send(f)
        opts.onFrame?.(f)
      })
      void (async () => {
        for (let i = 0; i < script.length; i++) {
          const f = script[i]
          if (f.delayMs && !interrupted) await wait(f.delayMs)
          if (!interrupted && opts.interrupt && signal?.aborted) {
            interrupted = true
            script = opts.interrupt.ending
            i = -1
            continue
          }
          send(f)
          opts.onFrame?.(f)
          const hold = interrupted ? undefined : opts.holdAfter?.(f)
          if (hold) {
            const aborted = new Promise<readonly MockFrame[]>((resolve) => {
              if (signal?.aborted) resolve([])
              signal?.addEventListener('abort', () => resolve([]), { once: true })
            })
            const next = await Promise.race([hold, aborted])
            if (next.length && !signal?.aborted)
              script = [...script.slice(0, i + 1), ...next, ...script.slice(i + 1)]
          }
        }
        opts.onDone?.()
        if (reading) controller.close()
      })()
    },
    cancel() {
      reading = false
    },
  })
  return new Response(body, { status: 200, headers: { 'Content-Type': 'text/event-stream' } })
}

/**
 * A server turn's later readers (`tasks/resubscribe`, sessions/live.rs `sse`): each gets the frames the turn sends
 * after it subscribed, none from before, and its stream ends with the turn's.
 */
export function turnSubscribers(
  /** Frames a new reader is sent first, the latest (a background phase's replay, sessions/background/live.rs). */
  replay = 0,
) {
  const readers = new Set<ReadableStreamDefaultController<Uint8Array>>()
  const recent: MockFrame[] = []
  let ended = false
  return {
    push(f: MockFrame) {
      if (replay) {
        recent.push(f)
        if (recent.length > replay) recent.shift()
      }
      for (const reader of readers) {
        try {
          reader.enqueue(enc.encode(encodeFrame(f)))
        } catch {
          readers.delete(reader)
        }
      }
    },
    end() {
      ended = true
      for (const reader of readers) {
        try {
          reader.close()
        } catch {
          /* the reader left */
        }
      }
      readers.clear()
    },
    subscribe(): Response {
      let own: ReadableStreamDefaultController<Uint8Array> | null = null
      const body = new ReadableStream<Uint8Array>({
        start(controller) {
          if (ended) controller.close()
          else {
            for (const f of recent) controller.enqueue(enc.encode(encodeFrame(f)))
            own = controller
            readers.add(controller)
          }
        },
        cancel() {
          if (own) readers.delete(own)
        },
      })
      return new Response(body, { status: 200, headers: { 'Content-Type': 'text/event-stream' } })
    },
  }
}

// ── Frame builders (shapes from oss/types/src/a2a.rs and a2a_dispatch.rs) ─────────────────

const TASK = 'task-5eed'
export const status = (state: string, parts: unknown[] = [], ctx = 'ctx') => ({
  statusUpdate: {
    taskId: TASK,
    contextId: ctx,
    status: { state, message: parts.length ? { role: 'ROLE_AGENT', parts } : undefined },
  },
})
export const dataPart = (data: Record<string, unknown>) => ({ data })
export const artifact = (
  text: string,
  opts: { append?: boolean; lastChunk?: boolean; id?: string } = {},
) => ({
  artifactUpdate: {
    taskId: TASK,
    contextId: 'ctx',
    artifact: { artifactId: opts.id ?? 'a1', parts: [{ text }] },
    append: opts.append ?? false,
    lastChunk: opts.lastChunk ?? false,
  },
})
export const traceMeta = (traceId: string) =>
  status('TASK_STATE_WORKING', [dataPart({ type: 'trace_meta', trace_id: traceId })])
export const usageMeta = (usage: Record<string, unknown>) =>
  status('TASK_STATE_WORKING', [dataPart({ type: 'usage_meta', ...usage })])

export type ChatScenario =
  | 'direct-plain'
  | 'direct-steps'
  | 'terminal-usage-terminal'
  | 'a2a03-message'
  | 'a2a03-task'
  | 'a2a10-task'
  | 'lowercase-states'
  | 'append-reset'
  | 'multi-artifact'
  | 'hitl-options'
  | 'stream-garbage'
  | 'failed'
  | 'empty-reply'
  | RoutedScenario
  | CodingScenario

/**
 * A coding session's turn (oss/docs/HARNESS_SESSIONS.md §3), sent to the user's own harness agent: the default
 * (`coding-plain`, which the chat store opens with a `sandbox` frame while the session's sandbox isn't running), one
 * whose agent hands work to a subagent that starts one of its own and asks for an approval (`coding-subagents`), one
 * whose two subagents work on after its answer, in a background phase of their own (`coding-background`; with
 * `coding-background-approval` one of them asks for an approval while the phase runs, with `coding-background-carried`
 * the turn asked it and answered with it still pending, with `coding-background-commands` its agent also leaves the build
 * running in the background), one whose turn carries on a subagent an earlier turn started
 * (`coding-carried`: sent while `coding-background`'s writer works), one
 * that says part of its reply and then fails (`coding-fails-midway`, opened the same way), a turn that never starts
 * (`coding-session-limit`, `coding-start-failed`), and three refusals before any frame (`coding-busy` HTTP 409
 * `-32608`, `coding-sessions-off` HTTP 403 `-32610`, `coding-limit-refused` HTTP 409 `-32611`: every session busy).
 */
export type CodingScenario =
  | 'coding-plain'
  | 'coding-subagents'
  | 'coding-background'
  | 'coding-background-long'
  | 'coding-background-approval'
  | 'coding-background-carried'
  | 'coding-background-commands'
  | 'coding-carried'
  | 'coding-fails-midway'
  | 'coding-session-limit'
  | 'coding-start-failed'
  | 'coding-busy'
  | 'coding-sessions-off'
  | 'coding-limit-refused'

/** Routed-chat scenarios (v1b §5.13): the orchestrator's stream, no `agent_id` on dispatch. */
type RoutedScenario =
  | 'routed-plain'
  | 'routed-multi-agent'
  | 'routed-no-tool'
  | 'routed-empty'
  | 'routed-sub-content-only'
  | 'routed-two-calls-one-turn'
  | 'routed-nested'
  | 'routed-hitl'
  | 'routed-hitl-truncated'
  | 'routed-hitl-no-reconnect'
  | 'routed-hitl-cancelled'
  | 'routed-hitl-expired'
  | 'routed-hitl-repeat'
  | 'routed-hitl-chained'
  | 'routed-agent-failed'
  | 'routed-policy-rejected'
  | 'routed-failed'
  | 'routed-oversized'
  | 'routed-malformed'
  | 'routed-cut'
  | 'routed-400'
  | 'routed-429'
  | 'routed-500'
  | 'routed-503'
  | 'routed-reconnect-400'
  | 'routed-reconnect-403'
  | 'create-slow'
  | 'direct-slow'

/**
 * Placeholders the chat store swaps for the first and second running seed agents' names, so
 * `tool_call.agent` names a real agent (the server sends the display form, react_loop.rs:817-820).
 */
export const AGENT_1 = '@agent-1@'
export const AGENT_2 = '@agent-2@'
/** Placeholder the chat store swaps for a fresh trace id per routed turn (settle is by trace, EN-2). */
export const ROUTED_TRACE = '@routed-trace@'

// Routed data parts (a2a_dispatch.rs:680-770): all ride in WORKING statuses.
const working = (data: Record<string, unknown>) => status('TASK_STATE_WORKING', [dataPart(data)])
export const toolCall = (
  agent: string,
  turn: number,
  message = 'Looking into it',
  extra: Record<string, unknown> = {},
) => working({ type: 'tool_call', agent, message, turn, ...extra })
export const toolResult = (
  agent: string,
  turn: number,
  success: boolean,
  result: string,
  durationMs = 800,
  extra: Record<string, unknown> = {},
) =>
  working({ type: 'tool_result', agent, result, success, turn, duration_ms: durationMs, ...extra })
export const subStatus = (agent: string, message: string) =>
  working({ type: 'sub_status', agent, message })
export const subContent = (agent: string, content: string) =>
  working({ type: 'sub_content', agent, content })
export const routedUsage = {
  duration_ms: 2400,
  trace_id: ROUTED_TRACE,
  input_tokens: 1450,
  output_tokens: 210,
  total_tokens: 1660,
  cost_usd: 0.0041,
  estimated: false,
  model: 'gpt-4o-mini',
}
const routedEnd: MockFrame[] = [
  { data: usageMeta(routedUsage) },
  { data: status('TASK_STATE_COMPLETED') },
]
const routedHitl: MockFrame[] = [
  { data: traceMeta(ROUTED_TRACE) },
  { data: toolCall(AGENT_1, 1, 'Checking the deploy window') },
  {
    data: status('TASK_STATE_INPUT_REQUIRED', [
      dataPart({
        type: 'awaiting_human',
        agent: AGENT_1,
        message: 'Which region should I deploy to?',
      }),
    ]),
  },
  {
    data: working({
      type: 'hitl',
      id: '5eedc000-0000-4000-8000-00000000b001',
      kind: 'input_required',
      task_id: 'sub-task',
      context_id: 'sub-ctx',
      agent: AGENT_1,
      question: {
        message: 'Which region should I deploy to?',
        options: [{ label: 'us-east-1' }, { label: 'eu-west-1' }],
      },
    }),
  },
]
/** Pre-stream failures carry no frames: the store answers them before the stream starts. */
const NO_FRAMES: MockFrame[] = []

/** The trace id baked into the scenarios (chatStore swaps it for a seeded trace). */
export const SCENARIO_TRACE = '5eedc0000000000000000000000000a1'
const usage = {
  duration_ms: 1240,
  trace_id: SCENARIO_TRACE,
  input_tokens: 812,
  output_tokens: 96,
  total_tokens: 908,
  cost_usd: 0.0021,
  estimated: false,
  model: 'gpt-4o-mini',
}

/** A direct turn as the server relays it: working, trace, chunks, agent terminal, usage, terminal. */
/** The `failed` script ending with the agent's own failure text (`configureChatMock({ failureText })`). */
export const failedWith = (text: string): MockFrame[] => [
  { data: status('TASK_STATE_WORKING') },
  { data: status('TASK_STATE_FAILED', [{ text }]) },
]

// ── Coding sessions (nasiko-cloud-rs eadcdae1c oss/server/src/coding/sse.rs `frames`, coding/events.rs `Event`) ────

/**
 * Placeholders the chat store swaps for a coding turn's task id, its session, the harness id, the time (and a time
 * `ms` after it, `codingTsAfter`) and the id of the approval a turn asks for.
 */
export const CODING_TASK = '@coding-task@'
export const CODING_SESSION = '@coding-session@'
export const CODING_HARNESS = '@coding-harness@'
export const CODING_TS = '@coding-ts@'
export const CODING_HITL = '@coding-hitl@'
export const codingTsAfter = (ms: number) => `@coding-ts+${ms}@`

/** `working_sse_tagged`: a WORKING status-update whose message carries `parts`, tagged `metadata.kind`. */
const codingWorking = (kind: string, parts: unknown[]) => ({
  statusUpdate: {
    taskId: CODING_TASK,
    contextId: CODING_SESSION,
    status: {
      state: 'TASK_STATE_WORKING',
      message: { contextId: CODING_SESSION, taskId: CODING_TASK, role: 'ROLE_AGENT', parts },
      timestamp: CODING_TS,
    },
    metadata: { kind },
  },
})

/** `event_sse`: one normalized event (its envelope, `event`, its body) as a data part, after its text part if any. */
const codingEvent = (
  seq: number,
  body: { event: string } & Record<string, unknown>,
  text?: string,
) =>
  codingWorking(body.event, [
    ...(text === undefined ? [] : [{ text }]),
    dataPart({
      schema_version: '1.0',
      seq,
      ts: CODING_TS,
      session_id: CODING_SESSION,
      turn_id: CODING_TASK,
      ...body,
    }),
  ])

/** The terminal frames (`completed_sse`, `failed_sse`, `canceled_sse`): no `metadata`. */
const codingTerminal = (state: string, text?: string) => ({
  statusUpdate: {
    taskId: CODING_TASK,
    contextId: CODING_SESSION,
    status: {
      state,
      ...(text
        ? {
            message: {
              contextId: CODING_SESSION,
              taskId: CODING_TASK,
              role: 'ROLE_AGENT',
              parts: [{ text }],
            },
          }
        : {}),
      timestamp: CODING_TS,
    },
  },
})

/** `sandbox_starting_sse`: the first frame of a turn whose session's sandbox is not running. */
export const codingSandboxFrame: MockFrame = {
  data: codingWorking('sandbox', [dataPart({ event: 'starting' })]),
}
/** `steered`: a message sent while the turn works, as the agent took it (`seq` 0: outside the script's numbering). */
export const codingSteeredFrame = (messageId: string, text: string): MockFrame => ({
  data: codingEvent(0, { event: 'steered', message_id: messageId, text }),
})
/** A cancelled turn's last frame (`tasks/cancel`). */
export const codingCanceledFrame: MockFrame = { data: codingTerminal('TASK_STATE_CANCELED') }
/** How long the mock's sandbox takes to start, so "Starting Codex…" shows. */
export const CODING_SANDBOX_START_MS = 600

/** `legacy_tool_call_sse`: the `tool_call` frame earlier clients read, sent before each `tool` event for one more release. */
const legacyToolCall = (id: string, title: string | null, kind: string | null, status: string) =>
  codingWorking('tool_call', [dataPart({ id, title, tool_kind: kind, status })])

/** `not_started_sse`: the `error` event (the only event of its turn, `seq` 1), then `failed` with the same text. */
const notStarted = (code: string, message: string, retryable: boolean): MockFrame[] => [
  {
    data: codingEvent(1, { event: 'error', code, message, retryable }),
    delayMs: CODING_SANDBOX_START_MS,
  },
  { data: codingTerminal('TASK_STATE_FAILED', message), delayMs: 15 },
]

const CODING_FILE = '/workspace/src/date.ts'
const codingThought =
  'The question is whether the date helper handles time zones. I should read it before answering.'
const codingChunks = [
  'I read `src/date.ts`. ',
  'It converts every date to UTC before formatting, so time zones are already handled and nothing needs to change.',
]
/** The reply the turn's `completed` carries and the server saves: every message chunk, in order. */
export const CODING_REPLY = codingChunks.join('')
const planEntries = (done: number) =>
  ['Read the date helper', 'Check how it formats dates', 'Answer'].map((content, i) => ({
    content,
    priority: i === 2 ? 'low' : 'medium',
    status: i < done ? 'completed' : i === done ? 'in_progress' : 'pending',
  }))

/**
 * A turn on a running sandbox, frame for frame: the mode it runs in, a thought, the plan, a read and its completion,
 * the plan again, the reply in chunks, the closing `final` message (the text after the last tool call, again) and the
 * terminal `completed` with the whole reply.
 */
const codingPlain: MockFrame[] = [
  { data: codingWorking('mode', [dataPart({ event: 'applied', canonical: 'ask', by: 'nasiko' })]) },
  { data: codingEvent(1, { event: 'thought', text: codingThought }, codingThought), delayMs: 60 },
  { data: codingEvent(2, { event: 'plan', entries: planEntries(0) }), delayMs: 40 },
  { data: legacyToolCall('call-1', 'Read src/date.ts', 'read', 'in_progress'), delayMs: 40 },
  {
    data: codingEvent(3, {
      event: 'tool',
      tool_id: 'call-1',
      tool_kind: 'read',
      title: 'Read src/date.ts',
      locations: [{ path: CODING_FILE }],
      source: { agent: CODING_HARNESS },
      status: 'in_progress',
      args: { view: 'paths', op: 'read', paths: [{ path: CODING_FILE }], count: 1 },
      risk: { severity: 'none', reasons: [] },
      started_at: CODING_TS,
    }),
  },
  { data: legacyToolCall('call-1', null, null, 'completed'), delayMs: 150 },
  {
    data: codingEvent(4, {
      event: 'tool',
      tool_id: 'call-1',
      status: 'completed',
      ended_at: CODING_TS,
    }),
  },
  { data: codingEvent(5, { event: 'plan', entries: planEntries(2) }), delayMs: 40 },
  ...codingChunks.map((text, i) => ({
    data: codingEvent(6 + i, { event: 'message', text }, text),
    delayMs: 80,
  })),
  {
    data: codingEvent(6 + codingChunks.length, {
      event: 'message',
      text: CODING_REPLY,
      final: true,
    }),
  },
  { data: codingTerminal('TASK_STATE_COMPLETED', CODING_REPLY), delayMs: 15 },
]

// ── A turn with subagents (coding/events.rs, coding/subagents.rs `SubagentEvent`, subagent_stream_tests.rs) ─────────

/** The subagent the turn's agent starts, and the one that subagent starts in turn: ACP session ids. */
export const CODING_SCOUT = 'a0e85200ce4e5f5a3'
export const CODING_DEPS = 'b7d1c96e04f2a8e10'
export const CODING_SCOUT_TITLE = 'Scout the host'
const subagentModel = { id: 'claude-haiku-4-5', name: 'Haiku 4.5' }
const scoutPrompt =
  'Find out which operating system and Node version the host runs, and whether the dependencies install cleanly. ' +
  'Read package.json first. Do not change any file.\n\nReport the versions you find and anything that looks wrong.'
const scoutReport = 'The host runs Linux x86_64 with Node 22.11. Every dependency resolves.'

/** A `subagent` event: everything known of it each time, its task and report only when they change. */
const subagentEvent = (seq: number, body: Record<string, unknown>) =>
  codingEvent(seq, { event: 'subagent', started_at: CODING_TS, ...body })

/** One of a subagent's own events: the envelope's `subagent` names it, and its calls' ids are `<subagent>:<id>`. */
const childEvent = (
  seq: number,
  subagent: string,
  body: { event: string } & Record<string, unknown>,
  text?: string,
) => codingEvent(seq, { subagent, ...body }, text)

const scoutFacts = {
  id: CODING_SCOUT,
  parent_id: null,
  parent_tool_id: 'toolu_launch',
  title: CODING_SCOUT_TITLE,
  role: 'general-purpose',
  model: subagentModel,
}
const depsFacts = {
  id: CODING_DEPS,
  parent_id: CODING_SCOUT,
  parent_tool_id: `${CODING_SCOUT}:toolu_deps`,
  title: 'Check the dependencies',
  role: 'Explore',
  model: subagentModel,
  started_at: codingTsAfter(2_000),
}
const unameCall = `${CODING_SCOUT}:call-2`
const unameArgs = { view: 'command', cmd: 'uname -a', cwd: '/workspace' }
const subagentAnswer = [
  "I'll send a scout to look at the host before changing anything.",
  'The scout found Linux with Node 22.11 and every dependency resolves, so nothing needs installing.',
]
/** The reply a `coding-subagents` turn saves: the agent's own text only (its subagents' is theirs), paragraphs apart. */
export const CODING_SUBAGENTS_REPLY = subagentAnswer.join('\n\n')

/**
 * A turn whose agent hands the work to a subagent ("Scout the host"), which reads a file, starts a subagent of its own
 * ("Check the dependencies", which runs a command and reports), then asks to run `uname -a`: the stream waits on the
 * `hitl` frame until the request is answered (`codingSubagentApprovalSettled` goes on from there), then the scout
 * reports and the agent answers. Each subagent's own events carry `subagent`; the frames from 15 to 18 are the answer's.
 */
const codingSubagents: MockFrame[] = [
  {
    data: codingWorking('mode', [
      dataPart({
        event: 'applied',
        canonical: 'ask',
        mode_id: 'default',
        mode_name: 'Manual',
        agent_mode_id: 'default',
        by: 'nasiko',
      }),
    ]),
  },
  {
    data: codingEvent(1, { event: 'message', text: subagentAnswer[0] }, subagentAnswer[0]),
    delayMs: 60,
  },
  {
    data: subagentEvent(2, { ...scoutFacts, state: 'running', tool_calls: 0, prompt: scoutPrompt }),
    delayMs: 80,
  },
  {
    data: childEvent(
      3,
      CODING_SCOUT,
      { event: 'thought', text: 'package.json first, then the dependencies.' },
      'package.json first, then the dependencies.',
    ),
    delayMs: 60,
  },
  {
    data: childEvent(4, CODING_SCOUT, {
      event: 'tool',
      tool_id: `${CODING_SCOUT}:call-1`,
      tool_kind: 'read',
      title: 'Read package.json',
      status: 'in_progress',
      locations: [{ path: '/workspace/package.json' }],
      args: { view: 'paths', op: 'read', paths: [{ path: '/workspace/package.json' }], count: 1 },
    }),
    delayMs: 60,
  },
  {
    data: childEvent(5, CODING_SCOUT, {
      event: 'tool',
      tool_id: `${CODING_SCOUT}:call-1`,
      status: 'completed',
    }),
    delayMs: 120,
  },
  { data: subagentEvent(6, { ...scoutFacts, state: 'running', tool_calls: 1 }) },
  {
    data: subagentEvent(7, {
      ...depsFacts,
      state: 'running',
      tool_calls: 0,
      prompt: 'Run npm ls and say whether every dependency resolves.',
    }),
    delayMs: 80,
  },
  {
    data: childEvent(8, CODING_DEPS, {
      event: 'tool',
      tool_id: `${CODING_DEPS}:call-1`,
      tool_kind: 'execute',
      title: 'npm ls --depth=0',
      status: 'in_progress',
      args: { view: 'command', cmd: 'npm ls --depth=0', cwd: '/workspace' },
    }),
    delayMs: 60,
  },
  {
    data: childEvent(9, CODING_DEPS, {
      event: 'tool',
      tool_id: `${CODING_DEPS}:call-1`,
      status: 'completed',
    }),
    delayMs: 200,
  },
  {
    data: childEvent(
      10,
      CODING_DEPS,
      { event: 'message', text: 'Every dependency resolves.' },
      'Every dependency resolves.',
    ),
    delayMs: 60,
  },
  {
    data: subagentEvent(11, {
      ...depsFacts,
      state: 'idle',
      stop_reason: 'end_turn',
      ended_at: codingTsAfter(9_000),
      tool_calls: 1,
      report: 'Every dependency resolves.',
    }),
  },
  {
    data: childEvent(12, CODING_SCOUT, {
      event: 'tool',
      tool_id: unameCall,
      tool_kind: 'execute',
      title: 'uname -a',
      status: 'awaiting_approval',
      args: unameArgs,
      risk: { severity: 'low', reasons: [] },
    }),
    delayMs: 80,
  },
  {
    data: childEvent(13, CODING_SCOUT, {
      event: 'approval',
      hitl_id: CODING_HITL,
      tool_id: unameCall,
      status: 'pending',
      options: [
        { id: 'allow', name: 'Allow', kind: 'allow_once' },
        { id: 'reject', name: 'Reject', kind: 'reject_once' },
      ],
      scopes: ['once'],
      asked_by: { id: CODING_SCOUT, title: CODING_SCOUT_TITLE },
    }),
  },
  { data: subagentEvent(14, { ...scoutFacts, state: 'requires_action', tool_calls: 2 }) },
  // coding/sse.rs `hitl_frame_sse`: an input-required status carrying the request; the stream waits here.
  {
    data: {
      statusUpdate: {
        taskId: CODING_TASK,
        contextId: CODING_SESSION,
        status: {
          state: 'TASK_STATE_INPUT_REQUIRED',
          message: {
            contextId: CODING_SESSION,
            taskId: CODING_TASK,
            role: 'ROLE_AGENT',
            parts: [
              dataPart({
                type: 'hitl',
                id: CODING_HITL,
                kind: 'tool_approval',
                task_id: CODING_TASK,
                context_id: CODING_SESSION,
                question: {
                  kind: 'acp_tool_permission',
                  tool_name: 'uname -a',
                  action: { type: 'command', command: 'uname -a' },
                  subagent: { id: CODING_SCOUT, title: CODING_SCOUT_TITLE },
                },
              }),
            ],
          },
          timestamp: CODING_TS,
        },
      },
    },
  },
  {
    data: childEvent(19, CODING_SCOUT, { event: 'message', text: scoutReport }, scoutReport),
    delayMs: 80,
  },
  {
    data: subagentEvent(20, {
      ...scoutFacts,
      state: 'idle',
      stop_reason: 'end_turn',
      ended_at: codingTsAfter(14_000),
      tool_calls: 2,
      report: scoutReport,
    }),
  },
  {
    data: codingEvent(21, { event: 'message', text: subagentAnswer[1] }, subagentAnswer[1]),
    delayMs: 80,
  },
  {
    data: codingEvent(22, { event: 'message', text: subagentAnswer[1], final: true }),
  },
  { data: codingTerminal('TASK_STATE_COMPLETED', CODING_SUBAGENTS_REPLY), delayMs: 15 },
]

// ── A turn whose subagents work on after its answer (sessions/background/, the "Wire contract for live delivery") ──

/**
 * Placeholder the chat store swaps for the background phase's own A2A task id, which the turn's terminal `completed`
 * names in `metadata.background_task_id` (coding/sse.rs `completed_sse`).
 */
export const CODING_BG_TASK = '@coding-bg-task@'
/** Codex-style subagent ids (`<root>:subagent:<thread>`): a `:` the routes' paths must encode. */
export const CODING_BG_MAPPER = `${CODING_SESSION}:subagent:1`
export const CODING_BG_WRITER = `${CODING_SESSION}:subagent:2`
export const CODING_BG_MAPPER_TITLE = 'Map the API routes'
export const CODING_BG_WRITER_TITLE = 'Write the migration'
const bgModel = { id: 'claude-sonnet-4-5', name: 'Sonnet 4.5' }
export const CODING_BG_MAPPER_TASK =
  'List every HTTP route in src/server, with its method, path and handler. Read only; change nothing.'
export const CODING_BG_WRITER_TASK =
  'Write a migration that adds the `archived_at` column to `projects`, with its down step, and run the migration tests.'
export const CODING_BG_MAPPER_REPORT =
  'Found 14 routes in src/server/routes.ts: 9 under /api/projects and 5 under /api/users.'
export const CODING_BG_WRITER_REPORT =
  'Added migrations/0042_projects_archived_at.sql with its down step; the migration tests pass.'
/** What the launching turn answers while its subagents work on. */
export const CODING_BG_REPLY =
  "I've started two agents in the background: one maps the API routes, the other writes the migration. I'll report back when they finish."
/** The agent's own cycles, after each subagent ends (Claude Code's `task-notification`). */
export const CODING_BG_CYCLES = [
  'The route map is in: 14 routes, 9 of them under /api/projects. The migration is still being written.',
  'Both agents are done. The migration adds archived_at with a down step, and its tests pass.',
]

const mapperFacts = {
  id: CODING_BG_MAPPER,
  parent_id: null,
  parent_tool_id: 'toolu_bg_map',
  title: CODING_BG_MAPPER_TITLE,
  role: 'Explore',
  model: bgModel,
}
const writerFacts = {
  id: CODING_BG_WRITER,
  parent_id: null,
  parent_tool_id: 'toolu_bg_write',
  title: CODING_BG_WRITER_TITLE,
  role: 'general-purpose',
  model: bgModel,
}

/**
 * The turn's phase starting, said on the turn's own stream before it drains (contract revision 2, early naming): a
 * `working` status naming `metadata.background_task_id`, so the page follows the phase at once.
 */
const backgroundNamed = (): MockFrame => ({
  data: {
    statusUpdate: {
      taskId: CODING_TASK,
      contextId: CODING_SESSION,
      status: { state: 'TASK_STATE_WORKING', timestamp: CODING_TS },
      metadata: { background_task_id: CODING_BG_TASK },
    },
  },
  delayMs: 20,
})

/** A coding turn's terminal `completed` with its reply (and `metadata`, when it names a background phase). */
const codingCompleted = (text: string, metadata?: Record<string, unknown>): MockFrame => ({
  data: {
    statusUpdate: {
      taskId: CODING_TASK,
      contextId: CODING_SESSION,
      status: {
        state: 'TASK_STATE_COMPLETED',
        message: {
          contextId: CODING_SESSION,
          taskId: CODING_TASK,
          role: 'ROLE_AGENT',
          parts: [{ text }],
        },
        timestamp: CODING_TS,
      },
      ...(metadata ? { metadata } : {}),
    },
  },
  delayMs: 15,
})

/**
 * The launching turn: the agent starts two subagents (Claude Code runs them in the background by default) and answers
 * at once; its stream names the background phase that follows them as it starts, and its terminal `completed` again.
 */
const codingBackground: MockFrame[] = [
  {
    data: codingWorking('mode', [
      dataPart({
        event: 'applied',
        canonical: 'auto_edit',
        mode_id: 'acceptEdits',
        mode_name: 'Accept edits',
        agent_mode_id: 'acceptEdits',
        by: 'nasiko',
      }),
    ]),
  },
  {
    data: subagentEvent(1, {
      ...mapperFacts,
      state: 'running',
      tool_calls: 0,
      prompt: CODING_BG_MAPPER_TASK,
    }),
    delayMs: 60,
  },
  {
    data: subagentEvent(2, {
      ...writerFacts,
      state: 'running',
      tool_calls: 0,
      prompt: CODING_BG_WRITER_TASK,
    }),
    delayMs: 40,
  },
  {
    data: childEvent(3, CODING_BG_MAPPER, {
      event: 'tool',
      tool_id: `${CODING_BG_MAPPER}:call-1`,
      tool_kind: 'search',
      title: 'Search for router definitions',
      status: 'completed',
      args: { view: 'paths', op: 'search', paths: [], count: 0, query: 'router.' },
    }),
    delayMs: 40,
  },
  {
    data: codingEvent(4, { event: 'message', text: CODING_BG_REPLY }, CODING_BG_REPLY),
    delayMs: 60,
  },
  { data: codingEvent(5, { event: 'message', text: CODING_BG_REPLY, final: true }) },
  backgroundNamed(),
  codingCompleted(CODING_BG_REPLY, { background_task_id: CODING_BG_TASK }),
]

/** `coding-background-long`'s third subagent: real-session sizes, for stress-testing the work log and the agent map. */
export const CODING_LONG_SUBAGENT = `${CODING_SESSION}:subagent:9`
export const CODING_LONG_TITLE = 'UI prettier check'
const longCommands = [
  'ls /workspace/nasiko-cloud-rs/ui',
  'cat /workspace/nasiko-cloud-rs/ui/package.json | grep -n prettier',
  'cat /workspace/nasiko-cloud-rs/ui/.prettierrc.json',
  'cat /workspace/nasiko-cloud-rs/ui/.prettierignore',
  'node --version && npm --version && npx --version',
  'mkdir -p /tmp/prettier-check && cd /tmp/prettier-check && npm init -y',
  'cd /tmp/prettier-check && npm install prettier@3.9.9 prettier-plugin-tailwindcss@0.8.1 tailwindcss@4.3.3',
  'cd /workspace/nasiko-cloud-rs/ui && /tmp/prettier-check/node_modules/.bin/prettier --version',
  'cd /workspace/nasiko-cloud-rs/ui && /tmp/prettier-check/node_modules/.bin/prettier --check . --plugin prettier-plugin-tailwindcss',
  'cd /workspace/nasiko-cloud-rs/ui && /tmp/prettier-check/node_modules/.bin/prettier --check "shared/**/*.{ts,tsx,css,md}"',
  'cd /workspace/nasiko-cloud-rs/ui && git status --short',
  'cd /workspace/nasiko-cloud-rs/ui && /tmp/prettier-check/node_modules/.bin/prettier --list-different "apps/**/*.{ts,tsx}"',
  'cd /workspace/nasiko-cloud-rs/ui && /tmp/prettier-check/node_modules/.bin/prettier --list-different "oss/**/*.{ts,tsx}"',
  'cd /workspace/nasiko-cloud-rs/ui && cat .nvmrc',
  'rm -rf /tmp/prettier-check',
  'cd /workspace/nasiko-cloud-rs/ui && git status --short && git diff --stat',
]
const longTask = [
  'Run the frontend formatting check (Prettier) for the UI at /workspace/nasiko-cloud-rs/ui and report the result. CHECK ONLY: do not modify any file in the repo (never `prettier --write` or `npm run format`).',
  '',
  "The repo's check is `format:check` in ui/package.json: `prettier --check .`, run from ui/. package.json pins `prettier` 3.9.9 and `prettier-plugin-tailwindcss` 0.8.1. Find and read the Prettier config and .prettierignore so you know which plugins and ignores apply.",
  '',
  'Environment constraints:',
  '- ui/node_modules does not exist. Installing the whole pnpm workspace is heavy; prefer installing only what the check needs into a separate temp dir such as /tmp/prettier-check, and run that prettier against ui/ with the repo config.',
  '- Node here is v22 (ui/.nvmrc asks for 24) and there is no python. npm and npx are available.',
  "- A long cargo build is running in the background in this repo. Don't touch target/ or run cargo.",
  '',
  'Report back: pass or fail, the exact command you ran, the prettier version and which plugins loaded; if it fails, the count of files flagged and their paths (just the list, not diffs); any caveat that might make your result differ from CI.',
].join('\n')
export const CODING_LONG_REPORT = [
  '**Result: pass.** `prettier --check .` from ui/ reports every file formatted.',
  '',
  '- Command: `/tmp/prettier-check/node_modules/.bin/prettier --check .` run from `/workspace/nasiko-cloud-rs/ui`',
  '- Prettier 3.9.9 with `prettier-plugin-tailwindcss` 0.8.1 (loaded from `.prettierrc.json`); `.prettierignore` skips `dist/`, `storybook-static/` and the generated route tree.',
  '- 2,131 files checked, 0 flagged.',
  '',
  'Caveats: Node 22 here, 24 in CI (Prettier does not depend on it); the temp install resolved `tailwindcss` 4.3.3, the version the plugin reads the stylesheet with. Nothing in the repo was changed: `git status` is clean, and /tmp/prettier-check was removed.',
].join('\n')
const longFacts = {
  id: CODING_LONG_SUBAGENT,
  parent_id: null,
  parent_tool_id: 'toolu_bg_long',
  title: CODING_LONG_TITLE,
  role: 'general-purpose',
  model: { id: 'claude-opus-5-5', name: 'Opus 5.5' },
}
/** The long subagent from start to its report: 16 shell calls titled "Bash" as Claude Code names them, one failing. */
const longSubagentFrames = (seq: number): MockFrame[] => [
  {
    data: subagentEvent(seq, { ...longFacts, state: 'running', tool_calls: 0, prompt: longTask }),
    delayMs: 30,
  },
  ...longCommands.map((cmd, i) => ({
    data: childEvent(seq + 1 + i, CODING_LONG_SUBAGENT, {
      event: 'tool',
      tool_id: `${CODING_LONG_SUBAGENT}:call-${i + 1}`,
      tool_kind: 'execute',
      title: 'Bash',
      status: i === 6 ? 'failed' : 'completed',
      args: { view: 'command', cmd },
    }),
    delayMs: 15,
  })),
  {
    data: childEvent(
      seq + 1 + longCommands.length,
      CODING_LONG_SUBAGENT,
      { event: 'message', text: CODING_LONG_REPORT },
      CODING_LONG_REPORT,
    ),
    delayMs: 20,
  },
  {
    data: subagentEvent(seq + 2 + longCommands.length, {
      ...longFacts,
      state: 'idle',
      stop_reason: 'end_turn',
      ended_at: codingTsAfter(17 * 60_000 + 57_000),
      tool_calls: longCommands.length,
      report: CODING_LONG_REPORT,
    }),
    delayMs: 20,
  },
]
/**
 * `coding-background`'s turn with a third subagent the size of a real one (a long task, 16 calls, a long report), for
 * stress-testing the work log and the agent map; its phase is `coding-background`'s.
 */
const codingBackgroundLong: MockFrame[] = (() => {
  const head = codingBackground.slice(0, 3)
  const extra = longSubagentFrames(3)
  const next = 3 + extra.length
  return [
    ...head,
    ...extra,
    {
      data: childEvent(next, CODING_BG_MAPPER, {
        event: 'tool',
        tool_id: `${CODING_BG_MAPPER}:call-1`,
        tool_kind: 'search',
        title: 'Search for router definitions',
        status: 'completed',
        args: { view: 'paths', op: 'search', paths: [], count: 0, query: 'router.' },
      }),
      delayMs: 40,
    },
    {
      data: codingEvent(next + 1, { event: 'message', text: CODING_BG_REPLY }, CODING_BG_REPLY),
      delayMs: 60,
    },
    { data: codingEvent(next + 2, { event: 'message', text: CODING_BG_REPLY, final: true }) },
    backgroundNamed(),
    codingCompleted(CODING_BG_REPLY, { background_task_id: CODING_BG_TASK }),
  ]
})()

/** One of the background phase's frames: the same coding frames a turn sends, under the phase's own task. */
const bgEvent = (body: { event: string } & Record<string, unknown>, text?: string) =>
  codingEvent(0, body, text)

/** `subagent` facts in the phase (its `seq` is the player's, `chatStore.ts` `playBackground`). */
const bgSubagent = (body: Record<string, unknown>) =>
  bgEvent({ event: 'subagent', started_at: CODING_TS, ...body })
const bgChild = (
  subagent: string,
  body: { event: string } & Record<string, unknown>,
  text?: string,
) => bgEvent({ subagent, ...body }, text)

/** A frame of the phase that belongs to one subagent: dropped when that subagent is stopped. */
export interface BackgroundFrame extends MockFrame {
  /** The subagent it is about; none for the root's own work. */
  of?: string
  /** The phase waits after it until its approval is answered (`codingBackgroundApprovalSettled` goes on from there). */
  hold?: true
  /** The request a `hold` frame waits on when the frame doesn't carry it (one its turn asked and the phase carried). */
  awaits?: string
}

/**
 * The background phase that follows `coding-background`'s turn (sessions/background/phase.rs, frames as coding/sse.rs
 * maps a turn's): the mapper reads, reports and goes idle; the agent writes a cycle of its own about it; the writer
 * edits, runs the tests, reports and goes idle (which closes the first cycle); a second cycle; then the terminal frame
 * (`chatStore.ts` adds it with the phase's end reason). Each frame's `seq` is set as it goes out.
 */
export const CODING_BACKGROUND_PHASE: BackgroundFrame[] = [
  {
    of: CODING_BG_MAPPER,
    data: bgChild(CODING_BG_MAPPER, {
      event: 'tool',
      tool_id: `${CODING_BG_MAPPER}:call-2`,
      tool_kind: 'read',
      title: 'Read src/server/routes.ts',
      status: 'in_progress',
      locations: [{ path: '/workspace/src/server/routes.ts' }],
      args: {
        view: 'paths',
        op: 'read',
        paths: [{ path: '/workspace/src/server/routes.ts' }],
        count: 1,
      },
    }),
    delayMs: 300,
  },
  {
    of: CODING_BG_WRITER,
    data: bgChild(CODING_BG_WRITER, {
      event: 'tool',
      tool_id: `${CODING_BG_WRITER}:call-1`,
      tool_kind: 'edit',
      title: 'Write migrations/0042_projects_archived_at.sql',
      status: 'in_progress',
      locations: [{ path: '/workspace/migrations/0042_projects_archived_at.sql' }],
    }),
    delayMs: 120,
  },
  {
    of: CODING_BG_MAPPER,
    data: bgChild(CODING_BG_MAPPER, {
      event: 'tool',
      tool_id: `${CODING_BG_MAPPER}:call-2`,
      status: 'completed',
    }),
    delayMs: 160,
  },
  {
    of: CODING_BG_MAPPER,
    data: bgChild(
      CODING_BG_MAPPER,
      { event: 'message', text: CODING_BG_MAPPER_REPORT },
      CODING_BG_MAPPER_REPORT,
    ),
    delayMs: 120,
  },
  {
    of: CODING_BG_MAPPER,
    data: bgSubagent({
      ...mapperFacts,
      state: 'idle',
      stop_reason: 'end_turn',
      ended_at: codingTsAfter(6_000),
      tool_calls: 2,
      report: CODING_BG_MAPPER_REPORT,
    }),
  },
  {
    data: bgEvent({ event: 'message', text: CODING_BG_CYCLES[0] }, CODING_BG_CYCLES[0]),
    delayMs: 200,
  },
  {
    of: CODING_BG_WRITER,
    data: bgChild(CODING_BG_WRITER, {
      event: 'tool',
      tool_id: `${CODING_BG_WRITER}:call-1`,
      status: 'completed',
    }),
    delayMs: 200,
  },
  {
    of: CODING_BG_WRITER,
    data: bgChild(CODING_BG_WRITER, {
      event: 'tool',
      tool_id: `${CODING_BG_WRITER}:call-2`,
      tool_kind: 'execute',
      title: 'npm run test:migrations',
      status: 'in_progress',
      args: { view: 'command', cmd: 'npm run test:migrations', cwd: '/workspace' },
    }),
    delayMs: 120,
  },
  {
    of: CODING_BG_WRITER,
    data: bgChild(CODING_BG_WRITER, {
      event: 'tool',
      tool_id: `${CODING_BG_WRITER}:call-2`,
      status: 'completed',
    }),
    delayMs: 400,
  },
  {
    of: CODING_BG_WRITER,
    data: bgChild(
      CODING_BG_WRITER,
      { event: 'message', text: CODING_BG_WRITER_REPORT },
      CODING_BG_WRITER_REPORT,
    ),
    delayMs: 120,
  },
  {
    of: CODING_BG_WRITER,
    data: bgSubagent({
      ...writerFacts,
      state: 'idle',
      stop_reason: 'end_turn',
      ended_at: codingTsAfter(14_000),
      tool_calls: 2,
      report: CODING_BG_WRITER_REPORT,
    }),
  },
  {
    data: bgEvent({ event: 'message', text: CODING_BG_CYCLES[1] }, CODING_BG_CYCLES[1]),
    delayMs: 200,
  },
]

// ── A turn that also leaves commands running in the background (ACP `asyncTasks`, coding/events.rs `task`) ──────────

/** Claude Code's background shells (`claude-code/async_tasks/background_shells.json`): the CLI's own shell ids. */
export const CODING_BG_BUILD = 'b0denx6a0'
export const CODING_BG_BUILD_NAME = 'Build the app'
export const CODING_BG_BUILD_COMMAND = 'npm run build'
export const CODING_BG_LINT = 'b4lint7q2'
export const CODING_BG_LINT_NAME = 'Lint the project'
const buildCall = 'toolu_bg_build'
const lintCall = 'toolu_bg_lint'
/** What `coding-background-commands`' turn answers, its agents and its build still at work. */
export const CODING_BG_COMMANDS_REPLY =
  "I've started two agents in the background and left the build running. I'll report back when they finish."

/** A `task` event: the whole state of one background command each time. */
const taskBody = (body: Record<string, unknown>) => ({
  event: 'task',
  kind: 'shell',
  parent_id: null,
  started_at: CODING_TS,
  ...body,
})
const buildTask = { id: CODING_BG_BUILD, name: CODING_BG_BUILD_NAME, tool_call_id: buildCall }
const lintTask = { id: CODING_BG_LINT, name: CODING_BG_LINT_NAME, tool_call_id: lintCall }
/** A root Bash call run in the background: it completes at once, its command goes on. */
const backgroundedCall = (seq: number, toolId: string, cmd: string) =>
  codingEvent(seq, {
    event: 'tool',
    tool_id: toolId,
    tool_kind: 'execute',
    title: cmd,
    status: 'completed',
    args: { view: 'command', cmd, cwd: '/workspace' },
  })

/** The bundled skill `coding-background-commands`' agent loads first (`claude-code/skills/skill_call.json`). */
export const CODING_SKILL = 'simplify'
/** A skill load as the stream reports it: `Load skill` of kind `other` at first, then named by its skill, of kind `skill`. */
const skillLoad = (title: string, kind: string, status: string) => ({
  event: 'tool',
  tool_id: 'toolu_skill',
  tool_kind: kind,
  title,
  status,
})

/**
 * `coding-background-commands`' turn: as `coding-background`'s, and its agent loads a skill, then runs the build and the
 * linter in the background (Bash `run_in_background`); the linter ends during the turn, the build still runs when it answers.
 */
const codingBackgroundCommands: MockFrame[] = [
  codingBackground[0]!,
  {
    data: subagentEvent(1, {
      ...mapperFacts,
      state: 'running',
      tool_calls: 0,
      prompt: CODING_BG_MAPPER_TASK,
    }),
    delayMs: 60,
  },
  {
    data: subagentEvent(2, {
      ...writerFacts,
      state: 'running',
      tool_calls: 0,
      prompt: CODING_BG_WRITER_TASK,
    }),
    delayMs: 40,
  },
  { data: codingEvent(3, skillLoad('Load skill', 'other', 'pending')), delayMs: 40 },
  { data: codingEvent(4, skillLoad(CODING_SKILL, 'skill', 'completed')), delayMs: 20 },
  { data: backgroundedCall(5, buildCall, CODING_BG_BUILD_COMMAND), delayMs: 40 },
  { data: codingEvent(6, taskBody({ ...buildTask, state: 'running' })), delayMs: 20 },
  { data: backgroundedCall(7, lintCall, 'npm run lint'), delayMs: 40 },
  { data: codingEvent(8, taskBody({ ...lintTask, state: 'running' })), delayMs: 20 },
  {
    data: codingEvent(
      9,
      taskBody({ ...lintTask, state: 'completed', ended_at: codingTsAfter(3_000) }),
    ),
    delayMs: 60,
  },
  {
    data: codingEvent(
      10,
      { event: 'message', text: CODING_BG_COMMANDS_REPLY },
      CODING_BG_COMMANDS_REPLY,
    ),
    delayMs: 60,
  },
  { data: codingEvent(11, { event: 'message', text: CODING_BG_COMMANDS_REPLY, final: true }) },
  backgroundNamed(),
  codingCompleted(CODING_BG_COMMANDS_REPLY, { background_task_id: CODING_BG_TASK }),
]

/** `coding-background-commands`' phase: as `CODING_BACKGROUND_PHASE`, the build ending before the agent's last cycle. */
export const CODING_BACKGROUND_COMMANDS_PHASE: BackgroundFrame[] = [
  ...CODING_BACKGROUND_PHASE.slice(0, -1),
  {
    data: bgEvent(taskBody({ ...buildTask, state: 'completed', ended_at: codingTsAfter(16_000) })),
    delayMs: 200,
  },
  ...CODING_BACKGROUND_PHASE.slice(-1),
]

const writerBash = `${CODING_BG_WRITER}:call-2`
const writerAsker = { id: CODING_BG_WRITER, title: CODING_BG_WRITER_TITLE }
/** What the writer's Bash asks to run while the phase works on. */
export const CODING_BG_APPROVAL_COMMAND = 'npm run test:migrations'

/**
 * `coding-background-approval`'s phase: as `CODING_BACKGROUND_PHASE`, but the writer's Bash (`npm run
 * test:migrations`) asks for an approval while the phase runs (background.json: a child's `session/request_permission`
 * on the child's session). The phase waits on the `hitl` frame until the request is answered, then
 * `codingBackgroundApprovalSettled` says what followed, and the writer reports.
 */
export const CODING_BACKGROUND_APPROVAL_PHASE: BackgroundFrame[] = [
  ...CODING_BACKGROUND_PHASE.slice(0, 7),
  {
    of: CODING_BG_WRITER,
    data: bgChild(CODING_BG_WRITER, {
      event: 'tool',
      tool_id: writerBash,
      tool_kind: 'execute',
      title: CODING_BG_APPROVAL_COMMAND,
      status: 'awaiting_approval',
      args: { view: 'command', cmd: CODING_BG_APPROVAL_COMMAND, cwd: '/workspace' },
      risk: { severity: 'low', reasons: [] },
    }),
    delayMs: 120,
  },
  {
    of: CODING_BG_WRITER,
    data: bgChild(CODING_BG_WRITER, {
      event: 'approval',
      hitl_id: CODING_HITL,
      tool_id: writerBash,
      status: 'pending',
      options: [
        { id: 'allow', name: 'Allow', kind: 'allow_once' },
        { id: 'reject', name: 'Reject', kind: 'reject_once' },
      ],
      scopes: ['once'],
      asked_by: writerAsker,
    }),
  },
  {
    of: CODING_BG_WRITER,
    data: bgSubagent({ ...writerFacts, state: 'requires_action', tool_calls: 2 }),
  },
  {
    of: CODING_BG_WRITER,
    hold: true,
    // coding/sse.rs `hitl_frame_sse`, on the phase's own task: an input-required status carrying the request.
    data: {
      statusUpdate: {
        taskId: CODING_TASK,
        contextId: CODING_SESSION,
        status: {
          state: 'TASK_STATE_INPUT_REQUIRED',
          message: {
            contextId: CODING_SESSION,
            taskId: CODING_TASK,
            role: 'ROLE_AGENT',
            parts: [
              dataPart({
                type: 'hitl',
                id: CODING_HITL,
                kind: 'tool_approval',
                task_id: CODING_TASK,
                context_id: CODING_SESSION,
                question: {
                  kind: 'acp_tool_permission',
                  tool_name: CODING_BG_APPROVAL_COMMAND,
                  action: { type: 'command', command: CODING_BG_APPROVAL_COMMAND },
                  subagent: writerAsker,
                },
              }),
            ],
          },
          timestamp: CODING_TS,
        },
      },
    },
  },
  ...CODING_BACKGROUND_PHASE.slice(9),
]

const writerBashAsks = {
  event: 'tool',
  tool_id: writerBash,
  tool_kind: 'execute',
  title: CODING_BG_APPROVAL_COMMAND,
  status: 'awaiting_approval',
  args: { view: 'command', cmd: CODING_BG_APPROVAL_COMMAND, cwd: '/workspace' },
  risk: { severity: 'low', reasons: [] },
}
const writerApproval = {
  event: 'approval',
  hitl_id: CODING_HITL,
  tool_id: writerBash,
  status: 'pending',
  options: [
    { id: 'allow', name: 'Allow', kind: 'allow_once' },
    { id: 'reject', name: 'Reject', kind: 'reject_once' },
  ],
  scopes: ['once'],
  asked_by: writerAsker,
}

/**
 * `coding-background-carried`'s turn: as `coding-background`'s, but the writer asks to run its Bash while the turn
 * still runs (the request is the turn's: `hitl_frame_sse` on the turn's task), and the agent answers with it still
 * pending, so the phase carries it (contract revision 2: the phase is seeded with the owners of carried questions).
 */
export const codingBackgroundCarried: MockFrame[] = [
  ...codingBackground.slice(0, 4),
  { data: childEvent(4, CODING_BG_WRITER, writerBashAsks), delayMs: 40 },
  { data: childEvent(5, CODING_BG_WRITER, writerApproval) },
  {
    data: subagentEvent(6, {
      ...writerFacts,
      state: 'requires_action',
      tool_calls: 1,
      prompt: CODING_BG_WRITER_TASK,
    }),
  },
  {
    data: {
      statusUpdate: {
        taskId: CODING_TASK,
        contextId: CODING_SESSION,
        status: {
          state: 'TASK_STATE_INPUT_REQUIRED',
          message: {
            contextId: CODING_SESSION,
            taskId: CODING_TASK,
            role: 'ROLE_AGENT',
            parts: [
              dataPart({
                type: 'hitl',
                id: CODING_HITL,
                kind: 'tool_approval',
                task_id: CODING_TASK,
                context_id: CODING_SESSION,
                question: {
                  kind: 'acp_tool_permission',
                  tool_name: CODING_BG_APPROVAL_COMMAND,
                  action: { type: 'command', command: CODING_BG_APPROVAL_COMMAND },
                  subagent: writerAsker,
                },
              }),
            ],
          },
          timestamp: CODING_TS,
        },
      },
    },
  },
  {
    data: codingEvent(7, { event: 'message', text: CODING_BG_REPLY }, CODING_BG_REPLY),
    delayMs: 60,
  },
  { data: codingEvent(8, { event: 'message', text: CODING_BG_REPLY, final: true }) },
  backgroundNamed(),
  codingCompleted(CODING_BG_REPLY, { background_task_id: CODING_BG_TASK }),
]

/**
 * `coding-background-carried`'s phase: the mapper's work and the agent's first cycle, then the writer waits on the
 * question it carried from the turn. The phase never sends that request again (its card is the turn's, the request's
 * `execution.task_id` null): it holds until it is answered, `codingBackgroundApprovalSettled` going on from there, and
 * the writer reports.
 */
export const CODING_BACKGROUND_CARRIED_PHASE: BackgroundFrame[] = [
  ...CODING_BACKGROUND_PHASE.slice(0, 7),
  {
    of: CODING_BG_WRITER,
    hold: true,
    awaits: CODING_HITL,
    data: bgSubagent({ ...writerFacts, state: 'requires_action', tool_calls: 2 }),
  },
  ...CODING_BACKGROUND_PHASE.slice(9),
]

/** What `coding-carried`'s turn answers while the writer it carried on reports. */
export const CODING_CARRIED_REPLY =
  'The migration agent from before is still on it. It just reported: the migration and its tests are in.'

/**
 * `coding-carried`: a message sent while `coding-background`'s writer still works takes the session over; this turn
 * carries the writer on (the same id, its facts again, `started_at` this turn's), which reads one more file, reports and
 * ends, and the turn answers. Its saved reply lists the writer too: the page shows it under the turn that started it.
 */
const codingCarried: MockFrame[] = [
  { data: subagentEvent(1, { ...writerFacts, state: 'running', tool_calls: 1 }), delayMs: 40 },
  {
    data: childEvent(2, CODING_BG_WRITER, {
      event: 'tool',
      tool_id: `${CODING_BG_WRITER}:call-3`,
      tool_kind: 'read',
      title: 'Read migrations/README.md',
      status: 'completed',
      locations: [{ path: '/workspace/migrations/README.md' }],
    }),
    delayMs: 60,
  },
  {
    data: subagentEvent(3, {
      ...writerFacts,
      state: 'idle',
      stop_reason: 'end_turn',
      ended_at: codingTsAfter(9_000),
      tool_calls: 3,
      report: CODING_BG_WRITER_REPORT,
    }),
    delayMs: 60,
  },
  {
    data: codingEvent(4, { event: 'message', text: CODING_CARRIED_REPLY }, CODING_CARRIED_REPLY),
    delayMs: 40,
  },
  { data: codingEvent(5, { event: 'message', text: CODING_CARRIED_REPLY, final: true }) },
  codingCompleted(CODING_CARRIED_REPLY),
]

/**
 * What the approval phase sends once its request is answered (`status`, the request's): allowed, the Bash runs and the
 * writer goes on; declined, the call is rejected and the writer goes on without it.
 */
export function codingBackgroundApprovalSettled(status: string): BackgroundFrame[] {
  if (status !== 'resolved' && status !== 'rejected') return []
  const allowed = status === 'resolved'
  const call = (body: Record<string, unknown>) =>
    bgChild(CODING_BG_WRITER, { event: 'tool', tool_id: writerBash, ...body })
  return [
    {
      of: CODING_BG_WRITER,
      data: bgChild(CODING_BG_WRITER, {
        event: 'approval',
        hitl_id: CODING_HITL,
        tool_id: writerBash,
        status: allowed ? 'approved' : 'rejected',
        chosen: allowed ? 'allow' : 'reject',
        asked_by: writerAsker,
      }),
      delayMs: 40,
    },
    { of: CODING_BG_WRITER, data: bgSubagent({ ...writerFacts, state: 'running', tool_calls: 2 }) },
    ...(allowed
      ? [
          { of: CODING_BG_WRITER, data: call({ status: 'in_progress' }), delayMs: 40 },
          { of: CODING_BG_WRITER, data: call({ status: 'completed' }), delayMs: 300 },
        ]
      : [{ of: CODING_BG_WRITER, data: call({ status: 'rejected' }), delayMs: 40 }]),
  ]
}

/** A subagent stopped (`session/cancel` naming it): idle, `cancelled` (background_cancel.json). */
export const codingBackgroundStopped = (id: string): MockFrame | null => {
  const facts = id === CODING_BG_MAPPER ? mapperFacts : id === CODING_BG_WRITER ? writerFacts : null
  return facts
    ? {
        data: bgSubagent({
          ...facts,
          state: 'idle',
          stop_reason: 'cancelled',
          ended_at: CODING_TS,
        }),
      }
    : null
}

/** The agent's own cycle reporting what was stopped (Claude Code runs one after a cancelled subagent). */
export const codingBackgroundStopNote = (titles: readonly string[]): MockFrame => {
  const text = `Stopped ${titles.join(' and ')} as asked.`
  return { data: bgEvent({ event: 'message', text }, text), delayMs: 60 }
}

/** The phase's terminal frame: `completed`, `metadata.background_ended.reason` saying why it ended. */
export const codingBackgroundEnded = (reason: string): MockFrame => ({
  data: {
    statusUpdate: {
      taskId: CODING_BG_TASK,
      contextId: CODING_SESSION,
      status: { state: 'TASK_STATE_COMPLETED', timestamp: CODING_TS },
      metadata: { background_ended: { reason } },
    },
  },
})

/**
 * What a `coding-subagents` turn sends once its approval is answered (`status`, the request's): allowed, the call runs
 * and the scout goes on; declined, the call is rejected and the scout goes on without it. Frames 15 to 18.
 */
export function codingSubagentApprovalSettled(status: string): MockFrame[] {
  if (status !== 'resolved' && status !== 'rejected') return []
  const allowed = status === 'resolved'
  const settled = (seq: number, body: Record<string, unknown>) =>
    childEvent(seq, CODING_SCOUT, { event: 'tool', tool_id: unameCall, ...body })
  return [
    {
      data: childEvent(15, CODING_SCOUT, {
        event: 'approval',
        hitl_id: CODING_HITL,
        tool_id: unameCall,
        status: allowed ? 'approved' : 'rejected',
        chosen: allowed ? 'allow' : 'reject',
        asked_by: { id: CODING_SCOUT, title: CODING_SCOUT_TITLE },
      }),
      delayMs: 40,
    },
    ...(allowed
      ? [
          { data: settled(16, { status: 'in_progress' }), delayMs: 40 },
          { data: settled(17, { status: 'completed' }), delayMs: 150 },
        ]
      : [{ data: settled(16, { status: 'rejected' }), delayMs: 40 }]),
    { data: subagentEvent(18, { ...scoutFacts, state: 'running', tool_calls: 2 }) },
  ]
}

/** `AcpError::ConnectionClosed`'s words (acp-client error.rs), which events.rs `error_code` calls `connection_lost`. */
export const CODING_CONNECTION_LOST_TEXT = 'acp connection closed'

/**
 * A turn on a running sandbox that loses its agent part way: the first chunk of the reply, then the `error` event
 * (retryable) and `failed` with the same text (coding/sse.rs `Ending::Failed`). The server still saves what was said.
 */
const codingFailsMidway: MockFrame[] = [
  { data: codingWorking('mode', [dataPart({ event: 'applied', canonical: 'ask', by: 'nasiko' })]) },
  {
    data: codingEvent(1, { event: 'message', text: codingChunks[0] }, codingChunks[0]),
    delayMs: 60,
  },
  {
    data: codingEvent(2, {
      event: 'error',
      code: 'connection_lost',
      message: CODING_CONNECTION_LOST_TEXT,
      retryable: true,
    }),
    delayMs: 60,
  },
  { data: codingTerminal('TASK_STATE_FAILED', CODING_CONNECTION_LOST_TEXT), delayMs: 15 },
]
/** What a `coding-fails-midway` turn said before it failed: the server saves it as the reply. */
export const CODING_PARTIAL_REPLY = codingChunks[0]

/** The server's words (coding/turn.rs `CodingTurnError::SessionLimit`, sessions/turn.rs `not_started_reason`). */
export const CODING_SESSION_LIMIT_TEXT =
  'all your running sessions of this harness are in use (working, starting, or their files or app preview were just used); stop a running turn or suspend a session, then try again'
export const CODING_START_FAILED_TEXT = "the session's sandbox could not be started"

export const CHAT_SCENARIOS: Record<ChatScenario, MockFrame[]> = {
  'direct-plain': [
    { data: status('TASK_STATE_WORKING') },
    { data: traceMeta(usage.trace_id) },
    { data: artifact('Hello ', { append: false }) },
    { data: artifact('from the agent.', { append: true, lastChunk: true }) },
    { data: status('TASK_STATE_COMPLETED') },
    { data: usageMeta(usage) },
    { data: status('TASK_STATE_COMPLETED') },
  ],
  'direct-steps': [
    { data: status('TASK_STATE_WORKING') },
    { data: traceMeta(usage.trace_id) },
    {
      data: status('TASK_STATE_WORKING', [
        dataPart({ type: 'tool_call', agent: 'search_docs', message: 'searching', turn: 1 }),
      ]),
    },
    {
      data: status('TASK_STATE_WORKING', [
        dataPart({
          type: 'tool_result',
          agent: 'search_docs',
          result: '3 hits',
          success: true,
          turn: 1,
          duration_ms: 1200,
        }),
      ]),
    },
    { data: artifact('Found three matches.', { lastChunk: true }) },
    { data: status('TASK_STATE_COMPLETED') },
    { data: usageMeta(usage) },
    { data: status('TASK_STATE_COMPLETED') },
  ],
  'terminal-usage-terminal': [
    { data: artifact('Done.', { lastChunk: true }) },
    { data: status('completed') },
    { data: usageMeta(usage) },
    { data: status('TASK_STATE_COMPLETED') },
  ],
  // 0.3 JSON-RPC results the server passes through unchanged.
  'a2a03-message': [
    {
      data: {
        jsonrpc: '2.0',
        id: 1,
        result: {
          kind: 'message',
          role: 'agent',
          parts: [{ kind: 'text', text: 'A 0.3 message reply.' }],
        },
      },
    },
    { data: usageMeta({ duration_ms: 300 }) },
    { data: status('TASK_STATE_COMPLETED') },
  ],
  'a2a03-task': [
    {
      data: {
        jsonrpc: '2.0',
        id: 1,
        result: {
          kind: 'task',
          id: 't',
          status: { state: 'completed' },
          artifacts: [{ artifactId: 'x', parts: [{ kind: 'text', text: 'A 0.3 task reply.' }] }],
        },
      },
    },
    { data: status('TASK_STATE_COMPLETED') },
  ],
  'a2a10-task': [
    {
      data: {
        task: {
          id: 't',
          status: { state: 'TASK_STATE_COMPLETED' },
          artifacts: [{ artifactId: 'x', parts: [{ text: 'A 1.0 task reply.' }] }],
        },
      },
    },
    { data: status('TASK_STATE_COMPLETED') },
  ],
  'lowercase-states': [
    { data: status('working') },
    { data: artifact('lower', { lastChunk: true }) },
    { data: status('completed') },
  ],
  'append-reset': [
    { data: artifact('draft that gets replaced', { append: false }) },
    { data: artifact('', { append: false }) },
    { data: artifact('final', { append: true, lastChunk: true }) },
    { data: status('TASK_STATE_COMPLETED') },
  ],
  'multi-artifact': [
    { data: artifact('Part one. ', { id: 'a1', lastChunk: true }) },
    { data: artifact('Part two.', { id: 'a2', lastChunk: true }) },
    { data: status('TASK_STATE_COMPLETED') },
  ],
  'hitl-options': [
    { data: status('TASK_STATE_WORKING') },
    { data: status('TASK_STATE_INPUT_REQUIRED', [{ text: 'Which region?' }]) },
    {
      data: status('TASK_STATE_WORKING', [
        dataPart({
          type: 'hitl',
          id: '5eedc000-0000-4000-8000-00000000a001',
          kind: 'input_required',
          question: {
            message: 'Which region?',
            options: [{ label: 'us-east-1' }, { label: 'eu-west-1' }],
          },
        }),
      ]),
    },
  ],
  'stream-garbage': [
    { raw: 'not json' },
    { data: artifact('still here', { lastChunk: true }) },
    { data: status('TASK_STATE_COMPLETED') },
  ],
  failed: failedWith('upstream timeout'),
  'empty-reply': [{ data: status('TASK_STATE_WORKING') }, { data: status('TASK_STATE_COMPLETED') }],

  // ── Routed (v1b §2.4): trace, calls as tools, the orchestrator's own artifact text, usage, terminal.
  'routed-plain': [
    { data: traceMeta(ROUTED_TRACE) },
    { data: working({ type: 'thinking', content: 'Choosing who can answer this.' }) },
    { data: toolCall(AGENT_1, 1, 'Summarise the latest incidents') },
    { data: subStatus(AGENT_1, 'Reading incident reports') },
    { data: subContent(AGENT_1, 'Three incidents: login latency, queue backlog, failed deploy.') },
    {
      data: toolResult(
        AGENT_1,
        1,
        true,
        'Three incidents last week: login latency, queue backlog, one failed deploy.',
        1300,
      ),
    },
    { data: artifact('Last week had **three incidents**: ', { append: false }) },
    {
      data: artifact('login latency, a queue backlog and one failed deploy.', {
        append: true,
        lastChunk: true,
      }),
    },
    ...routedEnd,
  ],
  'routed-multi-agent': [
    { data: traceMeta(ROUTED_TRACE) },
    { data: toolCall(AGENT_1, 1, 'Find the failing deploy') },
    { data: toolResult(AGENT_1, 1, true, 'Deploy 42 failed on a missing secret.', 900) },
    { data: toolCall(AGENT_2, 2, 'Draft a fix') },
    { data: subStatus(AGENT_2, 'Drafting the change') },
    { data: toolResult(AGENT_2, 2, true, 'Add the secret to the staging vault.', 1100) },
    {
      data: artifact(
        'Deploy 42 failed on a missing secret. Add it to the staging vault and redeploy.',
        { lastChunk: true },
      ),
    },
    ...routedEnd,
  ],
  'routed-no-tool': [
    { data: traceMeta(ROUTED_TRACE) },
    {
      data: artifact('Hello! Ask me about your agents, deploys or incidents.', { lastChunk: true }),
    },
    ...routedEnd,
  ],
  'routed-empty': [
    { data: traceMeta(ROUTED_TRACE) },
    { data: toolCall(AGENT_1, 1) },
    { data: toolResult(AGENT_1, 1, true, 'ok') },
    ...routedEnd,
  ],
  // Q2: sub-agent text is activity, never the reply.
  'routed-sub-content-only': [
    { data: traceMeta(ROUTED_TRACE) },
    { data: toolCall(AGENT_1, 1) },
    { data: subContent(AGENT_1, 'Sub-agent text that is not the reply.') },
    { data: toolResult(AGENT_1, 1, true, 'done') },
    ...routedEnd,
  ],
  // G-1: two calls to one agent under one turn, the first failing.
  'routed-two-calls-one-turn': [
    { data: traceMeta(ROUTED_TRACE) },
    { data: toolCall(AGENT_1, 1, 'First try') },
    { data: toolResult(AGENT_1, 1, false, 'connection refused', 300) },
    { data: toolCall(AGENT_1, 1, 'Second try') },
    { data: toolResult(AGENT_1, 1, true, 'Found it.', 700) },
    { data: artifact('Found it on the second try.', { lastChunk: true }) },
    ...routedEnd,
  ],
  // EN-7 / G-2: a nested agent's own call is relayed with `via_agent` and isn't a top-level call.
  'routed-nested': [
    { data: traceMeta(ROUTED_TRACE) },
    { data: toolCall(AGENT_1, 1, 'Plan the rollout') },
    { data: toolCall(AGENT_2, 1, 'Nested lookup', { via_agent: AGENT_1 }) },
    { data: toolResult(AGENT_2, 1, true, 'nested ok', 200, { via_agent: AGENT_1 }) },
    { data: toolResult(AGENT_1, 1, true, 'Rollout planned.', 1200) },
    { data: artifact('The rollout is planned in two waves.', { lastChunk: true }) },
    ...routedEnd,
  ],
  'routed-hitl': routedHitl,
  'routed-hitl-truncated': routedHitl,
  'routed-hitl-no-reconnect': routedHitl,
  'routed-hitl-cancelled': routedHitl,
  'routed-hitl-expired': routedHitl,
  'routed-hitl-repeat': routedHitl,
  'routed-hitl-chained': routedHitl,
  'routed-agent-failed': [
    { data: traceMeta(ROUTED_TRACE) },
    { data: toolCall(AGENT_1, 1) },
    { data: toolResult(AGENT_1, 1, false, 'agent unreachable', 60_000) },
    {
      data: artifact(
        'I couldn’t reach the agent that knows this, so here is what I can tell you directly.',
        { lastChunk: true },
      ),
    },
    ...routedEnd,
  ],
  'routed-policy-rejected': [
    { data: traceMeta(ROUTED_TRACE) },
    { data: toolCall(AGENT_1, 1) },
    { data: toolResult(AGENT_1, 1, true, 'part one') },
    {
      data: working({
        type: 'policy_rejected',
        agent: AGENT_2,
        reason: 'max fan-out exceeded: 21/20 invocations',
        turn: 2,
      }),
    },
    {
      data: artifact('I could only finish part of this before hitting a limit.', {
        lastChunk: true,
      }),
    },
    ...routedEnd,
  ],
  'routed-failed': [
    { data: traceMeta(ROUTED_TRACE) },
    { data: toolCall(AGENT_1, 1) },
    { data: status('TASK_STATE_FAILED', [{ text: 'orchestrator error: model unavailable' }]) },
  ],
  // EN-1: 3 × 64 KiB of artifact text; tests lower MAX_TURN_BYTES to trip the drain.
  'routed-oversized': [
    { data: traceMeta(ROUTED_TRACE) },
    { data: artifact('x'.repeat(65_536), { append: false }) },
    { data: artifact('y'.repeat(65_536), { append: true }) },
    { data: artifact('z'.repeat(65_536), { append: true, lastChunk: true }) },
    ...routedEnd,
  ],
  'routed-malformed': [
    { data: traceMeta(ROUTED_TRACE) },
    ...Array.from({ length: 25 }, () => ({ raw: 'not json' })),
    { data: artifact('Still answered.', { lastChunk: true }) },
    ...routedEnd,
  ],
  'routed-cut': [
    { data: traceMeta(ROUTED_TRACE) },
    { data: toolCall(AGENT_1, 1) },
    { data: toolResult(AGENT_1, 1, true, 'ok') },
    { data: artifact('The first half of the answer', { append: false }) },
  ],
  'routed-400': NO_FRAMES,
  'routed-429': NO_FRAMES,
  'routed-500': NO_FRAMES,
  'routed-503': NO_FRAMES,
  'routed-reconnect-400': routedHitl,
  'routed-reconnect-403': routedHitl,
  'create-slow': [
    { data: traceMeta(ROUTED_TRACE) },
    { data: artifact('Answered after a slow start.', { lastChunk: true }) },
    ...routedEnd,
  ],
  // v1c §5.11: a direct reply slow enough to leave the chat mid-stream (background-turn signals).
  'direct-slow': [
    { data: status('TASK_STATE_WORKING') },
    { data: traceMeta(usage.trace_id) },
    { data: artifact('A slow ', { append: false }), delayMs: 400 },
    { data: artifact('reply, ', { append: true }), delayMs: 400 },
    { data: artifact('finally done.', { append: true, lastChunk: true }), delayMs: 400 },
    { data: status('TASK_STATE_COMPLETED') },
    { data: usageMeta(usage) },
    { data: status('TASK_STATE_COMPLETED') },
  ],

  // ── Coding sessions: the chat store fills the placeholders and opens `coding-plain` with the sandbox frame when the
  // session's sandbox isn't running. A turn that cannot start waits for its sandbox first, so it always does.
  'coding-plain': codingPlain,
  'coding-subagents': codingSubagents,
  'coding-background': codingBackground,
  'coding-background-long': codingBackgroundLong,
  // The same turn; its phase is `CODING_BACKGROUND_APPROVAL_PHASE` (chatStore.ts picks it by scenario).
  'coding-background-approval': codingBackground,
  'coding-background-carried': codingBackgroundCarried,
  // Its phase is `CODING_BACKGROUND_COMMANDS_PHASE`.
  'coding-background-commands': codingBackgroundCommands,
  'coding-carried': codingCarried,
  'coding-fails-midway': codingFailsMidway,
  'coding-session-limit': [
    codingSandboxFrame,
    ...notStarted('session_limit', CODING_SESSION_LIMIT_TEXT, true),
  ],
  'coding-start-failed': [
    codingSandboxFrame,
    ...notStarted('start_failed', CODING_START_FAILED_TEXT, true),
  ],
  'coding-busy': NO_FRAMES,
  'coding-sessions-off': NO_FRAMES,
  'coding-limit-refused': NO_FRAMES,
}

/** The coding scenarios, for the chat store's dispatch. */
export const isCodingScenario = (sc: ChatScenario | null | undefined): sc is CodingScenario =>
  !!sc && sc.startsWith('coding-')

/**
 * What a resolved routed request's continuation buffer holds (hitl/mod.rs): first the sub-agent's
 * own resumed stream, verbatim (deliver → consume_sse_to_terminal), then the orchestrator's new
 * turn with its own flow and trace (trigger_new_orchestrator_turn). Only the latter is the reply.
 */
export const routedContinuation = (answer: string): MockFrame[] => [
  { data: status('TASK_STATE_WORKING') },
  { data: artifact(`Sub-agent: region ${answer} confirmed.`, { id: 'sub-a1', lastChunk: true }) },
  { data: status('TASK_STATE_COMPLETED') },
  { data: traceMeta(ROUTED_TRACE) },
  { data: toolCall(AGENT_1, 1, `Deploying to ${answer}`) },
  { data: toolResult(AGENT_1, 1, true, `Deployed to ${answer}.`, 900) },
  { data: artifact(`Done: deployed to ${answer}.`, { lastChunk: true }) },
  ...routedEnd,
]

/** The chained pause's second question (stream frame and stored row alike). */
export const chainedQuestion = (answer: string) => ({
  message: `Deploy to ${answer} now or at the next window?`,
  options: [{ label: 'now' }, { label: 'next window' }],
})

/**
 * A resumed sub-agent that asks again (hitl/mod.rs:612-620, cb3aaf0c): its own INPUT_REQUIRED
 * status, then a `hitl` frame built with no agent. No awaiting_human and no orchestrator turn.
 */
export const routedChainedContinuation = (answer: string, requestId: string): MockFrame[] => [
  { data: status('TASK_STATE_WORKING') },
  { data: status('TASK_STATE_INPUT_REQUIRED') },
  {
    data: working({
      type: 'hitl',
      id: requestId,
      kind: 'input_required',
      task_id: 'sub-task',
      context_id: 'sub-ctx',
      question: chainedQuestion(answer),
    }),
  },
]

/** The routed reply text the server would persist at Done: the orchestrator's artifact text only, from its trace_meta on (§2.3). */
export function routedReplyOf(frames: readonly MockFrame[]): string {
  const arts = new Map<string, string>()
  const from = frames.findIndex((f) => JSON.stringify(f.data ?? '').includes('"trace_meta"'))
  for (const f of frames.slice(Math.max(0, from))) {
    const u = (
      f.data as
        | {
            artifactUpdate?: {
              artifact?: { artifactId?: string; parts?: { text?: string }[] }
              append?: boolean
            }
          }
        | undefined
    )?.artifactUpdate
    if (!u) continue
    const id = u.artifact?.artifactId ?? 'a1'
    const t = (u.artifact?.parts ?? []).map((p) => p.text ?? '').join('')
    arts.set(id, u.append ? (arts.get(id) ?? '') + t : t)
  }
  return [...arts.values()].join('')
}
