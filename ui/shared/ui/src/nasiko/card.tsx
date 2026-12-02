/**
 * The design system's Card (kit `Card.jsx`) on the app's `Card` primitive: r12, a 1 px `border-primary` hairline on the
 * group fill, flat. `interactive` adds the kit's hover (the border turns `border-secondary` and the card's one shadow
 * appears, 200 ms), and the same when a link or button inside it has keyboard focus. `render` makes it any element (a
 * named `<section>`, a `<ul>`). Spacing is the caller's: a card holds a form, a list or a few lines alike.
 */
import type { ComponentProps } from 'react'
import { Card } from '../primitives/card'
import { cn } from '../lib/utils'

export function NdsCard({
  interactive = false,
  className,
  ...props
}: ComponentProps<typeof Card> & { interactive?: boolean }) {
  return (
    <Card
      data-nds-interactive={interactive || undefined}
      className={cn(
        'gap-0 rounded-nds-12 border border-nds-primary bg-nds-group py-0 font-nds-body text-nds-primary',
        interactive &&
          'transition-[border-color,box-shadow] duration-200 ease-nds-standard hover:border-nds-secondary hover:shadow-nds-card has-focus-visible:border-nds-secondary has-focus-visible:shadow-nds-card motion-reduce:transition-none',
        className,
      )}
      {...props}
    />
  )
}

/** A card's title (the kit's: Inter 20 bold), an `h3`. */
export function NdsCardTitle({ className, ...props }: ComponentProps<'h3'>) {
  return (
    <h3
      className={cn('font-nds-body text-nds-body-primary font-bold text-nds-primary', className)}
      {...props}
    />
  )
}
