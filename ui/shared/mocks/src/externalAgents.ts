/**
 * External agents (nasiko-cloud-rs `oss/server/src/catalog/external*.rs`): `POST /api/agents/external`, and per agent
 * `/sync`, `/credential` (PUT, DELETE) and `/connect`. Answers use the standard envelopes: `{data}`, and
 * `{error, code}` for a refusal.
 *
 * There is no network here, so the URL stands in for the agent it would reach (any host, `https://<label>…`):
 * - a host ending in `.internal` is a private address (`400 private_address`);
 * - a URL containing `nocard` serves no card (`502 card_unreachable`), `oldproto` an A2A 0.2 card;
 * - `asleep` in the host: the card is read but its endpoint does not answer (`unreachable`);
 * - `secure` in the host: the card asks for a bearer token; `oauth`: only for OAuth 2, which Nasiko can't send.
 * The card's name is the host's first label, title-cased, plus " Agent".
 */
import { HttpResponse, http, type HttpHandler } from 'msw'
import type { AgentsState, MockAgent } from './agents'

interface Ctx {
  getAgents: () => AgentsState
  ownerId: () => string
  now: () => number
  loggedIn: () => boolean
}

interface AuthScheme {
  scheme: string
  kind: 'api_key' | 'bearer'
  header: string
}

interface Card {
  cardUrl: string
  endpoint: string
  name: string
  card: Record<string, unknown>
  auth: AuthScheme | null
  authUnsupported: string[]
  reachable: boolean
}

let seq = 0
/** Which external agents have a stored credential (the value is never kept, as the server never returns it). */
const credentials = new Set<string>()

export function resetExternalAgents() {
  credentials.clear()
}

const refusal = (status: number, code: string, error: string) =>
  HttpResponse.json({ error, code }, { status })

const title = (label: string) => label.charAt(0).toUpperCase() + label.slice(1)

const endpointKey = (endpoint: string) => {
  let h = 0
  for (const c of endpoint) h = (h * 31 + c.charCodeAt(0)) >>> 0
  return h.toString(16).padStart(8, '0').repeat(2)
}

/** The card the mock "fetches" from `raw`, or the refusal the server would send. */
function readCard(raw: unknown): Card | Response {
  let url: URL
  try {
    url = new URL(String(raw ?? '').trim())
    if (!['http:', 'https:'].includes(url.protocol)) throw new Error('scheme')
  } catch {
    return refusal(400, 'invalid_url', 'invalid url: url must be an http or https URL with a host')
  }
  if (url.hostname.endsWith('.internal'))
    return refusal(
      400,
      'private_address',
      'agent url refused: the address is private. An agent on a private address needs AGENT_ALLOW_PRIVATE_URLS=true on the server.',
    )
  if (url.href.includes('nocard'))
    return refusal(
      502,
      'card_unreachable',
      `no agent card could be read (${url.origin}/.well-known/agent.json: HTTP 404 Not Found)`,
    )
  if (url.href.includes('oldproto'))
    return refusal(
      400,
      'unsupported_protocol',
      'the card speaks A2A 0.2.5; Nasiko speaks 0.3.x and 1.x',
    )
  const label = url.hostname.split('.')[0] ?? 'remote'
  const name = `${title(label)} Agent`
  const cardUrl = url.pathname.endsWith('.json')
    ? url.href
    : `${url.origin}${url.pathname.replace(/\/$/, '')}/.well-known/agent-card.json`
  const endpoint = `${url.origin}/a2a`
  const secure = url.hostname.includes('secure')
  const oauth = url.hostname.includes('oauth')
  const card = {
    name,
    description: `An agent running at ${url.host}`,
    version: '1.0.0',
    url: endpoint,
    protocolVersion: '0.3.0',
    capabilities: { streaming: true },
    skills: [{ id: 'answer', name: 'Answer questions', description: 'Answers', tags: [] }],
    ...(secure ? { securitySchemes: { token: { type: 'http', scheme: 'bearer' } } } : {}),
    ...(oauth ? { securitySchemes: { oauth: { type: 'oauth2', flows: {} } } } : {}),
  }
  return {
    cardUrl,
    endpoint,
    name,
    card,
    auth: secure ? { scheme: 'token', kind: 'bearer', header: 'Authorization' } : null,
    authUnsupported: oauth ? ['oauth'] : [],
    reachable: !url.hostname.includes('asleep'),
  }
}

const isExternal = (a: MockAgent) => !a.deleted && a.metadata?.source === 'external'

