/**
 * The Settings page anatomy, shared by every section (the EE ones too) so each reads the same:
 * - `SettingRows`: one hairline card per group of settings, a row (`SettingRow`) per setting with its label and hint on
 *   the left and the control on the right (stacked in a narrow card, or when the control needs the full width).
 * - `ServerValues`: what the server's environment fixes, read-only, in one block that names each variable once.
 * - `SettingNote`: a pointer elsewhere ("keys live on the LLM router"), never a row with an empty control column.
 * - `SettingSwitch`: an on/off setting's switch, its state also in words, for a `trailing` row.
 * - `SaveBar`: a form's Save, rising from the bottom of the column while there are unsaved changes.
 * - `SettingHeading`: a sub-heading between cards in a section (SCIM provisioning, Organization rules).
 */
import { Info, Server } from 'lucide-react'
import type { ComponentProps, ReactNode } from 'react'
import { Button } from '@nasiko/ui/primitives/button'
import { FieldError, FieldLabel } from '@nasiko/ui/primitives/field'
import { Switch } from '@nasiko/ui/primitives/switch'
import { cn } from '@nasiko/ui/lib/utils'
import { copy } from '../copy'

/** The card: the query target for its rows' two-column switch. */
export function SettingRows({
  children,
  footer,
  stickyFooter = false,
  className,
}: {
  children: ReactNode
  /** The card's action bar, on a muted strip under the rows (a Settings form's Save is the `SaveBar` instead). */
  footer?: ReactNode
  /**
   * Keep the action bar at the bottom of the viewport while the card is on screen (the Optimization page's unsaved
   * changes, plans/feat-optimization-page.md R2G). `overflow-clip`, not hidden, so the card isn't the bar's scroller.
   */
  stickyFooter?: boolean
  className?: string
}) {
  return (
    <div
      className={cn(
        '@container rounded-lg border border-border bg-card text-card-foreground',
        stickyFooter ? 'overflow-clip' : 'overflow-hidden',
        className,
      )}
    >
      {children}
      {footer ? (
        <div
          data-setting-footer
          className={cn(
            'flex flex-wrap items-center justify-end gap-3 border-t border-border px-5 py-3',
            stickyFooter ? 'sticky bottom-0 z-10 bg-muted' : 'bg-muted/40',
          )}
        >
          {footer}
        </div>
      ) : null}
    </div>
  )
}

export function SettingRow({
  htmlFor,
  label,
  hint,
  hintId,
  error,
  stacked = false,
  trailing = false,
  children,
}: {
  /** The control's id; omit for a row with no control (a note). */
  htmlFor?: string
  label: string
  hint?: ReactNode
  /** Lets the control point `aria-describedby` at the hint. */
  hintId?: string
  error?: string
  /** The control goes under the label at full width (choice grids). */
  stacked?: boolean
  /**
   * The control is small (a switch): it hugs the row's right edge at every width and the words keep the rest, instead
   * of floating in a 20rem column far from what it changes.
   */
  trailing?: boolean
  children?: ReactNode
}) {
  return (
    <div
      className={cn(
        // Hairlines between rows; a row last in its parent (the card, or a section wrapper) has none, and neither has the
        // row right above the card's footer, which draws its own top border.
        'grid gap-3 border-b border-border px-5 py-5 last:border-b-0 [&:has(+[data-setting-footer])]:border-b-0',
        // Two columns only with a control: a row without one keeps the card's whole width for its words.
        !stacked &&
          children &&
          (trailing
            ? 'grid-cols-[minmax(0,1fr)_auto] gap-6'
            : '@[640px]:grid-cols-[minmax(0,1fr)_minmax(0,20rem)] @[640px]:gap-10'),
        stacked && 'gap-4',
      )}
    >
      <div className="min-w-0">
        {htmlFor ? (
          <FieldLabel htmlFor={htmlFor} className="text-sm font-medium">
            {label}
          </FieldLabel>
        ) : (
          <p className="text-sm font-medium">{label}</p>
        )}
        {hint ? (
          <div id={hintId} className="mt-1 max-w-prose text-sm text-muted-foreground">
            {hint}
          </div>
        ) : null}
      </div>
      {children ? (
        <div className={cn('min-w-0', !stacked && 'self-center', trailing && 'justify-self-end')}>
          {children}
          {error ? <FieldError className="mt-1.5">{error}</FieldError> : null}
        </div>
      ) : null}
    </div>
  )
}

/**
 * An on/off setting's switch with its state in words beside it ("On" / "Off"), so the state never rests on the off
 * track's pale fill alone. The word is hidden from screen readers: the switch announces its own state.
 */
export function SettingSwitch({ checked, ...props }: ComponentProps<typeof Switch>) {
  return (
    <span className="flex items-center gap-2.5">
      <span
        aria-hidden
        className={cn('text-sm', checked ? 'font-medium' : 'text-muted-foreground')}
      >
        {checked ? copy.switchOn : copy.switchOff}
      </span>
      <Switch checked={checked} {...props} />
    </span>
  )
}

