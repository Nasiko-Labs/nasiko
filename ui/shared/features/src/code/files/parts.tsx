/** The panel's small shared pieces: an icon button with a tooltip, a note line, and a centered state. */
import type { LucideIcon } from 'lucide-react'
import type { ReactNode } from 'react'
import { Button } from '@nasiko/ui/primitives/button'
import {
  Empty,
  EmptyContent,
  EmptyDescription,
  EmptyHeader,
  EmptyMedia,
  EmptyTitle,
} from '@nasiko/ui/primitives/empty'
import { Tooltip, TooltipContent, TooltipTrigger } from '@nasiko/ui/primitives/tooltip'
import { cn } from '@nasiko/ui/lib/utils'

/** An icon button with its name as a tooltip (the name is also its accessible name). */
export function IconAction({
  label,
  icon: Icon,
  onClick,
  pressed,
  disabled,
  className,
  spin,
}: {
  label: string
  icon: LucideIcon
  onClick(): void
  pressed?: boolean
  disabled?: boolean
  className?: string
  /** Turn the icon while something runs (a refresh). */
  spin?: boolean
}) {
  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <Button
            size="icon-sm"
            variant="ghost"
            aria-label={label}
            aria-pressed={pressed}
            disabled={disabled}
            className={cn(
              'pointer-coarse:size-11',
              pressed && 'bg-accent text-accent-foreground',
              className,
            )}
            onClick={onClick}
          />
        }
      >
        <Icon aria-hidden className={cn(spin && 'animate-spin motion-reduce:animate-none')} />
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  )
}

export function Note({
  icon: Icon,
  tone = 'muted',
  children,
}: {
  icon: LucideIcon
  tone?: 'muted' | 'warning'
  children: ReactNode
}) {
  return (
    <p
      role="note"
      className={cn(
        'flex items-start gap-2 border-b border-border px-3 py-2 text-xs',
        tone === 'warning' ? 'text-warning' : 'text-muted-foreground',
      )}
    >
      <Icon aria-hidden className="mt-px size-3.5 shrink-0" />
      <span>{children}</span>
    </p>
  )
}

export function Centered({
  icon: Icon,
  spin,
  title,
  body,
  children,
}: {
  icon: LucideIcon
  spin?: boolean
  title: string
  body?: string
  children?: ReactNode
}) {
  return (
    <Empty className="p-6 md:p-6">
      <EmptyHeader>
        <EmptyMedia variant="icon">
          <Icon aria-hidden className={cn(spin && 'animate-spin motion-reduce:animate-none')} />
        </EmptyMedia>
        <EmptyTitle className="text-base">{title}</EmptyTitle>
        {body ? <EmptyDescription>{body}</EmptyDescription> : null}
      </EmptyHeader>
      {children ? <EmptyContent>{children}</EmptyContent> : null}
    </Empty>
  )
}
