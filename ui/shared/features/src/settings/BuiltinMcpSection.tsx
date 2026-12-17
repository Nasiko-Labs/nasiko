/**
 * Settings → Workspace → MCP toolkits (`?section=mcp`), above the Composio form: the built-in remote MCP servers.
 * Each is on for everyone by default; a switch hides it (the server removes its public grant), and switching one off
 * that agents use asks first. Workspace admins only, like the rest of the section. Empty, so nothing renders, when the server
 * runs with `BUILTIN_MCP_CATALOG` off.
 */
import { useState } from 'react'
import { toast } from 'sonner'
import { PageLoader } from '@nasiko/ui/composites/page-loader'
import { PanelError } from '@nasiko/ui/composites/panel'
import { Switch } from '@nasiko/ui/primitives/switch'
import { ApiError } from '@nasiko/data-access/client'
import { AgentMark } from '@nasiko/features/agents/components/bits'
import { ConfirmDialog } from '@nasiko/features/agents/components/dialogs'
import { useBuiltinMcp, useSetBuiltinMcp } from './api'
import { SettingRow, SettingRows } from './components/SettingRow'
import { copy } from './copy'
import type { BuiltinMcp } from './types'

const c = copy.builtinMcp

export function BuiltinMcpSection() {
  const servers = useBuiltinMcp()
  if (servers.isPending) return <PageLoader label={c.loading} />
  if (servers.isError)
    return (
      <PanelError error={servers.error} what={c.loadWhat} onRetry={() => void servers.refetch()} />
    )
  if (servers.data.length === 0) return null
  return <BuiltinMcpList servers={servers.data} />
}

function BuiltinMcpList({ servers }: { servers: BuiltinMcp[] }) {
  const set = useSetBuiltinMcp()
  const [confirming, setConfirming] = useState<BuiltinMcp | null>(null)
  const [switching, setSwitching] = useState<string | null>(null)

  const apply = (server: BuiltinMcp, enabled: boolean, done?: () => void) => {
    setSwitching(server.slug)
    set.mutate(
      { slug: server.slug, enabled },
      {
        onSuccess: () => {
          toast.success(
            enabled ? c.switchedOn(server.display_name) : c.switchedOff(server.display_name),
          )
          done?.()
        },
        onError: (err) =>
          toast.error(
            c.switchFailed(
              server.display_name,
              (err instanceof ApiError && err.serverMessage) || (err as Error).message,
            ),
          ),
        onSettled: () => setSwitching(null),
      },
    )
  }

  const onToggle = (server: BuiltinMcp, enabled: boolean) => {
    if (!enabled && server.agents_using > 0) setConfirming(server)
    else apply(server, enabled)
  }

  return (
    <>
      <SettingRows>
        <SettingRow stacked label={c.label} hint={c.hint}>
          <ul className="grid gap-2 @[640px]:grid-cols-2">
            {servers.map((s) => (
              <li
                key={s.slug}
                className="flex items-start gap-3 rounded-md border border-border p-3 pointer-coarse:min-h-11"
              >
                <AgentMark name={s.display_name} iconUrl={s.logo_url} size={24} />
                <span className="min-w-0 flex-1">
                  <span className="block text-sm font-medium">{s.display_name}</span>
                  <span className="block text-xs font-normal text-muted-foreground">
                    {s.description}
                  </span>
                  <span className="mt-1 block text-xs text-muted-foreground">
                    {c.auth[s.auth_type] ?? s.auth_type}
                    {s.tool_count > 0 ? ` · ${c.tools(s.tool_count)}` : ''}
                  </span>
                </span>
                <Switch
                  aria-label={c.switchLabel(s.display_name)}
                  checked={s.enabled}
                  disabled={switching === s.slug}
                  onCheckedChange={(on) => onToggle(s, on)}
                />
              </li>
            ))}
          </ul>
        </SettingRow>
      </SettingRows>
      <ConfirmDialog
        open={confirming !== null}
        onOpenChange={(open) => {
          if (!open) setConfirming(null)
        }}
        title={confirming ? c.offTitle(confirming.display_name) : ''}
        body={confirming ? c.offBody(confirming.agents_using) : ''}
        confirmLabel={c.offConfirm}
        destructive
        pending={set.isPending}
        error={set.error}
        onConfirm={() => confirming && apply(confirming, false, () => setConfirming(null))}
      />
    </>
  )
}
