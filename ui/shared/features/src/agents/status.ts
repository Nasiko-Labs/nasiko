/**
 * The one status matrix (plan §6.1): raw `agents.status` → display status → allowed
 * lifecycle actions, badge tone and tooltip. Rows, the detail header, the Your agents tabs
 * and tests all read this table; nothing else maps statuses.
 */

export type DisplayStatus =
  | 'running'
  | 'parked'
  | 'deploying'
  | 'attention'
  | 'stopped'
  | 'not-deployed'
  | 'harness'
  | 'external'
  | 'unreachable'
  | 'unknown'
export type LifecycleAction = 'restart' | 'stop' | 'start'
type BadgeTone = 'success' | 'info' | 'warning' | 'muted' | 'outline'

interface StatusInfo {
  label: string
  tone: BadgeTone
  actions: readonly LifecycleAction[]
  hint: string
}

export const STATUS: Record<DisplayStatus, StatusInfo> = {
  running: {
    label: 'Running',
    tone: 'success',
    actions: ['restart', 'stop'],
    hint: 'The runtime reports the container as running.',
  },
  parked: {
    label: 'Parked',
    tone: 'muted',
    // Start wakes it now (the wake a message would do); Stop keeps the next message from waking it.
    actions: ['start', 'stop'],
    hint: 'Idle for a while, so its container was released to save resources. The next message, or Start, brings it back.',
  },
  deploying: {
    label: 'Deploying',
    tone: 'info',
    actions: ['stop'],
    hint: 'A deploy, restart or roll back is in progress.',
  },
  attention: {
    label: 'Needs attention',
    tone: 'warning',
    actions: ['restart', 'stop'],
    hint: 'The runtime reports the agent as crashed or failed.',
  },
  stopped: {
    label: 'Stopped',
    tone: 'muted',
    actions: ['start'],
    hint: 'The container is stopped.',
  },
  'not-deployed': {
    label: 'Not deployed',
    tone: 'muted',
    actions: [],
    hint: 'Registered but never deployed (status "registered").',
  },
  harness: {
    label: 'Coding harness',
    tone: 'outline',
    actions: [],
    hint: 'Reported by the nasiko CLI; it never runs as a container.',
  },
  external: {
    label: 'Connected',
    tone: 'success',
    actions: [],
    hint: 'Runs outside Open Runtime and answered when it was last added or synced. Open Runtime calls it at its own address.',
  },
  unreachable: {
    label: 'Unreachable',
    tone: 'warning',
    actions: [],
    hint: 'Runs outside Open Runtime and did not answer at its address, or its card was renamed. Sync it once it is back.',
  },
  unknown: {
    label: 'Unknown',
    tone: 'muted',
    actions: [],
    hint: 'The server reported a status this page does not know.',
  },
}

/** Order of the Your agents tabs after "All". */
export const TAB_STATUSES = ['running', 'parked', 'deploying', 'attention', 'stopped'] as const

interface HarnessMarkers {
  tags?: string[] | null
  metadata?: unknown
  is_coding_agent?: boolean | null
}

/**
 * The coding harness behind an agent (`claude`, `codex`, `opencode`, `cursor`): the detail's own field, else the
 * registration's metadata (the list has only that); null for an ordinary agent.
 */
export function harnessIntegration(
  a: HarnessMarkers & { coding_agent_integration_id?: string | null },
): string | null {
  if (a.coding_agent_integration_id) return a.coding_agent_integration_id
  const meta = a.metadata as { integration_id?: unknown } | null | undefined
  return isHarness(a) && typeof meta?.integration_id === 'string' ? meta.integration_id : null
}

/** A coding harness row: the list has only tags/metadata; the detail says so outright. */
export function isHarness(a: HarnessMarkers): boolean {
  if (a.is_coding_agent) return true
  if (a.tags?.includes('coding-agent')) return true
  const meta = a.metadata as { source?: unknown } | null | undefined
  return meta?.source === 'nasiko-cli-integration'
}

/**
 * A user's own platform harness agent (`harness-claude-code`, …): each conversation with it is a harness
 * session, with a mode, a sandbox and a stream of tool calls. Not `isHarness`, which is a coding agent that runs
 * on someone's machine. The agent list carries `workload_kind` though its generated type does not.
 */
export function isSessionAgent(a: object): boolean {
  return (a as { workload_kind?: unknown }).workload_kind === 'harness'
}

/** The same test under the name the coding-session code uses: a user's own harness agent. */
export function isHarnessAgent(a: { workload_kind?: string | null }): boolean {
  return isSessionAgent(a)
}

/**
 * An A2A agent the CLI found running on a user's machine (`nasiko agents discover`; catalog/discovered.rs). Like a
 * harness it runs outside any Nasiko flow, so the MCP gateway has no approval to ask for its tool calls.
 */
export function isDiscovered(a: { metadata?: unknown }): boolean {
  const meta = a.metadata as { source?: unknown } | null | undefined
  return meta?.source === 'nasiko-cli-discovery'
}

/**
 * An A2A agent that runs outside Open Runtime, added by its card's URL (`POST /api/agents/external`;
 * catalog/external.rs). Open Runtime never deploys it, so it has no lifecycle actions.
 */
export function isExternal(a: { metadata?: unknown }): boolean {
  const meta = a.metadata as { source?: unknown } | null | undefined
  return meta?.source === 'external'
}

/** `external`: the row is an external agent ([`isExternal`]), whose `running` means it answered when last synced. */
export function displayStatus(
  raw: string | null | undefined,
  harness: boolean,
  external = false,
): DisplayStatus {
  if (harness) return 'harness'
  if (raw === 'unreachable') return 'unreachable'
  if (external && raw === 'running') return 'external'
  switch (raw) {
    case 'running':
      return 'running'
    case 'parked':
      return 'parked'
    case 'deploying':
    case 'pending':
      return 'deploying'
    case 'crashed':
    case 'failed':
      return 'attention'
    case 'stopped':
      return 'stopped'
    case 'registered':
      return 'not-deployed'
    default:
      return 'unknown'
  }
}

/** Tooltip text: the hint plus the raw value when it isn't obvious from the label. */
export function statusTooltip(display: DisplayStatus, raw: string | null | undefined): string {
  const base = STATUS[display].hint
  return raw && display !== 'harness' ? `${base} Raw status: "${raw}".` : base
}

export function actionsFor(display: DisplayStatus): readonly LifecycleAction[] {
  return STATUS[display].actions
}
