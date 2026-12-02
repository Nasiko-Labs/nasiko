/**
 * A pick among a few options, drawn as the design system's buttons: `NdsChoiceGroup` is the app's `RadioGroup` (arrow
 * keys move the pick, one tab stop, `radiogroup` / `radio` roles), and each `NdsChoice` a label wrapping a visually
 * hidden radio, so the whole button is its label. Unpicked it is a tertiary button; the picked one is secondary (the
 * brand fill and `border-secondary`), as the kit's selected states are. The focus ring shows on the button whose radio
 * has keyboard focus.
 */
import type { ComponentProps } from 'react'
import { Label } from '../primitives/label'
import { RadioGroup, RadioGroupItem } from '../primitives/radio-group'
import { cn } from '../lib/utils'
import { ndsButtonVariants, type NdsButtonSize } from './button'
import { NDS_FOCUS_WITHIN } from './focus'

const PICKED =
  'has-[[data-checked]]:border-nds-secondary has-[[data-checked]]:bg-nds-secondary-brand has-[[data-checked]]:text-nds-primary has-[[data-checked]]:hover:bg-nds-secondary-brand-hover has-[[data-checked]]:hover:text-nds-primary'
const HELD =
  'has-disabled:cursor-not-allowed has-disabled:border-nds-disabled has-disabled:bg-nds-disabled has-disabled:text-nds-disabled'

export function NdsChoiceGroup({ className, ...props }: ComponentProps<typeof RadioGroup>) {
  return <RadioGroup className={cn('flex flex-wrap gap-2', className)} {...props} />
}

export function NdsChoice({
  value,
  disabled,
  size = 'sm',
  className,
  children,
  ...props
}: Omit<ComponentProps<'label'>, 'htmlFor'> & {
  value: string
  disabled?: boolean
  size?: Extract<NdsButtonSize, 'sm' | 'md' | 'lg'>
}) {
  return (
    <Label
      data-slot="nds-choice"
      className={cn(
        ndsButtonVariants({ variant: 'tertiary', size }),
        PICKED,
        NDS_FOCUS_WITHIN,
        HELD,
        className,
      )}
      {...props}
    >
      <RadioGroupItem value={value} disabled={disabled} className="sr-only" />
      {children}
    </Label>
  )
}
