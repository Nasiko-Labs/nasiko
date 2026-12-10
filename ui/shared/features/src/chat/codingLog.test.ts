/**
 * A coding turn's work log in words (`codingLog.ts`): paths relative to the workspace, each call's row by kind and
 * status, a group's sentence and icon, the turn in order (its messages between its calls, the thinking in a group, the
 * plan, the mode's notices and a pending approval in their places, the answer it ended on), an answered approval read as
 * its call's outcome, the reply and calls a turn was saved with, the running turn's activity and thinking, and the timer
 * row's words.
 */
import { describe, expect, it } from 'vitest'
import { applyCoding, emptyCoding, type CodingEvent, type CodingTool } from './codingEvents'
import {
  groupSentence,
  inWorkspace,
  liveActivity,
  mainKind,
  relativize,
  savedCoding,
  thoughtTail,
  toolKind,
  toolLabel,
  toolPhase,
  turnLog,
  turnTimeLabel,
  withAnswers,
} from './codingLog'
import { copy } from './copy'
import { tuning } from './tuning'
import type { ChatMessage } from './types'

const SESSION = '/workspace/s-0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d'
const fold = (events: CodingEvent[]) => events.reduce(applyCoding, emptyCoding())
const call = (id: string, over: Partial<CodingTool> = {}): CodingEvent => ({
  kind: 'tool',
  tool: { id, status: 'completed', ...over },
})
const denied = (id: string): CodingEvent => ({
  kind: 'mode',
  frame: { event: 'denied', tool_call_id: id, tool_kind: 'execute', reason: 'no' },
})
const plan: CodingEvent = {
  kind: 'plan',
  entries: [{ content: 'Fix it', status: 'in_progress', priority: 'medium' }],
}
const say = (text: string): CodingEvent => ({ kind: 'message', text, final: false })
const think = (text: string): CodingEvent => ({ kind: 'thought', text })

describe('paths, relative to the workspace', () => {
  it('drops /workspace/ and a session folder, and leaves other paths alone', () => {
    expect(inWorkspace('/workspace/src/a.ts')).toBe('src/a.ts')
    expect(inWorkspace(`${SESSION}/src/a.ts`)).toBe('src/a.ts')
    expect(inWorkspace('/workspace')).toBe('.')
    expect(inWorkspace(SESSION)).toBe('.')
    expect(inWorkspace('/workspaces/a.ts')).toBe('/workspaces/a.ts')
    expect(inWorkspace('/etc/hosts')).toBe('/etc/hosts')
    expect(inWorkspace('src/a.ts')).toBe('src/a.ts')
  })

  it('does the same for every path inside a title or a command', () => {
    expect(relativize(`cat ${SESSION}/a.txt "/workspace/b c"`)).toBe('cat a.txt "b c"')
    expect(relativize('cd /workspace && ls')).toBe('cd . && ls')
    expect(relativize('ls /workspacefoo /tmp/workspace/x')).toBe(
      'ls /workspacefoo /tmp/workspace/x',
    )
  })
})

