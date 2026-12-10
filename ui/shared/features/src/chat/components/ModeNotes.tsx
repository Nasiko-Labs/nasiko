/**
 * What a harness turn says about its mode: the mode it runs in (and why, when it is not what was asked), the
 * agent's own mode when it switched to one mid-turn, and the calls the mode refused. Plain lines: the page's
 * announcer is the only live region.
 */
import { Ban, Shuffle } from 'lucide-react'
import { Badge } from '@nasiko/ui/primitives/badge'
import type { CodingState } from '../codingEvents'
import { copy } from '../copy'
import { keyed } from '../keyed'

export function ModeNotes({ coding }: { coding: CodingState }) {
  const { mode, notices } = coding
  if (!mode && !notices.length) return null
  return (
    <div className="space-y-1 text-xs" data-testid="mode-notes">
      {mode ? (
        <p className="flex flex-wrap items-center gap-2">
          <Badge variant="muted">{copy.coding.modeLabel(mode.canonical)}</Badge>
          {mode.agentModeId ? (
            <span className="text-muted-foreground">{copy.coding.agentMode(mode.agentModeId)}</span>
          ) : null}
          {mode.warning ? <span className="text-warning">{mode.warning}</span> : null}
        </p>
      ) : null}
      {keyed(notices, 'n').map((notice) => (
        <p
          key={notice.key}
          className="flex items-start gap-2 text-muted-foreground"
          data-notice={notice.kind}
        >
          {notice.kind === 'switched' ? (
            <>
              <Shuffle className="mt-0.5 size-3.5 shrink-0" aria-hidden />
              <span>{copy.coding.switchedNotice(notice.agentModeId)}</span>
            </>
          ) : (
            <>
              <Ban className="mt-0.5 size-3.5 shrink-0 text-warning" aria-hidden />
              <span>{copy.coding.deniedNotice(notice.toolKind, notice.reason)}</span>
            </>
          )}
        </p>
      ))}
    </div>
  )
}
