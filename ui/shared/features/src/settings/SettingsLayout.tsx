/**
 * The Settings module (plans/feat-settings.md §1), around each of its pages. Its sections are the sidebar's drill-in
 * panel (`SidebarPanel`: one sidebar, never two side by side); with the sidebar collapsed they fall back as Chat's
 * rail does: the same nav in a full-height column beside the rail from 1024 px, a sheet opened from above the page
 * below that. The page scrolls in its own column (the shell fills the viewport on /settings, as on /chat). The rows
 * are grouped by job (`SettingsGroup`, in `GROUPS` order), each group listed once it has a row the caller may open:
 * - Workspace: General, (EE: License). AI behavior: (EE: Orchestrator, Organization policy, Content guardrails, Memory
 *   recall). Runtime: Flow limits, Optimization tiers (`/settings/optimization-tiers`). Integrations: Registry, MCP
 *   toolkits, (EE: Budget alerts). Security: (EE: Single sign-on). Yours: Secrets (`/settings/secrets`), then a
 *   layer's personal pages (EE: Memory). `/settings?section=` for the sections of the one form.
 * A layer's sections come from the `settingsSections` slot, placed after the row they name (else at their group's
 * end); a layer's `personalSettingsLinks` (its own routes) close their group, each listed once its own `available`
 * check, when it has one, answers true. Each section is listed to whoever its API lets in (`CORE_REQUIRES`, a layer
 * section's `requires`): an admin sees the core's sections, the creator every section too, a member Secrets and
 * their own links only. This is the sidebar's Organization → Settings.
 * With `account`, the same layout holds the account's own settings (the account menu's Settings): Appearance
 * (`/account/appearance`; the lab's, this browser's mode and theme) and Password (`/account/password`; Change
 * password), then a layer's `personalSettingsLinks` rows with `group: 'account'` (EE: Devices). Optimization moved to
 * /optimization (plans/feat-optimization-page.md P2).
 */
import { skipToken, useQueries, useQuery, type UseQueryOptions } from '@tanstack/react-query'
import { Link, useRouterState } from '@tanstack/react-router'
import { PanelLeft, Settings } from 'lucide-react'
import { useState, type ReactNode } from 'react'
import { useSlots } from '@nasiko/app-core/edition/edition-context'
import type { SettingsGroup, SettingsSection } from '@nasiko/app-core/edition/edition'
import { ACTIVE_ROW, ROW } from '@nasiko/app-core/shell/rowStyles'
import { SidebarPanel } from '@nasiko/app-core/shell/SidebarPanel'
import { TopBar } from '@nasiko/app-core/shell/TopBar'
import { Button } from '@nasiko/ui/primitives/button'
import { Sheet, SheetContent, SheetTitle } from '@nasiko/ui/primitives/sheet'
import {
  SidebarGroup,
  SidebarGroupLabel,
  SidebarMenu,
  SidebarMenuButton,
  SidebarMenuItem,
} from '@nasiko/ui/primitives/sidebar'
import { meQuery } from '@nasiko/data-access/auth'
import { useMediaQuery } from '@nasiko/ui/lib/useMediaQuery'
import { cn } from '@nasiko/ui/lib/utils'
import { copy } from './copy'
import { hasCapability } from './logic'
import { CORE_GROUP, CORE_REQUIRES, CORE_SECTIONS } from './search'

interface Row {
  key: string
  label: string
  // A layer's own `personalSettingsLinks` entry carries its own route (its own `/settings/<name>`), not one of the
  // core's — same widening `LayerNavItem` uses for the app sidebar (edition.ts).
  to: string
  section?: string
  reloadDocument?: boolean
  group?: SettingsGroup
}

/** The nav's groups, in order. */
const GROUPS: readonly SettingsGroup[] = [
  'general',
  'ai',
  'runtime',
  'integrations',
  'security',
  'personal',
]

/** `rows` with each layer section inserted after the row it names (or appended). */
function withLayer(rows: Row[], layer: readonly SettingsSection[]): Row[] {
  const out = [...rows]
  for (const s of layer) {
    const row: Row = { key: s.key, label: s.label, to: '/settings', section: s.key, group: s.group }
    const at = s.after ? out.findIndex((r) => r.key === s.after) : -1
    if (at < 0) out.push(row)
    else out.splice(at + 1, 0, row)
  }
  return out
}

