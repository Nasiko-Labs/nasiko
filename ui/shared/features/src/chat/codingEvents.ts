/**
 * The normalized events of a harness session's turn that a person's approval card, plan checklist,
 * streamed reply and failure notice draw (server: `oss/server/src/coding/events.rs` and
 * `coding/sse.rs`; the guide is `oss/docs/HARNESS_SESSIONS.md` §3).
 *
 * Each rides in a WORKING status as a data part tagged by `event` (not `type`, which Nasiko's other
 * data parts use), beside `schema_version`, `seq`, `ts`, `session_id` and `turn_id`. Read here:
 * - `tool`: a call and what it asks for. Only `tool_id` is always present; a later event for the same
 *   id carries just what changed, so a call's fields are merged.
 * - `approval`: the question about a call, pointing at its `tool` by `tool_id`. The card joins the two.
 * - `plan`: the agent's checklist, the whole list every time.
 * - `message`: a chunk of the reply, in order. The closing one (`final`) repeats the text after the
 *   turn's last tool call, so it is not added again; the terminal `completed` carries the whole reply.
 * - `thought`: a chunk of the agent's thinking, in order.
 * - `warning`: a fact about the turn (`changes_incomplete`), `{code, message}`.
 * - `error`: why the turn failed, `{code, message, retryable}`, sent just before the A2A `failed`.
 * - `subagent`: what is known of one of the turn's subagents (`coding/subagents.rs`), its whole state each time but
 *   its task (`prompt`) and report, which come only when they change; merged by `id`. A subagent's own `message`,
 *   `thought`, `plan`, `tool` and `approval` events carry the envelope field `subagent` (its id); they are its own log,
 *   never the turn's reply, and its calls' ids are `<subagent>:<call id>`, so they never meet the turn's own.
 * - `changes`: the turn's changed files, by path; `source` says whether git or the agent's own diffs said so.
 * - `task`: a command the agent left running in the background (ACP `asyncTasks`: Claude Code's background shells,
 *   Codex's background terminals), its whole state each time; merged by `id`. Kept for the agent map, never in the log.
 * The legacy `tool_call` frame is not read here. A call's `blocks` (what it produced) are kept only as text, and only
 * for a call that delegates to another agent (OpenCode's `task`), whose card shows it as the report.
 *
 * Shapes are checked as loosely as the server promises: unknown fields pass, and a field this build
 * cannot read is dropped, not the whole event, so a newer server never blanks a card.
 *
 * Pure: no DOM, no fetch, no clock.
 */
import { z } from 'zod'
import { tuning } from './tuning'

/** A field that is absent, or unreadable, is `undefined`. */
const lenient = <T extends z.ZodType>(schema: T) => schema.optional().catch(undefined)

const hunkLineSchema = z.looseObject({ t: z.enum(['ctx', 'add', 'del']), s: z.string() })
const hunkSchema = z.looseObject({
  old_start: z.number().nullish(),
  new_start: z.number().nullish(),
  lines: z.array(hunkLineSchema),
})
/** One file's change. `exact` false means the line numbers are a guess (`exact_reason` says why). */
const fileDiffSchema = z.looseObject({
  op: z.enum(['add', 'modify', 'delete', 'move']),
  path: z.string(),
  old_path: z.string().nullish(),
  added: z.number(),
  removed: z.number(),
  exact: z.boolean(),
  exact_reason: z.string().nullish(),
  hunks: z.array(hunkSchema),
  /** Set when the hunks were cut; `full_url` is where the whole diff can be fetched. */
  truncated: z.boolean().nullish(),
  full_url: z.string().nullish(),
  /** Set from its `changes` event: `git` (against `HEAD`) or `agent` (the agent's own diff: no git repository). */
  source: z.string().nullish(),
})
export type FileDiff = z.infer<typeof fileDiffSchema>

const locationSchema = z.looseObject({ path: z.string(), line: z.number().nullish() })
const formFieldSchema = z.looseObject({
  name: z.string(),
  label: z.string(),
  type: z.string(),
  value: z.unknown().optional(),
  options: z.array(z.unknown()).nullish(),
  default: z.unknown().optional(),
  required: z.boolean().nullish(),
})

/** What a call will do, as one view, tagged by `view`. */
export const argsViewSchema = z.discriminatedUnion('view', [
  z.looseObject({
    view: z.literal('diff'),
    diff_source: z.string().nullish(),
    files: z.array(fileDiffSchema),
  }),
  z.looseObject({
    view: z.literal('command'),
    cmd: z.string(),
    cwd: z.string().nullish(),
    shell: z.string().nullish(),
    env_changes: z.array(z.looseObject({ key: z.string(), value: z.string() })).nullish(),
  }),
  z.looseObject({
    view: z.literal('paths'),
    op: z.enum(['read', 'search', 'delete', 'move']),
    paths: z.array(locationSchema),
    count: z.number(),
    query: z.string().nullish(),
    matches: z.number().nullish(),
  }),
  z.looseObject({
    view: z.literal('fetch'),
    method: z.string(),
    url: z.string(),
    domain: z.string().nullish(),
    body_preview: z.string().nullish(),
  }),
  z.looseObject({
    view: z.literal('form'),
    fields: z.array(formFieldSchema),
    raw_fallback: z.unknown().optional(),
    truncated: z.boolean().nullish(),
  }),
  z.looseObject({
    view: z.literal('raw'),
    input: z.unknown().optional(),
    note: z.string().nullish(),
    truncated: z.boolean().nullish(),
    /** What a binary value was, in place of its bytes. */
    binary: z.looseObject({ size_bytes: z.number(), mime: z.string() }).nullish(),
  }),
])
export type ArgsView = z.infer<typeof argsViewSchema>

