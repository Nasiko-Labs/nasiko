import type { MouseEvent } from 'react'
import { useCallback, useState } from 'react'

/**
 * Focus back to the opener (plan §4.8). The router's sheets open from plain buttons and menu items, not Base UI
 * triggers, so Base UI has nothing to return focus to. Remember what had focus when the sheet opened and focus it on
 * close. A menu item is gone by then, so a sheet opened from a row menu returns to that menu's trigger (Base UI links it
 * to the menu with `aria-controls`). An opener that was re-rendered elsewhere meanwhile (a routing change moves its row
 * out of the folded group) is found again by its accessible name.
 */
function openerOf(el: Element | null): HTMLElement | null {
  if (!(el instanceof HTMLElement)) return null
  const menu = el.closest('[role="menu"]')
  const trigger = menu?.id
    ? document.querySelector<HTMLElement>(`[aria-controls="${CSS.escape(menu.id)}"]`)
    : null
  return trigger ?? el
}
export function useReturnFocus(open: boolean) {
  const [opener, setOpener] = useState<HTMLElement | null>(null)
  const [wasOpen, setWasOpen] = useState(open)
  if (open !== wasOpen) {
    setWasOpen(open)
    if (open) setOpener(openerOf(document.activeElement))
  }
  return useCallback(
    (e: Event) => {
      const label = opener?.getAttribute('aria-label')
      const target = opener?.isConnected
        ? opener
        : label
          ? document.querySelector<HTMLElement>(`[aria-label="${CSS.escape(label)}"]`)
          : null
      if (target) {
        e.preventDefault()
        target.focus()
      }
    },
    [opener],
  )
}

/**
 * A click on a row opens its Change, unless it landed on something with a job of its own (a link, a button, the tick
 * box and its cell) or came from the row's menu, which React bubbles here though it is drawn elsewhere.
 */
export const rowClick = (open: () => void) => (e: MouseEvent<HTMLElement>) => {
  const target = e.target as HTMLElement
  if (!e.currentTarget.contains(target)) return
  if (target.closest('a, button, input, [role="checkbox"], [data-row-own-click]')) return
  open()
}
