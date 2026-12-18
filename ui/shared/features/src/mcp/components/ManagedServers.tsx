/**
 * The catalog's All servers view (Track C): every custom server the caller manages, with its owner, for a workspace
 * manager (`manages_all_resources`). A management list, so no Connect: each row opens the server's page.
 */
import { Link } from '@tanstack/react-router'
import { Plug, RotateCw, SearchX } from 'lucide-react'
import { PageLoader } from '@nasiko/ui/composites/page-loader'
import { EmptyState, StateCard } from '@nasiko/ui/composites/state-card'
import { Button } from '@nasiko/ui/primitives/button'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@nasiko/ui/primitives/table'
import { useManagedConnectors } from '../api'
import { copy, reason } from '../copy'
import { labelOf, serverStatus } from '../logic'
import { ServerStatusBadge } from './bits'

export function ManagedServers({ q }: { q: string }) {
  const list = useManagedConnectors(true)
  if (list.isPending) return <PageLoader label={copy.loadingCatalog} inline className="min-h-64" />
  if (list.isError)
    return (
      <StateCard
        tone="error"
        title={copy.loadFailed}
        fix={reason(list.error)}
        action={
          <Button size="sm" variant="outline" onClick={() => void list.refetch()}>
            <RotateCw className="size-3.5" aria-hidden /> {copy.retry}
          </Button>
        }
      />
    )
  const rows = list.data.connectors
    .map((c) => ({ c, label: labelOf(c), owner: c.owner_name ?? c.owner_username ?? '—' }))
    .sort((a, b) => a.label.localeCompare(b.label))
  const needle = q.trim().toLowerCase()
  const shown = needle
    ? rows.filter((r) => [r.label, r.c.name, r.owner].some((t) => t.toLowerCase().includes(needle)))
    : rows
  if (!rows.length)
    return (
      <EmptyState icon={Plug} title={copy.empty.managed.title}>
        {copy.empty.managed.desc}
      </EmptyState>
    )
  if (!shown.length) return <EmptyState icon={SearchX} title={copy.noResults(q.trim())} />
  return (
    <Table className="text-sm" aria-label={copy.managedLabel}>
      <TableHeader>
        <TableRow className="hover:bg-transparent">
          <TableHead>{copy.colServer}</TableHead>
          <TableHead>{copy.colOwner}</TableHead>
          <TableHead>{copy.colStatus}</TableHead>
          <TableHead className="text-right">{copy.colTools}</TableHead>
        </TableRow>
      </TableHeader>
      <TableBody>
        {shown.map(({ c, label, owner }) => (
          <TableRow key={c.connector_id}>
            <TableCell className="min-w-0">
              <Link
                to="/mcp/$connectorId"
                params={{ connectorId: c.connector_id }}
                search={{}}
                className="font-medium underline-offset-4 hover:underline"
              >
                {label}
              </Link>
              <p className="truncate font-mono text-xs text-muted-foreground">{c.name}</p>
            </TableCell>
            <TableCell className="text-muted-foreground">{owner}</TableCell>
            <TableCell>
              <ServerStatusBadge status={serverStatus(c)} />
            </TableCell>
            <TableCell className="text-right tabular-nums">{c.tool_count}</TableCell>
          </TableRow>
        ))}
      </TableBody>
    </Table>
  )
}