const SEVERITIES = ['none', 'low', 'medium', 'high'] as const
/** How risky a call is, and why. */
export const riskSchema = z.looseObject({
  severity: z.enum(SEVERITIES),
  reasons: z.array(
    z.looseObject({ code: z.string(), message: z.string(), origin: z.string().nullish() }),
  ),
})
export type Risk = z.infer<typeof riskSchema>

/** The facts about the MCP tool a call goes to; `external` is the network badge. */
export const mcpInfoSchema = z.looseObject({
  server: z.string(),
  tool: z.string(),
  class: z.enum(['read', 'write', 'destructive']),
  external: z.boolean(),
  trusted: z.boolean(),
})
export type McpInfo = z.infer<typeof mcpInfoSchema>

/** Who decided a call could run, in which mode, and whether Nasiko could have stopped it. */
const authorizationSchema = z.looseObject({
  /** `allow` or `deny`. */
  decision: z.string(),
  mode: z.string(),
  /** `mode_gate`. */
  decided_by: z.string(),
  /** True only where Nasiko does the work itself (files and commands an agent asks it to handle). */
  enforced: z.boolean(),
})
export type Authorization = z.infer<typeof authorizationSchema>
export type Location = z.infer<typeof locationSchema>

/** The subagent an event belongs to (its session id); absent for the turn's own session. */
const subagentTag = lenient(z.string().min(1))

/** A call that hands work to another agent (OpenCode's `task`): what for, and to which agent type. */
const delegationSchema = z.looseObject({ description: z.string().nullish(), agent: z.string() })

const toolEventSchema = z.looseObject({
  event: z.literal('tool'),
  seq: lenient(z.number()),
  subagent: subagentTag,
  /** A background phase's update of a call its turn left open (Codex): the turn's own call, not the phase's work. */
  turn_call: lenient(z.boolean()),
  tool_id: z.string().min(1),
  tool_kind: lenient(z.string()),
  tool_name: lenient(z.string()),
  title: lenient(z.string()),
  /** pending, awaiting_approval, approved, in_progress, completed, failed, rejected, expired, canceled. */
  status: lenient(z.string()),
  /** The files the call touches. */
  locations: lenient(z.array(locationSchema)),
  args: lenient(argsViewSchema),
  risk: lenient(riskSchema),
  mcp: lenient(mcpInfoSchema),
  authorization: lenient(authorizationSchema),
  delegation: lenient(delegationSchema),
  /** What the call produced; only its text is read, for a delegation's report. */
  blocks: lenient(z.array(z.unknown())),
})

const approvalOptionSchema = z.looseObject({
  id: z.string(),
  name: z.string(),
  kind: z.string(),
})
const approvalWarningSchema = z.looseObject({
  code: z.string(),
  message: z.string(),
  path: z.string().nullish(),
})
type ApprovalWarning = z.infer<typeof approvalWarningSchema>

/** The subagent behind an approval (`coding/subagents.rs` `Asker`): its id, and its title when known. */
const askerSchema = z.looseObject({ id: z.string().min(1), title: z.string().nullish() })

const approvalEventSchema = z.looseObject({
  event: z.literal('approval'),
  seq: lenient(z.number()),
  subagent: subagentTag,
  hitl_id: z.string().min(1),
  tool_id: z.string().min(1),
  /** pending, approved, rejected, expired, canceled. */
  status: z.string(),
  options: lenient(z.array(approvalOptionSchema)),
  scopes: lenient(z.array(z.string())),
  expires_at: lenient(z.string()),
  /** On a settled approval: `allow` or `reject`. */
  chosen: lenient(z.string()),
  scope: lenient(z.string()),
  /** The person's reason, on a rejection. */
  note: lenient(z.string()),
  /** What changed between the preview and the approval: `file_changed_since_preview`, `approval_not_applied`. */
  warnings: lenient(z.array(approvalWarningSchema)),
  asked_by: lenient(askerSchema),
})

const planEntrySchema = z.looseObject({
  content: z.string(),
  /** high, medium, low. */
  priority: z.string(),
  /** pending, in_progress, completed. */
  status: z.string(),
})
export type PlanEntry = z.infer<typeof planEntrySchema>

const planEventSchema = z.looseObject({
  event: z.literal('plan'),
  seq: lenient(z.number()),
  subagent: subagentTag,
  entries: z.array(planEntrySchema),
})

const messageEventSchema = z.looseObject({
  event: z.literal('message'),
  seq: lenient(z.number()),
  subagent: subagentTag,
  text: z.string(),
  /** The closing answer: the text after the turn's last tool call, sent again. Absent means false. */
  final: lenient(z.boolean()),
})

const changesEventSchema = z.looseObject({
  event: z.literal('changes'),
  seq: lenient(z.number()),
  // Each file is read on its own below, so one this build cannot read does not drop the others.
  files: z.array(z.unknown()),
  removed: lenient(z.array(z.string())),
  /** `git`, or `agent` in a workspace that is no git repository (the calls' own diffs). */
  source: lenient(z.string()),
})

const thoughtEventSchema = z.looseObject({
  event: z.literal('thought'),
  seq: lenient(z.number()),
  subagent: subagentTag,
  text: z.string(),
})

const warningEventSchema = z.looseObject({
  event: z.literal('warning'),
  seq: lenient(z.number()),
  code: z.string(),
  message: z.string(),
})

