import { describe, expect, it } from 'vitest'
import { emptyTurn, reduceSseEvent, type TurnState } from './a2aReducer'
import { codingApprovalFor, codingTools } from './codingEvents'
import { tuning } from './tuning'

type Json = Record<string, unknown>

const statusFrame = (data: Json): Json => ({
  jsonrpc: '2.0',
  id: '1',
  result: { kind: 'status-update', status: { state: 'working', message: { parts: [{ data }] } } },
})

/** A normalized event as the server frames it: tagged by `event`, with its envelope. */
const wire = (seq: number, body: Json): Json =>
  statusFrame({
    schema_version: '1.0',
    seq,
    ts: '2026-11-30T09:00:00Z',
    session_id: 's1',
    turn_id: 't1',
    ...body,
  })

const feed = (frames: Json[], from: TurnState = emptyTurn()): TurnState =>
  frames.reduce(
    (s, f) => reduceSseEvent(s, { event: 'update', data: JSON.stringify(f) }).state,
    from,
  )

const tool = (seq: number, over: Json = {}): Json =>
  wire(seq, { event: 'tool', tool_id: 'call-1', ...over })

const approval = (seq: number, over: Json = {}): Json =>
  wire(seq, {
    event: 'approval',
    hitl_id: 'h1',
    tool_id: 'call-1',
    status: 'pending',
    scopes: ['once'],
    ...over,
  })

const DIFF_ARGS = {
  view: 'diff',
  diff_source: 'acp_diff',
  files: [
    {
      op: 'modify',
      path: '/workspace/a.txt',
      added: 1,
      removed: 1,
      exact: false,
      exact_reason: 'snippet_only',
      hunks: [
        {
          old_start: null,
          new_start: null,
          lines: [
            { t: 'del', s: 'old' },
            { t: 'add', s: 'new' },
          ],
        },
      ],
    },
  ],
}

describe('a harness session’s tool events', () => {
  it('tracks a call by its id', () => {
    const s = feed([
      tool(1, { tool_kind: 'edit', title: 'Edit a.txt', status: 'awaiting_approval' }),
    ])
    expect(s.coding.tools['call-1']).toMatchObject({
      id: 'call-1',
      kind: 'edit',
      title: 'Edit a.txt',
      status: 'awaiting_approval',
    })
  })

  it('a later event for the same call changes only what it carries', () => {
    const s = feed([
      tool(1, { title: 'Edit a.txt', status: 'awaiting_approval', args: DIFF_ARGS }),
      tool(2, { status: 'completed' }),
    ])
    expect(s.coding.tools['call-1']).toMatchObject({
      title: 'Edit a.txt',
      status: 'completed',
    })
    expect(s.coding.tools['call-1'].args?.view).toBe('diff')
  })

  it('reads every view of what a call will do', () => {
    const views: Json[] = [
      DIFF_ARGS,
      { view: 'command', cmd: 'make deploy', cwd: '/workspace' },
      { view: 'paths', op: 'read', paths: [{ path: '/workspace/a.txt' }], count: 1 },
      {
        view: 'fetch',
        method: 'GET',
        url: 'https://example.com',
        domain: 'example.com',
        body_preview: null,
      },
      { view: 'form', fields: [{ name: 'to', label: 'To', type: 'string', value: 'a@b.c' }] },
      { view: 'raw', input: { x: 1 } },
    ]
    for (const args of views) {
      const s = feed([tool(1, { args })])
      expect(s.coding.tools['call-1'].args?.view, JSON.stringify(args)).toBe(args.view)
    }
  })

  it('keeps the call and drops a field this build cannot read', () => {
    const s = feed([
      tool(1, {
        status: 'awaiting_approval',
        args: { view: 'telepathy', thought: 'x' },
        risk: { severity: 'catastrophic', reasons: [] },
      }),
    ])
    expect(s.coding.tools['call-1'].status).toBe('awaiting_approval')
    expect(s.coding.tools['call-1'].args).toBeUndefined()
    expect(s.coding.tools['call-1'].risk).toBeUndefined()
  })

  it('carries a risk and the facts of an MCP tool', () => {
    const s = feed([
      tool(1, {
        risk: {
          severity: 'high',
          reasons: [
            { code: 'untrusted_mcp', message: 'Nobody vouches for it.', origin: 'mcp_class' },
          ],
        },
        mcp: { server: 'Mail', tool: 'send', class: 'destructive', external: true, trusted: false },
      }),
    ])
    expect(s.coding.tools['call-1'].risk?.severity).toBe('high')
    expect(s.coding.tools['call-1'].mcp).toMatchObject({ server: 'Mail', external: true })
  })

  it('stops tracking new calls past the cap but keeps updating the ones it has', () => {
    const frames = Array.from({ length: tuning.MAX_CODING_TOOLS + 5 }, (_, i) =>
      tool(i + 1, { tool_id: `c${i}`, status: 'pending' }),
    )
    let s = feed(frames)
    expect(Object.keys(s.coding.tools)).toHaveLength(tuning.MAX_CODING_TOOLS)
    s = feed([tool(1000, { tool_id: 'c0', status: 'completed' })], s)
    expect(s.coding.tools.c0.status).toBe('completed')
    expect(s.coding.tools[`c${tuning.MAX_CODING_TOOLS + 1}`]).toBeUndefined()
  })
})

