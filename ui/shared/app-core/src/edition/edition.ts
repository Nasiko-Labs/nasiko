/**
 * How an edition builds on the core (docs/lab-vs-react-migration-review.md §10.4). Pure TypeScript, no React:
 * the glue is edition-context.tsx.
 *
 * - The EDITION is fixed at build time: each edition's `src/edition.ts` names its id and its layers, and nothing
 *   checks it at run time except `useEdition()`. An OSS build contains no EE code at all (the build's leak guard).
 * - A layer changes the core only through `slots` (each has an OSS fallback in the core) and `nav` patches
 *   relative to core items; it never redeclares the item list, so a new core item shows in every edition.
 * - Capability (what this server can do right now) is still probed at run time, and only for features both
 *   editions have (the harness usage endpoint's bare vs coded 404, crash-guardian fields). A probe never stands in
 *   for the edition.
 */
import type { ComponentType, ReactNode } from 'react'
import type { TourStep } from '@nasiko/app-core/tour'
import type { NavGroupId, NavItem } from '../shell/nav'

/** 'oss' is the core's own; any other edition names itself in its own `src/edition.ts`. */
export type EditionId = string

/** What the Harnesses page may show above the individual view. OSS: only the viewer's own usage. */
interface HarnessOrgScope {
  /** The org-level page (units, landing rules, org/team rows, the breadcrumb root). */
  Page: ComponentType
}

/** A query a layer hands the core to run (from a lazy chunk, so the layer's entry code needs no query hooks). */
interface SlotQuery<T> {
  queryKey: readonly unknown[]
  queryFn: (ctx: { signal: AbortSignal }) => Promise<T>
  staleTime?: number
}

/** A level the home's scope control adds after Yours and Fleet (EE: an org unit, with its subtree). */
export interface HomeLevel {
  /** The level's id, written to `?scope=unit:<id>`. */
  id: string
  label: string
  /** Its ancestors' names and its own ("Engineering › Platform"): the accessible name, so same-named units differ. */
  path: string
  /** Nesting under its visible parent, for the picker's indent (0 = a root). */
  depth: number
}

/**
 * The home's org levels (plans/feat-agent-centric.md PR2c; eng "homeOrgScope defines { levels, filterRows, rollup }").
 * OSS: Yours and Fleet only.
 * - `levels`: the units the viewer may pick (the server already limits them: a manager's led subtrees, nothing for a
 *   member).
 * - `owners`: the users whose agents a level shows (its members, subtree included); the home keeps the rows they own.
 *   The roll-up stays the sum of those rows: there is no team budget to show (R-L10 has owner and agent budgets only).
 */
export interface HomeOrgScope<L = unknown, M = unknown> {
  levels: { query: SlotQuery<L>; list: (data: L) => readonly HomeLevel[] }
  owners: {
    query: (id: string) => SlotQuery<M>
    /** The owners, or null when the server wouldn't say (`{"available": false}`): the level reads as not visible. */
    ids: (data: M) => ReadonlySet<string> | null
    /** Owners' names, so a manager's unit groups rows by person even without the user list. */
    names: (data: M) => ReadonlyMap<string, string>
  }
}

export const homeOrgScope = <L, M>(s: HomeOrgScope<L, M>) => s as unknown as HomeOrgScope

/** A parked agent's words where a layer's plan meters compute (`useParkedWords`). */
export interface ParkedWords {
  /** The status badge, and the agent page's note title. */
  label: string
  /** The agent list's tab, which names the state alone. */
  tab: string
}

/** Who else an agent can be shared with, besides users (EE: org units). */
export interface GranteeKind {
  key: string
  label: string
  /** The Access tab section for this kind of grantee. */
  Section: ComponentType<{ agentId: string }>
}

/**
 * A tab a layer adds to an agent's detail page. It shows once `query` answers and `shown` agrees with the answer; a
 * read that fails shows it too, and the tab reports the failure itself. Build it with `agentTab()`, which pairs the
 * query's data type with `shown`.
 */
