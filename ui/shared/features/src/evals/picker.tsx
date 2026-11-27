/** Observe › Sessions' picking for Evals (docs/superpowers/specs/2026-11-27-evals-redesign.md, PRD "Test on other models"). */
import { Link } from '@tanstack/react-router'
import { FlaskConical } from 'lucide-react'
import { useState, type ReactNode } from 'react'
import { cn } from '@nasiko/ui/lib/utils'
import { asButton, Button } from '@nasiko/ui/primitives/button'
import { Checkbox } from '@nasiko/ui/primitives/checkbox'
import { useEligibility } from './api'
import { copy } from './copy'
import { Chip } from './parts'

/** What a session row is, for Evals: only Claude Code sessions can become tasks today. */
export type EvalRowKind = 'claude' | 'other-harness' | 'agent'

export interface EvalPicker {
  /** The checkbox cell for a row (an empty cell keeps the columns lined up). */
  pick: (id: string, title: string, kind: EvalRowKind) => ReactNode
  /** "Can it become a task?" for a row. */
  label: (id: string, kind: EvalRowKind, harness: string) => ReactNode
  /** The bulk bar while something is ticked. */
  bar: ReactNode
}

/** Observe › Sessions' picking: checkboxes on Claude Code rows, their labels, and the bulk bar. */
export function useEvalPicker(claudeIds: readonly string[]): EvalPicker {
  const [sel, setSel] = useState<ReadonlySet<string>>(new Set())
  const labels = useEligibility(claudeIds)
  const ready = [...sel].filter((id) => labels.data?.[id] === 'ready').length
  const [bold, rest] = copy.entry.bulk(sel.size, ready)
  return {
    pick: (id, title, kind) => (
      <span className="flex w-9 shrink-0 items-center justify-center">
        {kind === 'claude' ? (
          <Checkbox
            checked={sel.has(id)}
            aria-label={copy.entry.selectRow(title)}
            onCheckedChange={(on) => {
              const next = new Set(sel)
              if (on) next.add(id)
              else next.delete(id)
              setSel(next)
            }}
          />
        ) : null}
      </span>
    ),
    label: (id, kind, harness) => {
      // Agent rows get no label: there are many, and the missing checkbox already says they can't be picked.
      if (kind === 'agent') return null
      if (kind === 'other-harness')
        return (
          <span className="text-xs text-muted-foreground">{copy.entry.unsupported(harness)}</span>
        )
      const l = labels.data?.[id]
      return l ? <Chip tone={l === 'ready' ? 'ok' : 'muted'}>{copy.label[l]}</Chip> : null
    },
    bar: sel.size ? (
      <div className="sticky bottom-0 z-20 -mx-4 flex flex-wrap items-center gap-3 border-t border-border bg-background px-4 py-3 text-sm">
        <span className="min-w-0 flex-1">
          <b className="font-semibold">{bold}</b>
          {rest}
        </span>
        <Button variant="ghost" onClick={() => setSel(new Set())}>
          {copy.entry.clear}
        </Button>
        <Link
          to="/evals/new"
          search={{ sessions: [...sel].join(',') }}
          {...asButton({ className: cn(!ready && 'pointer-events-none opacity-50') })}
          aria-disabled={!ready}
        >
          <FlaskConical aria-hidden />
          {copy.entry.testOther}
        </Link>
      </div>
    ) : null,
  }
}
