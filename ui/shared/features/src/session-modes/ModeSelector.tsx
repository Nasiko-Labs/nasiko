/**
 * The session-mode picker (TRD TECH-2026-019 §12): the session's harness's own modes as radio rows, under the
 * harness's names and descriptions, the mode in force chosen, a row the agent's ceiling forbids disabled with its
 * reason, and under each the Nasiko level it counts as, small. Presentational: it takes the server's view
 * (`GET /api/sessions/{id}/modes`) and reports a pick as `agent:<id>`; `SessionModePicker` is the connected one. It sits
 * in the chat composer's `targetSlot` for a conversation with a harness agent (`chat/components/SessionModeSlot.tsx`).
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
  DropdownMenuTrigger,
} from '@nasiko/ui/primitives/dropdown-menu'
import { copy } from './copy'
import { modeRows, selectedKey, triggerText, type ModeRow as Row } from './logic'
import type { SessionMode, SessionModes } from './types'

/** One icon per level, so a mode's strictness reads the same whichever harness names it. */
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
  /** `agent:<id>`, as `PUT /api/sessions/{id}/mode` (and a session's create) takes it. */
  onPick(mode: string): void
  className?: string
}

export function ModeSelector({ modes, saving = false, onPick, className }: ModeSelectorProps) {
  const text = triggerText(modes)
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
          <DropdownMenuRadioGroup value={selectedKey(modes)}>
            {modeRows(modes).map((row) => (
              <ModeRow key={row.key} row={row} onPick={pick} />
            ))}
          </DropdownMenuRadioGroup>
        </DropdownMenuGroup>
        <DropdownMenuSeparator />
        <p className="px-2 py-1.5 text-xs text-muted-foreground">{copy.appliesNext}</p>
      </DropdownMenuContent>
    </DropdownMenu>
  )
}

function ModeRow({ row, onPick }: { row: Row; onPick(value: string): void }) {
  const Icon = ICONS[row.level]
  return (
    <DropdownMenuRadioItem
      value={row.key}
      label={row.name}
      // Why it cannot be picked is part of the row, so a screen reader reads it.
      disabled={row.unavailable !== null}
      closeOnClick
      onClick={() => onPick(row.key)}
      data-testid={`mode-row-${row.key}`}
      className="items-start pointer-coarse:min-h-11"
    >
      <Icon aria-hidden className="mt-0.5" />
      <span className="flex min-w-0 flex-col">
        <span className="flex flex-wrap items-center gap-x-1.5 gap-y-0.5">
          {row.name}
          {row.isDefault ? <Badge variant="muted">{copy.defaultTag}</Badge> : null}
          {row.unavailable ? <Badge variant="warning">{row.unavailable}</Badge> : null}
        </span>
        {row.description ? (
          <span className="text-xs text-muted-foreground">{row.description}</span>
        ) : null}
        <span className="text-2xs text-muted-foreground" data-testid="mode-counts-as">
          {copy.countsAs(row.countsAs)}
        </span>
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
