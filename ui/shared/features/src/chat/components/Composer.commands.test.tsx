/**
 * A coding session's composer: the "/" menu of its harness's commands (filtering, the keyboard, a pick that inserts
 * without sending, Esc that closes the menu and never stops the turn, the line before the first turn, sending a "/"
 * message as typed), and Stop's states (Esc stops, "Stopping…" held, one press per STOP_DEBOUNCE_MS).
 */
import { fireEvent, render, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { useState } from 'react'
import { describe, expect, it, vi } from 'vitest'
import { copy } from '../copy'
import { Composer, type ComposerMode } from './Composer'

const COMMANDS = [
  { name: 'compact', description: 'Summarize the conversation', hint: null },
  { name: 'init', description: 'Write an AGENTS.md', hint: null },
  { name: 'review', description: 'Review the changes', hint: 'what to focus on' },
]

function Harness({
  commands = COMMANDS,
  mode = { kind: 'ready' },
  onSend,
  onStop = vi.fn(),
}: {
  commands?: typeof COMMANDS
  mode?: ComposerMode
  onSend(text: string): void
  onStop?(): void
}) {
  const [value, setValue] = useState('')
  return (
    <Composer
      agentName="Codex"
      commands={commands}
      value={value}
      onChange={setValue}
      onSend={() => {
        onSend(value)
        setValue('')
      }}
      onStop={onStop}
      onGoToRequest={vi.fn()}
      onNewChat={vi.fn()}
      mode={mode}
    />
  )
}

const box = () => screen.getByLabelText('Message Codex')
const menu = () => screen.queryByRole('listbox', { name: copy.commandsLabel })
const options = () => screen.getAllByRole('option').map((o) => o.textContent)

describe('the "/" menu', () => {
  it('opens on "/" with every command, and narrows as the name is typed', async () => {
    render(<Harness onSend={vi.fn()} />)
    await userEvent.type(box(), '/')
    expect(menu()).toBeInTheDocument()
    expect(options()).toHaveLength(3)
    expect(screen.getByRole('option', { name: /\/review/ })).toHaveTextContent(
      /Review the changes.*what to focus on/,
    )
    await userEvent.type(box(), 'in')
    expect(options()).toEqual([expect.stringMatching(/^\/init/)])
    // Nothing matches: the menu steps aside, so Enter sends.
    await userEvent.type(box(), 'zz')
    expect(menu()).toBeNull()
  })

  it('moves with the arrows and puts "/name " in the box on Enter or Tab, without sending', async () => {
    const onSend = vi.fn()
    render(<Harness onSend={onSend} />)
    await userEvent.type(box(), '/')
    // The box points at the selected option while it keeps focus.
    const first = screen.getByRole('option', { name: /\/compact/ })
    expect(first).toHaveAttribute('aria-selected', 'true')
    await vi.waitFor(() => expect(box()).toHaveAttribute('aria-activedescendant', first.id))
    expect(box()).toHaveAttribute('aria-controls', menu()!.id)
    await userEvent.keyboard('{ArrowDown}{ArrowDown}')
    const review = screen.getByRole('option', { name: /\/review/ })
    expect(review).toHaveAttribute('aria-selected', 'true')
    await vi.waitFor(() => expect(box()).toHaveAttribute('aria-activedescendant', review.id))
    // ArrowUp wraps past the first.
    await userEvent.keyboard('{ArrowUp}{ArrowUp}{ArrowUp}')
    expect(screen.getByRole('option', { name: /\/review/ })).toHaveAttribute(
      'aria-selected',
      'true',
    )
    await userEvent.keyboard('{Enter}')
    expect(box()).toHaveValue('/review ')
    expect(box()).toHaveFocus()
    expect((box() as HTMLTextAreaElement).selectionStart).toBe('/review '.length)
    expect(menu()).toBeNull()
    expect(onSend).not.toHaveBeenCalled()

    await userEvent.clear(box())
    await userEvent.type(box(), '/co')
    await userEvent.keyboard('{Tab}')
    expect(box()).toHaveValue('/compact ')
    expect(box()).toHaveFocus()
  })

  it('a click on a row inserts it and leaves focus in the box', async () => {
    render(<Harness onSend={vi.fn()} />)
    await userEvent.type(box(), '/i')
    await userEvent.click(screen.getByRole('option', { name: /\/init/ }))
    expect(box()).toHaveValue('/init ')
    expect(box()).toHaveFocus()
  })

  it('replaces only the typed word, keeping what follows', async () => {
    render(<Harness onSend={vi.fn()} />)
    await userEvent.type(box(), '/re the diff')
    // The caret back in the first word opens the menu again.
    ;(box() as HTMLTextAreaElement).setSelectionRange(3, 3)
    fireEvent.select(box())
    expect(menu()).toBeInTheDocument()
    await userEvent.keyboard('{Enter}')
    expect(box()).toHaveValue('/review the diff')
  })

  it('Esc closes the menu only: a running turn is not stopped', async () => {
    const onStop = vi.fn()
    render(
      <Harness
        onSend={vi.fn()}
        onStop={onStop}
        mode={{ kind: 'streaming', stopLabel: copy.stopTurn, escape: true }}
      />,
    )
    await userEvent.type(box(), '/')
    expect(menu()).toBeInTheDocument()
    await userEvent.keyboard('{Escape}')
    expect(menu()).toBeNull()
    expect(onStop).not.toHaveBeenCalled()
    // Typing on opens it again.
    await userEvent.type(box(), 'r')
    expect(menu()).toBeInTheDocument()
  })

  it('before the first turn says when commands come, and Enter still sends', async () => {
    const onSend = vi.fn()
    render(<Harness onSend={onSend} commands={[]} />)
    await userEvent.type(box(), '/')
    expect(menu()).toHaveTextContent(copy.commandsEmpty)
    expect(screen.queryAllByRole('option')).toHaveLength(0)
    await userEvent.type(box(), 'status{Enter}')
    expect(onSend).toHaveBeenCalledWith('/status')
  })

  it('never holds a "/" message: with the menu closed, Enter sends it as typed', async () => {
    const onSend = vi.fn()
    render(<Harness onSend={onSend} />)
    await userEvent.type(box(), '/whatever args{Enter}')
    expect(onSend).toHaveBeenCalledWith('/whatever args')
  })

  it('is closed while the box doesn’t have focus', async () => {
    render(<Harness onSend={vi.fn()} />)
    await userEvent.type(box(), '/')
    expect(menu()).toBeInTheDocument()
    box().blur()
    await vi.waitFor(() => expect(menu()).toBeNull())
  })

  it('isn’t there without commands to offer (Chat, Code’s launcher)', async () => {
    const onSend = vi.fn()
    render(
      <Composer
        agentName="Codex"
        value="/"
        onChange={vi.fn()}
        onSend={onSend}
        onStop={vi.fn()}
        onGoToRequest={vi.fn()}
        onNewChat={vi.fn()}
        mode={{ kind: 'ready' }}
      />,
    )
    box().focus()
    expect(menu()).toBeNull()
    expect(box()).not.toHaveAttribute('aria-autocomplete')
  })
})

describe('Stop on a coding turn', () => {
  const streaming = (stopping = false): ComposerMode => ({
    kind: 'streaming',
    stopLabel: copy.stopTurn,
    stopping,
    escape: true,
  })

  it('Esc in the box is Stop, named on the button', async () => {
    const onStop = vi.fn()
    render(<Harness onSend={vi.fn()} onStop={onStop} mode={streaming()} />)
    const stop = screen.getByRole('button', { name: copy.stopTurn })
    expect(stop).toHaveAttribute('aria-keyshortcuts', 'Escape')
    box().focus()
    await userEvent.keyboard('{Escape}')
    expect(onStop).toHaveBeenCalledOnce()
  })

  it('a double click is one press', async () => {
    const onStop = vi.fn()
    render(<Harness onSend={vi.fn()} onStop={onStop} mode={streaming()} />)
    await userEvent.dblClick(screen.getByRole('button', { name: copy.stopTurn }))
    expect(onStop).toHaveBeenCalledOnce()
  })

  it('reads Stopping… and is held until the turn ends; Esc does nothing more', async () => {
    const onStop = vi.fn()
    render(<Harness onSend={vi.fn()} onStop={onStop} mode={streaming(true)} />)
    const stop = screen.getByRole('button', { name: copy.stoppingTurn })
    expect(stop).toHaveAttribute('aria-disabled', 'true')
    await userEvent.click(stop)
    box().focus()
    await userEvent.keyboard('{Escape}')
    expect(onStop).not.toHaveBeenCalled()
  })

  it('Esc leaves a turn alone while a menu or dialog is open', async () => {
    const onStop = vi.fn()
    render(
      <>
        <div role="menu" aria-label="Mode" />
        <Harness onSend={vi.fn()} onStop={onStop} mode={streaming()} />
      </>,
    )
    box().focus()
    await userEvent.keyboard('{Escape}')
    expect(onStop).not.toHaveBeenCalled()
  })

  it('a plain chat’s Stop receiving takes no Esc', async () => {
    const onStop = vi.fn()
    render(<Harness onSend={vi.fn()} onStop={onStop} mode={{ kind: 'streaming' }} />)
    box().focus()
    await userEvent.keyboard('{Escape}')
    expect(onStop).not.toHaveBeenCalled()
    expect(screen.getByRole('button', { name: copy.stopReceiving })).not.toHaveAttribute(
      'aria-keyshortcuts',
    )
  })
})
