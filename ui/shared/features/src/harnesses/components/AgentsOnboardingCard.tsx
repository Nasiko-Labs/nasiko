/**
 * The coding-agent onboarding card (onboarding.ts). In the desktop app it asks first, then shows the desktop's own
 * run; in a browser it shows the setup guide's install and connect commands (running them is the consent), then the
 * runs local clients report. Phase changes are spoken through the card's one polite live region.
 */
import { useEffect, useRef } from 'react'
import { AlertTriangle } from 'lucide-react'
import { Announcer } from '@nasiko/ui/composites/announcer'
import { useAnnounce } from '@nasiko/ui/composites/announce'
import { CopyButton } from '@nasiko/ui/composites/copy-button'
import { Button } from '@nasiko/ui/primitives/button'
import { Card } from '@nasiko/ui/primitives/card'
import { useCodeHarnesses } from '@nasiko/features/code/nav'
import {
  HarnessSetupHeading,
  HarnessSetupSteps,
  LocalSetup,
  RunInNasiko,
  RunInNasikoHeading,
} from '@nasiko/features/onboarding/HarnessSetup'
import { copy as pageCopy } from '../copy'
import type { AgentsOnboarding, CardView, DesktopControl } from '../onboarding'
import { rejectedTurns, shownPhase, type SyncRun } from '../runs'
import { RunBlock } from './AgentsOnboardingRun'
import { ChatHistoryNotice } from './ChatHistoryNotice'
import { HarnessOptimization } from './HarnessOptimization'

const copy = pageCopy.agentsOnboarding

export function AgentsOnboardingCard({ onboarding }: { onboarding: AgentsOnboarding }) {
  const { view } = onboarding
  if (!view) return null
  return (
    <Announcer>
      <Card
        data-tour="harnesses-connect"
        className="gap-5 p-5 md:p-6"
        render={
          <section aria-labelledby="agents-onboarding-title" data-testid="agents-onboarding" />
        }
      >
        <CardBody view={view} onboarding={onboarding} />
        <PhaseAnnouncer view={view} />
      </Card>
    </Announcer>
  )
}

function CardBody({ view, onboarding }: { view: CardView; onboarding: AgentsOnboarding }) {
  const { desktop, retry, mode, waiting } = onboarding
  const busy = !!desktop?.busy
  const harnesses = useCodeHarnesses()
  switch (view.kind) {
    case 'command':
      // While Code lists a harness, running one in Nasiko leads and the commands fold under it (user 2026-12-07), as
      // in the setup guide's last step. Its sessions are Code's, not this page's: the card says where they are.
      if (harnesses)
        return (
          <>
            {/* As the mockup (user 2026-12-07): what it is on the left, a button per harness on the right, and the
                local route as the card's foot, edge to edge. */}
            <div className="flex flex-wrap items-center justify-between gap-x-6 gap-y-4">
              <div className="min-w-0 flex-[1_1_26rem]">
                <RunInNasikoHeading id="agents-onboarding-title" />
              </div>
              <RunInNasiko harnesses={harnesses} layout="row" />
            </div>
            <LocalSetup variant="band" className="-mx-5 -mb-5 md:-mx-6 md:-mb-6">
              <ChatHistoryNotice />
            </LocalSetup>
          </>
        )
      return (
        <>
          <HarnessSetupHeading id="agents-onboarding-title" />
          {/* The setup guide's own steps (onboarding/HarnessStep.tsx): `nasiko connect` signs in, then sets up the
              coding agents, which reports the run this card follows. */}
          <HarnessSetupSteps />
          <ChatHistoryNotice />
        </>
      )
    case 'ask':
      return (
        <>
          <Title>{copy.title}</Title>
          <p className="max-w-[70ch] text-sm text-muted-foreground">{copy.body}</p>
          <ChatHistoryNotice />
          <div className="flex flex-wrap gap-2">
            <Button size="sm" disabled={busy} onClick={() => desktop?.act('start')}>
              {copy.yes}
            </Button>
            <Button
              size="sm"
              variant="outline"
              disabled={busy}
              onClick={() => desktop?.act('decline')}
            >
              {copy.notNow}
            </Button>
          </div>
          <ActionError desktop={desktop} />
        </>
      )
    case 'declined':
    case 'idle':
      return (
        <>
          <div className="flex flex-wrap items-center justify-between gap-2">
            <h2 id="agents-onboarding-title" className="text-sm text-muted-foreground">
              {view.kind === 'declined' ? copy.declined : copy.idle}
            </h2>
            <Button
              size="sm"
              variant="outline"
              disabled={busy}
              onClick={() => desktop?.act('start')}
            >
              {copy.findMyAgents}
            </Button>
          </div>
          <ActionError desktop={desktop} />
        </>
      )
    case 'running':
    case 'finished':
      return (
        <>
          <div className="flex flex-col gap-1">
            <Title>{view.kind === 'running' ? copy.runningTitle : finishedTitle(view.runs)}</Title>
            {view.kind === 'running' ? (
              <p className="text-sm text-muted-foreground">{copy.runningBody}</p>
            ) : null}
          </div>
          {/* One block per device, a hairline apart. */}
          <div className="flex flex-col divide-y [&>*]:py-5 [&>*:first-child]:pt-0 [&>*:last-child]:pb-0">
            {view.runs.map((run) => (
              <RunBlock key={run.device_id} run={run} retry={retry} waiting={waiting} />
            ))}
          </div>
          {view.runs.some((r) => r.phase === 'failed') ? (
            desktop ? (
              <TryAgain desktop={desktop} runs={view.runs} />
            ) : mode === 'browser' ? (
              <Command />
            ) : null
          ) : view.kind === 'finished' ? (
            <HarnessOptimization />
          ) : null}
          <ActionError desktop={desktop} />
        </>
      )
  }
}

