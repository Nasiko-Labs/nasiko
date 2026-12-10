/**
 * Each session's one status in Code's list (`/code`) and the workspace's rail (`/code/<id>`): Needs approval, Working,
 * Failed and Finished before its sandbox's state, an unread one's title standing out, and opening a session marks what
 * it says as seen. The rule itself is tested in `status.test.ts`.
 */
import { screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, describe, expect, it } from 'vitest'
import { copy as chatCopy } from '@nasiko/features/chat/copy'
import { clearDrafts } from '@nasiko/features/chat/drafts'
import { clearChatRegistry } from '@nasiko/features/chat/registry'
import type { HitlDto } from '@nasiko/features/chat/types'
import { chatMockRequests } from '@nasiko/mocks/chatStore'
import {
  codingSessionsMockState,
  SEEDED_CODING_SESSION,
  SEEDED_CODING_TURN,
} from '@nasiko/mocks/codingSessions'
import { configureMocks } from '@nasiko/mocks/handlers'
import { now, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { copy } from './copy'

setupPinnedSeed()

afterEach(() => {
  clearChatRegistry()
  clearDrafts()
})

const url = (p: string) => new URL(p, globalThis.location.origin)
/** A minute after the page's clock (pinned): a turn that ends then ends after the list first looked. */
const LATER = now() + 60_000

/** The seeded Codex session, made on the first read. */
async function seeded() {
  configureMocks({ chatVariants: ['coding-session'] })
  await fetch(url('/api/sessions'))
}

async function seededRow() {
  renderApp('/code')
  const [row] = await screen.findAllByTestId('code-session')
  return row!
}

const statusOf = (row: HTMLElement) => within(row).findByTestId('session-status')

/** A coding agent's approval waiting in the seeded session (keyed by the session, coding/questions.rs). */
function approvalWaits() {
  const row: HitlDto = {
    id: '5eed0012-0000-4000-8000-000000000c01',
    kind: 'tool_approval',
    status: 'pending',
    resume_status: 'not_started',
    question: { kind: 'acp_tool_permission', tool_name: 'bash' },
    human_response: null,
    execution: {
      origin: 'coding_agent',
      agent_id: null,
      task_id: null,
      context_id: SEEDED_CODING_SESSION,
      chat_session_id: null,
      maf_execution_id: null,
      maf_step_index: null,
    },
    allowed_actions: ['approve', 'reject', 'cancel'],
    expires_at: new Date(LATER + 3_600_000).toISOString(),
    created_at: new Date(LATER).toISOString(),
    resolved_at: null,
  }
  chatMockRequests(SEEDED_CODING_SESSION).push(row)
}

describe('a session’s status in the list', () => {
  it('is its sandbox’s state when nothing is new', async () => {
    await seeded()
    const row = await seededRow()
    expect(within(row).getByTestId('session-state')).toHaveTextContent(chatCopy.sessionState.parked)
    expect(within(row).queryByTestId('session-status')).toBeNull()
  })

  it('needs approval before anything else, even while a turn runs', async () => {
    await seeded()
    codingSessionsMockState().setRunningTurn(SEEDED_CODING_SESSION, 'task-9')
    approvalWaits()
    const badge = await statusOf(await seededRow())
    expect(badge).toHaveAttribute('data-status', 'approval')
    expect(badge).toHaveTextContent(copy.status.approval)
    expect(badge).toHaveAttribute('title', copy.statusHint.approval)
  })

  it('is Working while a turn runs', async () => {
    await seeded()
    codingSessionsMockState().setRunningTurn(SEEDED_CODING_SESSION, 'task-9')
    const badge = await statusOf(await seededRow())
    expect(badge).toHaveTextContent(copy.status.working)
  })

  it('is Failed for a failed turn not seen yet, its title standing out', async () => {
    await seeded()
    codingSessionsMockState().endTurn(SEEDED_CODING_SESSION, 'failed', LATER)
    const row = await seededRow()
    expect(await statusOf(row)).toHaveTextContent(copy.status.failed)
    expect(within(row).getByRole('link', { name: SEEDED_CODING_TURN.user })).toHaveClass(
      'font-semibold',
    )
  })

  it('is Finished (unread) until the session is opened, then its state again', async () => {
    await seeded()
    codingSessionsMockState().endTurn(SEEDED_CODING_SESSION, 'completed', LATER)
    const { router } = renderApp('/code')
    const [row] = await screen.findAllByTestId('code-session')
    expect(await statusOf(row!)).toHaveTextContent(copy.status.finished)
    await userEvent.click(within(row!).getByRole('link', { name: SEEDED_CODING_TURN.user }))
    await screen.findByText(/three cases: UTC, a positive offset and a negative one/)
    // The open session has nothing unseen in the rail either.
    const rail = screen.getByRole('navigation', { name: copy.rail.label })
    const open = (await within(rail).findAllByTestId('code-rail-row')).find(
      (r) => r.getAttribute('aria-current') === 'page',
    )
    expect(open).toHaveTextContent(chatCopy.sessionState.parked)
    expect(open).not.toHaveTextContent(copy.status.finished)
    await router.navigate({ to: '/code', search: {} })
    const [again] = await screen.findAllByTestId('code-session')
    await waitFor(() =>
      expect(within(again!).getByTestId('session-state')).toHaveTextContent(
        chatCopy.sessionState.parked,
      ),
    )
  })
})

describe('a session’s status in the rail', () => {
  it('shows another session’s news as its dot and in words', async () => {
    await seeded()
    const res = await fetch(url('/api/sessions'), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ harness: 'claude-code' }),
    })
    const other = ((await res.json()) as { data: { session_id: string } }).data.session_id
    codingSessionsMockState().endTurn(SEEDED_CODING_SESSION, 'completed', LATER)
    renderApp(`/code/${other}`)
    const rail = await screen.findByRole('navigation', { name: copy.rail.label })
    const seededLink = await within(rail).findByRole('link', {
      name: new RegExp(SEEDED_CODING_TURN.user),
    })
    await waitFor(() => expect(seededLink).toHaveTextContent(copy.status.finished))
    expect(seededLink.querySelector('[data-status]')).toHaveAttribute('data-status', 'finished')
  })
})
