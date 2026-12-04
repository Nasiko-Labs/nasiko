/**
 * A labelled control on the app's `Field` primitives (as Deploy's forms are): the label (a star when `required`), the
 * control, then the error and the help, which describe it (`aria-describedby`, the error first); an error marks it
 * invalid. `required` adds the star and `aria-required` only: forms here are `noValidate` and say what is missing in
 * their own words. Errors are announced by the page's live region, so the error line is plain text, not an alert.
 */
import type { ReactNode } from 'react'
import { Field, FieldDescription, FieldLabel } from '@nasiko/ui/primitives/field'

export interface FieldAria {
  'aria-describedby'?: string
  'aria-invalid'?: true
  'aria-required'?: true
}

export function FormField({
  id,
  label,
  required,
  help,
  error,
  errorTestId,
  children,
}: {
  id: string
  label: ReactNode
  required?: boolean
  help?: ReactNode
  error?: ReactNode
  errorTestId?: string
  /** The control, given the ids and ARIA it needs. */
  children(aria: FieldAria): ReactNode
}) {
  const errorId = `${id}-error`
  const helpId = `${id}-help`
  const describedBy = [error ? errorId : null, help ? helpId : null].filter(Boolean).join(' ')
  return (
    <Field className="gap-1.5">
      <FieldLabel htmlFor={id}>
        {required ? (
          <span aria-hidden className="text-destructive">
            *
          </span>
        ) : null}
        {label}
      </FieldLabel>
      {children({
        'aria-describedby': describedBy || undefined,
        'aria-invalid': error ? true : undefined,
        'aria-required': required ? true : undefined,
      })}
      {error ? (
        <p id={errorId} className="text-xs text-destructive" data-testid={errorTestId}>
          {error}
        </p>
      ) : null}
      {help ? (
        <FieldDescription id={helpId} className="text-xs">
          {help}
        </FieldDescription>
      ) : null}
    </Field>
  )
}
