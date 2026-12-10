/**
 * What a harness turn says about its mode: the mode it runs in (the harness's own name for it when the server gives one,
 * and why, when it is not what was asked) at the top of
 * its work log, and, where each happened among the calls, a switch the agent made to one of its own modes and a call
 * the mode refused. Plain lines: the page's announcer is the only live region.
 */
import { Ban, Shuffle } from 'lucide-react'
import { Badge } from '@nasiko/ui/primitives/badge'
import type { CodingNotice, ModeState } from '../codingEvents'
import { copy } from '../copy'

/**
 * The harness's own mode by its name ("Manual"), with the level Nasiko holds it to; on a server that names none, the
 * level ("Ask mode") and the agent's mode id.
 */
export function ModeLine({ mode }: { mode: ModeState | null }) {
  if (!mode) return null
  const level = copy.coding.modeLabel(mode.canonical)
  return (
    <p className="flex flex-wrap items-center gap-2 px-2 text-xs" data-testid="mode-line">
      <Badge variant="muted">{mode.modeName ?? level}</Badge>
      {mode.modeName ? (
        <span className="text-muted-foreground">{copy.coding.countsAs(level)}</span>
      ) : mode.agentModeId ? (
        <span className="text-muted-foreground">{copy.coding.agentMode(mode.agentModeId)}</span>
      ) : null}
      {mode.warning ? <span className="text-warning">{mode.warning}</span> : null}
    </p>
  )
}

export function ModeNotice({ notice }: { notice: CodingNotice }) {
  return (
    <p
      className="flex min-h-8 items-start gap-2 px-2 py-1 text-sm text-muted-foreground"
      data-testid="mode-notice"
      data-notice={notice.kind}
    >
      {notice.kind === 'switched' ? (
        <>
          <Shuffle className="mt-0.5 size-4 shrink-0" aria-hidden />
          <span>{copy.coding.switchedNotice(notice.agentModeId)}</span>
        </>
      ) : (
        <>
          <Ban className="mt-0.5 size-4 shrink-0 text-warning" aria-hidden />
          <span>{copy.coding.deniedNotice(notice.toolKind, notice.reason)}</span>
        </>
      )}
    </p>
  )
}