export interface AgentTab<T = unknown> {
  /** Its `?tab=` value: unique among the core's tabs and every layer's. */
  key: string
  label: string
  /**
   * The core tab it follows (e.g. `activity`), after any earlier layer tab that follows it too; the end of the list
   * when absent or that tab isn't shown.
   */
  after?: string
  /** Whether this viewer may see it at all (the core's manage-only tabs go by `canManage`). */
  visible: (agent: { canManage: boolean; isHarness: boolean }) => boolean
  /** Its probe; it gets the agent too, for a layer whose own rule goes beyond `canManage`. */
  query: (agentId: string, agent: { canManage: boolean; isHarness: boolean }) => SlotQuery<T>
  shown: (data: T) => boolean
  Tab: ComponentType<{ agentId: string }>
}

export const agentTab = <T>(t: AgentTab<T>) => t as unknown as AgentTab

/** Who else an MCP server can be shared with, besides users (EE: org units). */
interface ConnectorGranteeKind {
  key: string
  label: string
  /** The server page's Access tab section for this kind of grantee. */
  Section: ComponentType<{ connectorId: string }>
}

/** What a Settings section asks of the caller: the creator alone, or any workspace admin (`canManageUsers`). */
export type SettingsCapability = 'superuser' | 'manage_users'

/**
 * Organization settings' nav groups, by job, in the order they show: General, AI behavior, Runtime, Integrations,
 * Security, then Yours (the caller's own: Secrets and a layer's personal pages).
 */
export type SettingsGroup = 'general' | 'ai' | 'runtime' | 'integrations' | 'security' | 'personal'

/** A section a layer adds to Settings' in-page nav (EE: Single sign-on), at `/settings?section=<key>`. */
export interface SettingsSection {
  /** A later layer's section with the same key replaces this one, where it stands. */
  key: string
  label: string
  /** Which nav group it sits in. */
  group: SettingsGroup
  /** The row it follows in its group (e.g. `general`); the end of the group when absent. */
  after?: string
  /** Who may open it, matching its API's gate; `superuser` when absent. */
  requires?: SettingsCapability
  /** It draws its own page header (its words load with it). */
  Section: ComponentType
  /** The layer's own check that the section exists on this server; listed once it answers true. Always listed when absent. */
  available?: (userId: string) => SlotQuery<boolean>
}

/**
 * A layer's own personal (non-admin) settings row. Unlike
 * `SettingsSection` — which renders at `/settings?section=<key>`, a page the core redirects every non-admin
 * away from — this is a plain nav link to the layer's own dedicated route (its own file under `routes/_app/`,
 * same as the core's Chat context), so every user, admin or not, can reach it. Placed in the Yours group,
 * after Secrets: a data preference, not an Account (UI/auth) one.
 */
export interface PersonalSettingsLink {
  key: string
  label: string
  /** The layer's own route, e.g. `/settings/<name>` — not `/settings?section=`. */
  to: string
  /**
   * Its nav group: Yours (after Secrets) when absent. Another group puts it after that group's sections, and shows
   * the group to a member for it (a layer's own admin-only Registry and MCP toolkits pages, which say so).
   * Account puts it in Account settings instead (the account menu's), after Password: the layer's route is then
   * under `/account/` and renders `SettingsLayout account` (EE: Devices).
   */
  group?: SettingsGroup | 'account'
  /**
   * The link is a full page load, not an in-app move: for a page the server serves as its own document (MT:
   * `/security`, which has a stricter Content-Security-Policy than the app's).
   */
  reloadDocument?: boolean
  /** The layer's own check that the page exists on this server; the link is listed once it answers true. */
  available?: (userId: string) => SlotQuery<boolean>
}

/** A tab a layer adds to Access control, after the edition's own (MT: Invites). Its page is the layer's own route. */
export interface AccessSection {
  label: string
  /** The layer's own route, e.g. `/access/invites`; it frames itself as an Access control page. */
  to: string
}

/**
 * Sign-in methods a layer adds under /login's password form (EE: single sign-on). A method leaves the app for its
 * provider: it calls `onStart` first, then sends the browser away with `returnTo` as the path to come back to.
 * `/login` finishes that sign-in itself; a failed one comes back with `#error=<code>`, handed over as `error`.
 */
export interface LoginMethodsProps {
  returnTo: string
  onStart: () => void
  error?: string
}

/** The org-unit filter a layer can add to TokenOps (planned in EE). */
export interface OrgUnitFilterProps {
  value?: string
  onChange: (orgUnit: string | undefined) => void
}

