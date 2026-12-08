/**
 * Each tour points at elements by `data-tour` (tours.ts). A target that disappears from its page only drops a step,
 * silently, so this renders every page on the seed and checks its targets are still there.
 */
import { waitFor } from '@testing-library/react'
import { describe, expect, it } from 'vitest'
import { buildId } from '@nasiko/mocks/deploy'
import { flowsMockState, mcpMockState, workflowsMockState } from '@nasiko/mocks/handlers'
import { SHOWCASE_SESSION } from '@nasiko/mocks/spanBuilder'
import { seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { TOURS } from './tours'

setupPinnedSeed()

const PAGES: Record<string, readonly string[]> = {
  '/': [
    'app-menu',
    'nav-work',
    'nav-fleet',
    'nav-observe',
    'nav-evals',
    'nav-tokenops',
    'nav-connect',
    'nav-org',
    'tour-button',
    'overview-views',
    'overview-range',
    'overview-summary',
    'overview-needs',
    'overview-health',
    'overview-spend',
    'overview-harness-activity',
    'overview-sessions',
    'overview-saved',
    'overview-chats',
  ],
  // The village (OSS) stands where the summary does.
  '/?view=village': ['overview-views', 'overview-range', 'overview-canvas', 'overview-needs'],
  '/chat': ['chat-rail', 'chat-target', 'chat-composer'],
  '/agents': ['section-nav', 'page-actions', 'agents-toolbar', 'agents-grid'],
  '/agents/mine': ['mine-status-tabs', 'mine-table'],
  // The page opens on the hub (Overview); the facts are on the Details tab.
  [`/agents/${seed.agents[0]?.id}`]: ['agent-header', 'agent-tabs', 'agent-overview'],
  [`/agents/${seed.agents[0]?.id}?tab=details`]: ['agent-facts'],
  '/deploy': ['deploy-methods', 'deploy-upload-form', 'deploy-requirements', 'deploy-cli'],
  '/deploy?method=github': ['deploy-github'],
  '/deploy?method=registry': ['deploy-registry'],
  '/builds': ['builds-filters', 'builds-panel'],
  '/workflows': ['workflows-toolbar', 'workflows-list'],
  '/workflows/runs': ['runs-filters', 'runs-list'],
  '/router': ['router-how', 'router-configs', 'router-agent-filters', 'router-agents'],
  '/mcp': ['mcp-toolbar', 'mcp-grid'],
  '/sessions': ['sessions-toolbar', 'sessions-list'],
  [`/sessions/${SHOWCASE_SESSION}`]: [
    'session-actions',
    'session-narrative',
    'session-spans',
    'session-span-panel',
  ],
  '/flows': ['flows-filters', 'flows-charts', 'flows-table'],
  '/tokenops': ['tokenops-filters', 'tokenops-summary', 'tokenops-sections'],
  '/optimization': [
    'optimization-header',
    'optimization-lead',
    'optimization-attention',
    'optimization-by-agent',
    'optimization-senders',
    'optimization-settings',
  ],
  '/harnesses': [
    'harnesses-header',
    'harnesses-summary',
    'harnesses-cards',
    'harnesses-sessions',
    'harnesses-connect',
  ],
  '/settings': ['settings-sections', 'settings-form'],
  '/settings?section=mcp': ['settings-mcp'],
  '/settings/optimization-tiers': ['settings-tiers'],
  '/settings/secrets': ['secrets-list', 'secrets-add'],
  '/account/appearance': ['settings-sections', 'appearance-mode', 'appearance-theme'],
  '/account/password': ['password-form'],
  '/account/shortcuts': ['shortcuts-list'],
  '/status': ['status-backend'],
  '/workflows/new': ['wf-name', 'wf-plan', 'wf-steps', 'wf-save'],
}
/** Detail pages: their ids come from the mocks, built per test. */
const DETAILS: [string, () => string, readonly string[]][] = [
  // Build 3 has failed: a finished build shows its outcome.
  ['build', () => `/builds/${buildId(3)}`, ['page-actions', 'build-outcome', 'build-stages']],
  [
    'deployed workflow',
    () => `/workflows/${workflowsMockState().workflows.find((w) => w.status === 'active')?.id}`,
    ['wf-steps', 'wf-run', 'wf-danger'],
  ],
  [
    'draft workflow',
    () => `/workflows/${workflowsMockState().workflows.find((w) => w.status === 'draft')?.id}`,
    ['wf-steps', 'wf-plan', 'wf-save', 'wf-danger'],
  ],
  [
    'workflow run',
    () => {
      const run = workflowsMockState().runs.find((r) => r.outcome.kind === 'success')
      return `/workflows/${run?.maf_id}?run=${run?.id}`
    },
    ['wf-run-steps', 'wf-run-output'],
  ],
  [
    'MCP server',
    () => `/mcp/${mcpMockState().connectors.find((c) => c.name === 'docs-search')?.id}`,
    ['mcp-detail-actions', 'mcp-detail-tabs', 'mcp-detail-overview'],
  ],
  [
    'flow',
    () => `/flows/${flowsMockState().flows.find((f) => f.title?.startsWith('Refund order'))?.id}`,
    ['flow-narrative', 'flow-kpis', 'flow-view', 'flow-steps'],
  ],
]
/**
 * Only in states the seed doesn't open on: a list's Previous/Next, the empty fleet's setup card, its CLI half, its
 * "Works before your first agent" panel and the agents' empty states; the Overview's try-a-run card (after the setup
 * guide's pick); agents needing attention; the sidebar's Views group (a layer's).
 */
const CONDITIONAL = [
  'page-stepper',
  'overview-setup-guide',
  'overview-cli',
  'overview-actions',
  'overview-try-run',
  'agents-empty',
  'mine-needs',
  'nav-views',
]

const has = (target: string) => document.querySelector(`[data-tour~="${target}"]`) !== null

describe('tour targets', () => {
  it('every target is checked on some page', () => {
    const checked = new Set([
      ...Object.values(PAGES).flat(),
      ...DETAILS.flatMap(([, , targets]) => targets),
      ...CONDITIONAL,
    ])
    const targets = Object.values(TOURS)
      .flat()
      .flatMap((s) => (s.target ? [s.target] : []))
    expect(targets.filter((t) => !checked.has(t))).toEqual([])
  })

  it.each(Object.entries(PAGES))('%s has its targets', async (url, targets) => {
    renderApp(url)
    await waitFor(() => expect(targets.filter((t) => !has(t))).toEqual([]))
  })

  it.each(DETAILS)('a %s has its targets', async (_, url, targets) => {
    renderApp(url())
    await waitFor(() => expect(targets.filter((t) => !has(t))).toEqual([]))
  })
})
