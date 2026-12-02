/**
 * The design system's Banner (kit `Banner.jsx`): an icon in a brand-tinted square, a title (Inter 20 bold), the body
 * (16, secondary text) and an action at the end, on the base fill with a hairline, r12. `titleAs` keeps the page's
 * outline right; `titleId` names the banner when it is a landmark (`aria-labelledby`). Anything under the body (a row of
 * buttons, a count) goes in `children`. `render` makes the banner any element (a `<section>`).
 */
import { mergeProps } from '@base-ui/react/merge-props'
import { useRender } from '@base-ui/react/use-render'
import type { ReactNode } from 'react'
import { cn } from '../lib/utils'

export function NdsBanner({
  icon,
  title,
  titleAs: Title = 'h3',
  titleId,
  body,
  action,
  children,
  className,
  render,
  ...props
}: Omit<useRender.ComponentProps<'div'>, 'title'> & {
  /** Decorative: hidden from assistive technology. */
  icon?: ReactNode
  title?: ReactNode
  titleAs?: 'h2' | 'h3' | 'h4'
  titleId?: string
  body?: ReactNode
  action?: ReactNode
}) {
  return useRender({
    defaultTagName: 'div',
    render,
    props: mergeProps<'div'>(
      {
        className: cn(
          'flex items-start gap-4 rounded-nds-12 border border-nds-primary bg-nds-base p-4 font-nds-body text-nds-primary',
          className,
        ),
        children: (
          <>
            {icon ? (
              <span
                aria-hidden
                className="flex size-8 shrink-0 items-center justify-center rounded-nds-8 bg-nds-secondary-brand text-nds-icon-secondary [&_svg]:size-4"
              >
                {icon}
              </span>
            ) : null}
            <div className="flex min-w-0 flex-1 flex-col gap-1">
              {title ? (
                <Title id={titleId} className="text-nds-body-primary font-bold text-nds-primary">
                  {title}
                </Title>
              ) : null}
              {body ? <p className="text-nds-body-secondary text-nds-secondary">{body}</p> : null}
              {children}
            </div>
            {action ? <div className="shrink-0 self-center">{action}</div> : null}
          </>
        ),
      },
      props,
    ),
    state: { slot: 'nds-banner' },
  })
}
