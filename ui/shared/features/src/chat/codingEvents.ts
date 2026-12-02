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
 * The rest (`mode`, `changes`, and the legacy `tool_call` frame) are not read here. A call's `blocks`
 * (what it produced) are not kept: no card draws them.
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

const toolEventSchema = z.looseObject({
  event: z.literal('tool'),
  seq: lenient(z.number()),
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

const approvalEventSchema = z.looseObject({
  event: z.literal('approval'),
  seq: lenient(z.number()),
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
  entries: z.array(planEntrySchema),
})

const messageEventSchema = z.looseObject({
  event: z.literal('message'),
  seq: lenient(z.number()),
  text: z.string(),
  /** The closing answer: the text after the turn's last tool call, sent again. Absent means false. */
  final: lenient(z.boolean()),
})

const thoughtEventSchema = z.looseObject({
  event: z.literal('thought'),
  seq: lenient(z.number()),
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
}

export type CodingEvent =
  | { kind: 'tool'; seq?: number; tool: CodingTool }
  | { kind: 'approval'; seq?: number; approval: CodingApproval }
  | { kind: 'plan'; seq?: number; entries: PlanEntry[] }
  | { kind: 'message'; seq?: number; text: string; final: boolean }
  | { kind: 'thought'; seq?: number; text: string }
  | { kind: 'warning'; seq?: number; warning: CodingWarning }
  | { kind: 'error'; seq?: number; failure: CodingFailure }

export interface CodingState {
  /** The highest `seq` folded in: the server orders a turn's events and a client drops one it has seen. */
  lastSeq: number
  tools: Record<string, CodingTool>
  /** The calls' ids in the order they first appeared (an object's key order is not that for numeric ids). */
  order: string[]
  approvals: Record<string, CodingApproval>
  /** The latest checklist, or `null` before the agent sent one. */
  plan: PlanEntry[] | null
  /** The reply as it streams: every `message` chunk but the closing `final` one, which repeats them. */
  reply: string
  /** The agent's thinking: its `thought` chunks, in order. */
  thought: string
  warnings: CodingWarning[]
  /** Why the turn failed, from its `error` event; the A2A `failed` frame that follows carries only text. */
  failure: CodingFailure | null
}

export const emptyCoding = (): CodingState => ({
  lastSeq: -1,
  tools: {},
  order: [],
  approvals: {},
  plan: null,
  reply: '',
  thought: '',
  warnings: [],
  failure: null,
})

/** `d` as a coding event, or `null` for one this build does not read or cannot make sense of. */
export function parseCodingEvent(d: Record<string, unknown>): CodingEvent | null {
  switch (d.event) {
    case 'tool': {
      const r = toolEventSchema.safeParse(d)
      if (!r.success) return null
      const t = r.data
      return {
        kind: 'tool',
        seq: t.seq,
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
        },
      }
    }
    case 'plan': {
      const r = planEventSchema.safeParse(d)
      return r.success ? { kind: 'plan', seq: r.data.seq, entries: r.data.entries } : null
    }
    case 'message': {
      const r = messageEventSchema.safeParse(d)
      return r.success
        ? { kind: 'message', seq: r.data.seq, text: r.data.text, final: r.data.final === true }
        : null
    }
    case 'thought': {
      const r = thoughtEventSchema.safeParse(d)
      return r.success ? { kind: 'thought', seq: r.data.seq, text: r.data.text } : null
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

/** Fold one event in. Returns a new object; the input is never mutated. */
export function applyCoding(s: CodingState, e: CodingEvent): CodingState {
  if (e.seq !== undefined && e.seq <= s.lastSeq) return s
  const next = e.seq === undefined ? s : { ...s, lastSeq: e.seq }
  switch (e.kind) {
    case 'tool': {
      const prev = next.tools[e.tool.id]
      // A flood of calls: stop tracking new ones rather than grow without bound.
      if (!prev && next.order.length >= tuning.MAX_CODING_TOOLS) return next
      const status = e.tool.status
      const history =
        status && status !== prev?.history?.at(-1)
          ? [...(prev?.history ?? []), status].slice(-HISTORY_MAX)
          : prev?.history
      return {
        ...next,
        tools: { ...next.tools, [e.tool.id]: { ...merge(prev, e.tool), history } },
        order: prev ? next.order : [...next.order, e.tool.id],
      }
    }
    case 'approval': {
      const prev = next.approvals[e.approval.hitlId]
      return {
        ...next,
        approvals: { ...next.approvals, [e.approval.hitlId]: merge(prev, e.approval) },
      }
    }
    case 'plan':
      return { ...next, plan: e.entries.slice(0, tuning.MAX_PLAN_ENTRIES) }
    // The closing answer repeats chunks already added; the turn's `completed` carries the whole reply anyway.
    case 'message':
      return e.final || !e.text ? next : { ...next, reply: next.reply + e.text }
    case 'thought':
      return e.text ? { ...next, thought: next.thought + e.text } : next
    case 'warning':
      return next.warnings.length >= tuning.MAX_CODING_WARNINGS
        ? next
        : { ...next, warnings: [...next.warnings, e.warning] }
    case 'error':
      return { ...next, failure: e.failure }
  }
}

/** The calls, in the order they first appeared. */
export function codingTools(s: CodingState): CodingTool[] {
  return s.order.flatMap((id) => (s.tools[id] ? [s.tools[id]] : []))
}

/** An approval and the call it is about, which may not have arrived (or been tracked) yet. */
export interface CodingApprovalView {
  approval: CodingApproval
  tool: CodingTool | null
}

/** The approval the legacy `hitl` frame `hitlId` names, joined to its call; `null` if none arrived. */
export function codingApprovalFor(s: CodingState, hitlId: string): CodingApprovalView | null {
  const approval = s.approvals[hitlId]
  return approval ? { approval, tool: s.tools[approval.toolId] ?? null } : null
}