const errorEventSchema = z.looseObject({
  event: z.literal('error'),
  seq: lenient(z.number()),
  /** `session_limit`, `session_busy`, `not_configured`, `start_failed`, or an agent failure (`agent_timeout`, …). */
  code: z.string(),
  message: z.string(),
  /** Whether sending the message again may work. Absent reads as true, the server's default for an unknown failure. */
  retryable: lenient(z.boolean()),
})

/**
 * What is known of one subagent (`coding/subagents.rs` `SubagentEvent`): everything each time, except its task and
 * report, sent only when they change. `state` is ACP's (`running`, `requires_action`, `idle`, `unknown`, or the agent's
 * own) and read as a plain string.
 */
const subagentEventSchema = z.looseObject({
  event: z.literal('subagent'),
  seq: lenient(z.number()),
  id: z.string().min(1),
  /** `null` for the turn's own session, else the subagent that announced it. */
  parent_id: lenient(z.string().nullable()),
  /** The call that launched it, in its parent's transcript; often one no `tool` event showed. */
  parent_tool_id: lenient(z.string()),
  title: lenient(z.string()),
  role: lenient(z.string()),
  state: lenient(z.string()),
  stop_reason: lenient(z.string()),
  /** What failed, on `stop_reason: error`, masked. */
  error: lenient(z.string()),
  model: lenient(z.looseObject({ id: z.string().nullish(), name: z.string().nullish() })),
  started_at: lenient(z.string()),
  /** When it last went idle; absent while it works. */
  ended_at: lenient(z.string()),
  tool_calls: lenient(z.number()),
  prompt: lenient(z.string()),
  report: lenient(z.string()),
})

/**
 * A command the agent left running (`coding/events.rs`'s `task` event, from ACP `asyncTasks`): `kind` is the adapter's
 * task type (`shell`, `workflow`, …), `state` `running`, `completed`, `failed`, `stopped` or `lost` (read as a plain
 * string). `parent_id` names the subagent whose session started it; the envelope's `subagent` says the same.
 */
const taskEventSchema = z.looseObject({
  event: z.literal('task'),
  seq: lenient(z.number()),
  subagent: subagentTag,
  id: z.string().min(1),
  kind: lenient(z.string()),
  name: lenient(z.string()),
  description: lenient(z.string()),
  state: lenient(z.string()),
  tool_call_id: lenient(z.string()),
  parent_id: lenient(z.string().nullable()),
  started_at: lenient(z.string()),
  ended_at: lenient(z.string()),
})

/** A fact about the turn, not about one call (`changes_incomplete`). */
export interface CodingWarning {
  code: string
  message: string
}

/** Why a turn failed, as its `error` event said. */
export interface CodingFailure {
  code: string
  message: string
  retryable: boolean
}

/**
 * What the server says about the session's mode (`coding/modes/event.rs`). These frames carry no envelope (no
 * `schema_version`, no `seq`), unlike every other event here, and are told apart by their `event` name.
 */
const modeFrameSchema = z.discriminatedUnion('event', [
  /** The mode the turn started in. `by` is `user`, `agent` or `nasiko`; `warning` says why it is not what was asked. */
  z.looseObject({
    event: z.literal('applied'),
    canonical: z.string(),
    /** The harness's own mode, by its id and name ("Manual"), when the server knows it. */
    mode_id: z.string().nullish(),
    mode_name: lenient(z.string()),
    agent_mode_id: z.string().nullish(),
    by: z.string(),
    warning: lenient(z.string()),
  }),
  /** The agent changed its own mode during the turn. */
  z.looseObject({ event: z.literal('switched'), agent_mode_id: z.string(), by: z.string() }),
  /** The gate refused a call the mode does not allow. */
  z.looseObject({
    event: z.literal('denied'),
    tool_call_id: z.string(),
    tool_kind: z.string().nullish(),
    reason: z.string(),
  }),
])
type ModeFrame = z.infer<typeof modeFrameSchema>
const MODE_FRAMES = new Set(['applied', 'switched', 'denied'])

/** The session's mode as this turn has said it. */
export interface ModeState {
  /** `plan`, `ask`, `auto_edit` or `auto`. */
  canonical: string
  /** The agent's own mode it is in, when known. */
  agentModeId: string | null
  /** The harness's mode the session runs in, by its id and its own name ("Manual"), when the server said. */
  modeId?: string | null
  modeName?: string
  by: string
  /** Why it is not exactly what was asked for. */
  warning?: string
}

/** Something that happened to the mode mid-turn, for an inline note where it happened (the turn's `log`). */
export type CodingNotice =
  | { kind: 'switched'; agentModeId: string; by: string }
  | { kind: 'denied'; toolId: string; toolKind?: string; reason: string }

/**
 * One thing a turn did, in the order it happened: a piece of its reply or of its thinking (the chunks between two other
 * things, joined), a call (its fields are in `tools`, by id), the plan card (where the first plan came; it shows the
 * latest), a mode notice, or a subagent it started (its own log is in the turn's `subagents`, by id), where it was
 * first seen.
 */
export type CodingLogItem =
  | { kind: 'text'; text: string }
  | { kind: 'thought'; text: string }
  | { kind: 'tool'; id: string }
  | { kind: 'plan' }
  | { kind: 'notice'; notice: CodingNotice }
  | { kind: 'subagent'; id: string }

/** A call that hands work to another agent (OpenCode's `task`, whose subagents stream nothing of their own). */
export interface Delegation {
  description?: string
  agent: string
}

/** A call, as far as the stream has said. */
export interface CodingTool {
  id: string
  kind?: string
  name?: string
  title?: string
  status?: string
  /** The statuses it has had, in order, without repeats of the one before. */
  history?: string[]
  locations?: Location[]
  args?: ArgsView
  risk?: Risk
  mcp?: McpInfo
  authorization?: Authorization
  /** Set when the call delegates to another agent: its row is a subagent's card. */
  delegation?: Delegation
  /** What a delegating call produced, as text (its report); kept for no other call. */
  output?: string
}

