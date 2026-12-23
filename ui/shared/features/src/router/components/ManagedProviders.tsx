/**
 * The Providers page's All providers view (Track C): every custom provider a workspace manager manages
 * (`?scope=managed`), with who added it and Edit. Management only: configs never route through a member's provider.
 */
import { Pencil } from 'lucide-react'
import { Button } from '@nasiko/ui/primitives/button'
import { Skeleton } from '@nasiko/ui/primitives/skeleton'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@nasiko/ui/primitives/table'
import { useUsers } from '@nasiko/features/agents/api'
import { useManagedCustomProviders } from '../api'
import { copy } from '../copy'
import type { CustomProvider } from '../types'
import { SectionError } from './SectionError'

export function ManagedProviders({ onEdit }: { onEdit: (p: CustomProvider) => void }) {
  const list = useManagedCustomProviders(true)
  const names = useUsers(true).data
  return (
    <section aria-labelledby="router-managed-h" className="space-y-2">
      <div>
        <h2 id="router-managed-h" className="text-sm font-medium">
          {copy.managedTitle}
        </h2>
        <p className="text-xs text-muted-foreground">{copy.managedNote}</p>
      </div>
      {list.isPending ? (
        <Skeleton className="h-24" />
      ) : list.isError ? (
        <SectionError
          error={list.error}
          onRetry={() => void list.refetch()}
          title={copy.managedTitle}
        />
      ) : !list.data.length ? (
        <p className="text-sm text-muted-foreground">{copy.managedEmpty}</p>
      ) : (
        <Table className="text-sm" aria-label={copy.managedTitle}>
          <TableHeader>
            <TableRow className="hover:bg-transparent">
              <TableHead>{copy.managedColProvider}</TableHead>
              <TableHead>{copy.managedColOwner}</TableHead>
              <TableHead className="sr-only">{copy.managedColActions}</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {list.data.map((p) => (
              <TableRow key={p.id}>
                <TableCell className="min-w-0">
                  <p className="font-medium">{p.display_name || p.label}</p>
                  <p className="truncate font-mono text-xs text-muted-foreground">{p.base_url}</p>
                </TableCell>
                <TableCell className="text-muted-foreground">
                  {(p.created_by && names?.get(p.created_by)) ||
                    p.owner_name ||
                    copy.managedOwnerUnknown}
                </TableCell>
                <TableCell className="text-right">
                  {p.can_manage === false ? null : (
                    <Button
                      size="sm"
                      variant="ghost"
                      className="pointer-coarse:min-h-11"
                      onClick={() => onEdit(p)}
                      aria-label={copy.managedEdit(p.display_name || p.label)}
                    >
                      <Pencil aria-hidden /> {copy.edit}
                    </Button>
                  )}
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      )}
    </section>
  )
}
