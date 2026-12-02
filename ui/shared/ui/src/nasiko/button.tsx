/**
 * The design system's Button (kit `Button.jsx`): primary | secondary | tertiary | destructive | link, in sm | md | lg,
 * plus square `icon` / `icon-sm` for a lone icon (ours: the kit has none). It renders Base UI's `Button`, the primitive
 * the app's own `Button` (primitives/button.tsx) wraps, so keyboard, focus and the disabled states behave as every
 * button in the app; only the look is the design system's. Hover, press, focus and disabled are CSS (the kit set them
 * from mouse handlers). `aria-disabled` looks disabled too, for a button that stays focusable to say why it holds.
 *
 * A link styled as a button spreads `asNdsButton({ variant, size })` onto the link, as the app's `asButton` does.
 */
import { Button as ButtonPrimitive } from '@base-ui/react/button'
import { cva, type VariantProps } from 'class-variance-authority'
import { cn } from '../lib/utils'
import { NDS_FOCUS } from './focus'

const ndsButtonClasses = cva(
  [
    'inline-flex shrink-0 cursor-pointer items-center justify-center gap-2 border border-transparent font-nds-body font-medium whitespace-nowrap no-underline select-none',
    'transition-[color,background-color,border-color] duration-150 ease-nds-standard motion-reduce:transition-none',
    "[&_svg]:pointer-events-none [&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-4",
    NDS_FOCUS,
    // Disabled (or held with aria-disabled): the design system's grey, whatever the variant; listed after the hovers.
    'data-disabled:cursor-not-allowed data-disabled:border-nds-disabled data-disabled:bg-nds-disabled data-disabled:text-nds-disabled data-disabled:no-underline',
    'aria-disabled:cursor-not-allowed aria-disabled:border-nds-disabled aria-disabled:bg-nds-disabled aria-disabled:text-nds-disabled aria-disabled:no-underline',
  ],
  {
    variants: {
      variant: {
        primary: 'bg-nds-action text-nds-on-action hover:bg-nds-action-hover',
        secondary:
          'border-nds-secondary bg-nds-secondary-brand font-bold text-nds-primary hover:bg-nds-secondary-brand-hover active:bg-nds-secondary-brand-active',
        tertiary:
          'border-nds-primary bg-transparent text-nds-primary hover:border-nds-secondary hover:text-nds-brand-hover',
        destructive: 'bg-nds-destructive text-nds-on-destructive hover:bg-nds-destructive-hover',
        link: 'bg-transparent text-nds-brand-link underline underline-offset-2 hover:text-nds-brand-hover aria-disabled:bg-transparent data-disabled:bg-transparent',
      },
      size: {
        sm: 'rounded-nds-8 px-3 py-2 text-nds-button-small',
        md: 'rounded-nds-8 px-4 py-3 text-nds-button-secondary',
        lg: 'rounded-nds-10 px-6 py-5 text-nds-button-primary',
        icon: 'size-10 rounded-nds-8 p-0',
        'icon-sm': 'size-8 rounded-nds-8 p-0',
      },
    },
    // The kit's link is padded the same on every side.
    compoundVariants: [{ variant: 'link', size: ['sm', 'md', 'lg'], className: 'px-3' }],
    defaultVariants: { variant: 'primary', size: 'md' },
  },
)

export type NdsButtonVariant = NonNullable<VariantProps<typeof ndsButtonClasses>['variant']>
export type NdsButtonSize = NonNullable<VariantProps<typeof ndsButtonClasses>['size']>

/** The classes of an `NdsButton` (merged through `cn`, so a caller's `className` wins where they clash). */
export function ndsButtonVariants(
  props: { variant?: NdsButtonVariant; size?: NdsButtonSize; className?: string } = {},
): string {
  return cn(ndsButtonClasses({ variant: props.variant, size: props.size }), props.className)
}

export function NdsButton({
  variant = 'primary',
  size = 'md',
  className,
  ...props
}: Omit<ButtonPrimitive.Props, 'className'> & {
  variant?: NdsButtonVariant
  size?: NdsButtonSize
  /** A string only: the design system's states are CSS, never Base UI's state callback. */
  className?: string
}) {
  return (
    <ButtonPrimitive
      data-slot="nds-button"
      data-variant={variant}
      data-size={size}
      className={ndsButtonVariants({ variant, size, className })}
      {...props}
    />
  )
}

/** What a link styled as an `NdsButton` carries (spread it onto the router's `Link` or an `<a>`): it stays a link. */
export function asNdsButton({
  variant = 'primary',
  size = 'md',
  className,
}: { variant?: NdsButtonVariant; size?: NdsButtonSize; className?: string } = {}) {
  return {
    'data-slot': 'nds-button',
    'data-variant': variant,
    'data-size': size,
    className: ndsButtonVariants({ variant, size, className }),
  }
}
