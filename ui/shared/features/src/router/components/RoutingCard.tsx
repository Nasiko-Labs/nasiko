/**
 * The agent detail's routing card (plan §4.5, Overview under the status block): the routing sentence, the key
 * source and "Change routing". The read is enabled only for whoever manages the agent (`can_manage`: the owner, a
 * superuser or a workspace admin; eng #9); a 403 or any other
 * failed read hides the card (never the 401 path, which the query client owns). Non-owners see nothing.
 */
import { useQuery } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { useState } from 'react'
import { Button } from '@nasiko/ui/primitives/button'
import { Skeleton } from '@nasiko/ui/primitives/skeleton'
import { meQuery } from '@nasiko/data-access/auth'
import { useAgentRouting, useCatalog, useConfigs } from '../api'
import { copy } from '../copy'
import { keySource, routingSentence, routingUnsupported } from '../routing'
import { Announcer, KeySourceChip, SentenceText, SourceBadge } from './bits'
import { RoutingSheet } from './RoutingSheet'

export function RoutingCard({
  agent,
}: {
  agent: {
    id: string
    name: string
    displayName: string
    ownerId: string
    /** The harness behind it, when it is one (`AgentView.integrationId`). */
    integrationId?: string | null
    /** `AgentView.canManage`: the server's llm-config read admits whoever manages the agent. */
    canManage?: boolean
  }
}) {
  const me = useQuery(meQuery).data
  const superuser = !!me?.is_superuser
  const owner = !!me?.sub && me.sub === agent.ownerId
  const reader = agent.canManage ?? (owner || superuser)
  const routing = useAgentRouting(agent.id, reader)
  if (!reader) return null
  if (routing.isError) return null
  return (
    <Announcer>
      <Card
        agent={agent}
        owner={owner}
        superuser={superuser}
        sub={me?.sub}
        routing={routing.data}
      />
    </Announcer>
  )
}

function Card({
  agent,
  owner,
  superuser,
  sub,
  routing,
}: {
  agent: {
    id: string
    name: string
    displayName: string
    ownerId: string
    /** The harness behind it, when it is one (`AgentView.integrationId`). */
    integrationId?: string | null
  }
  owner: boolean
  superuser: boolean
  sub?: string
  routing: ReturnType<typeof useAgentRouting>['data']
}) {
  const [open, setOpen] = useState(false)
  const unsupported = routingUnsupported(agent.integrationId ?? null)
  // Configs are the viewer's own, so they only help when the viewer owns the agent; both only matter once the sheet opens.
  const configs = useConfigs(owner && open)
  const catalog = useCatalog(open)
  return (
    <section
      aria-labelledby={`routing-${agent.id}`}
      className="space-y-2 rounded-lg border border-border bg-card p-4 text-sm"
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h2 id={`routing-${agent.id}`} className="font-semibold">
          {copy.cardTitle}
        </h2>
        <Link
          to="/router"
          className="text-xs text-muted-foreground underline-offset-4 hover:underline pointer-coarse:min-h-11"
        >
          {copy.cardOpenRouter}
        </Link>
      </div>
      {!routing ? (
        <Skeleton className="h-10" />
      ) : (
        <div className="flex flex-wrap items-center gap-2">
          <SourceBadge source={routing.source} viewerIsOwner={owner} granted={!!routing.granted} />
          <SentenceText
            sentence={routingSentence(routing.llm_config, routing.pinned_model, routing.granted)}
            full
            className="min-w-0"
          />
          <KeySourceChip source={keySource(routing.llm_config, routing.granted)} />
          <Button
            size="sm"
            variant="ghost"
            className="ml-auto h-8 px-2 text-primary-text pointer-coarse:min-h-11"
            onClick={() => setOpen(true)}
            disabled={unsupported}
            aria-describedby={unsupported ? `routing-unsupported-${agent.id}` : undefined}
          >
            {copy.changeRouting}
          </Button>
        </div>
      )}
      {unsupported ? (
        <p id={`routing-unsupported-${agent.id}`} className="text-xs text-muted-foreground">
          {copy.routingUnsupported}
        </p>
      ) : null}
      <RoutingSheet
        target={open ? agent : null}
        viewer={{ sub, superuser }}
        configs={owner ? configs.data : undefined}
        catalog={catalog.data}
        onClose={() => setOpen(false)}
        onSaved={() => {}}
      />
    </section>
  )
}
