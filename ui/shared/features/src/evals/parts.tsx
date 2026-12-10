/** Pieces every Evals page shares (docs/superpowers/specs/2026-11-27-evals-redesign.md). */
import { Database, Filter, ListChecks, Scale, type LucideIcon } from 'lucide-react'
import type { ReactNode } from 'react'
import { TopBar } from '@nasiko/app-core/shell/TopBar'
import { isEndpointAbsent } from '@nasiko/data-access/detect'
import { StateCard } from '@nasiko/ui/composites/state-card'
import { Stepper } from '@nasiko/ui/composites/stepper'
import { cn } from '@nasiko/ui/lib/utils'
import { Badge } from '@nasiko/ui/primitives/badge'
import { Button } from '@nasiko/ui/primitives/button'
import { copy } from './copy'

/** The page: the breadcrumb past "Evals", then the content, at the same width and padding as other pages (the user, 2026-12-10). */
export function Page({ trail, children }: { trail?: ReactNode[]; children: ReactNode }) {
  return (
    <div className="flex min-h-[calc(100dvh-6rem)] w-full flex-col gap-4">
      <TopBar trail={trail ?? []} />
      {children}
    </div>
  )
}

/** The sticky bar at the foot of a step: a summary on the left, then the step count and the step's actions. */
export function ActionBar({
  summary,
  step,
  children,
}: {
  summary?: ReactNode
  step?: string
  children: ReactNode
}) {
  return (
    <div className="sticky bottom-0 z-20 -mx-4 mt-auto flex flex-wrap items-center gap-x-4 gap-y-2 border-t border-border bg-background px-4 py-3">
      <div className="min-w-0 flex-1 text-sm">{summary}</div>
      {step ? (
        <span className="text-sm whitespace-nowrap text-muted-foreground">{step}</span>
      ) : null}
      <div className="flex flex-wrap items-center gap-2">{children}</div>
    </div>
  )
}

export type Tone = 'ok' | 'warn' | 'bad' | 'info' | 'muted' | 'line'
const TONE: Record<Tone, string> = {
  ok: 'border-success/40 bg-success/10 text-success',
  warn: 'border-warning/50 bg-warning/10 text-warning',
  bad: 'border-destructive/40 bg-destructive/10 text-destructive',
  info: 'border-info/40 bg-info/10 text-info',
  muted: 'border-border bg-muted text-muted-foreground',
  line: 'border-foreground/25 bg-transparent text-foreground',
}
/** A status chip; the colour never carries the meaning alone (the text does). */
export function Chip({
  tone = 'muted',
  className,
  children,
}: {
  tone?: Tone
  className?: string
  children: ReactNode
}) {
  return (
    <Badge variant="outline" className={cn('rounded-full font-medium', TONE[tone], className)}>
      {children}
    </Badge>
  )
}

/** An info or warning box with an icon. */
export function Callout({
  icon: Icon,
  tone = 'muted',
  className,
  children,
}: {
  icon: LucideIcon
  tone?: 'info' | 'warn' | 'muted'
  className?: string
  children: ReactNode
}) {
  return (
    <div
      className={cn(
        'flex items-start gap-3 rounded-lg border px-4 py-3 text-sm',
        tone === 'info' && 'border-transparent bg-info/10',
        tone === 'warn' && 'border-transparent bg-warning/10',
        tone === 'muted' && 'border-border bg-muted/50',
        className,
      )}
    >
      <Icon
        aria-hidden
        className={cn(
          'mt-0.5 size-4 shrink-0',
          tone === 'info'
            ? 'text-info'
            : tone === 'warn'
              ? 'text-warning'
              : 'text-muted-foreground',
        )}
      />
      <div className="min-w-0 flex-1">{children}</div>
    </div>
  )
}

/** A bordered panel with a header (Tasks, Models). */
export function Panel({
  title,
  hint,
  className,
  children,
}: {
  title: ReactNode
  hint?: ReactNode
  className?: string
  children: ReactNode
}) {
  return (
    <section className={cn('rounded-xl border border-border bg-card', className)}>
      <header className="border-b border-border px-4 py-3">
        <h3 className="text-sm font-semibold">{title}</h3>
        {hint ? <p className="mt-1 text-xs text-muted-foreground">{hint}</p> : null}
      </header>
      {children}
    </section>
  )
}

export const SectionLabel = ({ children }: { children: ReactNode }) => (
  <div className="px-4 pt-3 pb-1 text-xs text-muted-foreground">{children}</div>
)

/** The flow's steps: three for engineers, four (scope first) for admins and team leads. */
export function EvalSteps({
  scoped,
  active,
  details,
}: {
  scoped: boolean
  active: number
  details: (string | undefined)[]
}) {
  const titles: [string, LucideIcon][] = scoped
    ? [
        [copy.steps.scope, Filter],
        [copy.steps.sampleOrPick, ListChecks],
        [copy.steps.build, Database],
        [copy.steps.results, Scale],
      ]
    : [
        [copy.steps.pick, ListChecks],
        [copy.steps.build, Database],
        [copy.steps.results, Scale],
      ]
  return (
    <Stepper
      label={copy.steps.label}
      className="my-6"
      active={active}
      steps={titles.map(([title, icon], i) => ({ title, icon, detail: details[i] ?? '—' }))}
    />
  )
}

/** What a failed read means: a server without the routes, or a failure worth retrying. */
export function EvalsError({ error, retry }: { error: unknown; retry: () => void }) {
  return isEndpointAbsent(error) ? (
    <StateCard title={copy.absent}>{copy.absentBody}</StateCard>
  ) : (
    <StateCard
      tone="error"
      title={copy.failed}
      action={
        <Button size="sm" variant="outline" onClick={retry}>
          {copy.retry}
        </Button>
      }
    />
  )
}

/** A five-segment bar for one session's build: done, current (pulsing), failed. */
export function StageBar({
  stage,
  state,
}: {
  stage: number
  state: 'queued' | 'building' | 'ready' | 'cant_use'
}) {
  return (
    <div aria-hidden className="grid w-36 shrink-0 grid-cols-5 gap-0.5">
      {Array.from({ length: 5 }, (_, i) => (
        <span
          key={i}
          className={cn(
            'h-1 rounded-full bg-border',
            i < stage && 'bg-foreground',
            i === stage && state === 'building' && 'bg-info motion-safe:animate-pulse',
            i === stage && state === 'cant_use' && 'bg-destructive',
          )}
        />
      ))}
    </div>
  )
}