/**
 * The product tour of a layer's own pages (EE: Access control). Matched before the core's pages; its steps load only
 * when it opens, so a layer's tour text stays out of its shell.
 */
export interface LayerTour {
  /** Remembered as seen under this id: unique across the core's tours (`features/tour/logic.ts`) and every layer's. */
  id: string
  /** The pages it covers (pathname). */
  match: RegExp
  steps: () => Promise<readonly TourStep[]>
}

/**
 * Budgets are an **Enterprise** feature end to end (docs/requirements/budgets.md, user decision 2026-10-14): the
 * feature, its queries, its mocks and its pages live in the Enterprise layer, and an OSS build contains
 * none of it. What stays in the core is this contract — the shapes the core's own surfaces render when a layer
 * fills them, exactly as `HomeLevel` is the contract for EE's org units.
 *
 * Every member is a hook or a component, and the OSS answer (`NO_BUDGETS`) is a real implementation returning
 * "off", not `null`: the core calls these unconditionally, so a nullable slot would make them conditional hooks.
 */
/** A budget that needs the viewer, as a Needs you row. */
export interface BudgetItem {
  id: string
  label: string
  /** An agent budget's agent: the row opens that agent's Budget section on its hub. */
  agentId: string | null
  crossed: number | null
  state: 'warning' | 'exceeded'
  /** Dollars over its limit, when it is. */
  over: number | null
  /** Its calls are refused right now. */
  stopped: boolean
  /** It stops calls at its limit (else it alerts only). */
  stops: boolean
  /** The day it is projected to reach its limit, before the reset. */
  runsOutOn: string | null
  resetsAt: string | null
  /** For the detail line: what period and population it counts. */
  period: 'month' | 'quarter' | 'session'
  covers: 'routed_calls' | 'all_priced'
}

/** What the Overview's fleet-health rating needs from budgets: a stopped or exceeded budget is an agent's reason. */
export interface OverviewBudgets {
  byAgent: ReadonlyMap<string, { stopped: boolean; exceeded: boolean }>
  /** Every budget read has answered (or is absent): Needs you may say "nothing needs you". */
  settled: boolean
  /** A read failed: cost reasons are incomplete, never an all-clear. */
  failed: boolean
  /** Re-run the budget reads behind this rating. */
  retry: () => void
}

/** A loading / absent / failed / present answer, the shape Needs you and the hub both take. */
export type BudgetSource<T> =
  | { state: 'loading' }
  | { state: 'absent' }
  | { state: 'failed' }
  | { state: 'ok'; value: T; incomplete?: boolean }

/** One section a layer adds to an agent's Settings tab. */
export interface AgentSettingsSection {
  key: string
  Section: ComponentType<{ agent: AgentSettingsRef }>
}

/** The agent an `agentSettingsSections` entry renders for. */
export interface AgentSettingsRef {
  id: string
  name: string
}

/** The fields the hub's Budget section needs; the core passes them rather than its own `AgentView`. */
export interface HubBudgetAgent {
  id: string
  name: string
  ownerId: string | null
  isHarness: boolean
}

