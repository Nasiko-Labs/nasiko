/**
 * Evals' ways in from other pages (PRD "Information architecture and entry points"):
 * - TokenOps › Monitor: "You spent $X on Claude Code in the last 30 days" with "Test on cheaper models" and "Not now"
 *   (remembered per browser);
 * - Observe › Sessions: a checkbox on each Claude Code row, "Can it become a task?", and a bulk bar
 *   "Test on other models" that opens Step 1 with those sessions ticked.
 */
import { Link } from '@tanstack/react-router'
import { FlaskConical } from 'lucide-react'
import { useState } from 'react'
import { asButton, Button } from '@nasiko/ui/primitives/button'
import { useMonitorHint } from './api'
import { copy } from './copy'
import { usdWhole } from './logic'

const DISMISSED = 'nasiko.evals.monitorCard.dismissed'

function readDismissed(): boolean {
  try {
    return globalThis.localStorage?.getItem(DISMISSED) === '1'
  } catch {
    return false
  }
}

/** Monitor's entry card: shown when there is any Claude Code spend in the last 30 days and not put away with "Not now". */
export function EvalsMonitorCard() {
  const hint = useMonitorHint()
  const [hidden, setHidden] = useState(readDismissed)
  if (hidden || !hint.data?.show) return null
  return (
    <section className="flex flex-wrap items-center gap-4 rounded-xl border border-border bg-card px-5 py-4">
      <FlaskConical aria-hidden className="size-6 text-muted-foreground" />
      <div className="min-w-64 flex-1">
        <h3 className="text-sm font-semibold">
          {copy.entry.monitorTitle(usdWhole(hint.data.spend), hint.data.sessions)}
        </h3>
        <p className="mt-1 text-sm text-muted-foreground">{copy.entry.monitorBody}</p>
      </div>
      <Button
        variant="ghost"
        onClick={() => {
          try {
            globalThis.localStorage?.setItem(DISMISSED, '1')
          } catch {
            // No storage: hidden for this visit only.
          }
          setHidden(true)
        }}
      >
        {copy.entry.notNow}
      </Button>
      <Link to="/evals/new" {...asButton({})}>
        {copy.entry.test}
      </Link>
    </section>
  )
}
