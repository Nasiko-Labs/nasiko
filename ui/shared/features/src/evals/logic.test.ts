import { describe, expect, it } from 'vitest'
import {
  buildEstimate,
  difficultyBands,
  difficultyTakeaway,
  cardOrder,
  headline,
  leadModel,
  lowestCost,
  minutes,
  routeModel,
  runEstimate,
  withOriginal,
} from './logic'
import type { ModelResult, RunRow } from './types'

const m = (
  name: string,
  solved: number,
  cost: number,
  matched: number | null = null,
): ModelResult => ({
  name,
  provider: 'x',
  baseline: name === 'claude-opus-5-5',
  solved,
  matched,
  cost,
  builder: false,
})
const opus = m('claude-opus-5-5', 3, 1.84)
const glm = m('GLM-5.3', 2, 0.58, 2)
const flash = m('GLM-5.3-Flash', 1, 0.07, 1)
const kimi = m('Kimi-K3', 3, 2.2, 3)

describe('Evals arithmetic (docs/superpowers/specs/2026-11-27-evals-redesign.md)', () => {
  it('words a cheaper model in dollars and keeps the task count', () => {
    const h = headline({ models: [opus, glm, flash], tasks: 3, original_cost: 6.41 }, glm)
    expect(h.line).toBe('GLM-5.3 solved 2 of the 3 tasks Opus solved, at 68% lower cost.')
    expect(h.sub).toBe('$0.58 instead of $1.84 for the same 3 tasks: $1.26 less.')
    expect(h.card).toBe(
      'GLM-5.3 solved 2 of the 3 tasks Opus solved, at 68% lower cost: $0.58 instead of $1.84.',
    )
  })

  it('says "higher" for a costlier model, and "all N" when it matched every task', () => {
    const big = m('claude-opus-5-5', 10, 11.8)
    expect(
      headline(
        { models: [big, m('GLM-5.3', 10, 3.4, 10)], tasks: 10, original_cost: 1 },
        m('GLM-5.3', 10, 3.4, 10),
      ).line,
    ).toBe('GLM-5.3 solved all 10 tasks Opus solved, at 71% lower cost.')
    expect(headline({ models: [opus, kimi], tasks: 3, original_cost: 1 }, kimi).line).toMatch(
      /at 20% higher cost\.$/,
    )
  })

  it('compares with the original session when no baseline was re-run', () => {
    const sol = m('GPT-5.6-sol', 0, 0.02, 0)
    const h = headline({ models: [sol], tasks: 1, original_cost: 0.37 }, sol)
    expect(h.noBaseline).toBe(true)
    expect(h.line).toBe('GPT-5.6-sol didn’t solve this task.')
    expect(h.sub).toBe('It cost $0.02. The original session cost $0.37.')
  })

  it('takes the original session as the baseline when none was re-run', () => {
    const gpt = m('gpt-5.2', 1, 0.14)
    const oss = m('gpt-oss', 0, 0)
    const run = withOriginal({ models: [gpt, oss], tasks: 1, original_cost: 0.19 })
    expect(run.models.map((x) => [x.name, x.baseline, x.solved, x.matched])).toEqual([
      ['Original session', true, 1, null],
      ['gpt-5.2', false, 1, 1],
      ['gpt-oss', false, 0, 0],
    ])
    const h = headline(run, gpt)
    expect(h.line).toBe('gpt-5.2 solved this task at 26% lower cost than the original session.')
    expect(h.sub).toBe('$0.14 instead of $0.19 for the same task: $0.05 less.')
    expect(h.noBaseline).toBe(true)
    // Nothing solved, no saving claimed.
    expect(headline(run, oss).line).toBe('gpt-oss didn’t solve this task.')
    // A re-run baseline is left alone.
    expect(withOriginal({ models: [opus, glm], tasks: 3, original_cost: 6 }).models).toHaveLength(2)
  })

  it('leads with the cheaper model that matched most, and routes only to a cheaper one', () => {
    expect(leadModel([opus, glm, flash, kimi])?.name).toBe('GLM-5.3')
    expect(routeModel([opus, kimi])).toBeNull()
    expect(leadModel([opus, kimi])?.name).toBe('Kimi-K3')
    expect(cardOrder([flash, opus, glm], 'save').map((x) => x.name)).toEqual([
      'claude-opus-5-5',
      'GLM-5.3-Flash',
      'GLM-5.3',
    ])
  })

  it('marks the cheapest model that solved a task: a cheap failure saves nothing', () => {
    const cell = (solved: boolean, cost: number) => ({
      model: 'm',
      solved,
      cost,
      minutes: 1,
      outcome: null,
      broke: null,
    })
    const row: RunRow = {
      task_id: 't',
      title: 't',
      difficulty: 'under_15',
      original: { cost: 1, minutes: 5 },
      cells: [cell(true, 0.92), cell(false, 0.31), cell(true, 0.5), cell(false, 0.02)],
    }
    expect(lowestCost(row)).toBe(2)
    expect(lowestCost({ ...row, cells: [cell(false, 1)] })).toBe(-1)
  })

  it('estimates the build and the run', () => {
    expect(buildEstimate(8)).toEqual({ minutes: 80, lo: 3, hi: 5 })
    expect(minutes(80)).toBe('1 h 20 min')
    expect(minutes(180)).toBe('3 h')
    const r = runEstimate(3, [0.62, 0.2, 0.03], 1)
    expect(r.cost).toBeCloseTo(2.55)
    expect(r.minutes).toBe(30)
  })

  it('splits tasks solved by difficulty and names where a model keeps up', () => {
    const cell = (model: string, solved: boolean) => ({
      model,
      solved,
      cost: 1,
      minutes: 1,
      outcome: null,
      broke: null,
    })
    const row = (d: 'under_15' | 'over_60', a: boolean, b: boolean) => ({
      task_id: d + String(a) + String(b),
      title: 't',
      difficulty: d,
      original: { cost: 1, minutes: 1 },
      cells: [cell('opus', a), cell('glm', b)],
    })
    const bands = difficultyBands({
      by_difficulty: null,
      rows: [
        row('under_15', true, true),
        row('under_15', true, false),
        row('over_60', true, false),
        row('over_60', true, false),
      ],
    })
    expect(bands.map((b) => [b.difficulty, b.tasks, b.solved])).toEqual([
      ['under_15', 2, { opus: 2, glm: 1 }],
      ['over_60', 2, { opus: 2, glm: 0 }],
    ])
    // Two tasks a band is too few to compare.
    expect(difficultyTakeaway(bands, 'glm', 'opus')).toBeNull()
    const big = bands.map((b) => ({
      ...b,
      tasks: b.tasks * 5,
      solved: { opus: (b.solved.opus ?? 0) * 5, glm: (b.solved.glm ?? 0) * 5 },
    }))
    const t = difficultyTakeaway(big, 'glm', 'opus')
    expect([t?.keeps.difficulty, t?.keepsGap, t?.drops.difficulty, t?.dropsGap]).toEqual([
      'under_15',
      50,
      'over_60',
      100,
    ])
  })
})