export interface BudgetsSurface {
  /** The Overview's rating inputs. */
  useOverviewBudgets: (enabled: boolean) => OverviewBudgets
  /** Needs you's budget rows. */
  useBudgetNeeds: (
    me: { sub: string; is_superuser: boolean },
    enabled: boolean,
    agentLabel: (agentId: string) => string | undefined,
    shownAsAgent: (agentId: string) => boolean,
  ) => {
    value: BudgetSource<BudgetItem[]>
    retry: () => void
    /** When the rows were read, for Needs you's "checked at" line; 0 when nothing was read. */
    stamp: number
  }
  /** One agent's budget for the hub's Needs you (`null` level: the budget needs nothing). */
  useAgentBudgetNeed: (
    agent: { id: string; ownerId: string; isHarness: boolean },
    me: { sub: string; is_superuser: boolean } | undefined,
  ) => {
    state: BudgetSource<{ level: 'action' | 'watch' | null; sentence: string }>
    retry: () => void
  }
  /**
   * TokenOps' "Budgets →" link beside Month-end at pace. A component, not a boolean: the core cannot type a link
   * to `/budgets`, a route only the EE build has.
   */
  OpenLink: ComponentType | null
  /** Needs you's "Open budgets" action on a budget row that names no agent. Same reason as `OpenLink`. */
  NeedsLink: ComponentType<{ label: string; ariaLabel: string }> | null
  /**
   * Sidebar paths to hide right now. OSS has no budgets item at all, so `[]`; EE hides `/budgets` while its
   * availability probe is out, fails, or says this server has none. The core never names the path.
   */
  useNavHidden: () => readonly string[]
  /**
   * Home's Budget burn panel, which leads the chart band. A hook, not a component: the band also needs to know the
   * panel is still loading, so it can hold its row and withhold Over time rather than swap mid-look.
   */
  useHomePanel: (args: {
    /** `fleet`, `yours`, or `unit:<id>`; null while the scope is still resolving. */
    scope: string | null
    meSub: string
    isSuperuser: boolean
    /** The picked unit's name, when the scope is a unit. */
    unitLabel: string | null
  }) => { node: ReactNode; pending: boolean }
  /** The agent hub's Budget section. */
  HubSection: ComponentType<{ agent: HubBudgetAgent }> | null
  /**
   * The session ledger's per-turn budgets (the AH-8 preview). The core owns the ledger's sticky bar and table, so
   * the layer hands back the three pieces they need rather than rendering them: the per-turn running share for the
   * table's column, the headline for the bar, and the panel below.
   */
  useLedgerBudgets: (
    sessionId: string,
    enabled: boolean,
  ) => { shares: Map<string, number> | null; headline: ReactNode; panel: ReactNode }
  /** The session ledger's budget. */
  LedgerSection: ComponentType<{
    sessionId: string
    title: string
    /** The session is one of the viewer's own chats. */
    ownSession: boolean
  }> | null
  /**
   * The Overview's first run (no agents yet): a full-width strip under the hero about the viewer's spending limit, set
   * before anything runs. The layer renders nothing on a server without budgets.
   */
  FirstRunStrip: ComponentType | null
  /** Whether the LLM router page lists a Budgets tab (the layer's own availability probe). */
  useRouterTab: () => boolean
  /** The Budgets tab's content, rendered inside the router page's `TabsContent`. */
  RouterTab: ComponentType<{
    agents: readonly { id: string; name: string }[]
    agentName: (agentId: string) => string | undefined
    announce: (message: string) => void
    /** The page's other reads have settled, so `#router-budgets` can scroll to its final position. */
    pageReady: boolean
  }> | null
  /**
   * Whether this viewer is refused the whole budgets surface outright — a plan decision, not a role one (MT: the
   * shared Free plane, where nobody is ever an org admin, so nobody could ever satisfy the owner-budget write rule).
   * `/budgets` shows `BlockedPage` instead of the real page when this is true; EE and OSS never block.
   */
  useBlocked: () => boolean
  /** What `/budgets` shows instead, while `useBlocked` is true. `null` where nothing ever blocks (EE, OSS). */
  BlockedPage: ComponentType | null
}

const NO_BUDGET_SOURCE = { state: 'absent' } as const
const NO_PATHS: readonly string[] = []
const NO_PANEL = { node: null, pending: false }
const NO_LEDGER_BUDGETS = { shares: null, headline: null, panel: null }
const NO_RETRY = () => {}
/** The OSS answer: budgets do not exist in this build, so every surface is off and nothing is ever read. */
export const NO_BUDGETS: BudgetsSurface = {
  useOverviewBudgets: () => ({
    byAgent: new Map(),
    settled: true,
    failed: false,
    retry: NO_RETRY,
  }),
  useBudgetNeeds: () => ({ value: NO_BUDGET_SOURCE, retry: NO_RETRY, stamp: 0 }),
  useAgentBudgetNeed: () => ({ state: NO_BUDGET_SOURCE, retry: NO_RETRY }),
  OpenLink: null,
  NeedsLink: null,
  useNavHidden: () => NO_PATHS,
  HubSection: null,
  LedgerSection: null,
  useHomePanel: () => NO_PANEL,
  useLedgerBudgets: () => NO_LEDGER_BUDGETS,
  useRouterTab: () => false,
  RouterTab: null,
  FirstRunStrip: null,
  useBlocked: () => false,
  BlockedPage: null,
}

