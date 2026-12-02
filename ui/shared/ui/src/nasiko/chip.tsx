/**
 * The design system's Chip (kit `Chip.jsx`): neutral | brand, plus success | warning | error | information for status
 * badges, from the design system's feedback colours (fill `bg-*`, text `fg-*`); sm | md. A status chip always carries
 * its word: the colour is never the only signal. Static (the kit's dismiss is not ported: nothing here removes one).
 */
import { mergeProps } from '@base-ui/react/merge-props'
import { useRender } from '@base-ui/react/use-render'
import { cva, type VariantProps } from 'class-variance-authority'
import { cn } from '../lib/utils'

const ndsChipClasses = cva(
  'inline-flex w-fit shrink-0 items-center gap-1 rounded-nds-8 font-nds-body font-medium whitespace-nowrap [&>svg]:pointer-events-none [&>svg]:size-3.5 [&>svg]:shrink-0',
  {
    variants: {
      variant: {
        neutral: 'bg-nds-chip text-nds-primary',
        brand: 'bg-nds-secondary-brand text-nds-primary',
        success: 'bg-nds-success text-nds-success',
        warning: 'bg-nds-warning text-nds-warning',
        error: 'bg-nds-error text-nds-error',
        information: 'bg-nds-information text-nds-information',
      },
      size: {
        sm: 'px-2 py-1 text-nds-body-tertiary',
        md: 'px-3 py-2 text-nds-body-secondary',
      },
    },
    defaultVariants: { variant: 'neutral', size: 'md' },
  },
)

export type NdsChipVariant = NonNullable<VariantProps<typeof ndsChipClasses>['variant']>

export function NdsChip({
  variant = 'neutral',
  size = 'md',
  className,
  render,
  ...props
}: useRender.ComponentProps<'span'> & VariantProps<typeof ndsChipClasses>) {
  return useRender({
    defaultTagName: 'span',
    render,
    props: mergeProps<'span'>(
      { className: cn(ndsChipClasses({ variant, size }), className) },
      props,
    ),
    state: { slot: 'nds-chip', variant, size },
  })
}
