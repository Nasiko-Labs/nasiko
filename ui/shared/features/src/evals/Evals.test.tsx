import { screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, describe, expect, it } from 'vitest'
import { configureMocks } from '@nasiko/mocks/handlers'
import { now, seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { copy } from './copy'

setupPinnedSeed()
afterEach(() => configureMocks({ seed, now, loggedIn: true, variant: null, evalsVariants: [] }))

const T = { timeout: 8000 }

describe('Evals (docs/superpowers/specs/2026-11-27-evals-redesign.md)', () => {
  it('home: builds in progress, then every eval as a cost-first card that opens its results', async () => {
    renderApp('/evals')
    expect(await screen.findByRole('heading', { name: copy.home.building }, T)).toBeInTheDocument()
    expect(screen.getByRole('link', { name: copy.home.viewProgress })).toBeInTheDocument()
    const [card] = await screen.findAllByRole(
      'link',
      { name: /Open results for nasiko-cloud-rs/ },
      T,
    )
    expect(card).toHaveTextContent(
      'GLM-5.3 solved 2 of the 3 tasks Opus solved, at 68% lower cost: $0.58 instead of $1.84.',
    )
    // No baseline re-run: the original session is what each model is compared with.
    expect(
      screen.getByText(
        /GLM-5\.3 solved this task at 70% lower cost than the original session: \$0\.11 instead of \$0\.37\./,
      ),
    ).toBeInTheDocument()
    expect(screen.getByText(/at 17% higher cost/)).toBeInTheDocument()
    // Engineers see no coverage figures and no Eval settings.
    expect(screen.queryByText(copy.coverage.routed)).toBeNull()
    expect(screen.queryByRole('link', { name: copy.settings })).toBeNull()
  })

  it('home: sort and filters live in the URL, and a filter no eval matches shows them all', async () => {
    const { data } = (await (await fetch(new URL('/api/evals', location.origin))).json()) as {
      data: { evals: { name: string; repo: string; status: string }[] }
    }
    const done = data.evals.filter((e) => e.status !== 'building')
    const repo = done.find((e) => done.some((o) => o.repo !== e.repo))!.repo
    const names = (r: string) => done.filter((e) => e.repo === r).map((e) => e.name)
    const { router } = renderApp(`/evals?repo=${encodeURIComponent(repo)}`)
    const cards = await screen.findAllByRole('link', { name: /^Open results for / }, T)
    expect(cards).toHaveLength(names(repo).length)
    await userEvent.click(screen.getByRole('radio', { name: copy.home.oldest }))
    await waitFor(() => expect(router.state.location.search).toMatchObject({ repo, sort: 'old' }))
    await router.navigate({ to: '/evals', search: { repo: 'Nasiko-Labs/no-such-repo' } })
    await waitFor(() =>
      expect(screen.getAllByRole('link', { name: /^Open results for / })).toHaveLength(done.length),
    )
  })

  it('picks sessions, builds tasks in the background, runs them, and shows the results', async () => {
    let clock = now()
    configureMocks({ now: () => clock })
    renderApp('/evals/new')
    await screen.findByRole('heading', { name: copy.pick.title }, T)
    const build = screen.getByRole('button', { name: copy.pick.build(0) })
    expect(build).toBeDisabled()
    for (const t of [
      'Recovery call drops the original request',
      'Server build failure after merge',
    ])
      await userEvent.click(screen.getByRole('checkbox', { name: copy.pick.select(t) }))
    expect(screen.getByText(/· 2 can become tasks · about 20 min to build/)).toBeInTheDocument()
    await userEvent.click(screen.getByRole('button', { name: copy.pick.build(2) }))

    // Building: stages per session; Run waits for the build.
    expect(await screen.findByText(/You can leave this page/, {}, T)).toBeInTheDocument()
    expect(screen.getByRole('button', { name: copy.build.run })).toBeDisabled()
    clock += 60_000

    // Ready: the funnel, the tasks, the models with the baseline pinned; the Run button carries its estimate.
    const run = await screen.findByRole(
      'button',
      { name: /^Run 2 tasks on 2 models · about/ },
      { timeout: 10_000 },
    )
    expect(screen.getByText('2 ready to run')).toBeInTheDocument()
    // The baseline is the original sessions, with what they cost for the ticked tasks.
    expect(screen.getByText(copy.models.originalSessions)).toBeInTheDocument()
    expect(screen.getByText(copy.models.originalFor(2))).toBeInTheDocument()
    expect(screen.getByText(copy.models.builder)).toBeInTheDocument()
    await userEvent.click(run)

    // Results: the mockup's own numbers for these tasks and models.
    expect(
      await screen.findByRole('heading', { name: copy.results.compare }, { timeout: 10_000 }),
    ).toBeInTheDocument()
    expect(await screen.findByText(copy.routing.setUp, {}, T)).toBeInTheDocument()
    const table = screen.getByRole('table', { name: copy.results.byTask })
    expect(within(table).getAllByText(copy.results.lowest).length).toBeGreaterThan(0)
    expect(within(table).getByText('Code no longer compiles')).toBeInTheDocument()

    // A model cell opens what that model did on the task.
    await userEvent.click(within(table).getAllByRole('button', { name: /’s attempt$/ })[0]!)
    expect(await screen.findByText(copy.drawer.request, {}, T)).toBeInTheDocument()
  })

  it('admins start from a scope and see coverage, schedules and Eval settings', async () => {
    configureMocks({ variant: 'evals-admin' })
    renderApp('/evals')
    expect(await screen.findByText(copy.coverage.routed, {}, T)).toBeInTheDocument()
    expect(screen.getByRole('heading', { name: copy.schedule.title })).toBeInTheDocument()
    await userEvent.click(screen.getByRole('button', { name: copy.schedule.pause }))
    expect(await screen.findByRole('button', { name: copy.schedule.resume }, T)).toBeInTheDocument()
    await userEvent.click(screen.getByRole('link', { name: copy.newEval }))
    expect(await screen.findByText(copy.admin.scopeTitle, {}, T)).toBeInTheDocument()
    await waitFor(() => expect(screen.getByText(/1,284 sessions in scope/)).toBeInTheDocument())
  })

  it('an admin with no evals of their own but the team’s sees no empty state', async () => {
    configureMocks({ evalsVariants: ['evals-empty', 'evals-admin'] })
    renderApp('/evals')
    expect(await screen.findByRole('heading', { name: copy.home.teamEvals }, T)).toBeInTheDocument()
    expect(screen.queryByText(copy.home.none)).toBeNull()
  })

  it('an admin opens someone else’s eval as they see it, and can’t run or change it', async () => {
    configureMocks({ evalsVariants: ['evals-empty', 'evals-admin'] })
    renderApp('/evals')
    // The second team eval has a run, so it opens on its results.
    const [, card] = await screen.findAllByRole('link', { name: /Open results for/ }, T)
    expect(card).toHaveTextContent(copy.home.by('Arjun Mehta'))
    await userEvent.click(card!)
    expect(await screen.findByText(copy.readOnly.banner('Arjun Mehta'), {}, T)).toBeInTheDocument()
    expect(screen.getByRole('heading', { name: copy.results.compare })).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: copy.results.testAnother })).toBeNull()
  })

  it('a team lead over the limit asks an admin instead of building', async () => {
    configureMocks({ variant: 'evals-lead' })
    renderApp('/evals/new')
    expect(await screen.findByText(copy.admin.leadLocked, {}, T)).toBeInTheDocument()
    await userEvent.click(await screen.findByRole('button', { name: copy.admin.nextSample }, T))
    expect(screen.getByText(copy.admin.overLimit('$20'))).toBeInTheDocument()
    expect(screen.getByRole('button', { name: copy.admin.requestApproval })).toBeInTheDocument()
  })

  it('says when the server has no evals routes', async () => {
    configureMocks({ variant: 'evals-absent' })
    renderApp('/evals')
    expect(await screen.findByText(copy.absent, {}, T)).toBeInTheDocument()
  })
})
