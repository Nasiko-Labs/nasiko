/**
 * How risky a harness session's tool call is, and why: a banner above what the call will do. A call
 * with no risk draws nothing. Severity is told in words as well as colour, and the banner is not a
 * live region: the page's announcer is the only one (the request card's own rule).
 */
import { TriangleAlert } from 'lucide-react'
import { cn } from '@nasiko/ui/lib/utils'
import type { Risk } from '../codingEvents'
import { copy } from '../copy'
import { keyed } from '../keyed'

const TONE: Record<string, string> = {
  low: 'border-border bg-muted/40',
  medium: 'border-warning/50 bg-warning/5',
  high: 'border-destructive/50 bg-destructive/5',
}

export function RiskBanner({ risk }: { risk: Risk }) {
  if (risk.severity === 'none') return null
  return (
    <div
      className={cn('rounded-md border px-3 py-2 text-xs', TONE[risk.severity])}
      data-testid="risk-banner"
      data-severity={risk.severity}
    >
      <p className="flex items-center gap-2 font-medium">
        <TriangleAlert
          className={cn('size-3.5', risk.severity === 'high' ? 'text-destructive' : 'text-warning')}
          aria-hidden
        />
        {copy.coding.risk[risk.severity] ?? risk.severity}
      </p>
      {risk.reasons.length ? (
        <ul className="mt-1 list-disc space-y-0.5 pl-5 text-muted-foreground">
          {keyed(risk.reasons, 'r').map((reason) => (
            <li key={reason.key}>{reason.message}</li>
          ))}
        </ul>
      ) : null}
    </div>
  )
}
