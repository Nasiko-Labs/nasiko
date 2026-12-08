/**
 * The agents table's row for an agent the viewer can use but does not own (the route answers 400 for an owner). It
 * reads like an owned one: the config its calls use for the viewer (their choice for it, else their default), that
 * config's model and key, the viewer's spend on it, and Change, which picks the config from a menu. A row is a read
 * of its own, so the table mounts only its current page's.
 */
import { useQuery } from '@tanstack/react-query'
import { useState } from 'react'
import { cn } from '@nasiko/ui/lib/utils'
import { Button } from '@nasiko/ui/primitives/button'
import { Checkbox } from '@nasiko/ui/primitives/checkbox'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuTrigger,
} from '@nasiko/ui/primitives/dropdown-menu'
import { TableCell, TableRow } from '@nasiko/ui/primitives/table'
import { AgentLinkTo, AgentMark } from '@nasiko/features/agents/components/bits'
import type { Agent } from '@nasiko/features/agents/types'
import { mineQuery, useSetMyConfig } from '../api'
import { copy } from '../copy'
import { rowClick } from '../focus'
import { routerError } from '../errors'
import type { LlmConfig } from '../types'
import {
  CELL,
  CHANGE_BUTTON,
  ModelCell,
  PaidCell,
  ROW,
  ROW_OPENS,
  ROW_STILL,
  SpendCell,
  type SpendState,
} from './agentCells'
import { LinkButton } from './bits'

/** The menu's value for "no choice"; a config id is a UUID, so it cannot collide. */
const DEFAULT = 'default'

// Not in copy.ts: that module is in an app's shell chunk, whose size budget has no room left.
const text = {
  help: 'Someone shared this agent with you. Your calls to it use the config you pick here, else your default config, unless the agent’s owner covers them.',
  followDefault: 'Follow my default',
  nothing: 'Nothing set',
}

export interface SharedAgents {
  /** The shared agents under the table's current filter. */
  agents: readonly Agent[]
  /** How many are shared with the viewer in all, whatever the filter. */
  count: number
  /** The directory read failed: the table says so, with a way to read it again. */
  failed: boolean
  onRetry: () => void
}

export function SharedRow({
  agent,
  configs,
  spend,
  onShowConfig,
  ticked,
  onTick,
}: {
  ticked: boolean
  onTick: (on: boolean) => void
  agent: Agent
  configs: readonly LlmConfig[]
  spend: SpendState
  onShowConfig: (configId: string) => void
}) {
  const name = agent.display_name || agent.name
  const read = useQuery(mineQuery(agent.id))
  const write = useSetMyConfig(agent.id)
  const [menu, setMenu] = useState(false)
  const canChange = read.isSuccess && !write.isPending
  // While a write runs the pick stays shown; a failed write leaves the stored value showing.
  const picked = write.isPending ? write.variables : read.data?.llm_config_id
  // A choice of a config deleted since this row was read is no choice, as the server reads it.
  const chosen = picked ? configs.find((c) => c.id === picked) : undefined
  /** What the viewer's calls to this agent use: their choice for it, else their default config. */
  const config = chosen ?? configs.find((c) => c.is_default) ?? null
  const none = (
    <span className="text-muted-foreground">
      <span aria-hidden>—</span>
      <span className="sr-only">{text.nothing}</span>
    </span>
  )
  return (
    <TableRow
      data-agent={agent.id}
      data-shared
      data-state={ticked ? 'selected' : undefined}
      className={cn(ROW, canChange ? ROW_OPENS : ROW_STILL)}
      onClick={canChange ? rowClick(() => setMenu(true)) : undefined}
    >
      <TableCell data-row-own-click className={CELL}>
        <Checkbox aria-label={copy.selectAgent(name)} checked={ticked} onCheckedChange={onTick} />
      </TableCell>
      <TableCell className={CELL}>
        <div className="flex min-w-0 items-center gap-2" title={name}>
          <AgentMark name={name} size={28} />
          <AgentLinkTo id={agent.id} className="block min-w-0 truncate font-medium">
            {name}
          </AgentLinkTo>
        </div>
      </TableCell>
      <TableCell className={cn(CELL, 'text-muted-foreground')} title={text.help}>
        {copy.filterNames.shared}
      </TableCell>
      {read.isError ? (
        <TableCell colSpan={3} className={CELL}>
          <div className="flex items-center gap-2">
            <span className="text-destructive">{copy.couldntRead}</span>
            <Button
              size="sm"
              variant="outline"
              className="h-7 pointer-coarse:min-h-11"
              onClick={() => void read.refetch()}
            >
              {copy.retry}
            </Button>
          </div>
        </TableCell>
      ) : read.isPending ? (
        <TableCell colSpan={3} className={cn(CELL, 'text-muted-foreground')}>
          {copy.readingRouting}
        </TableCell>
      ) : (
        <>
          <TableCell className={cn(CELL, 'min-w-0')}>
            {config ? (
              <span className="flex min-w-0 items-baseline gap-2">
                <LinkButton
                  className="block min-w-0 truncate text-sm font-normal text-foreground"
                  onClick={() => onShowConfig(config.id)}
                >
                  {config.name}
                </LinkButton>
                {chosen ? null : (
                  <span className="shrink-0 text-xs text-muted-foreground">
                    {copy.source.default}
                  </span>
                )}
              </span>
            ) : (
              <span className="text-muted-foreground">{copy.source.none}</span>
            )}
            {write.isError ? (
              <p role="alert" className="mt-1 text-xs text-destructive">
                {routerError(write.error).problem}
              </p>
            ) : null}
          </TableCell>
          <TableCell className={cn(CELL, 'min-w-0')}>
            {config ? <ModelCell config={config} pinned={null} /> : none}
          </TableCell>
          <TableCell className={cn(CELL, 'min-w-0')}>
            {config ? <PaidCell config={config} /> : none}
          </TableCell>
        </>
      )}
      <TableCell className={cn(CELL, 'text-muted-foreground md:text-right')}>
        <SpendCell agentId={agent.id} spend={spend} />
      </TableCell>
      <TableCell className={cn(CELL, 'md:text-right')}>
        <DropdownMenu open={menu} onOpenChange={setMenu}>
          <DropdownMenuTrigger
            render={
              <Button
                size="sm"
                variant="ghost"
                className={CHANGE_BUTTON}
                disabled={!canChange}
                aria-label={`${copy.changeRouting}: ${name}`}
              />
            }
          >
            {copy.changeShort}
          </DropdownMenuTrigger>
          <DropdownMenuContent align="end" className="w-64">
            <DropdownMenuRadioGroup
              value={chosen?.id ?? DEFAULT}
              onValueChange={(v: string) => write.mutate(v === DEFAULT ? null : v)}
            >
              <DropdownMenuRadioItem value={DEFAULT}>{text.followDefault}</DropdownMenuRadioItem>
              {configs.map((c) => (
                <DropdownMenuRadioItem key={c.id} value={c.id}>
                  {c.name}
                </DropdownMenuRadioItem>
              ))}
            </DropdownMenuRadioGroup>
          </DropdownMenuContent>
        </DropdownMenu>
      </TableCell>
    </TableRow>
  )
}