describe('a call’s row', () => {
  const label = (over: Partial<CodingTool>) => toolLabel({ id: 'c', ...over })

  it('names a kind it knows, and calls an MCP tool or an unknown kind "other"', () => {
    expect(toolKind({ kind: 'execute' })).toBe('execute')
    expect(toolKind({ kind: 'switch_mode' })).toBe('other')
    expect(toolKind({})).toBe('other')
    expect(
      toolKind({
        kind: 'fetch',
        mcp: { server: 'Mail', tool: 'send', class: 'write', external: true, trusted: true },
      }),
    ).toBe('other')
  })

  it('reads every status as going, asking, done, failed, declined or stopped', () => {
    expect(toolPhase(undefined)).toBe('going')
    expect(['pending', 'approved', 'in_progress'].map(toolPhase)).toEqual([
      'going',
      'going',
      'going',
    ])
    expect(toolPhase('awaiting_approval')).toBe('asking')
    expect(toolPhase('completed')).toBe('done')
    expect(toolPhase('failed')).toBe('failed')
    expect(toolPhase('rejected')).toBe('declined')
    expect(['canceled', 'expired'].map(toolPhase)).toEqual(['stopped', 'stopped'])
    expect(toolPhase('constructor')).toBe('unknown')
  })

  it('says a command by its verb for where it stands', () => {
    const cmd = { kind: 'execute', args: { view: 'command' as const, cmd: 'npm test\necho done' } }
    expect(label({ ...cmd, status: 'in_progress' })).toBe('Running npm test')
    expect(label({ ...cmd, status: 'completed' })).toBe('Ran npm test')
    expect(label({ ...cmd, status: 'failed' })).toBe('Failed npm test')
    expect(label({ ...cmd, status: 'rejected' })).toBe('Declined npm test')
    expect(label({ ...cmd, status: 'canceled' })).toBe('Stopped npm test')
    expect(label({ ...cmd, status: 'awaiting_approval' })).toBe('Running npm test')
  })

  it('names files relative to the workspace, and counts the rest', () => {
    expect(
      label({ kind: 'read', status: 'completed', locations: [{ path: `${SESSION}/src/a.ts` }] }),
    ).toBe('Read src/a.ts')
    expect(
      label({
        kind: 'edit',
        status: 'in_progress',
        locations: [{ path: '/workspace/a.ts' }, { path: '/workspace/b.ts' }],
      }),
    ).toBe('Editing a.ts and 1 more')
    expect(
      label({
        kind: 'read',
        args: { view: 'paths', op: 'read', paths: [{ path: '/workspace/a.ts' }], count: 3 },
      }),
    ).toBe('Reading a.ts and 2 more')
  })

  it('says what a search looked for and where a fetch went', () => {
    expect(
      label({
        kind: 'search',
        status: 'completed',
        args: { view: 'paths', op: 'search', paths: [], count: 0, query: 'TODO' },
      }),
    ).toBe('Searched for “TODO”')
    expect(
      label({
        kind: 'fetch',
        status: 'completed',
        args: { view: 'fetch', method: 'GET', url: 'https://example.com/a' },
      }),
    ).toBe('Fetched https://example.com/a')
  })

  it('falls back on the title, without a verb its kind already says', () => {
    expect(label({ kind: 'edit', title: 'Edit /workspace/src/date.test.ts' })).toBe(
      'Editing src/date.test.ts',
    )
    expect(label({ kind: 'execute', title: 'Run npm test -- date', status: 'completed' })).toBe(
      'Ran npm test -- date',
    )
    expect(label({ kind: 'execute', title: 'pwd; ls -a', status: 'completed' })).toBe(
      'Ran pwd; ls -a',
    )
    expect(label({ title: 'send_email', status: 'completed' })).toBe('Called send_email')
    expect(label({ kind: 'read', title: 'Readme', status: 'completed' })).toBe('Read Readme')
  })

  it('says something when the stream named nothing', () => {
    expect(label({ kind: 'execute', status: 'completed' })).toBe('Ran a command')
    expect(label({ status: 'failed' })).toBe("Couldn't call a tool")
    expect(label({ kind: 'think', status: 'completed' })).toBe('Thought')
  })
})

describe('a group', () => {
  const tools = (...kinds: string[]): CodingTool[] =>
    kinds.map((kind, i) => ({ id: `c${i}`, kind, status: 'completed' }))

  it('counts its calls by kind, in the order each kind came', () => {
    expect(groupSentence(tools('read', 'read', 'execute', 'read', 'edit', 'execute'))).toBe(
      'Read 3 files, ran 2 commands, edited 1 file',
    )
    expect(groupSentence(tools('search', 'fetch', 'tool'))).toBe(
      'Ran 1 search, fetched 1 page, called 1 tool',
    )
  })

  it('takes the icon of the kind most of its calls are, the first on a tie', () => {
    expect(mainKind(tools('read', 'execute', 'execute'))).toBe('execute')
    expect(mainKind(tools('edit', 'read'))).toBe('edit')
  })
})

describe('the turn, in order', () => {
  const kinds = (events: CodingEvent[], asking?: Set<string>) =>
    turnLog(fold(events), asking).entries.map((e) =>
      e.kind === 'group'
        ? `group:${e.steps.map((step) => (step.kind === 'tool' ? step.tool.id : 'thought')).join(',')}`
        : e.kind === 'tool' || e.kind === 'approval'
          ? `${e.kind}:${e.tool.id}`
          : e.kind === 'text'
            ? `text:${e.text}`
            : e.kind,
    )

  it('groups consecutive calls and keeps a lone call a row', () => {
    expect(kinds([call('a'), call('b'), call('c')])).toEqual(['group:a,b,c'])
    expect(kinds([call('a')])).toEqual(['tool:a'])
    expect(kinds([])).toEqual([])
  })

  it('puts each message between the calls it came between, and keeps the one it ends on as its answer', () => {
    const log = turnLog(
      fold([
        say('I will check '),
        say('the workspace.'),
        call('a'),
        call('b'),
        say('I will route by alias.'),
        call('c'),
        say('Built it.'),
      ]),
    )
    expect(log.entries.map((e) => (e.kind === 'text' ? e.text : e.kind))).toEqual([
      'I will check the workspace.',
      'group',
      'I will route by alias.',
      'tool',
    ])
    expect(log.answer).toBe('Built it.')
    expect(log.placed).toBe(true)
  })

  it('has no answer while the turn stands on a call, and says when no text came at all', () => {
    const onCall = turnLog(fold([say('Running it.'), call('a')]))
    expect(onCall.answer).toBeNull()
    expect(onCall.placed).toBe(true)
    expect(turnLog(fold([call('a')])).placed).toBe(false)
  })

  it('keeps the thinking between calls in their group, and thinking elsewhere as its own row', () => {
    expect(
      kinds([think('look'), call('a'), think('then'), call('b'), say('ok'), think('hm')]),
    ).toEqual(['group:thought,a,thought,b', 'text:ok', 'thought'])
    expect(kinds([think('look'), call('a'), say('ok')])).toEqual(['thought', 'tool:a'])
  })

  it('puts the plan where it first came, breaking a group', () => {
    expect(kinds([plan, call('a'), call('b')])).toEqual(['plan', 'group:a,b'])
    expect(kinds([call('a'), call('b'), plan, call('c'), { ...plan }])).toEqual([
      'group:a,b',
      'plan',
      'tool:c',
    ])
  })

  it('puts a mode notice where it happened, breaking a group', () => {
    expect(kinds([call('a'), call('b'), denied('b'), call('c'), call('d')])).toEqual([
      'group:a,b',
      'notice',
      'group:c,d',
    ])
  })

  it('stands a call a person is asked about alone, in its place', () => {
    expect(kinds([call('a'), call('b'), call('c'), call('d')], new Set(['b']))).toEqual([
      'tool:a',
      'approval:b',
      'group:c,d',
    ])
  })
})