function response(
  read: Card,
  agent: MockAgent | null,
  extra: { created: boolean; cardChanged: boolean },
) {
  return {
    agent_id: agent?.id ?? null,
    name: agent?.name ?? null,
    created: extra.created,
    status: read.reachable ? 'running' : 'unreachable',
    endpoint: read.endpoint,
    card_url: read.cardUrl,
    card_changed: extra.cardChanged,
    auth: read.auth,
    auth_unsupported: read.authUnsupported,
    credential_set: agent ? credentials.has(agent.id) : false,
    card: read.card,
  }
}

function metadataFor(read: Card): Record<string, unknown> {
  return {
    source: 'external',
    card_name: read.name,
    endpoint_key: endpointKey(read.endpoint),
    card_url: read.cardUrl,
    card_hash: endpointKey(JSON.stringify(read.card)),
    auth: read.auth,
    status_reason: null,
  }
}

const slug = (name: string) =>
  name
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-|-$/g, '')

export function externalAgentHandlers(ctx: Ctx): HttpHandler[] {
  const unauthorized = () => refusal(401, 'unauthenticated', 'a user session is required')
  /** The caller's external agent, or the refusal (`owned_external_agent`). */
  const owned = (id: unknown): MockAgent | Response => {
    const agent = ctx.getAgents().agents.find((a) => a.id === id && !a.deleted)
    if (!agent || agent.owner_id !== ctx.ownerId())
      return refusal(404, 'agent_not_found', 'agent not found')
    if (!isExternal(agent))
      return refusal(
        409,
        'not_external',
        'this route is for external agents; a deployed agent is managed through its deploy',
      )
    return agent
  }

  return [
    http.post('/api/agents/external', async ({ request }) => {
      if (!ctx.loggedIn()) return unauthorized()
      const body = (await request.json().catch(() => null)) as {
        url?: unknown
        dry_run?: unknown
      } | null
      if (!body || typeof body.url !== 'string')
        return refusal(
          422,
          'invalid_body',
          'expected {"url": string, "dry_run"?: bool}: missing field `url`',
        )
      const read = readCard(body.url)
      if (read instanceof Response) return read
      const state = ctx.getAgents()
      const key = endpointKey(read.endpoint)
      const existing =
        state.agents.find(
          (a) =>
            isExternal(a) &&
            a.owner_id === ctx.ownerId() &&
            a.metadata?.endpoint_key === key &&
            a.metadata.card_name === read.name,
        ) ?? null
      if (body.dry_run === true)
        return HttpResponse.json({
          data: response(read, existing, { created: false, cardChanged: false }),
        })
      const now = new Date(ctx.now()).toISOString()
      const status = read.reachable ? 'running' : 'unreachable'
      if (existing) {
        existing.status = status
        existing.metadata = { ...existing.metadata, ...metadataFor(read) }
        existing.updated_at = now
        return HttpResponse.json({
          data: response(read, existing, { created: false, cardChanged: false }),
        })
      }
      const taken = new Set(state.agents.filter((a) => !a.deleted).map((a) => a.name))
      const base = slug(read.name)
      const name = taken.has(base) ? `${base}-${new URL(read.endpoint).hostname}` : base
      const agent: MockAgent = {
        id: `5eed0017-0000-4000-8000-${String(seq++).padStart(12, '0')}`,
        name,
        display_name: read.name,
        description: String(read.card.description),
        owner_id: ctx.ownerId(),
        status,
        version: '1.0.0',
        tags: ['external', 'a2a'],
        skills: [{ id: 'answer', name: 'Answer questions', description: 'Answers', tags: [] }],
        capabilities: { streaming: true },
        created_at: now,
        updated_at: now,
        image: null,
        icon_url: null,
        documentation_url: null,
        is_public: false,
        harness: null,
        compress: false,
        compressSeeded: false,
        deleted: false,
        versions: [],
        deployment: null,
        secrets: [],
        userGrants: [],
        agentAcl: [],
        rollback: null,
        metadata: metadataFor(read),
        workload_kind: 'external',
      }
      // A renamed card at the same endpoint: the owner's old agent there is marked (`mark_renamed`).
      for (const old of state.agents)
        if (
          isExternal(old) &&
          old.owner_id === ctx.ownerId() &&
          old.metadata?.endpoint_key === key
        ) {
          old.status = 'unreachable'
          old.metadata = {
            ...old.metadata,
            status_reason:
              'the card at this endpoint now has another name; that is a new agent: register it',
          }
        }
      state.agents.push(agent)
      return HttpResponse.json(
        { data: response(read, agent, { created: true, cardChanged: false }) },
        { status: 201 },
      )
    }),

    http.post('/api/agents/:id/sync', async ({ params, request }) => {
      if (!ctx.loggedIn()) return unauthorized()
      const agent = owned(params.id)
      if (agent instanceof Response) return agent
      const text = await request.text()
      const body = text.trim() ? (JSON.parse(text) as { url?: string }) : {}
      const read = readCard(body.url ?? agent.metadata?.card_url)
      if (read instanceof Response) return read
      if (read.name !== agent.metadata?.card_name)
        return refusal(
          409,
          'card_name_changed',
          `the card is now named '${read.name}', not '${String(agent.metadata?.card_name)}'; a renamed card is a new agent, so register it`,
        )
      const changed = agent.metadata.card_url !== read.cardUrl
      agent.status = read.reachable ? 'running' : 'unreachable'
      agent.metadata = { ...agent.metadata, ...metadataFor(read) }
      agent.updated_at = new Date(ctx.now()).toISOString()
      return HttpResponse.json({
        data: response(read, agent, { created: false, cardChanged: changed }),
      })
    }),

    http.put('/api/agents/:id/credential', async ({ params, request }) => {
      if (!ctx.loggedIn()) return unauthorized()
      const body = (await request.json().catch(() => null)) as { value?: unknown } | null
      if (!body || typeof body.value !== 'string')
        return refusal(422, 'invalid_body', 'expected {"value": string}: missing field `value`')
      const agent = owned(params.id)
      if (agent instanceof Response) return agent
      const auth = agent.metadata?.auth as AuthScheme | null | undefined
      if (!auth)
        return refusal(
          409,
          'no_auth_scheme',
          "this agent's card declares no API-key or bearer scheme; calls go without a credential",
        )
      const value = body.value.trim()
      if (!value || value.length > 4096 || /[\r\n]/.test(value))
        return refusal(
          400,
          'invalid_credential',
          'the credential must be 1-4096 characters usable in a request header',
        )
      credentials.add(agent.id)
      return HttpResponse.json({ data: { agent_id: agent.id, auth, credential_set: true } })
    }),

    http.delete('/api/agents/:id/credential', ({ params }) => {
      if (!ctx.loggedIn()) return unauthorized()
      const agent = owned(params.id)
      if (agent instanceof Response) return agent
      const auth = agent.metadata?.auth as AuthScheme | null | undefined
      if (!auth)
        return refusal(
          409,
          'no_auth_scheme',
          "this agent's card declares no API-key or bearer scheme",
        )
      credentials.delete(agent.id)
      return HttpResponse.json({ data: { agent_id: agent.id, auth, credential_set: false } })
    }),

    // external_connect.rs: the same variables the deploy injectors write, pointed at the server's public address.
    http.post('/api/agents/:id/connect', ({ params, request }) => {
      if (!ctx.loggedIn()) return unauthorized()
      const agent = owned(params.id)
      if (agent instanceof Response) return agent
      const base = new URL(request.url).origin
      const gateway = `ngt_mock${agent.id.slice(-6)}${String(seq++).padStart(4, '0')}`
      const env: Record<string, string> = {
        ANTHROPIC_API_KEY: 'eyJhbGciOiJIUzI1NiJ9.mock-router-key',
        ANTHROPIC_BASE_URL: base,
        MCP_GATEWAY_CONNECT_URL: `${base}/api/mcp/s/${gateway}`,
        MCP_GATEWAY_TOKEN: gateway,
        MCP_GATEWAY_URL: `${base}/api/mcp`,
        OPENAI_API_KEY: 'eyJhbGciOiJIUzI1NiJ9.mock-router-key',
        OPENAI_BASE_URL: `${base}/v1`,
        OTEL_EXPORTER_OTLP_ENDPOINT: `${base}/api/otlp`,
        OTEL_EXPORTER_OTLP_HEADERS: `Authorization=Bearer%20${gateway}`,
        OTEL_EXPORTER_OTLP_PROTOCOL: 'http/protobuf',
        OTEL_SEMCONV_STABILITY_OPT_IN: 'gen_ai_latest_experimental',
        OTEL_SERVICE_NAME: agent.name,
      }
      const envFile = Object.entries(env)
        .map(([k, v]) => `${k}=${v}\n`)
        .join('')
      return HttpResponse.json({ data: { agent_id: agent.id, env, env_file: envFile } })
    }),
  ]
}