/** The subagent behind an approval: its id, and its title when known. */
export interface Asker {
  id: string
  title?: string
}

/** The question about a call. */
interface CodingApproval {
  hitlId: string
  toolId: string
  status: string
  options?: z.infer<typeof approvalOptionSchema>[]
  scopes?: string[]
  expiresAt?: string
  chosen?: string
  scope?: string
  note?: string
  warnings?: ApprovalWarning[]
  /** The subagent whose call it is about; absent for the turn's own. */
  subagent?: string
  askedBy?: Asker
}

/** What a `subagent` event says of one subagent; a later one replaces all of it but a missing task or report. */
export interface SubagentFacts {
  id: string
  /** The session that started it: `null` for the turn's own, else another subagent's id. */
  parentId: string | null
  /** The call that launched it, in its parent's transcript; a call no `tool` event may ever show. */
  parentToolId?: string
  title?: string
  /** What its parent says it is (Claude Code's `Explore`, `general-purpose`). */
  role?: string
  /** ACP's work state: `running`, `requires_action`, `idle`, `unknown`, or the agent's own. */
  state?: string
  /** Why an idle one stopped: `end_turn`, `cancelled`, `error`, … */
  stopReason?: string
  /** What failed, masked, when it stopped on an error. */
  error?: string
  model?: { id?: string; name?: string }
  startedAt?: string
  /** When it last went idle; absent while it works. */
  endedAt?: string
  /** How many calls it has made, as the server counts them. */
  toolCalls?: number
  /** The task it was given. */
  prompt?: string
  /** What it reported back. */
  report?: string
}

/** One of a turn's subagents: what is known of it, and its own work, logged as a turn's is. */
export interface Subagent extends SubagentFacts {
  coding: CodingState
}

/** A command the agent left running in the background, as its `task` events (or a saved reply) said. */
export interface CodingTask {
  id: string
  /** The adapter's task type: `shell`, `workflow`, … */
  kind?: string
  name?: string
  description?: string
  /** `running`, `completed`, `failed`, `stopped`, `lost`, or another word. */
  state?: string
  /** The call that started it, in its session's transcript. */
  toolCallId?: string
  /** The subagent whose session started it; `null` for the turn's own. */
  parentId?: string | null
  startedAt?: string
  endedAt?: string
}

/** The events a subagent's own log takes (the turn's own approvals map keeps its approvals). */
type SubagentActivity = Extract<CodingEvent, { kind: 'tool' | 'plan' | 'message' | 'thought' }>

export type CodingEvent =
  | { kind: 'tool'; seq?: number; subagent?: string; turnCall?: boolean; tool: CodingTool }
  | { kind: 'approval'; seq?: number; approval: CodingApproval }
  | { kind: 'plan'; seq?: number; subagent?: string; entries: PlanEntry[] }
  | { kind: 'message'; seq?: number; subagent?: string; text: string; final: boolean }
  | { kind: 'thought'; seq?: number; subagent?: string; text: string }
  | { kind: 'warning'; seq?: number; warning: CodingWarning }
  | { kind: 'error'; seq?: number; failure: CodingFailure }
  | { kind: 'changes'; seq?: number; files: FileDiff[]; removed: string[]; source?: string }
  | { kind: 'subagent'; seq?: number; facts: SubagentFacts }
  | { kind: 'task'; seq?: number; task: CodingTask }
  | { kind: 'mode'; frame: ModeFrame }

export interface CodingState {
  /** The highest `seq` folded in: the server orders a turn's events and a client drops one it has seen. */
  lastSeq: number
  tools: Record<string, CodingTool>
  /** The calls' ids in the order they first appeared (an object's key order is not that for numeric ids). */
  order: string[]
  approvals: Record<string, CodingApproval>
  /** The latest checklist, or `null` before the agent sent one. */
  plan: PlanEntry[] | null
  /**
   * The reply as it streams: every `message` chunk but the closing `final` one, which repeats them, with a paragraph
   * break where something else came between two of them, as the server joins the reply it saves (`coding/reply.rs`).
   */
  reply: string
  /** What the turn did, in order: the work log and the reply's pieces between its calls. */
  log: CodingLogItem[]
  warnings: CodingWarning[]
  /** Why the turn failed, from its `error` event; the A2A `failed` frame that follows carries only text. */
  failure: CodingFailure | null
  /** The files the turn changed, as git sees them against `HEAD`, by path, with their paths in the order first seen. */
  changes: Record<string, FileDiff>
  changeOrder: string[]
  /** What the agent thought aloud, as it said it (the latest part, if long). */
  thoughts: string
  /** The mode the turn runs in, once the server has said; `null` before (or on a path that sends none). */
  mode: ModeState | null
  /** Mode switches and refusals, in order. */
  notices: CodingNotice[]
  /**
   * The last thing the agent did: thought, wrote reply text, made or updated a call, had a call refused by the mode, or
   * one of its subagents did something (`latestSubagent` says which). What a running turn's status line says, and
   * whether a turn ended on a refusal. A later update of the refused call itself is not new work, so it leaves `denied`
   * in place.
   */
  latest: 'thought' | 'message' | 'tool' | 'denied' | 'subagent' | null
  /**
   * The turn's subagents, by id, with the order they were first seen. Only the turn's own state has them: a subagent's
   * log names the subagents it started, and those are here too.
   */
  subagents: Record<string, Subagent>
  subagentOrder: string[]
  /** The subagent that acted last, while `latest` is `subagent`. */
  latestSubagent: string | null
  /** The commands the agent (or one of its subagents) left running, by id, with the order they were first seen. */
  tasks: Record<string, CodingTask>
  taskOrder: string[]
}

