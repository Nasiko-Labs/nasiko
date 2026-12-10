/**
 * The composer's "/" menu for a coding session: the session's slash commands (`available_commands`) that match what is
 * typed, in a popup above the message box. It is the `Command` primitive's listbox, driven from the box: focus never
 * leaves the textarea, which moves the selection (`active`) with ArrowUp/ArrowDown and picks with Enter or Tab
 * (Composer). The box points at the selected option through `aria-activedescendant`; the primitive names its options
 * itself, so the ids are read back from the list (`onIds`). A click picks too, and never takes focus from the box.
 * Before the session's first turn the harness hasn't listed its commands: one muted line says so.
 */
import { useEffect, useRef } from 'react'
import { Command, CommandEmpty, CommandItem, CommandList } from '@nasiko/ui/primitives/command'
import { commandName } from '../commands'
import type { AvailableCommand } from '../coding/types'
import { copy } from '../copy'

/** The listbox's id and its selected option's, for the box's `aria-controls` and `aria-activedescendant`. */
export interface CommandMenuIds {
  list: string
  option: string | null
}

export function CommandMenu({
  commands,
  active,
  onActive,
  onPick,
  onIds,
}: {
  /** The matching commands, in the order shown; empty shows the "after your first message" line. */
  commands: readonly AvailableCommand[]
  /** The selected row's index. */
  active: number
  /** The pointer moved over a row. */
  onActive(index: number): void
  onPick(command: AvailableCommand): void
  onIds(ids: CommandMenuIds | null): void
}) {
  const list = useRef<HTMLDivElement>(null)
  // The handler the observer calls, as of the latest render.
  const report = useRef(onIds)
  useEffect(() => {
    report.current = onIds
  })
  useEffect(() => {
    const el = list.current
    if (!el) return
    const read = () => {
      const option = el.querySelector<HTMLElement>('[cmdk-item][aria-selected="true"]')
      option?.scrollIntoView?.({ block: 'nearest' })
      report.current({ list: el.id, option: option?.id ?? null })
    }
    read()
    const observer = new MutationObserver(read)
    observer.observe(el, {
      subtree: true,
      childList: true,
      attributes: true,
      attributeFilter: ['aria-selected', 'id'],
    })
    return () => {
      observer.disconnect()
      report.current(null)
    }
  }, [])
  const selected = commands[active]
  return (
    <Command
      shouldFilter={false}
      loop
      value={selected ? `/${commandName(selected)}` : ''}
      onValueChange={(v) => {
        const i = commands.findIndex((c) => `/${commandName(c)}` === v)
        if (i !== -1 && i !== active) onActive(i)
      }}
      // A press on a row must not take focus from the message box (the root is focusable).
      onMouseDown={(e) => e.preventDefault()}
      className="absolute inset-x-0 bottom-full z-20 mb-2 h-auto rounded-lg border border-border shadow-md"
      data-testid="command-menu"
    >
      <CommandList ref={list} label={copy.commandsLabel} className="max-h-64 p-1">
        <CommandEmpty className="px-2 py-1.5 text-left text-xs text-muted-foreground">
          {copy.commandsEmpty}
        </CommandEmpty>
        {commands.map((c) => {
          const name = commandName(c)
          return (
            <CommandItem
              key={name}
              value={`/${name}`}
              onSelect={() => onPick(c)}
              className="items-baseline gap-2 pointer-coarse:min-h-11"
            >
              <span className="shrink-0 font-mono text-code">/{name}</span>
              <span className="min-w-0 flex-1 truncate text-muted-foreground">{c.description}</span>
              {c.hint ? (
                <span className="max-w-[40%] shrink-0 truncate text-xs text-muted-foreground">
                  {c.hint}
                </span>
              ) : null}
            </CommandItem>
          )
        })}
      </CommandList>
    </Command>
  )
}