export function SettingsLayout({
  children,
  account = false,
}: {
  children: ReactNode
  account?: boolean
}) {
  const me = useQuery(meQuery)
  // Chat's breakpoint for an inline rail (ChatPage `wide`).
  const wide = useMediaQuery('(min-width: 1024px)')
  const [sheetOpen, setSheetOpen] = useState(false)
  const { settingsSections, personalSettingsLinks } = useSlots()
  const location = useRouterState({ select: (s) => s.location })
  const can = (c: Parameters<typeof hasCapability>[1]) => hasCapability(me.data, c)
  const userId = me.data?.sub
  const linkChecks = useQueries({
    queries: personalSettingsLinks.map((l): UseQueryOptions<boolean> =>
      l.available && userId
        ? l.available(userId)
        : { queryKey: ['settings-link', l.key], queryFn: skipToken },
    ),
  })
  const links = personalSettingsLinks.filter((l, i) => !l.available || linkChecks[i]?.data === true)
  // Every user's own, like Secrets — never gated by a capability (personalSettingsLinks is a plain nav link to the
  // layer's own route, not a `/settings?section=` page).
  const linkRows = (g: SettingsGroup | 'account') =>
    links
      .filter((l) => (l.group ?? 'personal') === g)
      .map((l): Row => ({ key: l.key, label: l.label, to: l.to, reloadDocument: l.reloadDocument }))
  // A layer's section with its own `available` check is listed once that answers true (EE: Memory recall, absent
  // while memory is off). Asked only of a caller the section's `requires` lets in.
  const allowed = (s: SettingsSection) => can(s.requires ?? 'superuser')
  const sectionChecks = useQueries({
    queries: settingsSections.map((s): UseQueryOptions<boolean> =>
      s.available && allowed(s) && userId
        ? s.available(userId)
        : { queryKey: ['settings-section', s.key], queryFn: skipToken },
    ),
  })
  const sections = settingsSections.filter(
    (s, i) => allowed(s) && (!s.available || sectionChecks[i]?.data === true),
  )
  // One ordered list of what the caller may open, each row tagged with its group: the core's sections, a layer's
  // placed after the row it names, then Secrets. The nav splits it by group, in `GROUPS` order, and a layer's own
  // links close each group.
  const placed = withLayer(
    [
      ...CORE_SECTIONS.filter((k) => can(CORE_REQUIRES[k])).flatMap((k): Row[] => [
        {
          key: k,
          label: copy.sections[k].label,
          to: '/settings',
          // General is the default: its link carries no section.
          section: k === 'general' ? undefined : k,
          group: CORE_GROUP[k],
        },
        // A sub-page after Flow limits (plans/feat-context-optimization.md F4): its own route and read,
        // workspace admins on the API (`PUT /api/settings/context-tiers`).
        ...(k === 'limits' && can('manage_users')
          ? [
              {
                key: 'optimization-tiers',
                label: copy.optimizationTiers.label,
                to: '/settings/optimization-tiers',
                group: 'runtime' as const,
              },
            ]
          : []),
      ]),
      { key: 'secrets', label: copy.secrets.title, to: '/settings/secrets', group: 'personal' },
    ],
    sections,
  )
  const groups: { key: string; label: string; rows: Row[] }[] = account
    ? [
        {
          key: 'account',
          label: copy.nav.account,
          rows: [
            { key: 'appearance', label: copy.appearance.label, to: '/account/appearance' },
            { key: 'password', label: copy.password.label, to: '/account/password' },
            // A layer's own account pages (EE: Devices), before the read-only shortcuts list.
            ...linkRows('account'),
            { key: 'shortcuts', label: copy.shortcuts.label, to: '/account/shortcuts' },
          ],
        },
      ]
    : GROUPS.map((g) => ({
        key: g,
        label: copy.nav.groups[g],
        rows: [...placed.filter((r) => r.group === g), ...linkRows(g)],
      })).filter((g) => g.rows.length > 0)
  const known = new Set(groups.flatMap((g) => g.rows.map((r) => r.key)))
  const raw = (location.search as { section?: unknown }).section
  // A sub-page (Secrets, Tiers, Appearance, Password, Shortcuts) is current by its path; the workspace page by `?section=`.
  const page = groups
    .flatMap((g) => g.rows)
    .find((r) => r.to === location.pathname && r.to !== '/settings')
  const onSubPage = page !== undefined
  const current = page ? page.key : typeof raw === 'string' && known.has(raw) ? raw : 'general'
  const linkProps = (r: Row) => ({
    to: r.to,
    search: r.to === '/settings' ? { section: r.section } : undefined,
    // Sections of the workspace page replace each other; a move between pages is pushed.
    replace: r.to === '/settings' && !onSubPage,
    reloadDocument: r.reloadDocument,
    'aria-current': current === r.key ? ('page' as const) : undefined,
  })
  const nav = (framed = false, onNavigate?: () => void) => (
    <SectionsNav
      groups={groups}
      current={current}
      linkProps={linkProps}
      onNavigate={onNavigate}
      framed={framed}
      title={account ? copy.accountTitle : copy.title}
    />
  )
  const label = groups.flatMap((g) => g.rows).find((r) => r.key === current)?.label
  return (
    <>
      {/* Settings › Secrets; Account settings has no nav item of its own, so it is the first level. */}
      <TopBar
        root={account ? <Link to="/account/appearance">{copy.accountTitle}</Link> : undefined}
        trail={label ? [label] : []}
      />
      <SidebarPanel panel={nav()}>
        {(inSidebar) => (
          // The page keeps its place in the tree whichever way the sections show, so a collapse never remounts it.
          <div className="flex h-full min-h-0">
            {inSidebar ? null : wide ? (
              <aside className="flex w-60 shrink-0 flex-col border-r border-border">
                {nav(true)}
              </aside>
            ) : (
              <Sheet open={sheetOpen} onOpenChange={setSheetOpen}>
                <SheetContent side="left" className="w-[85vw] max-w-80 p-0">
                  <SheetTitle className="sr-only">{copy.nav.label}</SheetTitle>
                  {/* The sheet's close button sits top-right; start the list below it. */}
                  <div className="flex h-full min-h-0 flex-col pt-4">
                    {nav(true, () => setSheetOpen(false))}
                  </div>
                </SheetContent>
              </Sheet>
            )}
            {/* `relative`: the scroll box is the positioning context, so an absolutely placed child (the hidden form
              input behind a Switch) scrolls inside it instead of stretching the document and moving the shell. */}
            <div className="@container relative min-h-0 min-w-0 flex-1 overflow-y-auto px-4 py-4">
              <div className="mx-auto flex w-full max-w-3xl flex-col gap-4 @[768px]:pt-6">
                {inSidebar || wide ? null : (
                  <Button
                    variant="ghost"
                    size="sm"
                    className="-ml-2 self-start text-muted-foreground pointer-coarse:min-h-11"
                    onClick={() => setSheetOpen(true)}
                  >
                    <PanelLeft aria-hidden />
                    {copy.nav.label}
                  </Button>
                )}
                <div className="min-w-0">{children}</div>
              </div>
            </div>
          </div>
        )}
      </SidebarPanel>
    </>
  )
}

