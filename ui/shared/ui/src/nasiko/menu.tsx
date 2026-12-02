/**
 * The design system's Menu (kit `Menu.jsx`) on the app's dropdown-menu primitive (Base UI's Menu: roving focus, type
 * ahead, Escape, focus back to the trigger): the group fill, a hairline, r8, its menu shadow; items 16 px in secondary
 * text, the highlighted one on the brand hover fill in primary text, a `selected` one on the brand fill with
 * `border-secondary` and bold, a `destructive` one in the error colour (primary text while highlighted, as the kit's
 * hover does). The trigger is the caller's (`NdsMenuTrigger render={<NdsButton …/>}`).
 */
import type { ComponentProps } from 'react'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '../primitives/dropdown-menu'
import { cn } from '../lib/utils'

export const NdsMenu = DropdownMenu
export const NdsMenuTrigger = DropdownMenuTrigger

export function NdsMenuContent({
  className,
  ...props
}: ComponentProps<typeof DropdownMenuContent>) {
  return (
    <DropdownMenuContent
      className={cn(
        'flex min-w-44 flex-col gap-1 rounded-nds-8 border-nds-primary bg-nds-group p-2 font-nds-body text-nds-secondary shadow-nds-menu',
        className,
      )}
      {...props}
    />
  )
}

export function NdsMenuItem({
  destructive = false,
  selected = false,
  className,
  ...props
}: Omit<ComponentProps<typeof DropdownMenuItem>, 'variant'> & {
  destructive?: boolean
  selected?: boolean
}) {
  return (
    <DropdownMenuItem
      data-selected={selected || undefined}
      className={cn(
        'cursor-pointer rounded-nds-8 border border-transparent p-2 text-nds-body-secondary font-medium text-nds-secondary',
        'transition-[background-color,color] duration-150 ease-nds-standard motion-reduce:transition-none',
        'focus:bg-nds-secondary-brand-hover focus:text-nds-primary data-highlighted:bg-nds-secondary-brand-hover data-highlighted:text-nds-primary',
        'data-disabled:cursor-not-allowed data-disabled:text-nds-disabled data-disabled:opacity-100',
        destructive && 'text-nds-error',
        selected &&
          'border-nds-secondary bg-nds-secondary-brand font-bold text-nds-primary focus:bg-nds-secondary-brand data-highlighted:bg-nds-secondary-brand',
        className,
      )}
      {...props}
    />
  )
}

export function NdsMenuSeparator({
  className,
  ...props
}: ComponentProps<typeof DropdownMenuSeparator>) {
  return (
    <DropdownMenuSeparator
      className={cn('mx-0 my-0 h-0 border-t border-nds-primary bg-transparent', className)}
      {...props}
    />
  )
}
