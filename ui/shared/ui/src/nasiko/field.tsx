/**
 * The design system's Input (kit `Input.jsx`) as `NdsInput` and `NdsTextarea`, on the app's `Input`, `Textarea` and
 * `Label` primitives: a real `<label for>` (Inter 16 bold, a red star when `required`), the control (16 px on the group
 * fill, r8, a hairline that turns `border-secondary` on focus and `border-error` when invalid), then the error and the
 * help (12 px). The error and the help describe the control (`aria-describedby`, the error first), and an error marks it
 * invalid. `required` adds the star and `aria-required` only: the browser's own check never runs (forms here are
 * `noValidate` and say what is missing in their own words).
 *
 * `className` is the field's (the column); `controlClassName` the control's. `errorProps` lands on the error line (a
 * `data-testid`), and anything else on the control, `ref` included.
 */
import { useId, type ComponentProps, type ReactNode } from 'react'
import { Input } from '../primitives/input'
import { Label } from '../primitives/label'
import { Textarea } from '../primitives/textarea'
import { cn } from '../lib/utils'

/** The control's look, shared by the input and the textarea (over the primitives' own classes, through `cn`). */
const CONTROL = [
  'h-auto rounded-nds-8 border-nds-primary bg-nds-group px-3 py-4 font-nds-body text-nds-body-secondary text-nds-primary shadow-none md:text-nds-body-secondary dark:bg-nds-group',
  'selection:bg-nds-secondary-brand selection:text-nds-primary placeholder:text-nds-secondary',
  'transition-[border-color,outline-color] duration-150 ease-nds-standard motion-reduce:transition-none',
  // Focus: the border turns border-secondary, with a 1 px ring outside it in the focus colour, so focus never rests on
  // a colour change alone.
  'focus-visible:border-nds-secondary focus-visible:ring-0 focus-visible:ring-offset-0 focus-visible:outline-1 focus-visible:outline-offset-0 focus-visible:outline-solid focus-visible:outline-nds-focus',
  'aria-invalid:border-nds-error aria-invalid:ring-0 dark:aria-invalid:ring-0',
  'disabled:border-nds-disabled disabled:bg-nds-disabled disabled:text-nds-disabled disabled:opacity-100',
].join(' ')

interface FieldProps {
  label: ReactNode
  /** Adds the star and `aria-required`. */
  required?: boolean
  /** A line under the control that says how to fill it. */
  help?: ReactNode
  /** What is wrong with the value; set, the control is invalid. */
  error?: ReactNode
  /** Lands on the error line (a `data-testid`, a class). */
  errorProps?: ComponentProps<'p'> & { 'data-testid'?: string }
  controlClassName?: string
}

/** The label, the control and the lines under it; `control` gets the ids and ARIA it needs. */
function Field({
  id,
  label,
  required,
  help,
  error,
  errorProps,
  className,
  control,
}: FieldProps & {
  id: string
  className?: string
  control: (aria: {
    'aria-describedby'?: string
    'aria-invalid'?: true
    'aria-required'?: true
  }) => ReactNode
}) {
  const errorId = `${id}-error`
  const helpId = `${id}-help`
  const describedBy = [error ? errorId : null, help ? helpId : null].filter(Boolean).join(' ')
  return (
    <div data-slot="nds-field" className={cn('flex flex-col gap-3 font-nds-body', className)}>
      <Label
        htmlFor={id}
        className="block text-nds-body-secondary font-bold text-nds-primary select-auto"
      >
        {required ? (
          <span aria-hidden className="text-nds-error">
            *{' '}
          </span>
        ) : null}
        {label}
      </Label>
      {control({
        'aria-describedby': describedBy || undefined,
        'aria-invalid': error ? true : undefined,
        'aria-required': required ? true : undefined,
      })}
      {error || help ? (
        <div className="flex flex-col gap-1 text-nds-body-tertiary">
          {error ? (
            <p {...errorProps} id={errorId} className={cn('text-nds-error', errorProps?.className)}>
              {error}
            </p>
          ) : null}
          {help ? (
            <p id={helpId} className="text-nds-secondary">
              {help}
            </p>
          ) : null}
        </div>
      ) : null}
    </div>
  )
}

/** Joins the field's own description with one the caller passed. */
const describedBy = (own: string | undefined, extra: string | undefined) =>
  [own, extra].filter(Boolean).join(' ') || undefined

export function NdsInput({
  id,
  label,
  required,
  help,
  error,
  errorProps,
  className,
  controlClassName,
  'aria-describedby': extra,
  ...props
}: Omit<ComponentProps<'input'>, 'required'> & FieldProps) {
  const fallback = useId()
  const inputId = id ?? fallback
  return (
    <Field
      id={inputId}
      label={label}
      required={required}
      help={help}
      error={error}
      errorProps={errorProps}
      className={className}
      control={(aria) => (
        <Input
          id={inputId}
          {...props}
          {...aria}
          aria-describedby={describedBy(aria['aria-describedby'], extra)}
          className={cn(CONTROL, controlClassName)}
        />
      )}
    />
  )
}

export function NdsTextarea({
  id,
  label,
  required,
  help,
  error,
  errorProps,
  className,
  controlClassName,
  'aria-describedby': extra,
  ...props
}: Omit<ComponentProps<'textarea'>, 'required'> & FieldProps) {
  const fallback = useId()
  const inputId = id ?? fallback
  return (
    <Field
      id={inputId}
      label={label}
      required={required}
      help={help}
      error={error}
      errorProps={errorProps}
      className={className}
      control={(aria) => (
        <Textarea
          id={inputId}
          {...props}
          {...aria}
          aria-describedby={describedBy(aria['aria-describedby'], extra)}
          className={cn(CONTROL, 'min-h-24', controlClassName)}
        />
      )}
    />
  )
}
