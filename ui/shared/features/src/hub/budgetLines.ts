/**
 * A session's budgets as lines, the tightest one and its share per turn (AH-8). Pure, and apart from `ledger.ts`: a
 * slot hook loads these with the app shell, and `ledger.ts` pulls in the chat history code.
 */
import type { SessionBudget } from './types'

export interface BudgetLine {
  budget: SessionBudget
  /** Share of the limit this session used, 0-100+. */
  sessionPct: number
  /** Share used before the session started; null when not recorded. */
  beforePct: number | null
}

const PRECEDENCE: SessionBudget['scope'][] = ['session', 'agent', 'owner']

/** The budgets in precedence order (session → agent → owner), with the share each has used. */
export function budgetLines(budgets: readonly SessionBudget[]): BudgetLine[] {
  return [...budgets]
    .sort((a, b) => PRECEDENCE.indexOf(a.scope) - PRECEDENCE.indexOf(b.scope))
    .map((budget) => ({
      budget,
      sessionPct: (budget.session_used_usd / budget.limit_usd) * 100,
      beforePct:
        budget.used_before_usd === null ? null : (budget.used_before_usd / budget.limit_usd) * 100,
    }))
}

/**
 * The tightest budget: the highest share used by the end of the session. A budget whose earlier use isn't recorded is
 * compared on the session's own share. Ties keep precedence (session, agent, owner).
 */
export function tightest(lines: readonly BudgetLine[]): BudgetLine | null {
  let best: BudgetLine | null = null
  for (const l of lines) {
    const pct = (l.beforePct ?? 0) + l.sessionPct
    const bestPct = best ? (best.beforePct ?? 0) + best.sessionPct : -1
    if (pct > bestPct) best = l
  }
  return best
}

/** The share of a budget used by the end of each turn, keyed by turn id: before + this session's turns so far. */
export function runningShare(line: BudgetLine): Map<string, number> {
  const out = new Map<string, number>()
  let used = line.budget.used_before_usd ?? 0
  for (const t of line.budget.turns) {
    used += t.used_usd
    out.set(t.turn_id, (used / line.budget.limit_usd) * 100)
  }
  return out
}