/** Every slot has an OSS fallback in the core; a slot is added in the PR whose layer first fills it. */
/** What a chat turn's failure card says when a layer recognises the failure as a refusal. */
export interface ChatRefusal {
  problem: string
  cause: string
  action: string
  /** The server's own words, shown under Details in place of the raw failure text. */
  detail: string
  /** Running again may work (the agent wasn't ready yet), so the card offers it. */
  retry?: boolean
}

export interface Slots {
  harnessOrgScope: HarnessOrgScope | null
  homeOrgScope: HomeOrgScope | null
  granteeKinds: GranteeKind[]
  /** Tabs a layer adds to an agent's detail page. */
  agentTabs: AgentTab[]
  connectorGranteeKinds: ConnectorGranteeKind[]
  settingsSections: SettingsSection[]
  personalSettingsLinks: PersonalSettingsLink[]
  /**
   * Sections a layer adds to an agent's Settings tab (managers only, after Token optimization; EE: Memory recall).
   * A section decides for itself who sees it and renders nothing otherwise. Not shown for coding harnesses, which
   * have no Settings tab.
   */
  agentSettingsSections: AgentSettingsSection[]
  loginMethods: ComponentType<LoginMethodsProps> | null
  /** /login's username and password form. false when an edition signs in only through `loginMethods`. */
  passwordSignIn: boolean
  tokenopsOrgUnitFilter: ComponentType<OrgUnitFilterProps> | null
  topbarStart: ComponentType | null
  /**
   * Takes the brand row's place at the top of the sidebar (MT: the workspace switcher). In the collapsed rail it sits
   * under the mark, which stays the rail's Expand control. Renders a `SidebarMenuButton` (the core supplies the menu
   * item), which shrinks to its icon in the rail.
   */
  sidebarBrand: ComponentType | null
  /**
   * A layer's card at the end of the sidebar's scrolling nav (MT: the plan), at the bottom while the nav fits. Hidden
   * while a page's panel holds the sidebar; it draws its own collapsed-rail form.
   */
  sidebarCard: ComponentType | null
  /**
   * A layer's notices above the top bar on every page (MT: the plan's trial, grace and balance banners, and what a
   * 402 Payment Required means, from `paymentRequired.ts`).
   */
  shellNotice: ComponentType | null
  /**
   * Agents say where they run (MT: Local for a coding harness on a member's machine, Cloud for the rest), and the
   * Agents catalog lists the local ones by default, so an admin sees the whole fleet in one view (TM-5, FR-4).
   */
  agentPlacement: boolean
  /** Takes "Create user"'s place on Access control → Users (MT: a way to its Invites tab, where people are invited). */
  userInvites: ComponentType | null
  accessSections: AccessSection[]
  shellEnd: ComponentType<{ path: string }> | null
  /**
   * Wraps the page in a split with a panel of its own. While the panel shows beside the page, it sets
   * `--shell-split-end` (its width) on an ancestor of `children`, so fixed page layers (`PageLoader`) stop short of it.
   */
  shellSplit: ComponentType<{ path: string; children: ReactNode }> | null
  /**
   * Rows a layer adds to /optimization's Workspace footer, after the core's tiers row (EE: Organization policy;
   * plans/feat-optimization-page.md R5B). Superusers only, like the footer. Each renders a `WorkspaceRow` or nothing.
   */
  optimizationWorkspace: ComponentType | null
  /** Sidebar items to hide for this viewer (EE: Access control below `can_read_org`). */
  navHidden: NavHidden | null
  /** Tours of the layer's own pages. */
  tours: LayerTour[]
  /**
   * The viewer's org role for budgets (plans/feat-budget-burn.md B6; budgets.md §5). OSS: none, the superuser flag
   * alone. EE: an org admin reads and writes like a superuser, finance reads everything and writes nothing, a unit lead
   * reads (and, while the org allows it, writes) the units they lead; the units themselves are `homeOrgScope`'s levels.
   */
  budgetsOrgRole: BudgetsOrgRole | null
  /** Budgets (Enterprise only). `NO_BUDGETS` in an OSS build: every surface off, nothing read. */
  budgets: BudgetsSurface
  /**
   * Reads a failed chat turn's text, or the server's words for a turn it couldn't start, for a refusal the layer
   * knows (EE: a budget stop, which running again won't fix). Recognised, the card shows these words, with no Run
   * again and no agent logs unless the refusal says running again may work. OSS: none, every failure is the generic
   * one.
   */
  chatRefusal: ((detail: string) => ChatRefusal | null) | null
  /**
   * What a parked agent is called, for a layer whose plan meters compute by the hour (MT: "Asleep, using no hours" on
   * a plan sold by agent-months, PRD v9 A9). A hook, called wherever a status shows; null keeps the core's Parked.
   */
  useParkedWords: () => ParkedWords | null
  /**
   * Whether the setup guide offers its Starter pack tab: a layer that knows the workspace's plan answers it (the MT
   * layer offers it on the Free plan only, so an upgraded workspace starts clean and brings its own agents). Null: the
   * tab is always offered.
   */
  starterPack: StarterPack | null
}

