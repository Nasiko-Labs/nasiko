/**
 * "Run a coding agent": the way into Code from Home. One button per harness the catalog lists (`/code?harness=<id>`,
 * the launcher on that harness), and how the caller's sessions stand ("1 session running · 3 sleeping", over the
 * loaded page of `GET /api/sessions`; nothing when none is either). Shown only while Code is (`code/nav.ts`
 * `useCodeHarnesses`: hidden while coding sessions are off, not set up, loading or unreadable). Code's own way in, so it
 * is drawn with the Nasiko UI Design System (`NdsBanner`, `NdsButton`), not as the Overview's other cards.
 */
import { Link } from '@tanstack/react-router'
import { CodeXml } from 'lucide-react'
import { cn } from '@nasiko/ui/lib/utils'
import { NdsBanner } from '@nasiko/ui/nasiko/banner'
import { asNdsButton } from '@nasiko/ui/nasiko/button'
import { codingSessionRows, useCodingSessions } from '@nasiko/features/chat/coding/api'
import { useCodeHarnesses } from '@nasiko/features/code/nav'
import { copy } from '../copy'
import { TOUCH } from './Card'

const ID = 'home-run-coding-agent'
const RUNNING = new Set(['running', 'starting'])
const SLEEPING = new Set(['parked', 'stopping'])

export function RunCodingAgent({ className }: { className?: string }) {
  const harnesses = useCodeHarnesses()
  if (!harnesses) return null
  return (
    <NdsBanner
      render={<section aria-labelledby={ID} data-testid={ID} data-tour={ID} />}
      className={cn('min-w-0 flex-wrap sm:flex-nowrap', className)}
      icon={<CodeXml />}
      title={copy.code.title}
      titleAs="h2"
      titleId={ID}
      body={copy.code.line}
      action={
        <Link to="/code" {...asNdsButton({ variant: 'link', size: 'sm', className: TOUCH })}>
          {copy.code.link} <span aria-hidden>→</span>
        </Link>
      }
    >
      <ul aria-label={copy.code.harnesses} className="mt-3 flex flex-wrap gap-2">
        {harnesses.map((h) => (
          <li key={h.id}>
            <Link
              to="/code"
              search={{ harness: h.id }}
              {...asNdsButton({ variant: 'secondary', size: 'sm', className: TOUCH })}
            >
              {h.name}
            </Link>
          </li>
        ))}
      </ul>
      <SessionCounts />
    </NdsBanner>
  )
}

/** The caller's sessions by state, read only once the card shows. */
function SessionCounts() {
  const list = useCodingSessions()
  const rows = codingSessionRows(list.data)
  const text = copy.code.counts(
    rows.filter((s) => RUNNING.has(s.runtime_state)).length,
    rows.filter((s) => SLEEPING.has(s.runtime_state)).length,
  )
  return text ? (
    <p
      className="mt-2 text-nds-body-tertiary text-nds-secondary tabular-nums"
      data-testid="coding-session-counts"
    >
      {text}
    </p>
  ) : null
}