export const emptyCoding = (): CodingState => ({
  lastSeq: -1,
  tools: {},
  order: [],
  approvals: {},
  plan: null,
  reply: '',
  log: [],
  warnings: [],
  failure: null,
  changes: {},
  changeOrder: [],
  thoughts: '',
  mode: null,
  notices: [],
  latest: null,
  subagents: {},
  subagentOrder: [],
  latestSubagent: null,
  tasks: {},
  taskOrder: [],
})

/** The text a call produced (its `text` blocks), cut to what a card shows; `undefined` when it produced none. */
function blocksText(blocks: readonly unknown[] | undefined): string | undefined {
  const text = (blocks ?? [])
    .flatMap((block) => {
      if (typeof block !== 'object' || block === null) return []
      const b = block as Record<string, unknown>
      return b.type === 'text' && typeof b.text === 'string' && b.text.trim() ? [b.text] : []
    })
    .join('\n\n')
  return text ? text.slice(0, tuning.MAX_SUBAGENT_TEXT_CHARS) : undefined
}

/** The subagent a stored or streamed approval question names (`question.subagent`, `{id, title}`), if any. */
export function questionAsker(question: unknown): Asker | null {
  if (typeof question !== 'object' || question === null) return null
  const r = askerSchema.safeParse((question as Record<string, unknown>).subagent)
  return r.success ? { id: r.data.id, title: r.data.title ?? undefined } : null
}

/** `d` as a coding event, or `null` for one this build does not read or cannot make sense of. */
export function parseCodingEvent(d: Record<string, unknown>): CodingEvent | null {
  if (typeof d.event === 'string' && MODE_FRAMES.has(d.event)) {
    const r = modeFrameSchema.safeParse(d)
    return r.success ? { kind: 'mode', frame: r.data } : null
  }
  // Every other event carries the envelope; a data part without it is not one of ours.
  if (typeof d.schema_version !== 'string') return null
  switch (d.event) {
    case 'tool': {
      const r = toolEventSchema.safeParse(d)
      if (!r.success) return null
      const t = r.data
      return {
        kind: 'tool',
        seq: t.seq,
        subagent: t.subagent,
        ...(t.turn_call ? { turnCall: true } : {}),
        tool: {
          id: t.tool_id,
          kind: t.tool_kind,
          name: t.tool_name,
          title: t.title,
          status: t.status,
          locations: t.locations,
          args: t.args,
          risk: t.risk,
          mcp: t.mcp,
          authorization: t.authorization,
          delegation: t.delegation
            ? { description: t.delegation.description ?? undefined, agent: t.delegation.agent }
            : undefined,
          output: blocksText(t.blocks),
        },
      }
    }
    case 'approval': {
      const r = approvalEventSchema.safeParse(d)
      if (!r.success) return null
      const a = r.data
      return {
        kind: 'approval',
        seq: a.seq,
        approval: {
          hitlId: a.hitl_id,
          toolId: a.tool_id,
          status: a.status,
          options: a.options,
          scopes: a.scopes,
          expiresAt: a.expires_at,
          chosen: a.chosen,
          scope: a.scope,
          note: a.note,
          warnings: a.warnings,
          subagent: a.subagent,
          askedBy: a.asked_by
            ? { id: a.asked_by.id, title: a.asked_by.title ?? undefined }
            : undefined,
        },
      }
    }
    case 'plan': {
      const r = planEventSchema.safeParse(d)
      return r.success
        ? { kind: 'plan', seq: r.data.seq, subagent: r.data.subagent, entries: r.data.entries }
        : null
    }
    case 'message': {
      const r = messageEventSchema.safeParse(d)
      return r.success
        ? {
            kind: 'message',
            seq: r.data.seq,
            subagent: r.data.subagent,
            text: r.data.text,
            final: r.data.final === true,
          }
        : null
    }
    case 'changes': {
      const r = changesEventSchema.safeParse(d)
      if (!r.success) return null
      const files = r.data.files.flatMap((file) => {
        const read = fileDiffSchema.safeParse(file)
        return read.success ? [read.data] : []
      })
      return {
        kind: 'changes',
        seq: r.data.seq,
        files,
        removed: r.data.removed ?? [],
        source: r.data.source,
      }
    }
    case 'thought': {
      const r = thoughtEventSchema.safeParse(d)
      return r.success
        ? { kind: 'thought', seq: r.data.seq, subagent: r.data.subagent, text: r.data.text }
        : null
    }
    case 'subagent': {
      const r = subagentEventSchema.safeParse(d)
      if (!r.success) return null
      const a = r.data
      const model = a.model && (a.model.id || a.model.name)
      return {
        kind: 'subagent',
        seq: a.seq,
        facts: {
          id: a.id,
          parentId: a.parent_id || null,
          parentToolId: a.parent_tool_id,
          title: a.title,
          role: a.role,
          state: a.state,
          stopReason: a.stop_reason,
          error: a.error,
          model: model
            ? { id: a.model?.id ?? undefined, name: a.model?.name ?? undefined }
            : undefined,
          startedAt: a.started_at,
          endedAt: a.ended_at,
          toolCalls: a.tool_calls,
          prompt: a.prompt,
          report: a.report,
        },
      }
    }
    case 'task': {
      const r = taskEventSchema.safeParse(d)
      // Claude Code's own unprompted cycle is a task too (`turn`); the server sends none, and none is listed.
      if (!r.success || r.data.kind === 'turn') return null
      const t = r.data
      return {
        kind: 'task',
        seq: t.seq,
        task: {
          id: t.id,
          kind: t.kind,
          name: t.name,
          description: t.description,
          state: t.state,
          toolCallId: t.tool_call_id,
          parentId: t.parent_id ?? t.subagent ?? null,
          startedAt: t.started_at,
          endedAt: t.ended_at,
        },
      }
    }
    case 'warning': {
      const r = warningEventSchema.safeParse(d)
      return r.success
        ? {
            kind: 'warning',
            seq: r.data.seq,
            warning: { code: r.data.code, message: r.data.message },
          }
        : null
    }
    case 'error': {
      const r = errorEventSchema.safeParse(d)
      return r.success
        ? {
            kind: 'error',
            seq: r.data.seq,
            failure: {
              code: r.data.code,
              message: r.data.message,
              retryable: r.data.retryable !== false,
            },
          }
        : null
    }
    default:
      return null
  }
}

