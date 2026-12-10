import { describe, expect, it } from 'vitest'
import { emptyTurn, reduceSseEvent, type TurnState } from './a2aReducer'
import { changedFiles, codingApprovalFor, codingTools, hasCodingContent } from './codingEvents'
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

const changed = (seq: number, files: Json[], removed: string[] = []): Json =>
  wire(seq, { event: 'changes', files, removed })
const diffFile = (path: string, added = 1, removed = 0, over: Json = {}): Json => ({
  op: 'modify',
  path,
  added,
  removed,
  exact: true,
  hunks: [{ old_start: 1, new_start: 1, lines: [{ t: 'add', s: 'x' }] }],
  ...over,
})

describe('the files a turn changed', () => {
  it('lists them in the order they were first seen', () => {
    const s = feed([
      changed(1, [diffFile('b.rs'), diffFile('a.rs')]),
      changed(2, [diffFile('c.rs')]),
    ])
    expect(changedFiles(s.coding).map((f) => f.path)).toEqual(['b.rs', 'a.rs', 'c.rs'])
  })

  it('replaces a file seen again, keeping its place', () => {
    const s = feed([
      changed(1, [diffFile('a.rs', 1), diffFile('b.rs', 2)]),
      changed(2, [diffFile('a.rs', 9)]),
    ])
    expect(changedFiles(s.coding).map((f) => [f.path, f.added])).toEqual([
      ['a.rs', 9],
      ['b.rs', 2],
    ])
  })

  it('drops a file that no longer differs from HEAD', () => {
    const s = feed([changed(1, [diffFile('a.rs'), diffFile('b.rs')]), changed(2, [], ['a.rs'])])
    expect(changedFiles(s.coding).map((f) => f.path)).toEqual(['b.rs'])
    // And it can come back.
    expect(
      changedFiles(feed([changed(3, [diffFile('a.rs')])], s).coding).map((f) => f.path),
    ).toEqual(['b.rs', 'a.rs'])
  })

  it('skips a file it cannot read and keeps the rest', () => {
    const s = feed([
      changed(1, [diffFile('a.rs'), { op: 'teleport', path: 'x' }, diffFile('b.rs')]),
    ])
    expect(changedFiles(s.coding).map((f) => f.path)).toEqual(['a.rs', 'b.rs'])
  })

  it('stops tracking new files past the cap but keeps updating the ones it has', () => {
    const files = Array.from({ length: tuning.MAX_CHANGED_FILES + 5 }, (_, i) =>
      diffFile(`f${i}.rs`),
    )
    let s = feed([changed(1, files)])
    expect(changedFiles(s.coding)).toHaveLength(tuning.MAX_CHANGED_FILES)
    s = feed([changed(2, [diffFile('f0.rs', 77)])], s)
    expect(changedFiles(s.coding)[0]?.added).toBe(77)
  })

  it('takes a path the agent chose as a path, whatever it is called', () => {
    const s = feed([
      changed(1, [diffFile('constructor'), diffFile('__proto__'), diffFile('toString')]),
    ])
    expect(changedFiles(s.coding).map((f) => f.path)).toEqual([
      'constructor',
      '__proto__',
      'toString',
    ])
  })
})

describe('what the agent thought', () => {
  it('accumulates, in order', () => {
    const s = feed([
      wire(1, { event: 'thought', text: 'First, ' }),
      wire(2, { event: 'thought', text: 'then this.' }),
    ])
    expect(s.coding.thoughts).toBe('First, then this.')
  })

  it('keeps the latest of a long one', () => {
    const s = feed([
      wire(1, { event: 'thought', text: 'a'.repeat(tuning.MAX_THOUGHT_CHARS) }),
      wire(2, { event: 'thought', text: 'END' }),
    ])
    expect(s.coding.thoughts).toHaveLength(tuning.MAX_THOUGHT_CHARS)
    expect(s.coding.thoughts.endsWith('END')).toBe(true)
  })
})