describe('the reply, as it streams', () => {
  it('starts a new paragraph for the message after a call or a thought, as the server saves it', () => {
    const s = fold([say('locally.'), call('a'), say("I'll route."), think('hm'), say('Built.')])
    expect(s.reply).toBe("locally.\n\nI'll route.\n\nBuilt.")
  })

  it('joins the chunks of one message as they came', () => {
    expect(fold([say('I will '), say('check.')]).reply).toBe('I will check.')
    expect(fold([think('first'), say('Hi')]).reply).toBe('Hi')
  })

  it('keeps taking text past the log’s cap, so the answer is never lost', () => {
    const flood = Array.from({ length: tuning.MAX_CODING_LOG + 5 }, (_, i) =>
      i % 2 ? say(`t${i}`) : think(`h${i}`),
    )
    const s = fold([...flood, call('late'), say('The end.')])
    expect(s.log.length).toBeLessThanOrEqual(tuning.MAX_CODING_LOG + 1)
    expect(turnLog(s).answer).toContain('The end.')
  })
})

describe('an answered approval', () => {
  const asking = fold([
    call('c1', { status: 'awaiting_approval' }),
    {
      kind: 'approval',
      approval: { hitlId: 'h1', toolId: 'c1', status: 'pending' },
    },
  ])

  it('reads as its call’s outcome before the stream says so', () => {
    expect(withAnswers(asking, { h1: 'rejected' }).tools.c1?.status).toBe('rejected')
    expect(withAnswers(asking, { h1: 'resolved' }).tools.c1?.status).toBe('approved')
    expect(withAnswers(asking, { h1: 'expired' }).tools.c1?.status).toBe('expired')
  })

  it('takes the stream’s own word on the approval, and leaves a pending one alone', () => {
    const settled = applyCoding(asking, {
      kind: 'approval',
      approval: { hitlId: 'h1', toolId: 'c1', status: 'rejected' },
    })
    expect(withAnswers(settled, {}).tools.c1?.status).toBe('rejected')
    expect(withAnswers(asking, {})).toBe(asking)
  })

  it('never overrides what the stream said the call did', () => {
    const ran = applyCoding(asking, call('c1', { status: 'completed' }))
    expect(withAnswers(ran, { h1: 'rejected' }).tools.c1?.status).toBe('completed')
  })
})