/**
 * `prev` with the fields `next` carries laid over it: a later event changes only what it says, so a
 * field `next` leaves `undefined` keeps its earlier value. The cast is sound because `next` has the
 * required fields, which are never `undefined`.
 */
function merge<T extends object>(prev: T | undefined, next: T): T {
  const carried = Object.entries(next).filter(([, v]) => v !== undefined)
  return { ...prev, ...Object.fromEntries(carried) } as T
}

/** Statuses kept per call: a call has nine at most, and repeats of the one before are not kept. */
const HISTORY_MAX = 20

/**
 * `record[key]` only when `key` is the record's own: the keys here (a call's id, a file's path) come from
 * the agent, and `record['constructor']` is not a call it made.
 */
function own<T>(record: Record<string, T>, key: string): T | undefined {
  return Object.hasOwn(record, key) ? record[key] : undefined
}

/** Keep only what an agent-supplied `limit` allows of the notices (the newest). */
const capNotices = (notices: CodingNotice[]): CodingNotice[] =>
  notices.slice(-tuning.MAX_CODING_NOTICES)

/**
 * `log` with `item` added. A chunk of text or thinking joins the piece before it when that piece is of its kind (a
 * thought keeps only its latest part, if long). Past the log's cap only text is still taken, so the reply is never lost:
 * it joins the last piece when that is text, else starts the one piece the cap allows over it.
 */
function logged(log: CodingLogItem[], item: CodingLogItem): CodingLogItem[] {
  const last = log.at(-1)
  if ((item.kind === 'text' || item.kind === 'thought') && last?.kind === item.kind) {
    const joined = last.text + item.text
    const text = item.kind === 'thought' ? joined.slice(-tuning.MAX_THOUGHT_CHARS) : joined
    return [...log.slice(0, -1), { kind: item.kind, text }]
  }
  if (
    log.length >= tuning.MAX_CODING_LOG &&
    (item.kind !== 'text' || log.length > tuning.MAX_CODING_LOG)
  )
    return log
  return [...log, item]
}

/**
 * `s` with `sub` added and placed in its parent's log: the subagent that started it, or the turn's own when it names
 * none, or one this turn never reported (past the server's cap).
 */
function placed(s: CodingState, sub: Subagent): CodingState {
  const item: CodingLogItem = { kind: 'subagent', id: sub.id }
  const parent =
    sub.parentId && sub.parentId !== sub.id ? own(s.subagents, sub.parentId) : undefined
  const subagents = { ...s.subagents, [sub.id]: sub }
  const order = [...s.subagentOrder, sub.id]
  if (!parent) return { ...s, subagents, subagentOrder: order, log: logged(s.log, item) }
  const log = logged(parent.coding.log, item)
  return {
    ...s,
    subagents: { ...subagents, [parent.id]: { ...parent, coding: { ...parent.coding, log } } },
    subagentOrder: order,
  }
}

/** A `subagent` event: its facts replace what was known, but a task or report it doesn't repeat is kept. */
function withSubagent(s: CodingState, facts: SubagentFacts): CodingState {
  const prev = own(s.subagents, facts.id)
  if (!prev && s.subagentOrder.length >= tuning.MAX_SUBAGENTS) return s
  const sub: Subagent = {
    ...facts,
    prompt: facts.prompt ?? prev?.prompt,
    report: facts.report ?? prev?.report,
    coding: prev?.coding ?? emptyCoding(),
  }
  if (prev) return { ...s, subagents: { ...s.subagents, [sub.id]: sub } }
  // Starting a subagent is the agent's latest act: a running turn's status line says what it does now.
  return { ...placed(s, sub), latest: 'subagent', latestSubagent: sub.id }
}

/** The earlier of two instants as the server wrote them (one that doesn't parse loses to one that does). */
export function earliestAt(a: string | undefined, b: string | undefined): string | undefined {
  if (!a || !b) return a ?? b
  const [ta, tb] = [Date.parse(a), Date.parse(b)]
  if (Number.isNaN(tb)) return a
  return Number.isNaN(ta) || tb < ta ? b : a
}

/** `known` with what a later word says of the same command: its fields that it sets, its start the earliest known. */
export function laterTask(known: CodingTask | undefined, news: CodingTask): CodingTask {
  const merged = merge(known, news)
  const startedAt = earliestAt(known?.startedAt, news.startedAt)
  return startedAt === undefined ? merged : { ...merged, startedAt }
}

/** `s` with `task` merged into its commands (a new one past the cap is not tracked). */
export function withTask(s: CodingState, task: CodingTask): CodingState {
  const prev = own(s.tasks, task.id)
  if (!prev && s.taskOrder.length >= tuning.MAX_CODING_TASKS) return s
  return {
    ...s,
    tasks: { ...s.tasks, [task.id]: laterTask(prev, task) },
    taskOrder: prev ? s.taskOrder : [...s.taskOrder, task.id],
  }
}

