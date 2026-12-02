/**
 * The design system's ListItem (kit `ListItem.jsx`): leading, a title (16, medium) over a subtitle (12, secondary
 * text), trailing; r4. `selected` is the kit's: the brand fill, `border-secondary` and a bold title. `render` makes the
 * row the element it is (the router's `Link`, which then carries `aria-current`).
 *
 * Lab edit: a row at rest has no fill and takes the kit's surface fill on hover (a list of rows each filled grey reads
 * as a wall, and the kit's secondary text misses 4.5:1 on that fill, so the subtitle darkens with it); a selected row's
 * subtitle is primary text for the same reason.
 */
import { mergeProps } from '@base-ui/react/merge-props'
import { useRender } from '@base-ui/react/use-render'
import type { ReactNode } from 'react'
import { cn } from '../lib/utils'
import { NDS_FOCUS } from './focus'

export function NdsListItem({
  selected = false,
  leading,
  title,
  subtitle,
  trailing,
  className,
  render,
  ...props
}: Omit<useRender.ComponentProps<'div'>, 'title'> & {
  selected?: boolean
  leading?: ReactNode
  title: ReactNode
  subtitle?: ReactNode
  trailing?: ReactNode
}) {
  return useRender({
    defaultTagName: 'div',
    render,
    props: mergeProps<'div'>(
      {
        className: cn(
          'group/nds-item flex min-w-0 items-center gap-3 rounded-nds-4 border border-transparent px-3 py-2 font-nds-body text-nds-primary',
          'transition-[background-color,border-color] duration-150 ease-nds-standard hover:bg-nds-surface motion-reduce:transition-none',
          NDS_FOCUS,
          selected &&
            'border-nds-secondary bg-nds-secondary-brand hover:bg-nds-secondary-brand-hover',
          className,
        ),
        children: (
          <>
            {leading}
            <span className="flex min-w-0 flex-1 flex-col">
              <span
                className={cn(
                  'truncate text-nds-body-secondary',
                  selected ? 'font-bold' : 'font-medium',
                )}
              >
                {title}
              </span>
              {subtitle ? (
                <span
                  className={cn(
                    'truncate text-nds-body-tertiary',
                    selected
                      ? 'text-nds-primary'
                      : 'text-nds-secondary group-hover/nds-item:text-nds-primary',
                  )}
                >
                  {subtitle}
                </span>
              ) : null}
            </span>
            {trailing}
          </>
        ),
      },
      props,
    ),
    state: { slot: 'nds-list-item', selected },
  })
}
