/**
 * The sidebar's items (plans/feat-app-shell.md §3): one source for AppSidebar and its tests.
 * Only pages that exist get an item. Home is `/`; Status (`/status`) is reached from the footer's status row,
 * and Settings (the account's) opens from the account menu. Deploy and Builds belong to Agents (its sub-nav), so they mark it current.
 *
 * `shared` items carry the shared context (window, filters, compare) between them through
 * `pickShared` (src/app/shell/context.ts), as the old header nav did.
 */
import {
  Bot,
  CodeXml,
  Cloud,
  DollarSign,
  FlaskConical,
  Gauge,
  House,
  ListTree,
  MessageSquare,
  Network,
  Plug,
  Settings,
  SquareTerminal,
  Waypoints,
  Workflow,
  type LucideIcon,
} from 'lucide-react'
import type { AnyNavItem } from '../edition/edition'
import { copy } from './copy'

export type NavGroupId =
  'work' | 'fleet' | 'observe' | 'evals' | 'tokenops' | 'connect' | 'views' | 'org' | 'lab'

/** In display order, grouped by job; the first group has no header. */
export const NAV_GROUPS: readonly { id: NavGroupId; label: string | null }[] = [
  { id: 'work', label: null },
  { id: 'fleet', label: copy.nav.fleet },
  { id: 'observe', label: copy.nav.observe },
  { id: 'evals', label: copy.nav.evals },
  { id: 'tokenops', label: copy.nav.tokenops },
  { id: 'connect', label: copy.nav.connect },
  // EE's Custom views is its only item, so the core never draws it.
  { id: 'views', label: copy.nav.views },
  // The workspace's settings (EE inserts Access control before them).
  { id: 'org', label: copy.nav.org },
  { id: 'lab', label: copy.nav.lab },
]

export interface NavItem {
  to:
    | '/'
    | '/chat'
    | '/code'
    | '/agents'
    | '/providers'
    | '/router'
    | '/mcp'
    | '/workflows'
    | '/sessions'
    | '/flows'
    | '/evals'
    | '/tokenops'
    | '/optimization'
    | '/harnesses'
    | '/settings'
  label: string
  icon: LucideIcon
  group: NavGroupId
  shared: boolean
  /** Other pages (and their sub-routes) that belong to this item and mark it current. */
  also?: readonly string[]
}

export const NAV_ITEMS: readonly NavItem[] = [
  // Home, then Chat on its own, ahead of Fleet (user request 2026-11-05).
  { to: '/', label: copy.nav.home, icon: House, group: 'work', shared: false },
  { to: '/chat', label: copy.nav.chat, icon: MessageSquare, group: 'work', shared: false },
  // Coding sessions' one home (`/code`, `/code/<id>`), right under Chat. Hidden while the harness catalog lists none
  // (sessions off or not set up): the `_app` layout's `useCodeNavHidden`.
  { to: '/code', label: copy.nav.code, icon: CodeXml, group: 'work', shared: false },
  // plans/feat-deploy.md §3: Deploy and Builds are Agents' sub-pages (its sub-nav and "Deploy an agent").
  {
    to: '/agents',
    label: copy.nav.agents,
    icon: Bot,
    group: 'fleet',
    shared: false,
    also: ['/deploy', '/builds'],
  },
  // Coding harnesses before Workflows (user request 2026-11-06).
  {
    to: '/harnesses',
    label: copy.nav.harnesses,
    icon: SquareTerminal,
    group: 'fleet',
    shared: true,
  },
  // plans/feat-workflows.md §1: Drafts and Runs are its sub-pages (/workflows/*).
  { to: '/workflows', label: copy.nav.workflows, icon: Workflow, group: 'fleet', shared: false },
  { to: '/sessions', label: copy.nav.sessions, icon: ListTree, group: 'observe', shared: true },
  // One request's orchestration (plans/feat-flows.md F1): its own 7-day window, so it doesn't carry the shared one.
  { to: '/flows', label: copy.nav.flows, icon: Network, group: 'observe', shared: false },
  // Harness sessions → eval dataset → model comparison (docs/superpowers/specs/2026-11-23-evals-design.md).
  { to: '/evals', label: copy.nav.evals, icon: FlaskConical, group: 'evals', shared: false },
  { to: '/tokenops', label: copy.nav.monitor, icon: DollarSign, group: 'tokenops', shared: true },
  // Budgets (Control) are Enterprise only (docs/requirements/budgets.md): the item is an EE nav patch, after Optimise.
  // What context optimization saves and your settings for it (plans/feat-optimization-page.md P7, P2).
  {
    to: '/optimization',
    label: copy.nav.optimise,
    icon: Gauge,
    group: 'tokenops',
    shared: true,
    also: ['/settings/optimization'],
  },
  // What agents can call: models, then tools (plans/feat-mcp.md §1). Models in the order they are set up: connect a
  // provider, then use it in a config on the LLM router (plans/feat-llm-router.md §4).
  { to: '/providers', label: copy.nav.providers, icon: Cloud, group: 'connect', shared: false },
  { to: '/router', label: copy.nav.router, icon: Waypoints, group: 'connect', shared: false },
  { to: '/mcp', label: copy.nav.mcp, icon: Plug, group: 'connect', shared: false },
  // Workspace and Security settings; the account's own (Appearance, Password) are /account, from the account menu.
  { to: '/settings', label: copy.nav.settings, icon: Settings, group: 'org', shared: false },
]

const under = (pathname: string, to: string) =>
  pathname === to || (to !== '/' && pathname.startsWith(`${to}/`))

/**
 * The item for a pathname, including its sub-routes (`/agents/mine`, `/chat/<id>`) and the pages it owns (`/builds/<id>`
 * is Agents); Home only on `/` itself, none on `/status` or `/account` (footer rows).
 */
export function activeItem(
  pathname: string,
  items: readonly AnyNavItem[] = NAV_ITEMS,
): AnyNavItem | undefined {
  return items.find((n) => [n.to, ...(n.also ?? [])].some((to) => under(pathname, to)))
}

export const pathOf = (href: string) => href.split(/[?#]/)[0] ?? href
/** The module a path belongs to (`/chat/abc` → `chat`, `/` → ''): moves inside it don't count as "where you came from". */
export const moduleOf = (path: string) => path.split('/')[1] ?? ''

/**
 * The drill-in panel's Back target: the index in `trail` (visited hrefs, oldest first, with their search) of the newest
 * page outside the current page's module, so another chat or another Settings section never counts; -1 when the user
 * started here. Back drops the trail from that index on, like history, so Chat → Settings → Back → Back keeps going back.
 */
export function backIndex(trail: readonly string[], pathname: string): number {
  const here = moduleOf(pathname)
  return trail.findLastIndex((h) => moduleOf(pathOf(h)) !== here)
}