/** A command the turn knows, by id. */
export const taskOf = (s: CodingState, id: string): CodingTask | undefined => own(s.tasks, id)

/**
 * A subagent's own message, thought, plan or call, folded into its log as the turn's own are into the turn's (its text
 * is never the turn's reply). Activity from a subagent no `subagent` event reported is still kept: it is placed under
 * the turn's own session, the only parent known.
 */
function inSubagent(s: CodingState, id: string, e: SubagentActivity): CodingState {
  const known = own(s.subagents, id)
  if (!known && s.subagentOrder.length >= tuning.MAX_SUBAGENTS) return s
  const next = known ? s : placed(s, { id, parentId: null, coding: emptyCoding() })
  const sub = own(next.subagents, id) as Subagent
  const coding = applyCoding(sub.coding, { ...e, seq: undefined, subagent: undefined })
  const acted = e.kind !== 'plan'
  return {
    ...next,
    subagents: { ...next.subagents, [id]: { ...sub, coding } },
    ...(acted ? { latest: 'subagent' as const, latestSubagent: id } : {}),
  }
}

/** Fold one event in. Returns a new object; the input is never mutated. */
export function applyCoding(s: CodingState, e: CodingEvent): CodingState {
  if (e.kind !== 'mode' && e.seq !== undefined && e.seq <= s.lastSeq) return s
  const next = e.kind === 'mode' || e.seq === undefined ? s : { ...s, lastSeq: e.seq }
  if (
    (e.kind === 'tool' || e.kind === 'plan' || e.kind === 'message' || e.kind === 'thought') &&
    e.subagent
  )
    return inSubagent(next, e.subagent, e)
  switch (e.kind) {
    case 'subagent':
      return withSubagent(next, e.facts)
    // A command is the turn's, whoever started it (its `parentId` says which subagent): never in a log.
    case 'task':
      return withTask(next, e.task)
    case 'tool': {
      const prev = own(next.tools, e.tool.id)
      // A flood of calls: stop tracking new ones rather than grow without bound.
      if (!prev && next.order.length >= tuning.MAX_CODING_TOOLS) return next
      const status = e.tool.status
      const history =
        status && status !== prev?.history?.at(-1)
          ? [...(prev?.history ?? []), status].slice(-HISTORY_MAX)
          : prev?.history
      const merged = merge(prev, e.tool)
      // Only a delegation's card shows what a call produced.
      const tool = merged.delegation ? merged : { ...merged, output: undefined }
      return {
        ...next,
        tools: { ...next.tools, [e.tool.id]: { ...tool, history } },
        order: prev ? next.order : [...next.order, e.tool.id],
        log: prev ? next.log : logged(next.log, { kind: 'tool', id: e.tool.id }),
        latest: refusedCall(next, e.tool.id) ? next.latest : 'tool',
      }
    }
    case 'approval': {
      const prev = own(next.approvals, e.approval.hitlId)
      return {
        ...next,
        approvals: { ...next.approvals, [e.approval.hitlId]: merge(prev, e.approval) },
      }
    }
    case 'plan':
      return {
        ...next,
        plan: e.entries.slice(0, tuning.MAX_PLAN_ENTRIES),
        log: next.plan === null ? logged(next.log, { kind: 'plan' }) : next.log,
      }
    // The closing answer repeats chunks already added; the turn's `completed` carries the whole reply anyway.
    case 'message': {
      if (e.final || !e.text) return next
      // Text after a call, a thought or a notice is the agent's next message: a new paragraph, not the same sentence.
      const broken = next.reply !== '' && next.log.at(-1)?.kind !== 'text'
      return {
        ...next,
        reply: `${next.reply}${broken ? '\n\n' : ''}${e.text}`,
        log: logged(next.log, { kind: 'text', text: e.text }),
        latest: 'message',
      }
    }
    case 'warning':
      return next.warnings.length >= tuning.MAX_CODING_WARNINGS
        ? next
        : { ...next, warnings: [...next.warnings, e.warning] }
    case 'error':
      return { ...next, failure: e.failure }
    case 'changes': {
      // Files replace the entries with the same path or are new; `removed` paths no longer differ from HEAD.
      let changes = next.changes
      let order = next.changeOrder
      for (const file of e.files) {
        if (!Object.hasOwn(changes, file.path)) {
          if (order.length >= tuning.MAX_CHANGED_FILES) continue
          order = [...order, file.path]
        }
        changes = { ...changes, [file.path]: e.source ? { ...file, source: e.source } : file }
      }
      if (e.removed.length) {
        const gone = new Set(e.removed)
        order = order.filter((path) => !gone.has(path))
        changes = Object.fromEntries(Object.entries(changes).filter(([path]) => !gone.has(path)))
      }
      return { ...next, changes, changeOrder: order }
    }
    case 'thought':
      return {
        ...next,
        thoughts: `${next.thoughts}${e.text}`.slice(-tuning.MAX_THOUGHT_CHARS),
        log: e.text ? logged(next.log, { kind: 'thought', text: e.text }) : next.log,
        latest: 'thought',
      }
    case 'mode': {
      const frame = e.frame
      if (frame.event === 'applied')
        return {
          ...next,
          mode: {
            canonical: frame.canonical,
            agentModeId: frame.agent_mode_id ?? null,
            modeId: frame.mode_id ?? undefined,
            modeName: frame.mode_name?.trim() || undefined,
            by: frame.by,
            warning: frame.warning,
          },
        }
      if (frame.event === 'switched') {
        const notice: CodingNotice = {
          kind: 'switched',
          agentModeId: frame.agent_mode_id,
          by: frame.by,
        }
        return {
          ...next,
          // The harness's mode name was the mode the turn started in; the agent has left it.
          mode: next.mode
            ? {
                ...next.mode,
                agentModeId: frame.agent_mode_id,
                modeName: undefined,
                by: frame.by,
              }
            : next.mode,
          notices: capNotices([...next.notices, notice]),
          log: logged(next.log, { kind: 'notice', notice }),
        }
      }
      const notice: CodingNotice = {
        kind: 'denied',
        toolId: frame.tool_call_id,
        toolKind: frame.tool_kind ?? undefined,
        reason: frame.reason,
      }
      return {
        ...next,
        notices: capNotices([...next.notices, notice]),
        log: logged(next.log, { kind: 'notice', notice }),
        latest: 'denied',
      }
    }
  }
}

