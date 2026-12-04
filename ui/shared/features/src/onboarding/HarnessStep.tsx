/**
 * The guide's last step (user request 2026-11-05, in place of Spend less and Ready): the CLI commands that bring a
 * developer's coding harnesses into Coding harnesses: install, then connect to this server (user review 2026-11-05: the
 * rest dropped). The installer is the CLI guide's own. The connect names this page's own origin, since a fresh CLI
 * otherwise signs in to the control plane built into its release (NAS-1464). It is the last command (user request
 * 2026-11-15): `nasiko connect` signs in itself, through SSO where the server has it, and then asks which coding agents
 * to connect, offering to move any connected to another server. While Code lists a harness, a link offers to run one on
 * this server instead (`/code`).
 */
import { Link } from '@tanstack/react-router'
import { Bot, MessageSquare, SquareTerminal } from 'lucide-react'
import { Button } from '@nasiko/ui/primitives/button'
import { useCodeHarnesses } from '@nasiko/features/code/nav'
import { copy as guideCopy } from './copy'
import { HarnessSetupSteps } from './HarnessSetup'
import { StepHeading } from './parts'

const copy = guideCopy.harness

/** The nav's own icons for each page. */
const CHOICES = [
  { to: '/harnesses', icon: SquareTerminal, key: 'harnesses' },
  { to: '/chat', icon: MessageSquare, key: 'chat' },
  { to: '/agents', icon: Bot, key: 'agents' },
] as const

/**
 * Into Code, where a harness runs in a sandbox on this server; only while Code lists a harness (`code/nav.ts`). A link
 * (a new tab works); a plain click leaves the guide the way its other ways out do.
 */
function RunHere({ onOpen }: { onOpen(): void }) {
  if (!useCodeHarnesses()) return null
  return (
    <p className="text-sm text-muted-foreground">
      {copy.runHere}{' '}
      <Link
        to="/code"
        onClick={(e) => {
          if (e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return
          e.preventDefault()
          onOpen()
        }}
        className="rounded-sm font-medium text-primary-text underline-offset-4 outline-none hover:underline focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background pointer-coarse:inline-flex pointer-coarse:min-h-11"
      >
        {copy.runOnOpenRuntime}
      </Link>
    </p>
  )
}

export function HarnessStep({
  onOpen,
}: {
  /** Out of the guide to one of these pages. */
  onOpen: (to: '/harnesses' | '/agents' | '/chat' | '/code') => void
}) {
  return (
    <div className="flex flex-col gap-6">
      <StepHeading title={copy.title} intro={copy.intro} />
      <HarnessSetupSteps />
      <RunHere onOpen={() => onOpen('/code')} />
      <section className="flex flex-col gap-3">
        <h3 className="text-sm font-medium">{copy.next}</h3>
        <div className="grid grid-cols-[repeat(auto-fit,minmax(13rem,1fr))] gap-3">
          {CHOICES.map(({ to, icon: Icon, key }) => (
            <Button
              key={to}
              type="button"
              variant="outline"
              onClick={() => onOpen(to)}
              className="h-auto justify-start gap-3 rounded-xl p-4 text-left whitespace-normal"
            >
              <span className="flex size-9 shrink-0 items-center justify-center rounded-lg bg-muted">
                <Icon aria-hidden className="size-4" />
              </span>
              <span className="min-w-0">
                <span className="block font-medium">{copy.choices[key].title}</span>
                <span className="block text-xs font-normal text-muted-foreground">
                  {copy.choices[key].line}
                </span>
              </span>
            </Button>
          ))}
        </div>
      </section>
    </div>
  )
}