describe('everything a call carries', () => {
  it('keeps the files it touches and who decided it could run', () => {
    const s = feed([
      tool(1, {
        tool_kind: 'edit',
        locations: [{ path: '/workspace/a.txt', line: 12 }, { path: '/workspace/b.txt' }],
      }),
      tool(2, {
        authorization: {
          decision: 'allow',
          mode: 'auto_edit',
          decided_by: 'mode_gate',
          enforced: true,
        },
      }),
    ])
    const call = s.coding.tools['call-1']
    expect(call.locations).toEqual([
      { path: '/workspace/a.txt', line: 12 },
      { path: '/workspace/b.txt' },
    ])
    expect(call.authorization).toMatchObject({
      decision: 'allow',
      mode: 'auto_edit',
      enforced: true,
    })
  })

  it('remembers the statuses a call has been through, without repeating one', () => {
    const s = feed([
      tool(1, { status: 'pending' }),
      tool(2, { status: 'awaiting_approval' }),
      tool(3, { status: 'awaiting_approval' }),
      tool(4, { title: 'only a title changed' }),
      tool(5, { status: 'approved' }),
      tool(6, { status: 'in_progress' }),
      tool(7, { status: 'completed' }),
    ])
    expect(s.coding.tools['call-1'].history).toEqual([
      'pending',
      'awaiting_approval',
      'approved',
      'in_progress',
      'completed',
    ])
    expect(s.coding.tools['call-1'].status).toBe('completed')
  })

  it('lists the calls in the order they first appeared, whatever their ids look like', () => {
    const s = feed([
      tool(1, { tool_id: '20' }),
      tool(2, { tool_id: '3' }),
      tool(3, { tool_id: 'call-x' }),
      tool(4, { tool_id: '20', status: 'completed' }),
    ])
    expect(codingTools(s.coding).map((t) => t.id)).toEqual(['20', '3', 'call-x'])
  })

  it('drops a decision or a list of files it cannot read, and keeps the call', () => {
    const s = feed([
      tool(1, {
        status: 'pending',
        locations: 'nowhere',
        authorization: { decision: 'allow' },
      }),
    ])
    expect(s.coding.tools['call-1'].status).toBe('pending')
    expect(s.coding.tools['call-1'].locations).toBeUndefined()
    expect(s.coding.tools['call-1'].authorization).toBeUndefined()
  })
})

