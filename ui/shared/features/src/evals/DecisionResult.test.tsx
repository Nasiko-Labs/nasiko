import { render, screen } from '@testing-library/react'
import { describe, expect, it } from 'vitest'
import { copy } from './copy'
import { DecisionResult } from './EvalsPage'
import type { EvalDecision } from './types'

describe('model switch decision', () => {
  const models = [{ id: 'candidate', name: 'Candidate' }]
  const pass: EvalDecision = {
    verdict: 'pass',
    paired: 12,
    reasons: [],
    savings: 0.25,
    difference: { value: 0, low95: -0.04, high95: 0.04 },
    models: [
      {
        model: 'candidate',
        resolved: { value: 0.75, low95: 0.5, high95: 1 },
        cost_per_task_usd: 0.03,
        share_of_reference: 0.75,
      },
    ],
  }
  it('names a passing switch and displays its server estimates', () => {
    render(<DecisionResult d={pass} models={models} />)
    expect(screen.getByText(copy.decision.verdict.pass!)).toBeVisible()
    expect(screen.getByText(/Resolved 75.0%.*50.0% to 100.0%/)).toBeVisible()
    expect(screen.getByText(/75.0% of the reference cost/)).toBeVisible()
    expect(screen.getByText(copy.decision.savings('25.0%'))).toBeVisible()
  })
  it('explains a cost-only block without claiming quality fell', () => {
    render(
      <DecisionResult
        d={{ ...pass, verdict: 'block', reasons: ['savings_below_minimum'] }}
        models={models}
      />,
    )
    expect(screen.getByText(copy.decision.verdict.block!)).toBeVisible()
    expect(screen.getByText(copy.decision.reasons.savings_below_minimum!)).toBeVisible()
  })
  it('explains why measured savings cannot settle an uncertain quality comparison', () => {
    render(
      <DecisionResult
        d={{
          ...pass,
          paired: 10,
          verdict: 'insufficient_evidence',
          reasons: ['quality_inconclusive'],
          difference: { value: 0, low95: -0.355, high95: 0.355 },
          savings: 0.5,
        }}
        models={models}
      />,
    )
    expect(screen.getByText(copy.decision.verdict.insufficient_evidence!)).toBeVisible()
    expect(screen.getByText(copy.decision.reasons.quality_inconclusive!)).toBeVisible()
    expect(screen.getByText(copy.decision.savings('50.0%'))).toBeVisible()
  })
  it('withholds savings and cost shares when the model has no settled price', () => {
    render(
      <DecisionResult
        d={{
          ...pass,
          verdict: 'insufficient_evidence',
          reasons: ['unpriced_attempt'],
          models: pass.models.map((m) => ({
            ...m,
            cost_per_task_usd: null,
            share_of_reference: null,
          })),
          savings: null,
        }}
        models={models}
      />,
    )
    expect(screen.getByText(copy.decision.verdict.insufficient_evidence!)).toBeVisible()
    expect(screen.getByText(copy.decision.reasons.unpriced_attempt!)).toBeVisible()
    expect(screen.getByText(/Price unavailable/)).toBeVisible()
    expect(screen.queryByText(/^Saving /)).toBeNull()
    expect(screen.queryByText(/of the reference cost/)).toBeNull()
  })
})
