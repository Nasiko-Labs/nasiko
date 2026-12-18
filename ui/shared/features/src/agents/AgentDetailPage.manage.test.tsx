/**
 * Track C (docs/ADMIN_ACCESS_TRD_C_IMPLEMENTATION_PLAN.md §5.2): a workspace admin manages a member's agent but neither
 * chats with it nor changes its code; a superuser does all three; a member gets neither on someone else's.
 */
import { screen, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, describe, expect, it } from 'vitest'
import { configureMocks } from '@nasiko/mocks/handlers'
import { ADMIN_ID, generateHarnessSeed } from '@nasiko/mocks/seed-harness'
import { agentWhere } from '@nasiko/testing/agents'
import { now, seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { copy } from './copy'

setupPinnedSeed()
afterEach(() => {
  configureMocks({ seed, now, loggedIn: true, persona: null, superuser: null, orgAdmin: false })
})

const superusers = new Set(
  generateHarnessSeed({ anchor: new Date(now()) })
    .users.filter((u) => u.is_superuser)
    .map((u) => u.id),
)

/**
 * A running agent a workspace admin manages but may not call: a member's (not the seed admin's, not a superuser's),
 * private, not a harness. The list rows don't say whether it's public, so the admin's detail read decides.
 */
async function membersAgent() {
  configureMocks({ superuser: false, orgAdmin: true })
  const seen = new Set<string>()
  try {
    for (;;) {
      const a = await agentWhere(
        (x) =>
          x.status === 'running' &&
          x.owner_id !== ADMIN_ID &&
          !superusers.has(x.owner_id ?? '') &&
          !seen.has(x.id),
      )
      const d = (await (await fetch(`/api/agents/${a.id}`)).json()) as {
        data: { can_manage: boolean; can_invoke: boolean }
      }
      if (d.data.can_manage && !d.data.can_invoke) return a
      seen.add(a.id)
    }
  } finally {
    configureMocks({ superuser: null, orgAdmin: false })
  }
}

const asAdmin = () => configureMocks({ superuser: false, orgAdmin: true })

describe('a workspace admin on a member’s private agent', () => {
  it('manages it (Settings, lifecycle) but gets no Try it, and is told how to get access', async () => {
    const a = await membersAgent()
    asAdmin()
    renderApp(`/agents/${a.id}`)
    await screen.findByRole('heading', { level: 1 })
    expect(screen.getByRole('tab', { name: copy.tabSettings })).toBeInTheDocument()
    expect(screen.queryByRole('link', { name: new RegExp(copy.tryIt) })).toBeNull()
    expect(await screen.findByText(new RegExp(copy.manageNotInvoke))).toBeInTheDocument()
    // The note's link opens the Access tab, where the admin grants themselves access.
    await userEvent.click(screen.getByRole('button', { name: copy.tabAccess }))
    expect(screen.getByRole('tab', { name: copy.tabAccess })).toHaveAttribute(
      'aria-selected',
      'true',
    )
  })

  it('reads its versions but cannot roll back', async () => {
    const a = await membersAgent()
    asAdmin()
    renderApp(`/agents/${a.id}?tab=versions`)
    expect(await screen.findByText(copy.versionsReadOnly)).toBeInTheDocument()
    const panel = screen.getByRole('tabpanel')
    expect(within(panel).queryByRole('button', { name: /^Actions for version/ })).toBeNull()
  })

  it('does not manage a superuser’s agent', async () => {
    asAdmin()
    const a = await agentWhere((x) => superusers.has(x.owner_id ?? '') && x.owner_id !== ADMIN_ID)
    renderApp(`/agents/${a.id}`)
    await screen.findByRole('heading', { level: 1 })
    expect(screen.queryByRole('tab', { name: copy.tabSettings })).toBeNull()
  })
})

describe('the other roles on the same agent', () => {
  it('a superuser manages, chats with and changes it, with no access note', async () => {
    const a = await membersAgent()
    renderApp(`/agents/${a.id}`)
    await screen.findByRole('heading', { level: 1 })
    expect(screen.getByRole('tab', { name: copy.tabSettings })).toBeInTheDocument()
    expect(await screen.findByRole('link', { name: new RegExp(copy.tryIt) })).toBeInTheDocument()
    expect(screen.queryByText(new RegExp(copy.manageNotInvoke))).toBeNull()
  })

  it('a member neither manages it nor sees the admin note', async () => {
    const a = await membersAgent()
    configureMocks({ persona: 'sam' })
    renderApp(`/agents/${a.id}`)
    await screen.findByRole('heading', { level: 1 })
    expect(screen.queryByRole('tab', { name: copy.tabSettings })).toBeNull()
    expect(screen.queryByText(new RegExp(copy.manageNotInvoke))).toBeNull()
  })
})