function finishedTitle(runs: readonly SyncRun[]) {
  if (runs.some((r) => r.phase === 'failed' || r.agents.some((a) => a.import.status === 'failed')))
    return copy.failedTitle
  return runs.some((r) => rejectedTurns(r) > 0) ? copy.rejectedTitle : copy.doneTitle
}

function Title({ children }: { children: string }) {
  return (
    <h2 id="agents-onboarding-title" className="text-base font-semibold">
      {children}
    </h2>
  )
}

/** A failed run's CLI command with its Copy button: `nasiko agents setup` resumes the import. */
function Command() {
  return (
    <div className="flex flex-col gap-2 text-sm">
      <p className="text-muted-foreground">{copy.commandBody}</p>
      <div className="flex flex-wrap items-center gap-2">
        <pre className="overflow-x-auto rounded-md bg-muted px-3 py-2 text-xs">
          <code>{copy.command}</code>
        </pre>
        <CopyButton text={copy.command} label={copy.copyCommand} />
      </div>
      <ChatHistoryNotice />
    </div>
  )
}

/** A failed desktop run starts again: Retry when it had turns refused (it re-queues them), else Start. */
function TryAgain({ desktop, runs }: { desktop: DesktopControl; runs: readonly SyncRun[] }) {
  const action = runs.some((r) => rejectedTurns(r) > 0) ? 'retry' : 'start'
  return (
    <div>
      <Button
        size="sm"
        variant="outline"
        disabled={!!desktop.busy}
        onClick={() => desktop.act(action)}
      >
        {copy.tryAgain}
      </Button>
    </div>
  )
}

/** A desktop start or decline that failed: what happened, and Try again repeats it. (A failed Retry says so on its
 *  run.) */
function ActionError({ desktop }: { desktop: DesktopControl | null }) {
  const failed = desktop?.failedAction
  if (!desktop || !failed || failed === 'retry') return null
  return (
    <div role="alert" className="flex flex-wrap items-center gap-2 text-sm text-destructive">
      <AlertTriangle aria-hidden className="size-4" />
      <span>{copy.actionFailed(desktop.error)}</span>
      <Button
        size="sm"
        variant="outline"
        disabled={!!desktop.busy}
        onClick={() => desktop.act(failed)}
      >
        {copy.tryAgain}
      </Button>
    </div>
  )
}

/** Speaks each phase change once: each run's discovering → connecting → importing → sending → done/failed. */
function PhaseAnnouncer({ view }: { view: CardView }) {
  const announce = useAnnounce()
  const message = phaseMessage(view)
  const last = useRef<string | null>(null)
  useEffect(() => {
    if (message === last.current) return
    const first = last.current === null
    last.current = message
    // The card's first state is on screen already: speak changes only.
    if (!first && message) announce(message)
  }, [message, announce])
  return null
}

function phaseMessage(view: CardView): string | null {
  const a = copy.announce
  if (view.kind !== 'running' && view.kind !== 'finished') return null
  return view.runs
    .map((r) => {
      switch (shownPhase(r)) {
        case 'discovering':
          return a.discovering(r.device_name)
        case 'connecting':
          return a.connecting(r.device_name)
        case 'importing':
          return a.importing(r.device_name)
        case 'sending':
          return a.sending(r.device_name)
        case 'done':
          return a.done(r.device_name)
        case 'failed':
          return a.failed(r.device_name)
        case 'awaiting_consent':
          return ''
      }
    })
    .filter(Boolean)
    .join(' ')
}
