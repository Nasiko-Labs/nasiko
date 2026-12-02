/**
 * One identity per chat kind (v1c §5.2): the rail row, the header and the composer target all read
 * it. Built on `chatKind`, so it never disagrees with how the page treats a chat. Pure.
 */
import type { Agent } from '@nasiko/features/agents/types'
import { copy } from './copy'
import { agentLabel, chatKind, statusLabel, type ChatKind } from './format'
import type { ChatSessionRow } from './types'

export type IdentityKind = 'agent' | 'orchestrator' | 'recorded' | 'removed' | 'coding'

export interface ChatIdentity {
  kind: IdentityKind
  /** The display name: the agent's, "Orchestrator", the harness agent's, a coding session's harness, or "Agent removed". */
  name: string
  /** Line 2 of a rail row: the name, or the kind in words for Recorded and Removed (DS7). */
  railLabel: string
  /** The header chip's accessible description (§5.2 sublines, DS5). */
  subline: string
  agentId?: string
  /** The agent's status from the directory; absent when the directory doesn't know the agent. */
  status?: string
}

const KIND: Record<ChatKind, IdentityKind> = {
  direct: 'agent',
  routed: 'orchestrator',
  recorded: 'recorded',
  removed: 'removed',
  coding: 'coding',
}

/** A harness from the catalog (`GET /api/harnesses`), as far as a chat's identity needs it. */
export interface HarnessName {
  id: string
  name: string
}

/**
 * A coding session's harness as people read it: the catalog's name ("Codex"), else the id made readable
 * (`claude-code` → "Claude Code"), so a harness the catalog no longer lists still has a name.
 */
export function harnessName(id: string, harnesses?: readonly HarnessName[]): string {
  const listed = harnesses?.find((h) => h.id === id)?.name.trim()
  if (listed) return listed
  return (
    id
      .split(/[\s_.-]+/)
      .filter(Boolean)
      .map((w) => w[0].toUpperCase() + w.slice(1))
      .join(' ') || id
  )
}

/**
 * A recorded chat's agent name: the list prefixes harness names with `<username>-` (§2.2). The list
 * is caller-scoped, so the prefix is always the viewer's; until `me` loads the raw name shows.
 */
export function recordedName(raw: string | null | undefined, username?: string): string {
  const name = raw?.trim() ?? ''
  const prefix = username ? `${username}-` : ''
  return prefix && name.startsWith(prefix) && name.length > prefix.length
    ? name.slice(prefix.length)
    : name
}

/**
 * `harnesses` is the harness catalog (`useHarnesses`), which names a coding session's harness; without it the name is
 * the id made readable.
 */
export function chatIdentity(
  row: Pick<
    ChatSessionRow,
    'agent_id' | 'agent_url' | 'is_coding_agent' | 'agent_name' | 'harness'
  >,
  byId: ReadonlyMap<string, Agent> | undefined,
  username?: string,
  harnesses?: readonly HarnessName[],
): ChatIdentity {
  const kind = KIND[chatKind(row)]
  switch (kind) {
    case 'agent': {
      const a = row.agent_id ? byId?.get(row.agent_id) : undefined
      const name = a ? agentLabel(a) : row.agent_name?.trim() || copy.identityAgent
      return {
        kind,
        name,
        railLabel: name,
        subline: a ? copy.identityAgentSubline(statusLabel(a.status)) : copy.identityAgent,
        agentId: row.agent_id ?? undefined,
        status: a?.status,
      }
    }
    case 'orchestrator':
      return {
        kind,
        name: copy.orchestratorName,
        railLabel: copy.orchestratorName,
        subline: copy.identityOrchestratorSubline,
      }
    case 'recorded': {
      const name = recordedName(row.agent_name, username) || copy.recordedBadge
      return {
        kind,
        name,
        railLabel: copy.recordedBadge,
        subline: copy.identityRecordedSubline,
        agentId: row.agent_id ?? undefined,
      }
    }
    case 'removed':
      return {
        kind,
        name: copy.identityRemoved,
        railLabel: copy.identityRemoved,
        subline: copy.identityRemovedSubline,
      }
    // A chat with the user's own harness agent, named for its harness: for now it otherwise behaves as a direct chat.
    case 'coding': {
      const a = row.agent_id ? byId?.get(row.agent_id) : undefined
      const name = harnessName(row.harness ?? '', harnesses)
      return {
        kind,
        name,
        railLabel: name,
        subline: copy.identityCodingSubline,
        agentId: row.agent_id ?? undefined,
        status: a?.status,
      }
    }
  }
}

/** The identity of a new chat's target (§5.4): an agent, the Orchestrator, a coding session's harness. */
export function targetIdentity(
  target:
    | { kind: 'direct'; agent: Agent }
    | { kind: 'routed' }
    | { kind: 'coding'; harness: HarnessName },
): ChatIdentity {
  if (target.kind === 'routed')
    return {
      kind: 'orchestrator',
      name: copy.orchestratorName,
      railLabel: copy.orchestratorName,
      subline: copy.identityOrchestratorSubline,
    }
  if (target.kind === 'coding') {
    const name = harnessName(target.harness.id, [target.harness])
    return { kind: 'coding', name, railLabel: name, subline: copy.identityCodingSubline }
  }
  const name = agentLabel(target.agent)
  return {
    kind: 'agent',
    name,
    railLabel: name,
    subline: copy.identityAgentSubline(statusLabel(target.agent.status)),
    agentId: target.agent.id,
    status: target.agent.status,
  }
}
