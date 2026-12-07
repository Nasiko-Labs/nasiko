/**
 * The CLI commands that bring a developer's coding harnesses in: install, then connect to this server, and what
 * happens next. One block for the setup guide's last step (HarnessStep.tsx) and Coding harnesses' empty state
 * (harnesses/components/AgentsOnboardingCard.tsx), so the two never drift apart. While Code lists a harness, both
 * lead with running one in Nasiko (`RunInNasiko`) and fold the commands under `LocalSetup` (user 2026-12-07).
 */
import type { ReactNode } from 'react'
import { Link } from '@tanstack/react-router'
import { ArrowRight, ChevronRight, CodeXml } from 'lucide-react'
import { CopyButton } from '@nasiko/ui/composites/copy-button'
import { asButton } from '@nasiko/ui/primitives/button'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@nasiko/ui/primitives/collapsible'
import { cn } from '@nasiko/ui/lib/utils'
import type { Harness } from '@nasiko/features/chat/coding/api'
import { connectCommand } from '@nasiko/features/cli/commands'
import { copy as cliCopy } from '@nasiko/features/cli/copy'
import { copy as guideCopy } from './copy'

const copy = guideCopy.harness

/** The block's title and intro as a card heading; `id` names it for the card's `aria-labelledby`. */
export function HarnessSetupHeading({ id }: { id: string }) {
  return (
    <div className="flex flex-col gap-1">
      <h2 id={id} className="text-base font-semibold">
        {copy.title}
      </h2>
      <p className="max-w-[70ch] text-sm text-muted-foreground">{copy.intro}</p>
    </div>
  )
}

/**
 * "Run coding agents in Nasiko" as a card heading, for Coding harnesses: that page reports local harnesses only, so it
 * also says where these sessions are listed.
 */
export function RunInNasikoHeading({ id }: { id: string }) {
  return (
    <div className="flex flex-col gap-1">
      <h2 id={id} className="text-base font-semibold">
        {copy.run.title}
      </h2>
      <p className="max-w-[70ch] text-sm text-muted-foreground">
        {copy.run.intro} {copy.run.where}
      </p>
      <p className="text-xs text-muted-foreground">{copy.run.repo}</p>
    </div>
  )
}

export function HarnessSetupSteps() {
  const steps = [
    { label: copy.steps.install, command: cliCopy.install.unixCommand },
    { label: copy.steps.connect, command: connectCommand() },
  ]
  return (
    <>
      <ol className="flex flex-col gap-4">
        {steps.map((s, i) => (
          <li key={s.label} className="flex gap-3">
            <span
              aria-hidden
              className="flex size-6 shrink-0 items-center justify-center rounded-md border font-mono text-xs"
            >
              {i + 1}
            </span>
            <div className="flex min-w-0 flex-1 flex-col gap-1.5">
              <span className="text-sm">{s.label}</span>
              <div className="flex items-center gap-2 rounded-md border bg-muted/50 py-1 pr-1 pl-3">
                <span aria-hidden className="font-mono text-xs text-muted-foreground select-none">
                  $
                </span>
                <code className="min-w-0 flex-1 font-mono text-xs break-all whitespace-pre-wrap">
                  {s.command}
                </code>
                <CopyButton text={s.command} label={copy.copy(s.label)} />
              </div>
            </div>
          </li>
        ))}
      </ol>
      <p className="text-sm text-muted-foreground">{copy.after}</p>
    </>
  )
}

/**
 * One way in per harness Code lists, each to its launcher (`/code?harness=<id>`): large tiles in the guide, a row of
 * buttons on Coding harnesses. `onStart` takes a plain click instead of following the link (the guide closes itself
 * first); a modified click still opens the link.
 */
export function RunInNasiko({
  harnesses,
  layout,
  onStart,
}: {
  harnesses: readonly Harness[]
  layout: 'tiles' | 'row'
  onStart?(harnessId: string): void
}) {
  const tiles = layout === 'tiles'
  return (
    <ul
      aria-label={copy.run.title}
      className={cn(
        tiles
          ? 'grid grid-cols-[repeat(auto-fit,minmax(11rem,1fr))] gap-3'
          : 'flex flex-wrap gap-2',
      )}
    >
      {harnesses.map((h) => (
        <li key={h.id} className={tiles ? 'grid' : undefined}>
          <Link
            to="/code"
            search={{ harness: h.id }}
            data-testid="run-in-nasiko"
            onClick={(e) => {
              if (!onStart || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey)
                return
              e.preventDefault()
              onStart(h.id)
            }}
            {...asButton({
              variant: 'outline',
              size: tiles ? 'default' : 'lg',
              className: tiles
                ? 'h-auto flex-col items-start gap-3 rounded-xl p-4 text-left whitespace-normal'
                : 'rounded-lg pointer-coarse:min-h-11',
            })}
          >
            {tiles ? (
              <>
                <span
                  aria-hidden
                  className="flex size-9 items-center justify-center rounded-lg bg-muted"
                >
                  <CodeXml className="size-4" />
                </span>
                <span className="flex flex-col gap-0.5">
                  <span className="text-base font-semibold">{h.name}</span>
                  <span className="flex items-center gap-1 text-xs font-normal text-muted-foreground">
                    {copy.run.start} <ArrowRight aria-hidden className="size-3" />
                  </span>
                </span>
              </>
            ) : (
              <>
                <CodeXml aria-hidden />
                {h.name}
              </>
            )}
          </Link>
        </li>
      ))}
    </ul>
  )
}

/**
 * The local route, folded: "Prefer your own machine?", opening to the install and connect commands (and `children`).
 * `box`, a rounded block of its own (the guide); `band`, the foot of the card it ends, edge to edge (`className` pulls
 * it over the card's padding).
 */
export function LocalSetup({
  variant = 'box',
  className,
  children,
}: {
  variant?: 'box' | 'band'
  className?: string
  children?: ReactNode
}) {
  const band = variant === 'band'
  return (
    <Collapsible
      className={cn(
        band ? 'rounded-b-lg border-t bg-muted/30' : 'rounded-xl border bg-muted/30',
        className,
      )}
      data-testid="local-setup"
    >
      <CollapsibleTrigger
        className={cn(
          'group flex w-full items-start gap-3 text-left outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset pointer-coarse:min-h-11',
          band ? 'rounded-b-lg px-5 py-3.5 md:px-6' : 'rounded-xl p-4',
        )}
      >
        <ChevronRight
          aria-hidden
          className="mt-0.5 size-4 shrink-0 text-muted-foreground transition-transform group-data-panel-open:rotate-90 motion-reduce:transition-none"
        />
        <span className="flex flex-col gap-0.5">
          <span className="text-sm font-semibold">{copy.local.title}</span>
          <span className={cn('text-muted-foreground', band ? 'text-xs' : 'text-sm')}>
            {band ? copy.local.lineHere : copy.local.line}
          </span>
        </span>
      </CollapsibleTrigger>
      <CollapsibleContent
        className={cn(
          'flex flex-col gap-4',
          band ? 'px-5 pb-5 pl-12 md:px-6 md:pl-13' : 'px-4 pb-4 pl-11',
        )}
      >
        <HarnessSetupSteps />
        {children}
      </CollapsibleContent>
    </Collapsible>
  )
}