describe('a harness session’s approval events', () => {
  it('joins an approval to the call it is about', () => {
    const s = feed([
      tool(1, { status: 'awaiting_approval', args: DIFF_ARGS }),
      approval(2, { options: [{ id: 'allow', name: 'Allow once', kind: 'allow_once' }] }),
    ])
    const joined = codingApprovalFor(s.coding, 'h1')
    expect(joined?.approval).toMatchObject({ hitlId: 'h1', toolId: 'call-1', status: 'pending' })
    expect(joined?.tool?.args?.view).toBe('diff')
  })

  it('has no approval for a request it never heard of, and a null call before the call arrives', () => {
    const s = feed([approval(1)])
    expect(codingApprovalFor(s.coding, 'nope')).toBeNull()
    expect(codingApprovalFor(s.coding, 'h1')?.tool).toBeNull()
  })

  it('a settled approval keeps what the pending one said and adds the answer', () => {
    const s = feed([
      approval(1, { expires_at: '2026-11-30T10:00:00Z' }),
      approval(2, { status: 'rejected', chosen: 'reject', note: 'use cargo clean' }),
    ])
    expect(s.coding.approvals.h1).toMatchObject({
      status: 'rejected',
      chosen: 'reject',
      note: 'use cargo clean',
      expiresAt: '2026-11-30T10:00:00Z',
    })
  })

  it('carries what changed since the preview', () => {
    const s = feed([
      approval(1, {
        warnings: [
          {
            code: 'file_changed_since_preview',
            message: 'a.txt changed after this diff was made.',
            path: '/workspace/a.txt',
          },
        ],
      }),
    ])
    expect(s.coding.approvals.h1.warnings?.[0].code).toBe('file_changed_since_preview')
  })

  it('leaves the legacy hitl frame working beside it', () => {
    const s = feed([
      tool(1, { status: 'awaiting_approval' }),
      approval(2),
      statusFrame({
        type: 'hitl',
        id: 'h1',
        kind: 'tool_approval',
        question: { tool_name: 'Edit' },
      }),
    ])
    expect(s.request).toMatchObject({ id: 'h1', kind: 'tool_approval' })
    expect(codingApprovalFor(s.coding, s.request?.id ?? '')?.approval.toolId).toBe('call-1')
  })
})

describe('a harness session’s plan', () => {
  const entry = (content: string, status = 'pending', priority = 'medium') => ({
    content,
    status,
    priority,
  })

  it('is the latest list, whole', () => {
    const s = feed([
      wire(1, { event: 'plan', entries: [entry('a'), entry('b')] }),
      wire(2, {
        event: 'plan',
        entries: [entry('a', 'completed'), entry('b', 'in_progress'), entry('c')],
      }),
    ])
    expect(s.coding.plan?.map((e) => [e.content, e.status])).toEqual([
      ['a', 'completed'],
      ['b', 'in_progress'],
      ['c', 'pending'],
    ])
  })

  it('shows no plan before the agent sends one', () => {
    expect(feed([tool(1)]).coding.plan).toBeNull()
  })

  it('shows at most the cap', () => {
    const entries = Array.from({ length: tuning.MAX_PLAN_ENTRIES + 10 }, (_, i) =>
      entry(`step ${i}`),
    )
    expect(feed([wire(1, { event: 'plan', entries })]).coding.plan).toHaveLength(
      tuning.MAX_PLAN_ENTRIES,
    )
  })
})

describe('reading a harness session’s stream', () => {
  it('drops an event it has already seen, as the server says a client should after a reconnect', () => {
    const first = feed([tool(5, { status: 'in_progress' })])
    const again = feed([tool(5, { status: 'failed' }), tool(3, { status: 'failed' })], first)
    expect(again.coding.tools['call-1'].status).toBe('in_progress')
    expect(again.coding.lastSeq).toBe(5)
    expect(feed([tool(6, { status: 'completed' })], again).coding.tools['call-1'].status).toBe(
      'completed',
    )
  })

  it('reads only data parts that carry the envelope', () => {
    const s = feed([statusFrame({ event: 'tool', tool_id: 'call-1', status: 'pending' })])
    expect(s.coding.tools).toEqual({})
  })

  it('leaves the events no card draws alone', () => {
    const before = feed([tool(1, { title: 'x' })])
    const after = feed(
      [
        wire(2, { event: 'message', text: 'hello', final: true }),
        wire(3, { event: 'thought', text: 'hmm' }),
        wire(4, { event: 'mode', canonical: 'ask' }),
        wire(5, { event: 'changes', files: [], removed: [] }),
        wire(6, { event: 'warning', code: 'w', message: 'm' }),
      ],
      before,
    )
    expect(after.coding.tools).toEqual(before.coding.tools)
    expect(after.coding.plan).toBeNull()
    expect(after.badFrames).toBe(0)
  })

  it('ignores the legacy tool_call frame as before', () => {
    const s = feed([
      statusFrame({ id: 'call-1', title: 'Edit', tool_kind: 'edit', status: 'pending' }),
    ])
    expect(s.coding.tools).toEqual({})
    expect(s.steps).toEqual([])
  })

  it('a malformed event is dropped, not fatal', () => {
    const s = feed([wire(1, { event: 'tool' }), wire(2, { event: 'plan', entries: 'nope' })])
    expect(s.coding.tools).toEqual({})
    expect(s.coding.plan).toBeNull()
    expect(s.badFrames).toBe(0)
  })
})
