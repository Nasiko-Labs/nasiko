/**
 * `openSessionFailure`: every `POST /api/sessions` refusal (sessions/routes.rs, sessions/admission.rs) in words, with
 * where it goes and whether trying again can help.
 */
import { describe, expect, it } from 'vitest'
import { ApiError } from '@nasiko/data-access/client'
import { openSessionFailure } from './errors'

const refused = (status: number, body: unknown) =>
  new ApiError(status, body, '/api/sessions', 'refused')
const coded = (status: number, code: string, error: string) => refused(status, { error, code })
const CODEX = { id: 'codex', name: 'Codex' }

describe('openSessionFailure', () => {
  it.each([
    [
      coded(400, 'unknown_harness', 'unknown or disabled harness'),
      'unknownHarness',
      'Codex is no longer available.',
    ],
    [
      coded(403, 'harness_sessions_disabled', 'coding sessions are not enabled on this server'),
      'sessionsDisabled',
      'Coding sessions are turned off on this server.',
    ],
    [
      coded(503, 'harness_not_ready', 'coding sessions are not set up on this server'),
      'notReady',
      "Coding sessions aren't set up on this server yet.",
    ],
    [
      coded(409, 'harness_agent_name_taken', 'you already have an agent named …'),
      'agentNameTaken',
      'You already have an agent named harness-codex. Rename or delete it to start Codex sessions.',
    ],
    [
      coded(409, 'harness_agent_deleted', 'your agent for this harness was deleted …'),
      'agentDeleted',
      'Your Codex agent was deleted while the session opened. Try again.',
    ],
  ])('words %#: %s', (err, key, text) => {
    expect(openSessionFailure(err, CODEX)).toMatchObject({ key, text, field: null })
  })

  it('puts an invalid repo under the repository field, in the server’s words', () => {
    expect(
      openSessionFailure(coded(400, 'invalid_repo', 'repo host is not in the allowed list'), CODEX),
    ).toEqual({
      key: 'invalidRepo',
      text: 'repo host is not in the allowed list',
      retryable: false,
      field: 'repo',
      refetchHarnesses: false,
      unclear: false,
      status: 400,
    })
  })

  it('asks for the catalog again only for a harness that is gone, and names it', () => {
    const gone = openSessionFailure(coded(400, 'unknown_harness', 'x'), {
      id: 'claude-code',
      name: 'Claude Code',
    })
    expect(gone).toMatchObject({
      text: 'Claude Code is no longer available.',
      refetchHarnesses: true,
      retryable: false,
    })
    expect(openSessionFailure(coded(503, 'harness_not_ready', 'x'), CODEX).refetchHarnesses).toBe(
      false,
    )
  })

  it('offers trying again only where it can help', () => {
    const retryable = (err: unknown) => openSessionFailure(err, CODEX).retryable
    expect(retryable(coded(409, 'harness_agent_deleted', 'x'))).toBe(true)
    expect(retryable(coded(409, 'harness_agent_name_taken', 'x'))).toBe(false)
    expect(retryable(coded(403, 'harness_sessions_disabled', 'x'))).toBe(false)
    expect(retryable(coded(503, 'harness_not_ready', 'x'))).toBe(false)
    expect(retryable(coded(400, 'invalid_repo', 'x'))).toBe(false)
  })

  it('shows an edition’s plan refusal in the server’s words, as the deploy form does', () => {
    const limit = refused(402, {
      error: "You've reached 2 cloud agents",
      code: 'plan_agent_limit_reached',
    })
    expect(openSessionFailure(limit, CODEX)).toMatchObject({
      key: 'refused',
      text: "You've reached 2 cloud agents",
      retryable: false,
      status: 402,
    })
    const license = refused(402, {
      error: 'Creating an agent requires a license.',
      code: 'license_required',
    })
    expect(openSessionFailure(license, CODEX).text).toBe('Creating an agent requires a license.')
    // A 403 or 409 with next steps is a plan refusal too (app-core/paymentRequired.ts).
    const quota = refused(403, { error: 'Upgrade to add agents', code: 'quota', actions: [] })
    expect(openSessionFailure(quota, CODEX)).toMatchObject({
      key: 'refused',
      text: 'Upgrade to add agents',
    })
  })

  it('reads anything else as a failure worth trying again', () => {
    for (const err of [
      refused(500, { error: 'internal error', code: 'internal_error' }),
      refused(502, null),
      coded(400, 'unknown_mode', 'unknown session mode'),
      refused(403, { error: 'nope', code: 'forbidden' }),
      new TypeError('Failed to fetch'),
      undefined,
    ])
      expect(openSessionFailure(err, CODEX)).toMatchObject({
        key: 'failed',
        text: "Couldn't start the session.",
        retryable: true,
        field: null,
      })
    expect(openSessionFailure(new Error('x'), CODEX).status).toBeNull()
    expect(openSessionFailure(refused(401, null), CODEX).status).toBe(401)
  })

  it('calls an answer unclear only when the session may have opened anyway: no word, the network, a 5xx', () => {
    const unclear = (err: unknown) => openSessionFailure(err, CODEX).unclear
    expect(unclear(new TypeError('Failed to fetch'))).toBe(true)
    expect(unclear(new DOMException('deadline', 'TimeoutError'))).toBe(true)
    // apiFetch's own word for a network failure.
    expect(unclear(refused(502, null))).toBe(true)
    expect(unclear(refused(500, { error: 'internal error', code: 'internal_error' }))).toBe(true)
    // A refusal is clear: nothing was opened.
    expect(unclear(coded(503, 'harness_not_ready', 'x'))).toBe(false)
    expect(unclear(coded(400, 'unknown_mode', 'x'))).toBe(false)
    expect(unclear(refused(403, { error: 'nope', code: 'forbidden' }))).toBe(false)
    expect(unclear(refused(402, { error: 'Upgrade', code: 'plan_agent_limit_reached' }))).toBe(
      false,
    )
  })
})
