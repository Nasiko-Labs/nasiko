/**
 * A pick among a few options (the launcher's harness and mode): the app's `RadioGroup` (arrow keys move the pick, one tab
 * stop, `radiogroup` / `radio` roles), each option an outline button that wraps its radio, so the whole button is its
 * label. The picked one carries the radio's dot and a `--primary` border on the theme's tint, never colour alone.
 */
import type { ComponentProps } from 'react'
import { buttonVariants } from '@nasiko/ui/primitives/button'
import { Label } from '@nasiko/ui/primitives/label'
import { RadioGroup, RadioGroupItem } from '@nasiko/ui/primitives/radio-group'
import { cn } from '@nasiko/ui/lib/utils'

/** A choice group's visible name, read as a field's label is. */
export const GROUP_LABEL = 'text-sm font-medium'

export function ChoiceGroup({ className, ...props }: ComponentProps<typeof RadioGroup>) {
  return <RadioGroup className={cn('flex flex-wrap gap-2', className)} {...props} />
}

export function Choice({
  value,
  disabled,
  className,
  children,
  ...props
}: Omit<ComponentProps<'label'>, 'htmlFor'> & { value: string; disabled?: boolean }) {
  return (
    <Label
      className={cn(
        buttonVariants({ variant: 'outline', size: 'sm' }),
        'cursor-pointer font-normal',
        'has-data-checked:border-primary has-data-checked:bg-accent has-data-checked:font-medium has-data-checked:text-accent-foreground',
        // The outline button's own dark border would win over the picked one.
        'dark:has-data-checked:border-primary dark:has-data-checked:bg-accent',
        'has-focus-visible:ring-2 has-focus-visible:ring-ring has-focus-visible:ring-offset-2 has-focus-visible:ring-offset-background',
        'has-disabled:cursor-not-allowed has-disabled:opacity-50',
        'pointer-coarse:min-h-11',
        className,
      )}
      {...props}
    >
      <RadioGroupItem
        value={value}
        disabled={disabled}
        // The label dims a held option once; the radio's own dimming would halve it again.
        className="size-3.5 focus-visible:ring-0 focus-visible:ring-offset-0 disabled:opacity-100 data-disabled:opacity-100"
      />
      {children}
    </Label>
  )
}