/** Whether `toolId` is the call the mode just refused: its own later updates are not new work. */
function refusedCall(s: CodingState, toolId: string): boolean {
  const last = s.notices.at(-1)
  return s.latest === 'denied' && last?.kind === 'denied' && last.toolId === toolId
}

/** A call still going: not yet run, waiting for a person, or running. */
const ACTIVE_TOOL_STATUSES = new Set(['pending', 'awaiting_approval', 'approved', 'in_progress'])

/** Whether a call is still going (not yet run, waiting for a person, or running). */
export const toolGoing = (status: string | undefined): boolean =>
  ACTIVE_TOOL_STATUSES.has(status ?? '')

/** What a running turn is doing now, as far as the stream has said; `null` when it hasn't said. */
export type CodingNow =
  { kind: 'thinking' } | { kind: 'asking' } | { kind: 'tool'; tool: CodingTool } | null

/**
 * What a running turn is doing now, for its status line: thinking, waiting for a person to approve a call, or running
 * the newest call still going. Only the agent's last act counts, so a call whose end never arrived doesn't read as
 * running once the agent has moved on to thinking or writing.
 */
export function codingNow(s: CodingState): CodingNow {
  if (s.latest === 'thought') return { kind: 'thinking' }
  if (s.latest !== 'tool') return null
  const going = codingTools(s)
    .reverse()
    .find((tool) => ACTIVE_TOOL_STATUSES.has(tool.status ?? ''))
  if (!going) return null
  return going.status === 'awaiting_approval' ? { kind: 'asking' } : { kind: 'tool', tool: going }
}

/**
 * The refusal a turn ended on: the mode refused a call and the agent did nothing after it. Codex's only answer to a
 * refused call ends its turn, so this is what a turn that stops mid-sentence after a refusal looks like.
 */
export function endingRefusal(s: CodingState): Extract<CodingNotice, { kind: 'denied' }> | null {
  if (s.latest !== 'denied') return null
  const last = s.notices.at(-1)
  return last?.kind === 'denied' ? last : null
}

/** The calls, in the order they first appeared. */
export function codingTools(s: CodingState): CodingTool[] {
  return s.order.flatMap((id) => {
    const tool = own(s.tools, id)
    return tool ? [tool] : []
  })
}

/** The files the turn changed, in the order they were first seen. */
export function changedFiles(s: CodingState): FileDiff[] {
  return s.changeOrder.flatMap((path) => {
    const file = own(s.changes, path)
    return file ? [file] : []
  })
}

/** Whether the turn has said anything a person is shown: a call, a plan, a change, a thought, a mode, its reply. */
export function hasCodingContent(s: CodingState): boolean {
  return (
    s.log.length > 0 ||
    s.order.length > 0 ||
    s.plan !== null ||
    s.changeOrder.length > 0 ||
    s.thoughts !== '' ||
    s.mode !== null ||
    s.notices.length > 0 ||
    s.subagentOrder.length > 0 ||
    s.taskOrder.length > 0
  )
}

/** An approval and the call it is about, which may not have arrived (or been tracked) yet. */
export interface CodingApprovalView {
  approval: CodingApproval
  tool: CodingTool | null
  /** The subagent that asked; absent when the turn's own session did. */
  askedBy?: Asker
}

/** The subagent `id`, if the turn has it. */
export const subagentOf = (s: CodingState, id: string): Subagent | undefined => own(s.subagents, id)

/** The call `id`, the turn's own or one of its subagents' (whose ids never meet the turn's own). */
export function codingToolById(s: CodingState, id: string): CodingTool | null {
  const mine = own(s.tools, id)
  if (mine) return mine
  for (const sub of s.subagentOrder) {
    const theirs = own(s.subagents, sub)?.coding.tools
    const tool = theirs && own(theirs, id)
    if (tool) return tool
  }
  return null
}

/** Who asked an approval: the subagent it names, titled from what the turn knows of it when the approval didn't say. */
function askerOf(s: CodingState, approval: CodingApproval): Asker | undefined {
  const id = approval.askedBy?.id ?? approval.subagent
  if (!id) return undefined
  return { id, title: approval.askedBy?.title || own(s.subagents, id)?.title || undefined }
}

/** The approval the legacy `hitl` frame `hitlId` names, joined to its call; `null` if none arrived. */
export function codingApprovalFor(s: CodingState, hitlId: string): CodingApprovalView | null {
  const approval = own(s.approvals, hitlId)
  if (!approval) return null
  const askedBy = askerOf(s, approval)
  return {
    approval,
    tool: codingToolById(s, approval.toolId),
    ...(askedBy ? { askedBy } : {}),
  }
}