describe('the session’s mode', () => {
  // The mode frames carry no envelope: no schema_version, no seq.
  const mode = (body: Json): Json => statusFrame(body)

  it('is the one the turn started in, and why it is not what was asked', () => {
    const s = feed([
      mode({
        event: 'applied',
        canonical: 'ask',
        agent_mode_id: 'default',
        by: 'nasiko',
        warning: 'this agent allows at most ask, so auto runs as ask',
      }),
    ])
    expect(s.coding.mode).toEqual({
      canonical: 'ask',
      agentModeId: 'default',
      by: 'nasiko',
      warning: 'this agent allows at most ask, so auto runs as ask',
    })
  })

  it('is read when the agent has no mode of its own to name', () => {
    const s = feed([mode({ event: 'applied', canonical: 'plan', agent_mode_id: null, by: 'user' })])
    expect(s.coding.mode).toMatchObject({ canonical: 'plan', agentModeId: null })
  })

  it('notes a switch the agent made and follows it', () => {
    const s = feed([
      mode({ event: 'applied', canonical: 'ask', agent_mode_id: 'default', by: 'user' }),
      mode({ event: 'switched', agent_mode_id: 'acceptEdits', by: 'agent' }),
    ])
    expect(s.coding.mode).toMatchObject({
      canonical: 'ask',
      agentModeId: 'acceptEdits',
      by: 'agent',
    })
    expect(s.coding.notices).toEqual([
      { kind: 'switched', agentModeId: 'acceptEdits', by: 'agent' },
    ])
  })

  it('notes a switch even when no mode has been announced', () => {
    const s = feed([mode({ event: 'switched', agent_mode_id: 'plan', by: 'agent' })])
    expect(s.coding.mode).toBeNull()
    expect(s.coding.notices).toHaveLength(1)
  })

  it('notes a call the mode refused', () => {
    const s = feed([
      mode({
        event: 'denied',
        tool_call_id: 'c1',
        tool_kind: 'edit',
        reason: 'plan mode never edits',
      }),
      mode({ event: 'denied', tool_call_id: 'c2', tool_kind: null, reason: 'not allowed here' }),
    ])
    expect(s.coding.notices).toEqual([
      { kind: 'denied', toolId: 'c1', toolKind: 'edit', reason: 'plan mode never edits' },
      { kind: 'denied', toolId: 'c2', toolKind: undefined, reason: 'not allowed here' },
    ])
  })

  it('keeps the newest notices past the cap', () => {
    const frames = Array.from({ length: tuning.MAX_CODING_NOTICES + 5 }, (_, i) =>
      mode({ event: 'denied', tool_call_id: `c${i}`, reason: `r${i}` }),
    )
    const s = feed(frames)
    expect(s.coding.notices).toHaveLength(tuning.MAX_CODING_NOTICES)
    expect(s.coding.notices.at(-1)).toMatchObject({ toolId: `c${tuning.MAX_CODING_NOTICES + 4}` })
  })

  it('is not an enveloped event: a "mode" event with an envelope is still left alone', () => {
    const s = feed([wire(1, { event: 'mode', canonical: 'ask' })])
    expect(s.coding.mode).toBeNull()
  })

  it('drops a frame it cannot read', () => {
    const s = feed([mode({ event: 'applied' }), mode({ event: 'denied', tool_call_id: 1 })])
    expect(s.coding.mode).toBeNull()
    expect(s.coding.notices).toEqual([])
  })

  it('does not mind a mode frame arriving among numbered events', () => {
    const s = feed([
      tool(5, { status: 'pending' }),
      mode({ event: 'applied', canonical: 'auto', agent_mode_id: null, by: 'user' }),
      tool(6, { status: 'completed' }),
    ])
    expect(s.coding.tools['call-1'].status).toBe('completed')
    expect(s.coding.mode?.canonical).toBe('auto')
  })
})

describe('a call named like an object’s own property', () => {
  it('is still a call: it is listed, updated and shown once', () => {
    const s = feed([
      tool(1, { tool_id: 'constructor', status: 'pending' }),
      tool(2, { tool_id: '__proto__', status: 'pending' }),
      tool(3, { tool_id: 'constructor', status: 'completed' }),
    ])
    const calls = codingTools(s.coding)
    expect(calls.map((c) => c.id)).toEqual(['constructor', '__proto__'])
    expect(calls[0]?.status).toBe('completed')
    expect(calls[0]?.history).toEqual(['pending', 'completed'])
  })

  it('has an approval join its call by such an id', () => {
    const s = feed([
      tool(1, { tool_id: 'constructor', status: 'awaiting_approval' }),
      approval(2, { tool_id: 'constructor' }),
    ])
    expect(codingApprovalFor(s.coding, 'h1')?.tool?.id).toBe('constructor')
  })
})

describe('whether a turn has anything to show', () => {
  it('has not until it says something', () => {
    expect(hasCodingContent(feed([]).coding)).toBe(false)
  })

  it('has once it has a call, a plan, a change, a thought, a mode or a notice', () => {
    for (const frame of [
      tool(1),
      wire(1, { event: 'plan', entries: [] }),
      changed(1, [diffFile('a.rs')]),
      wire(1, { event: 'thought', text: 'hm' }),
      statusFrame({ event: 'applied', canonical: 'ask', agent_mode_id: null, by: 'nasiko' }),
      statusFrame({ event: 'denied', tool_call_id: 'c', reason: 'no' }),
    ])
      expect(hasCodingContent(feed([frame]).coding), JSON.stringify(frame)).toBe(true)
  })
})
