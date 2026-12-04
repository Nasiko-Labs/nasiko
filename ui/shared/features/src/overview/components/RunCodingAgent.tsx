/**
 * "Run a coding agent": the way into Code from Home. One button per harness the catalog lists (`/code?harness=<id>`,
 * the launcher on that harness), and how the caller's sessions stand ("1 session running · 3 sleeping", over the
 * loaded page of `GET /api/sessions`; nothing when none is either). Shown only while Code is (`code/nav.ts`
 * `useCodeHarnesses`: hidden while coding sessions are off, not set up, loading or unreadable). One of the Overview's
 * cards (`Card`), with Code as its owning page.
 */
import { Link } from '@tanstack/react-router'
import { CodeXml } from 'lucide-react'
import { asButton } from '@nasiko/ui/primitives/button'
import { codingSessionRows, useCodingSessions } from '@nasiko/features/chat/coding/api'
import { useCodeHarnesses } from '@nasiko/features/code/nav'
import { copy } from '../copy'
import { Card, TOUCH } from './Card'

const ID = 'home-run-coding-agent'
const RUNNING = new Set(['running', 'starting'])
const SLEEPING = new Set(['parked', 'stopping'])

export function RunCodingAgent({ className }: { className?: string }) {
  const harnesses = useCodeHarnesses()
  if (!harnesses) return null
  return (
    <Card
      id={ID}
      title={copy.code.title}
      to="/code"
      linkLabel={copy.code.link}
      className={className}
    >
      <p className="text-sm text-muted-foreground">{copy.code.line}</p>
      <ul aria-label={copy.code.harnesses} className="mt-3 flex flex-wrap gap-2">
        {harnesses.map((h) => (
          <li key={h.id}>
            <Link
              to="/code"
              search={{ harness: h.id }}
              {...asButton({ variant: 'outline', size: 'sm', className: TOUCH })}
            >
              <CodeXml aria-hidden />
              {h.name}
            </Link>
          </li>
        ))}
      </ul>
      <SessionCounts />
    </Card>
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
      className="mt-2 text-xs text-muted-foreground tabular-nums"
      data-testid="coding-session-counts"
    >
      {text}
    </p>
  ) : null
}
