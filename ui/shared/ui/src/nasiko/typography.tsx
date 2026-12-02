/**
 * The design system's type helpers: `NdsTitle` (Chivo Mono, medium, the two title sizes), `NdsCaption` (Inter 12,
 * italic: the design system's one micro-tell) and `NDS_LINK`, its link (brand text, underlined, darker on hover).
 */
import type { ComponentProps } from 'react'
import { cn } from '../lib/utils'
import { NDS_FOCUS } from './focus'

const TITLE = {
  primary: 'text-nds-title-primary tracking-nds-title-primary',
  secondary: 'text-nds-title-secondary tracking-nds-title-secondary',
} as const

/** A page or section title in the display face. `as` keeps the outline right (an `h1` by default). */
export function NdsTitle({
  as: Tag = 'h1',
  size = 'secondary',
  className,
  ...props
}: ComponentProps<'h1'> & {
  as?: 'h1' | 'h2' | 'h3'
  /** `primary` 40 px, `secondary` 32 px. */
  size?: keyof typeof TITLE
}) {
  return (
    <Tag
      className={cn('font-nds-display font-medium text-nds-primary', TITLE[size], className)}
      {...props}
    />
  )
}

/** A caption: a quiet, italic line under or beside what it is about. A `<p>` unless `as` says otherwise. */
export function NdsCaption({
  as: Tag = 'p',
  className,
  ...props
}: ComponentProps<'p'> & { as?: 'p' | 'span' }) {
  return (
    <Tag
      className={cn(
        'font-nds-body text-nds-caption tracking-nds-caption text-nds-secondary italic',
        className,
      )}
      {...props}
    />
  )
}

/**
 * The design system's link, for an `<a>` or the router's `Link` (`className={NDS_LINK}`): its brand text (one step
 * darker than the kit's yellow, nasiko-ds.css), underlined, the hover shade on hover. Size and family are the
 * surrounding text's, so it sits inside a sentence.
 */
export const NDS_LINK = cn(
  'rounded-nds-4 text-nds-brand-link underline underline-offset-2 transition-colors duration-150 ease-nds-standard hover:text-nds-brand-hover motion-reduce:transition-none',
  NDS_FOCUS,
)
