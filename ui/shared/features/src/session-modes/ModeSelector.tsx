/**
 * The session-mode picker (TRD TECH-2026-019 §12): the four Nasiko modes as radio rows, the mode in force chosen, a
 * row the agent's ceiling forbids disabled with its reason, and the coding agent's own modes in a separate submenu.
 * Presentational: it takes the server's view (`GET /api/sessions/{id}/modes`) and reports a pick; `SessionModePicker`
 * is the connected one. It sits in the chat composer's `targetSlot` for a conversation with a harness agent
 * (`chat/components/SessionModeSlot.tsx`).
 */
import {
  ChevronDown,
  ClipboardList,
  FilePenLine,
  MessageCircleQuestionMark,
  TriangleAlert,
  Zap,
  type LucideIcon,
} from 'lucide-react'
import { cn } from '@nasiko/ui/lib/utils'
import { Badge } from '@nasiko/ui/primitives/badge'
import { Button } from '@nasiko/ui/primitives/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuGroup,
  DropdownMenuLabel,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuSeparator,
  DropdownMenuSub,
  DropdownMenuSubContent,
  DropdownMenuSubTrigger,
  DropdownMenuTrigger,
} from '@nasiko/ui/primitives/dropdown-menu'
import { copy } from './copy'
import { agentRows, canonicalRows, selectedKey, triggerText } from './logic'
import type { SessionMode, SessionModes } from './types'

const ICONS: Record<SessionMode, LucideIcon> = {
  plan: ClipboardList,
  ask: MessageCircleQuestionMark,
  auto_edit: FilePenLine,
  auto: Zap,
}

export interface ModeSelectorProps {
  modes: SessionModes
  /** A pick is being saved: further picks wait for it, and the trigger says it is busy. */
  saving?: boolean
  /** `plan`, `ask`, `auto_edit`, `auto` or `agent:<id>`, as `PUT /api/sessions/{id}/mode` takes it. */
  onPick(mode: string): void
  className?: string
}

export function ModeSelector({ modes, saving = false, onPick, className }: ModeSelectorProps) {
  const selected = selectedKey(modes)
  const text = triggerText(modes)
  const agent = agentRows(modes)
  const TriggerIcon = ICONS[modes.effective]
  // `onClick`, not the group's `onValueChange`: choosing the row already shown (a session's default) is still a pick.
  const pick = (key: string) => {
    if (!saving) onPick(key)
  }
  return (
    <DropdownMenu>
      <DropdownMenuTrigger
        render={
          <Button
            type="button"
            size="sm"
            variant="outline"
            aria-label={copy.triggerLabel(text)}
            aria-busy={saving}
            data-testid="mode-trigger"
            className={cn(
              'h-8 max-w-full min-w-0 gap-1.5 rounded-full px-2.5 font-normal pointer-coarse:min-h-11',
              className,
            )}
          />
        }
      >
        <TriggerIcon aria-hidden className="size-3.5 shrink-0 text-primary-text" />
        <span className="truncate">{text}</span>
        <ChevronDown aria-hidden className="size-3.5 shrink-0 text-muted-foreground" />
      </DropdownMenuTrigger>
      <DropdownMenuContent align="start" className="w-80">
        <DropdownMenuGroup>
          <DropdownMenuLabel>{copy.menuTitle}</DropdownMenuLabel>
          <DropdownMenuRadioGroup value={selected}>
            {canonicalRows(modes).map((row) => (
              <ModeRow
                key={row.mode}
                value={row.mode}
                name={row.name}
                icon={ICONS[row.mode]}
                lines={[row.summary]}
                tag={row.isDefault ? copy.defaultTag : null}
                unavailable={row.unavailable}
                onPick={pick}
              />
            ))}
          </DropdownMenuRadioGroup>
        </DropdownMenuGroup>
        {agent.length > 0 ? (
          <>
            <DropdownMenuSeparator />
            <DropdownMenuSub>
              <DropdownMenuSubTrigger>{copy.agentModes}</DropdownMenuSubTrigger>
              <DropdownMenuSubContent className="w-80">
                <p className="px-2 py-1.5 text-xs text-muted-foreground">{copy.agentModesHint}</p>
                <DropdownMenuRadioGroup value={selected}>
                  {agent.map((row) => (
                    <ModeRow
                      key={row.key}
                      value={row.key}
                      name={row.name}
                      lines={[row.description, copy.countsAs(row.countsAs)]}
                      unavailable={row.unavailable}
                      onPick={pick}
                    />
                  ))}
                </DropdownMenuRadioGroup>
              </DropdownMenuSubContent>
            </DropdownMenuSub>
          </>
        ) : null}
        <DropdownMenuSeparator />
        <p className="px-2 py-1.5 text-xs text-muted-foreground">{copy.appliesNext}</p>
      </DropdownMenuContent>
    </DropdownMenu>
  )
}

function ModeRow({
  value,
  name,
  icon: Icon,
  lines,
  tag = null,
  unavailable,
  onPick,
}: {
  value: string
  name: string
  icon?: LucideIcon
  /** Under the name; an absent line (an agent mode with no description) is skipped. */
  lines: readonly (string | null | undefined)[]
  tag?: string | null
  /** Why the row cannot be picked; null when it can. The reason is part of the row, so a screen reader reads it. */
  unavailable: string | null
  onPick(value: string): void
}) {
  return (
    <DropdownMenuRadioItem
      value={value}
      label={name}
      disabled={unavailable !== null}
      closeOnClick
      onClick={() => onPick(value)}
      data-testid={`mode-row-${value}`}
      className="items-start pointer-coarse:min-h-11"
    >
      {Icon ? <Icon aria-hidden className="mt-0.5" /> : null}
      <span className="flex min-w-0 flex-col">
        <span className="flex flex-wrap items-center gap-x-1.5 gap-y-0.5">
          {name}
          {tag ? <Badge variant="muted">{tag}</Badge> : null}
          {unavailable ? <Badge variant="warning">{unavailable}</Badge> : null}
        </span>
        {lines.map((line) =>
          line ? (
            <span key={line} className="text-xs text-muted-foreground">
              {line}
            </span>
          ) : null,
        )}
      </span>
    </DropdownMenuRadioItem>
  )
}

/** The server's notes about the mode in force: a pick held under the agent's ceiling, an unreadable stored pick. */
export function ModeWarnings({
  warnings,
  className,
}: {
  warnings: readonly string[]
  className?: string
}) {
  if (warnings.length === 0) return null
  return (
    <ul
      aria-label={copy.warningsLabel}
      data-testid="mode-warnings"
      className={cn('flex flex-col gap-1 text-xs text-muted-foreground', className)}
    >
      {warnings.map((warning) => (
        <li key={warning} className="flex items-start gap-1.5">
          <TriangleAlert aria-hidden className="mt-0.5 size-3.5 shrink-0 text-warning" />
          {warning}
        </li>
      ))}
    </ul>
  )
}
