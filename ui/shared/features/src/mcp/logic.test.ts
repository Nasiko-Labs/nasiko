import { describe, expect, it } from 'vitest'
import {
  authFlowOf,
  grantKind,
  inTab,
  inView,
  isBuilding,
  matchesQuery,
  matchesTool,
  nameFromFile,
  oauthPatch,
  registerBody,
  rulesWith,
  safePopupUrl,
  serverStatus,
  stanceCounts,
  tabCounts,
  toServices,
  unusable,
  type RegisterValues,
} from './logic'
import type { Connector, ConnectorList, Toolkit } from './types'

const server = (over: Partial<Connector>): Connector => ({
  connector_id: 'c1',
  name: 'docs',
  display_name: null,
  is_active: true,
  is_owner: true,
  tool_count: 2,
  is_connected: false,
  auth_type: 'none',
  source_kind: 'external_url',
  build_status: null,
  ...over,
})
const toolkit = (over: Partial<Toolkit>): Toolkit => ({
  connector_id: 't1',
  name: 'gmail',
  display_name: 'Gmail',
  auth_flow: 'oauth',
  tool_count: 3,
  is_connected: true,
  ...over,
})

describe('MCP logic (plans/feat-mcp.md)', () => {
  it('maps a custom server auth type onto the connect flow (catalog.rs auth_flow_for)', () => {
    expect(authFlowOf('oauth2')).toBe('oauth')
    for (const t of ['bearer', 'basic', 'url_param']) expect(authFlowOf(t)).toBe('api_key')
    expect(authFlowOf('none')).toBe('none')
    expect(authFlowOf(null)).toBe('none')
  })

  it('reads build status only for uploads', () => {
    expect(serverStatus(server({ source_kind: 'uploaded_build', build_status: 'pending' }))).toBe(
      'building',
    )
    expect(serverStatus(server({ source_kind: 'uploaded_build', build_status: 'building' }))).toBe(
      'building',
    )
    expect(serverStatus(server({ source_kind: 'uploaded_build', build_status: 'failed' }))).toBe(
      'failed',
    )
    expect(
      serverStatus(
        server({ source_kind: 'uploaded_build', build_status: 'running', is_active: true }),
      ),
    ).toBe('active')
    // A registered server never carries a build state, whatever the column says.
    expect(serverStatus(server({ build_status: 'failed', is_active: false }))).toBe('inactive')
  })

  it('merges toolkits and servers into one list sorted by display name, marking shared ones', () => {
    const list: ConnectorList = {
      created_by_you: [server({ connector_id: 'a', name: 'zeta' })],
      shared_with_you: [server({ connector_id: 'b', name: 'alpha', owner_username: 'alice' })],
    }
    const all = toServices(list, [toolkit({})])
    expect(all.map((s) => s.label)).toEqual(['alpha', 'Gmail', 'zeta'])
    expect(all.find((s) => s.id === 'b')).toMatchObject({ shared: true, owner: 'alice' })
    expect(all.find((s) => s.id === 't1')).toMatchObject({ kind: 'toolkit', status: null })
  })

  it('scopes, tabs and search filter the way the legacy nav did', () => {
    const all = toServices(
      {
        created_by_you: [
          server({ connector_id: 'a', is_connected: true, description: 'Search docs' }),
        ],
        shared_with_you: [server({ connector_id: 'b', name: 'ledger' })],
      },
      [toolkit({ is_connected: false })],
    )
    expect(all.filter((s) => inView(s, 'yours')).map((s) => s.id)).toEqual(['a'])
    expect(all.filter((s) => inView(s, 'shared')).map((s) => s.id)).toEqual(['b'])
    expect(all.filter((s) => inView(s, 'toolkits')).map((s) => s.id)).toEqual(['t1'])
    expect(tabCounts(all)).toEqual({ all: 3, available: 2, connected: 1 })
    expect(all.filter((s) => inTab(s, 'connected')).map((s) => s.id)).toEqual(['a'])
    expect(all.filter((s) => matchesQuery(s, '  SEARCH ')).map((s) => s.id)).toEqual(['a'])
  })

  it('puts a built-in vendor server in its own External source, never in Yours or Shared', () => {
    const builtin = { builtin: true, official: true }
    const all = toServices(
      {
        created_by_you: [
          server({ connector_id: 'a' }),
          server({ connector_id: 'x', name: 'linear', ...builtin }),
        ],
        shared_with_you: [
          server({ connector_id: 'b', name: 'ledger', owner_username: 'alice' }),
          server({ connector_id: 'y', name: 'notion', owner_username: 'admin', ...builtin }),
        ],
      },
      [toolkit({})],
    )
    const ids = (view: Parameters<typeof inView>[1]) =>
      all.filter((s) => inView(s, view)).map((s) => s.id)
    expect(ids('yours')).toEqual(['a'])
    expect(ids('shared')).toEqual(['b'])
    expect(ids('external')).toEqual(['x', 'y'])
    expect(ids('toolkits')).toEqual(['t1'])
    expect(all.find((s) => s.id === 'x')?.builtin).toBe(true)
    expect(all.find((s) => s.id === 'a')?.builtin).toBe(false)
  })

  it('carries the private network flag onto a server card; toolkits and older servers are off', () => {
    const all = toServices(
      {
        created_by_you: [
          server({ connector_id: 'p', private_network: true }),
          server({ connector_id: 'q', private_network: false }),
          server({ connector_id: 'r' }),
        ],
        shared_with_you: [],
      },
      [toolkit({})],
    )
    const flag = (id: string) => all.find((s) => s.id === id)?.privateNetwork
    expect(flag('p')).toBe(true)
    expect(flag('q')).toBe(false)
    expect(flag('r')).toBe(false)
    expect(flag('t1')).toBe(false)
  })

  it('matches a tool on its name or description, any case; a blank filter matches all', () => {
    const tool = { name: 'get_page', description: 'Read one page as Markdown.' }
    expect(matchesTool(tool, ' GET_')).toBe(true)
    expect(matchesTool(tool, 'markdown')).toBe(true)
    expect(matchesTool(tool, 'spaces')).toBe(false)
    expect(matchesTool({ name: 'x', description: null }, '  ')).toBe(true)
  })

  it('polls only while an upload is pending or building', () => {
    expect(isBuilding(undefined)).toBe(false)
    const l = (build_status: string): ConnectorList => ({
      created_by_you: [server({ source_kind: 'uploaded_build', build_status })],
      shared_with_you: [],
    })
    expect(isBuilding(l('pending'))).toBe(true)
    expect(isBuilding(l('running'))).toBe(false)
  })

  it('lists uploads agents cannot use yet, by id', () => {
    const list: ConnectorList = {
      created_by_you: [
        server({ connector_id: 'b', source_kind: 'uploaded_build', build_status: 'building' }),
        server({ connector_id: 'f', source_kind: 'uploaded_build', build_status: 'failed' }),
        server({ connector_id: 'r', source_kind: 'uploaded_build', build_status: 'running' }),
        server({ connector_id: 'x' }),
      ],
      shared_with_you: [],
    }
    expect([...unusable(list)]).toEqual([
      ['b', 'building'],
      ['f', 'failed'],
    ])
    expect(unusable(undefined).size).toBe(0)
  })

  it('names an upload from its file the way the legacy dialog does', () => {
    expect(nameFromFile('My MCP Server (v2).zip')).toBe('my-mcp-server-v2')
    expect(nameFromFile('--weird__name.ZIP')).toBe('weird__name')
    expect(nameFromFile(`${'a'.repeat(200)}.zip`)).toHaveLength(128)
  })

  it('sends only the fields of the chosen auth type, and only non-empty ones', () => {
    const v: RegisterValues = {
      name: ' gh ',
      display_name: '',
      url: ' https://mcp.example.com/mcp ',
      auth_type: 'basic',
      credential_header_name: 'X-Key',
      basic_username: 'bot',
      basic_password: 'pw',
      oauth_client_id: 'ignored',
      oauth_client_secret: '',
      oauth_scopes: '',
      oauth_send_resource: 'auto',
      url_param_name: '',
      description: 'Tools',
    }
    expect(registerBody(v)).toEqual({
      name: 'gh',
      url: 'https://mcp.example.com/mcp',
      auth_type: 'basic',
      description: 'Tools',
      basic_username: 'bot',
      basic_password: 'pw',
    })
  })

  describe('OAuth scope and resource parameter', () => {
    const oauth: RegisterValues = {
      name: 'ent',
      display_name: '',
      url: 'https://api.example.com/mcp',
      auth_type: 'oauth2',
      credential_header_name: '',
      basic_username: '',
      basic_password: '',
      oauth_client_id: 'cid',
      oauth_client_secret: '',
      oauth_scopes: '  ',
      oauth_send_resource: 'auto',
      url_param_name: '',
      description: '',
    }

    it('omits blank scopes and Automatic', () => {
      expect(registerBody(oauth)).toEqual({
        name: 'ent',
        url: 'https://api.example.com/mcp',
        auth_type: 'oauth2',
        oauth_client_id: 'cid',
      })
    })

    it('sends trimmed scopes and a real boolean for Always and Never', () => {
      expect(
        registerBody({
          ...oauth,
          oauth_scopes: ' api://x/.default ',
          oauth_send_resource: 'never',
        }),
      ).toMatchObject({ oauth_scopes: 'api://x/.default', oauth_send_resource: false })
      expect(registerBody({ ...oauth, oauth_send_resource: 'always' })).toMatchObject({
        oauth_send_resource: true,
      })
    })

    it('drops the OAuth fields for other auth types', () => {
      const body = registerBody({
        ...oauth,
        auth_type: 'none',
        oauth_scopes: 's',
        oauth_send_resource: 'never',
      })
      expect(body).not.toHaveProperty('oauth_scopes')
      expect(body).not.toHaveProperty('oauth_send_resource')
    })

    it('patches only what changed on edit, and clears scopes with an empty string', () => {
      const initial = { oauth_scopes: 'a b', oauth_send_resource: 'auto' as const }
      expect(oauthPatch(initial, initial)).toEqual({})
      expect(oauthPatch(initial, { ...initial, oauth_scopes: '  ' })).toEqual({ oauth_scopes: '' })
      expect(oauthPatch(initial, { oauth_scopes: 'a b', oauth_send_resource: 'never' })).toEqual({
        oauth_send_resource: false,
      })
      const forced = { oauth_scopes: 'a b', oauth_send_resource: 'never' as const }
      expect(oauthPatch(forced, { ...forced, oauth_send_resource: 'auto' })).toEqual({
        oauth_send_resource: null,
      })
    })
  })

  it('re-sends the whole rule set with one stance changed (PUT /tools replaces per connector)', () => {
    const tools = [
      { name: 'a', stance: 'allow' as const },
      { name: 'b', stance: 'ask' as const },
    ]
    expect(rulesWith('c1', tools, 'a', 'block')).toEqual([
      { connector_id: 'c1', tool_pattern: 'a', stance: 'block' },
      { connector_id: 'c1', tool_pattern: 'b', stance: 'ask' },
    ])
    expect(stanceCounts(tools)).toEqual({ total: 2, allowed: 1, asks: 1 })
  })

  it('labels access reasons, folding every org path into Inherited', () => {
    expect(['owner', 'direct', 'public', 'team', 'department', 'org_unit'].map(grantKind)).toEqual([
      'owner',
      'direct',
      'public',
      'inherited',
      'inherited',
      'inherited',
    ])
  })

  it('opens OAuth pages over https (or the mock about:) only', () => {
    expect(safePopupUrl('https://auth.example.com/authorize?x=1')).toBe(
      'https://auth.example.com/authorize?x=1',
    )
    expect(safePopupUrl('about:blank#mcp-oauth')).toBe('about:blank#mcp-oauth')
    expect(safePopupUrl('http://auth.example.com')).toBeNull()
    expect(safePopupUrl('javascript:alert(1)')).toBeNull()
    expect(safePopupUrl(undefined)).toBeNull()
    expect(safePopupUrl('not a url')).toBeNull()
  })
})