export interface BudgetsOrgRoleOf {
  /** The account the org context speaks for (owner budgets are this id's). */
  id: string
  admin: boolean
  finance: boolean
  /** Units the viewer leads (their sub-units come with them). */
  leads: readonly string[]
}

/** One query and the role it says. Build it with `budgetsOrgRole()`, which pairs the two. */
export interface BudgetsOrgRole<T = unknown> {
  query: SlotQuery<T>
  role: (data: T) => BudgetsOrgRoleOf
}

export const budgetsOrgRole = <T>(r: BudgetsOrgRole<T>) => r as unknown as BudgetsOrgRole

/**
 * One query and the items to hide given its data (`undefined` while it loads). The shell runs the query from its lazy
 * route chunk, so a layer's entry code needs no query hooks (they'd cost the EE shell ~3 KB gz). Build it with
 * `navHidden()`, which pairs the query's data type with `hidden`.
 */
export interface NavHidden<T = unknown> {
  query: {
    queryKey: readonly unknown[]
    queryFn: (ctx: { signal: AbortSignal }) => Promise<T>
    staleTime?: number
  }
  hidden: (data: T | undefined) => readonly string[]
}

export const navHidden = <T>(n: NavHidden<T>) => n as NavHidden

/** The setup guide's Starter pack tab, offered by `offered(data)` once `query` has answered (`Slots.starterPack`). */
export interface StarterPack<T = unknown> {
  query: SlotQuery<T>
  /** `data` is undefined when the read failed: the layer decides what that means. */
  offered: (data: T | undefined) => boolean
  /** A note at the top of the tab, such as what the plan includes for these agents; none without it. */
  note?: string
  /**
   * Where the pack is offered, what the Deploy page's model-key notice says in place of its own line, such as what the
   * plan includes for the agents a user deploys; without it the notice keeps its line.
   */
  deployNote?: string
}

export const starterPack = <T>(s: StarterPack<T>) => s as unknown as StarterPack

/** The core's answer for every slot: an OSS build renders exactly this. */
export const OSS_SLOTS: Slots = {
  harnessOrgScope: null,
  homeOrgScope: null,
  granteeKinds: [],
  agentTabs: [],
  connectorGranteeKinds: [],
  settingsSections: [],
  personalSettingsLinks: [],
  agentSettingsSections: [],
  loginMethods: null,
  passwordSignIn: true,
  tokenopsOrgUnitFilter: null,
  topbarStart: null,
  sidebarBrand: null,
  sidebarCard: null,
  shellNotice: null,
  agentPlacement: false,
  userInvites: null,
  accessSections: [],
  shellEnd: null,
  shellSplit: null,
  optimizationWorkspace: null,
  navHidden: null,
  tours: [],
  budgetsOrgRole: null,
  budgets: NO_BUDGETS,
  chatRefusal: null,
  starterPack: null,
  useParkedWords: () => null,
}

/** A layer's own sidebar item: any path its routes serve. */
type LayerNavItem = Omit<NavItem, 'to'> & { to: string }
export type AnyNavItem = NavItem | LayerNavItem

type NavPatch =
  | { op: 'insert'; after: string; items: LayerNavItem[] }
  | { op: 'hide'; urls: string[] }
  | { op: 'append'; group: NavGroupId; items: LayerNavItem[] }

export interface EditionLayer {
  id: Exclude<EditionId, 'oss'>
  slots?: Partial<Slots>
  nav?: NavPatch[]
}

export interface Edition {
  id: EditionId
  layers: readonly EditionLayer[]
}

export const OSS: Edition = { id: 'oss', layers: [] }

