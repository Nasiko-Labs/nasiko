/**
 * The design system's Modal (kit `Modal.jsx`) on the app's dialog and alert-dialog primitives (Base UI: focus trapped
 * and returned, Escape, the title and description wired to the popup): the base fill, a hairline, r8, the menu shadow,
 * 420 px wide; the title in Inter 20 bold, a rule under the header and over the footer, the body in 16 px secondary
 * text, the footer's buttons at the right, 16 px apart; the kit's slate scrim. `NdsDialog*` is a dialog that asks
 * something (a form), `NdsAlertDialog*` one that confirms (Escape and Cancel close it; a click outside does not).
 */
import type { ComponentProps } from 'react'
import {
  AlertDialog,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogTitle,
} from '../primitives/alert-dialog'
import { Dialog, DialogContent, DialogDescription, DialogTitle } from '../primitives/dialog'
import { cn } from '../lib/utils'
import { NdsButton } from './button'

const POPUP =
  'gap-4 rounded-nds-8 border-nds-primary bg-nds-base p-6 font-nds-body text-nds-primary shadow-nds-menu sm:max-w-nds-modal'
const SCRIM = 'bg-nds-overlay'
const TITLE = 'text-nds-body-primary font-bold text-nds-primary'
const DESCRIPTION = 'text-nds-body-secondary text-nds-secondary'

export const NdsDialog = Dialog
export const NdsAlertDialog = AlertDialog

export function NdsDialogContent({
  className,
  overlayClassName,
  ...props
}: ComponentProps<typeof DialogContent>) {
  return (
    <DialogContent
      className={cn(POPUP, className)}
      overlayClassName={cn(SCRIM, overlayClassName)}
      {...props}
    />
  )
}

export function NdsAlertDialogContent({
  className,
  overlayClassName,
  ...props
}: ComponentProps<typeof AlertDialogContent>) {
  return (
    <AlertDialogContent
      className={cn(POPUP, className)}
      overlayClassName={cn(SCRIM, overlayClassName)}
      {...props}
    />
  )
}

/** The header: the title (and a description, if any), then the kit's rule. */
export function NdsDialogHeader({ className, ...props }: ComponentProps<'div'>) {
  return (
    <div
      data-slot="nds-dialog-header"
      className={cn('flex flex-col gap-2 border-b border-nds-primary pr-8 pb-4', className)}
      {...props}
    />
  )
}

/** The footer: the kit's rule, then the actions at the right. */
export function NdsDialogFooter({ className, ...props }: ComponentProps<'div'>) {
  return (
    <div
      data-slot="nds-dialog-footer"
      className={cn(
        'flex flex-col-reverse gap-4 border-t border-nds-primary pt-4 sm:flex-row sm:justify-end',
        className,
      )}
      {...props}
    />
  )
}

export function NdsDialogTitle({ className, ...props }: ComponentProps<typeof DialogTitle>) {
  return <DialogTitle className={cn(TITLE, className)} {...props} />
}

export function NdsDialogDescription({
  className,
  ...props
}: ComponentProps<typeof DialogDescription>) {
  return <DialogDescription className={cn(DESCRIPTION, className)} {...props} />
}

export function NdsAlertDialogTitle({
  className,
  ...props
}: ComponentProps<typeof AlertDialogTitle>) {
  return <AlertDialogTitle className={cn(TITLE, className)} {...props} />
}

export function NdsAlertDialogDescription({
  className,
  ...props
}: ComponentProps<typeof AlertDialogDescription>) {
  return <AlertDialogDescription className={cn(DESCRIPTION, className)} {...props} />
}

/** Closes the alert dialog: a tertiary button. */
export function NdsAlertDialogCancel({
  className,
  ...props
}: Omit<ComponentProps<typeof AlertDialogCancel>, 'variant' | 'size' | 'render' | 'className'> & {
  className?: string
}) {
  return (
    <AlertDialogCancel {...props} render={<NdsButton variant="tertiary" className={className} />} />
  )
}
