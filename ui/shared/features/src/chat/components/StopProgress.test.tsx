/**
 * A coding turn's stop beside the composer (StopProgress): "Stopping · Ns" counts from the press, Force stop is offered
 * only once the stop has taken FORCE_STOP_AFTER_MS, and after it the line says the agent may still be running.
 */
import { act, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { copy } from '../copy'
import { tuning } from '../tuning'
import type { LiveTurn } from '../turnMachine'
import { StopProgress } from './StopProgress'

type View = Pick<LiveTurn, 'coding' | 'stopped' | 'stoppedAt' | 'forced' | 'phase'>
const T0 = Date.parse('2026-12-08T10:00:00Z')
const stopping: View = { coding: true, stopped: true, stoppedAt: T0, phase: 'streaming' }

beforeEach(() => {
  vi.useFakeTimers()
  vi.setSystemTime(T0)
})
afterEach(() => vi.useRealTimers())

describe('StopProgress', () => {
  it('counts the seconds since Stop, and offers Force stop only after FORCE_STOP_AFTER_MS', () => {
    const onForceStop = vi.fn()
    render(<StopProgress live={stopping} agentName="Codex" onForceStop={onForceStop} />)
    expect(screen.getByTestId('turn-stopping')).toHaveTextContent(copy.stoppingFor(0))
    act(() => {
      vi.advanceTimersByTime(4_000)
    })
    expect(screen.getByTestId('turn-stopping')).toHaveTextContent(copy.stoppingFor(4))
    expect(screen.queryByRole('button', { name: copy.forceStop })).toBeNull()
    act(() => {
      vi.advanceTimersByTime(tuning.FORCE_STOP_AFTER_MS - 4_000)
    })
    const force = screen.getByRole('button', { name: copy.forceStop })
    expect(force).toHaveAccessibleDescription(copy.forceStopHint('Codex'))
    fireEvent.click(force)
    expect(onForceStop).toHaveBeenCalledOnce()
  })

  it('says nothing for a turn that wasn’t stopped, one that ended, or a plain chat’s', () => {
    const { rerender, container } = render(
      <StopProgress
        live={{ ...stopping, stopped: false }}
        agentName="Codex"
        onForceStop={vi.fn()}
      />,
    )
    expect(container).toBeEmptyDOMElement()
    rerender(
      <StopProgress
        live={{ ...stopping, phase: 'done' }}
        agentName="Codex"
        onForceStop={vi.fn()}
      />,
    )
    expect(container).toBeEmptyDOMElement()
    rerender(
      <StopProgress
        live={{ ...stopping, coding: false }}
        agentName="Codex"
        onForceStop={vi.fn()}
      />,
    )
    expect(container).toBeEmptyDOMElement()
  })

  it('after Force stop, says the agent may still be running', () => {
    render(
      <StopProgress
        live={{ ...stopping, forced: true, phase: 'done' }}
        agentName="Codex"
        onForceStop={vi.fn()}
      />,
    )
    expect(screen.getByTestId('turn-force-stopped')).toHaveTextContent(copy.forceStopped('Codex'))
    expect(screen.queryByTestId('turn-stopping')).toBeNull()
  })
})