interface NavProps {
  groups: { key: string; label: string; rows: Row[] }[]
  current: string
  linkProps: (r: Row) => {
    to: Row['to']
    search: { section?: string } | undefined
    replace: boolean
    reloadDocument: boolean | undefined
    'aria-current': 'page' | undefined
  }
  /** Closes the sheet after a pick. */
  onNavigate?: () => void
  title: string
  /** Beside the rail or in the sheet: the title is a 48 px header row, as Chat's rail has (in the sidebar it sits under Back). */
  framed?: boolean
}

/**
 * The sections: the app nav's own rows and group headers, the same in the sidebar (the drill-in panel), the column
 * beside the collapsed rail and the phone sheet, as Chat's rail is.
 */
function SectionsNav({ groups, current, linkProps, onNavigate, framed = false, title }: NavProps) {
  return (
    <nav
      data-tour="settings-sections"
      aria-label={copy.nav.label}
      className="flex min-h-0 flex-1 flex-col overflow-y-auto pb-2"
    >
      <p
        className={cn(
          'flex items-center gap-2 px-5 text-sm font-semibold',
          framed ? 'h-12 shrink-0' : 'mt-2',
        )}
      >
        <Settings aria-hidden className="size-4 text-muted-foreground" />
        {title}
      </p>
      {groups.map((g) => (
        <SidebarGroup key={g.key} className="px-3 py-0">
          <SidebarGroupLabel className="mt-5 mb-1 h-4 px-2 text-2xs font-medium tracking-[0.04em] text-muted-foreground uppercase">
            {g.label}
          </SidebarGroupLabel>
          <SidebarMenu>
            {g.rows.map((r) => (
              <SidebarMenuItem key={r.key}>
                <SidebarMenuButton
                  isActive={current === r.key}
                  className={cn(ROW, ACTIVE_ROW)}
                  render={<Link {...linkProps(r)} onClick={onNavigate} />}
                >
                  {r.label}
                </SidebarMenuButton>
              </SidebarMenuItem>
            ))}
          </SidebarMenu>
        </SidebarGroup>
      ))}
    </nav>
  )
}