describe('the calls a reply was saved with', () => {
  const reply = (
    id: string,
    calls: unknown,
    content = 'done',
    offsets?: Record<string, unknown>,
  ): ChatMessage =>
    ({
      id,
      session_id: 's',
      role: 'assistant',
      content,
      timestamp: '2026-12-01T10:00:00Z',
      metadata: {
        coding_agent: {
          capture_policy: 'metadata_only',
          tool_calls: calls,
          ...(offsets ? { reply_offsets: offsets } : {}),
        },
      },
    }) as unknown as ChatMessage

  it('reads them back as calls, by title, kind and status', () => {
    const s = savedCoding([
      reply('m1', [
        { id: 'a', name: 'Edit src/date.test.ts', kind: 'edit', status: 'succeeded' },
        { id: 'b', name: 'Run npm test', kind: 'execute', status: 'failed' },
        { id: 'c', name: 'rm -rf build', kind: 'execute', status: 'denied' },
        { id: 'd', name: 'sleep 99', kind: 'execute', status: 'running' },
      ]),
    ])
    expect(Object.values(s?.tools ?? {}).map(toolLabel)).toEqual([
      'Edited src/date.test.ts',
      'Failed npm test',
      'Declined rm -rf build',
      'Ran sleep 99',
    ])
  })

  it('cuts the reply where each call came, so it reads back in order', () => {
    const content = 'Checking.\n\nRouting by alias.\n\nBuilt it.'
    const s = savedCoding([
      reply(
        'm1',
        [
          { id: 'a', name: 'ls', kind: 'execute', status: 'succeeded' },
          { id: 'b', name: 'go build', kind: 'execute', status: 'succeeded' },
          { id: 'c', name: 'go vet', kind: 'execute', status: 'succeeded' },
        ],
        content,
        { a: 9, b: 9, c: 28 },
      ),
    ])
    const log = turnLog(s ?? emptyCoding())
    expect(log.entries.map((e) => (e.kind === 'text' ? e.text : e.kind))).toEqual([
      'Checking.',
      'group',
      'Routing by alias.',
      'tool',
    ])
    expect(log.answer).toBe('Built it.')
  })

  it('puts a call with no place where the one before it went, and never cuts past the reply', () => {
    const s = savedCoding([
      reply(
        'm1',
        [
          { id: 'a', name: 'ls', kind: 'execute', status: 'succeeded' },
          { id: 'b', name: 'cat', kind: 'read', status: 'succeeded' },
          { id: 'c', name: 'go vet', kind: 'execute', status: 'succeeded' },
        ],
        'One. Two.',
        { a: 4, c: 999 },
      ),
    ])
    const log = turnLog(s ?? emptyCoding())
    expect(log.entries.map((e) => (e.kind === 'text' ? e.text : e.kind))).toEqual([
      'One.',
      'group',
      'Two.',
      'tool',
    ])
    expect(log.answer).toBeNull()
  })

  it('leaves a reply saved without places whole, after its calls', () => {
    const s = savedCoding([
      reply('m1', [{ id: 'a', name: 'ls', kind: 'execute', status: 'succeeded' }]),
    ])
    expect(turnLog(s ?? emptyCoding()).placed).toBe(false)
  })

  it('skips what it cannot read, and is nothing without calls', () => {
    const s = savedCoding([reply('m1', [null, { status: 'succeeded' }, { name: 'ok', status: 1 }])])
    expect(s?.order).toHaveLength(1)
    expect(savedCoding([reply('m1', 'not a list')])).toBeNull()
    expect(savedCoding([])).toBeNull()
  })
})

describe('what a running turn does now', () => {
  it('waits for a person first, then thinks, then runs its newest call, else works', () => {
    expect(liveActivity(fold([call('a', { status: 'in_progress' })]), true)).toEqual({
      kind: 'asking',
    })
    expect(liveActivity(fold([{ kind: 'thought', text: 'hmm' }]), false)).toEqual({
      kind: 'thinking',
    })
    const running = liveActivity(
      fold([call('a', { status: 'in_progress', kind: 'execute' })]),
      false,
    )
    expect(running.kind === 'tool' && running.tool.id).toBe('a')
    expect(liveActivity(emptyCoding(), false)).toEqual({ kind: 'working' })
  })

  it('shows the end of its thinking: the last lines, cut from the front, without emphasis marks', () => {
    expect(thoughtTail('**Plan**\n\none\ntwo\nthree\nfour\nfive')).toBe('two\nthree\nfour\nfive')
    const long = thoughtTail('x'.repeat(tuning.THOUGHT_TAIL_CHARS + 50))
    expect(long.startsWith('…')).toBe(true)
    expect(long).toHaveLength(tuning.THOUGHT_TAIL_CHARS + 1)
  })
})

describe('the timer row’s words', () => {
  it('says how long, in minutes and seconds', () => {
    expect(copy.coding.clock(42_400)).toBe('42s')
    expect(copy.coding.clock(83_000)).toBe('1m 23s')
    expect(copy.coding.clock(3_900_000)).toBe('1h 5m')
  })

  it('says how the turn went, with its time or without', () => {
    expect(turnTimeLabel('running', 83_000)).toBe('Working for 1m 23s')
    expect(turnTimeLabel('done', 133_000)).toBe('Worked for 2m 13s')
    expect(turnTimeLabel('stoppedHere', 42_000)).toBe('You stopped after 42s')
    expect(turnTimeLabel('stopped', 42_000)).toBe('Stopped after 42s')
    expect(turnTimeLabel('failed', 12_000)).toBe('Failed after 12s')
    expect(turnTimeLabel('done', undefined)).toBe('Worked')
    expect(turnTimeLabel('running', undefined)).toBe('Working…')
  })
})