/** Scalar slots: the upper layer wins. Array slots: concatenated, lowest layer first. */
export function resolveSlots(layers: readonly EditionLayer[]): Slots {
  const out: Slots = {
    ...OSS_SLOTS,
    granteeKinds: [],
    agentTabs: [],
    connectorGranteeKinds: [],
    settingsSections: [],
    personalSettingsLinks: [],
    agentSettingsSections: [],
    accessSections: [],
    tours: [],
  }
  for (const layer of layers) {
    const s = layer.slots ?? {}
    if (s.granteeKinds) out.granteeKinds = [...out.granteeKinds, ...s.granteeKinds]
    if (s.agentTabs) out.agentTabs = [...out.agentTabs, ...s.agentTabs]
    if (s.connectorGranteeKinds)
      out.connectorGranteeKinds = [...out.connectorGranteeKinds, ...s.connectorGranteeKinds]
    if (s.settingsSections) {
      // A later layer's section with an earlier one's key takes its place, where it stood.
      const own = s.settingsSections
      out.settingsSections = [
        ...out.settingsSections.map((x) => own.find((y) => y.key === x.key) ?? x),
        ...own.filter((y) => !out.settingsSections.some((x) => x.key === y.key)),
      ]
    }
    if (s.personalSettingsLinks)
      out.personalSettingsLinks = [...out.personalSettingsLinks, ...s.personalSettingsLinks]
    if (s.agentSettingsSections)
      out.agentSettingsSections = [...out.agentSettingsSections, ...s.agentSettingsSections]
    if (s.tours) out.tours = [...out.tours, ...s.tours]
    if (s.accessSections) out.accessSections = [...out.accessSections, ...s.accessSections]
    if (s.harnessOrgScope !== undefined) out.harnessOrgScope = s.harnessOrgScope
    if (s.loginMethods !== undefined) out.loginMethods = s.loginMethods
    if (s.passwordSignIn !== undefined) out.passwordSignIn = s.passwordSignIn
    if (s.homeOrgScope !== undefined) out.homeOrgScope = s.homeOrgScope
    if (s.tokenopsOrgUnitFilter !== undefined) out.tokenopsOrgUnitFilter = s.tokenopsOrgUnitFilter
    if (s.topbarStart !== undefined) out.topbarStart = s.topbarStart
    if (s.sidebarBrand !== undefined) out.sidebarBrand = s.sidebarBrand
    if (s.sidebarCard !== undefined) out.sidebarCard = s.sidebarCard
    if (s.shellNotice !== undefined) out.shellNotice = s.shellNotice
    if (s.agentPlacement !== undefined) out.agentPlacement = s.agentPlacement
    if (s.userInvites !== undefined) out.userInvites = s.userInvites
    if (s.shellEnd !== undefined) out.shellEnd = s.shellEnd
    if (s.shellSplit !== undefined) out.shellSplit = s.shellSplit
    if (s.optimizationWorkspace !== undefined) out.optimizationWorkspace = s.optimizationWorkspace
    if (s.navHidden !== undefined) out.navHidden = s.navHidden
    if (s.budgetsOrgRole !== undefined) out.budgetsOrgRole = s.budgetsOrgRole
    if (s.budgets !== undefined) out.budgets = s.budgets
    if (s.chatRefusal !== undefined) out.chatRefusal = s.chatRefusal
    if (s.useParkedWords !== undefined) out.useParkedWords = s.useParkedWords
    if (s.starterPack !== undefined) out.starterPack = s.starterPack
  }
  return out
}

/** The sidebar items after every layer's patches, in layer order. An unknown `after` appends to that item's group. */
export function applyNav(
  base: readonly AnyNavItem[],
  layers: readonly EditionLayer[],
): AnyNavItem[] {
  let items = [...base]
  for (const patch of layers.flatMap((l) => l.nav ?? [])) {
    if (patch.op === 'hide') items = items.filter((i) => !patch.urls.includes(i.to))
    else if (patch.op === 'append')
      items = [...items, ...patch.items.map((i) => ({ ...i, group: patch.group }))]
    else {
      const at = items.findIndex((i) => i.to === patch.after)
      items =
        at < 0
          ? [...items, ...patch.items]
          : [...items.slice(0, at + 1), ...patch.items, ...items.slice(at + 1)]
    }
  }
  return items
}