export interface ServerValue {
  key: string
  label: string
  hint?: ReactNode
  /** What the server reports; `null` when it reports nothing for it. */
  value: ReactNode
  /** The environment variable that sets it. */
  source: string
}

/**
 * What the server runs with, set by its environment and so shown, not edited: one card under a header that says so
 * once, each value in mono over the variable that sets it (the UI and the CLI agree: the operator can find it).
 */
export function ServerValues({
  title,
  description,
  setBy,
  unknown,
  values,
}: {
  title: string
  description: string
  /** Read before each variable's name by a screen reader ("Set by"). */
  setBy: string
  /** A value the server doesn't report. */
  unknown: string
  values: readonly ServerValue[]
}) {
  return (
    <section
      aria-label={title}
      className="@container overflow-hidden rounded-lg border border-border bg-card text-card-foreground"
    >
      <header className="flex gap-3 border-b border-border bg-muted/40 px-5 py-3">
        <Server aria-hidden className="mt-0.5 size-4 shrink-0 text-muted-foreground" />
        <div className="min-w-0">
          <h2 className="text-sm font-medium">{title}</h2>
          <p className="text-sm text-muted-foreground">{description}</p>
        </div>
      </header>
      <dl>
        {values.map((v) => (
          <div
            key={v.key}
            className="grid gap-2 border-b border-border px-5 py-4 last:border-b-0 @[640px]:grid-cols-[minmax(0,1fr)_minmax(0,20rem)] @[640px]:gap-10"
          >
            {/* The hint is part of the term: a dl's row div may hold only dt and dd, never a wrapper of its own. */}
            <dt className="min-w-0 text-sm font-medium">
              {v.label}
              {v.hint ? (
                <span className="mt-1 block max-w-prose font-normal text-muted-foreground">
                  {v.hint}
                </span>
              ) : null}
            </dt>
            <dd className="min-w-0 self-center">
              <p className="font-mono text-sm font-medium break-all tabular-nums">
                {v.value ?? <span className="font-sans text-muted-foreground">{unknown}</span>}
              </p>
              <p className="mt-0.5 font-mono text-xs break-all text-muted-foreground">
                <span className="sr-only">{setBy} </span>
                {v.source}
              </p>
            </dd>
          </div>
        ))}
      </dl>
    </section>
  )
}

/** A pointer that belongs on the page but has nothing to set here (where provider keys live, where a token comes from). */
export function SettingNote({ title, children }: { title?: string; children: ReactNode }) {
  return (
    <div className="flex gap-3 rounded-lg bg-muted/50 px-4 py-3 text-sm text-muted-foreground">
      <Info aria-hidden className="mt-0.5 size-4 shrink-0" />
      <div className="min-w-0">
        {title ? <p className="font-medium text-foreground">{title}</p> : null}
        <div className="max-w-prose">{children}</div>
      </div>
    </div>
  )
}

/**
 * A form's Save: shown only while something is unsaved, centred at the foot of the settings column and kept on screen
 * while the page scrolls under it. Centred, not at the right edge, so a floating launcher (EE's assistant, fixed
 * bottom-right) never covers it; on a phone it sits above that launcher. Discard puts the stored values back.
 * Without `onSave` its Save is the form's submit button, so it must sit inside the `<form>`.
 */
export function SaveBar({
  dirty,
  pending,
  onSave,
  onDiscard,
  labels,
}: {
  dirty: boolean
  pending: boolean
  onSave?: () => void
  onDiscard?: () => void
  labels: { unsaved: string; save: string; saving: string; discard?: string }
}) {
  // While a save runs the bar stays: its edits are not stored yet.
  if (!dirty && !pending) return null
  return (
    <div className="pointer-events-none sticky bottom-4 z-20 flex justify-center max-sm:bottom-20">
      <div className="pointer-events-auto flex w-full max-w-md animate-in items-center gap-2 rounded-xl border border-border bg-popover py-2 pr-2 pl-4 text-popover-foreground shadow-lg duration-200 fade-in-0 slide-in-from-bottom-2 motion-reduce:animate-none">
        <span role="status" className="mr-auto flex items-center gap-2 text-sm">
          <span aria-hidden className="size-2 rounded-full bg-warning" />
          {labels.unsaved}
        </span>
        {onDiscard && labels.discard ? (
          <Button
            type="button"
            variant="ghost"
            size="sm"
            className="pointer-coarse:min-h-11"
            disabled={pending}
            onClick={onDiscard}
          >
            {labels.discard}
          </Button>
        ) : null}
        <Button
          type={onSave ? 'button' : 'submit'}
          size="sm"
          className="pointer-coarse:min-h-11"
          disabled={pending}
          onClick={onSave}
        >
          {pending ? labels.saving : labels.save}
        </Button>
      </div>
    </div>
  )
}

/** A sub-heading between cards in a section (SCIM provisioning, Organization rules). */
export function SettingHeading({ children }: { children: ReactNode }) {
  return <h2 className="pt-6 pb-3 text-base font-semibold">{children}</h2>
}
