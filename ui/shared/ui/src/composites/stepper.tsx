/**
 * A step track: the steps of a flow on one line, each a circle with its title and a detail line under it, the done
 * ones checked, the current one pulsing. The flow's pages own the content and the action bar under it.
 *
 * Source: shadcn-space's `stepper-03` (components/shadcn-space/stepper/stepper-03.tsx), made a shared composite.
 * Local edits (re-apply after any re-vendor):
 * - the steps and the current step are props (the demo's own four steps, their content and its Continue are gone);
 *   the content and the footer moved out (the Evals redesign puts each step on its own page with a sticky action bar,
 *   2026-11-27), so the circles show progress and aren't buttons;
 * - the demo's motion is kept as named presets (`lib/motion.ts` `stepTrack`, `stepDot`, `stepLift`, `stepIcon`,
 *   `stepPulse`), the current step's pulse included (the user asked for the stepper's own animation, 2026-11-24).
 *   Under reduced motion nothing moves: the pulse is a still ring instead, and the dot (it moves by `left`, which
 *   `MotionConfig reducedMotion="user"` doesn't stop) jumps;
 * - theme tokens only: the check was `text-teal-400`, now `text-primary-foreground` on the primary circle;
 * - no card, edge to edge, so it is as wide as the content under it: the first step sits on the left edge and the last
 *   on the right (their labels aligned to that edge), the track runs from the first circle's center to the last's,
 *   and the steps between are evenly spaced on it (the demo centered every step in an equal column);
 * - an `ol` inside a `nav`; the current step is `aria-current="step"`; an optional `detail` line under each title;
 * - no "use client" (a Vite SPA).
 */
import { AnimatePresence, motion, useReducedMotion } from 'motion/react'
import { Check, type LucideIcon } from 'lucide-react'
import { transitions } from '../lib/motion'
import { cn } from '../lib/utils'

export interface StepperStep {
  title: string
  icon: LucideIcon
  /** A short line under the title: what was picked there, or how long it takes. */
  detail?: string | undefined
}

const ICON_IN = { scale: 1, rotate: 0, opacity: 1 }

export function Stepper({
  label,
  steps,
  active,
  className,
}: {
  /** Names the list of steps, e.g. "New eval steps". */
  label: string
  steps: readonly StepperStep[]
  /** The current step; `steps.length` when every step is done. */
  active: number
  className?: string
}) {
  const reduce = useReducedMotion()
  const n = steps.length
  const progress = n > 1 ? Math.min(1, active / (n - 1)) : 0

  return (
    <nav aria-label={label} className={cn('relative', className)}>
      {/* From the first circle's center to the last's: inset by a circle's radius (size-11 / 2). */}
      <div aria-hidden className="absolute inset-x-[22px] top-[22px]">
        <div className="h-0.5 bg-border" />
        <motion.div
          className="absolute inset-x-0 top-0 h-0.5 origin-left bg-primary"
          initial={false}
          animate={{ scaleX: progress }}
          transition={transitions.stepTrack}
        />
        <motion.span
          className="absolute top-px size-2 rounded-full bg-primary"
          style={{ x: '-50%', y: '-50%' }}
          initial={false}
          animate={{ left: `${progress * 100}%` }}
          transition={reduce ? { duration: 0 } : transitions.stepDot}
        />
      </div>
      {/* Over the track's width the end steps get half a share and the others a whole one, so every circle sits on
          its point of the track; the end steps are then nudged out by a radius, onto the edges. */}
      <ol className="relative flex items-start px-[22px]">
        {steps.map((step, i) => {
          const isActive = i === active
          const done = i < active
          const Icon = step.icon
          return (
            <li
              key={step.title}
              aria-current={isActive ? 'step' : undefined}
              className={cn(
                'relative flex min-w-0 flex-col gap-1',
                i === 0
                  ? '-left-[22px] flex-[0.5] items-start pr-2 text-left'
                  : i === n - 1
                    ? 'left-[22px] flex-[0.5] items-end pl-2 text-right'
                    : 'flex-1 items-center px-1 text-center',
              )}
            >
              <span className="relative mb-1.5 flex size-11 items-center justify-center rounded-full">
                <span
                  className={cn(
                    'absolute inset-0 rounded-full border transition-[background-color,border-color,box-shadow] duration-200',
                    done || isActive ? 'border-primary bg-primary' : 'border-border bg-muted',
                    isActive && reduce && 'ring-4 ring-primary/20',
                  )}
                />
                {isActive && !reduce ? (
                  <motion.span
                    aria-hidden
                    className="absolute inset-0 rounded-full ring-2 ring-primary/50"
                    initial={{ scale: 1, opacity: 1 }}
                    animate={{ scale: [1, 1.45, 1], opacity: [1, 0.2, 1] }}
                    transition={transitions.stepPulse}
                  />
                ) : null}
                <motion.span
                  className="relative flex items-center justify-center"
                  animate={{ scale: isActive ? 1.1 : 1 }}
                  transition={transitions.stepLift}
                >
                  <AnimatePresence mode="wait" initial={false}>
                    {done ? (
                      <motion.span
                        key="check"
                        initial={{ scale: 0, rotate: -90, opacity: 0 }}
                        animate={ICON_IN}
                        exit={{ scale: 0, rotate: 90, opacity: 0 }}
                        transition={transitions.stepIcon}
                        className="flex text-primary-foreground"
                      >
                        <Check aria-hidden className="size-5" strokeWidth={3} />
                      </motion.span>
                    ) : (
                      <motion.span
                        key="icon"
                        initial={{ scale: 0, opacity: 0 }}
                        animate={ICON_IN}
                        exit={{ scale: 0, opacity: 0 }}
                        transition={transitions.stepIcon}
                        className="flex"
                      >
                        <Icon
                          aria-hidden
                          className={cn(
                            'size-5',
                            isActive ? 'text-primary-foreground' : 'text-muted-foreground',
                          )}
                        />
                      </motion.span>
                    )}
                  </AnimatePresence>
                </motion.span>
              </span>
              <span
                className={cn(
                  'text-sm font-medium transition-colors duration-200',
                  isActive || done ? 'text-foreground' : 'text-muted-foreground',
                )}
              >
                {step.title}
              </span>
              {step.detail ? (
                <span className="max-w-full truncate text-xs text-muted-foreground">
                  {step.detail}
                </span>
              ) : null}
            </li>
          )
        })}
      </ol>
    </nav>
  )
}
