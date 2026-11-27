/**
 * Task detail (PRD "Task detail drawer"): what each model did on one task. Opens from any model cell and closes back
 * to the same results (×, Esc or a click outside). The request it got, which tests passed and which broke (partial
 * progress lives here, never in the headline), the real fix next to the model's, its steps, and its cost.
 */
import { CornerDownRight, ExternalLink, Play } from 'lucide-react'
import { Link } from '@tanstack/react-router'
import { cn } from '@nasiko/ui/lib/utils'
import { asButton } from '@nasiko/ui/primitives/button'
import {
  Sheet,
  SheetContent,
  SheetDescription,
  SheetHeader,
  SheetTitle,
} from '@nasiko/ui/primitives/sheet'
import { Skeleton } from '@nasiko/ui/primitives/skeleton'
import { ToggleGroup, ToggleGroupItem } from '@nasiko/ui/primitives/toggle-group'
import { useTaskDetail } from './api'
import { copy } from './copy'
import { usd } from './logic'
import { Chip } from './parts'
import type { Attempt, DiffFile } from './types'

export function TaskDrawer({
  evalId,
  runId,
  task,
  model,
  models,
  setModel,
  onClose,
}: {
  evalId: string
  runId: string
  task: string | null
  model: string | null
  models: string[]
  setModel: (m: string) => void
  onClose: () => void
}) {
  const detail = useTaskDetail(evalId, task, runId)
  const d = detail.data
  const attempt = d?.attempts.find((a) => a.model === model) ?? d?.attempts[0]
  return (
    <Sheet open={!!task} onOpenChange={(o) => !o && onClose()}>
      <SheetContent side="right" className="w-full gap-0 overflow-y-auto p-0 sm:max-w-4xl">
        <SheetHeader className="sticky top-0 z-10 border-b border-border bg-background px-6 py-4">
          <SheetDescription className="text-xs">
            {d
              ? copy.drawer.from(copy.difficulty[d.difficulty], d.session_title)
              : copy.drawer.loading}
          </SheetDescription>
          <SheetTitle className="text-lg">{d?.title ?? ''}</SheetTitle>
        </SheetHeader>
        {detail.isError ? (
          <p className="px-6 py-5 text-sm text-destructive">{copy.drawer.failed}</p>
        ) : !d || !attempt ? (
          <div className="flex flex-col gap-3 px-6 py-5">
            <Skeleton className="h-8 w-2/3" />
            <Skeleton className="h-24" />
            <Skeleton className="h-40" />
          </div>
        ) : (
          <div className="flex flex-col gap-6 px-6 pt-5 pb-8">
            <ToggleGroup
              aria-label={copy.drawer.switch}
              value={[attempt.model]}
              onValueChange={(v) => v[0] && setModel(v[0] as string)}
              className="flex w-fit flex-wrap rounded-lg border border-border p-0.5"
            >
              {models.map((m) => {
                const a = d.attempts.find((x) => x.model === m)
                return (
                  <ToggleGroupItem key={m} value={m} className="h-7 px-2.5 text-xs">
                    {m} · {a?.solved ? copy.drawer.solved : copy.drawer.notSolved}
                  </ToggleGroupItem>
                )
              })}
            </ToggleGroup>

            <section>
              <h3 className="text-sm font-semibold">{copy.drawer.request}</h3>
              <p className="mt-2 rounded-xl border border-border bg-card px-5 py-4 text-sm">
                {d.request}
              </p>
            </section>

            <Outcome a={attempt} />

            <section>
              <h3 className="text-sm font-semibold">{copy.drawer.diffs(attempt.model)}</h3>
              <div className="mt-2.5 grid gap-3 md:grid-cols-2">
                <div>
                  <div className="mb-1.5 text-xs text-muted-foreground">{copy.drawer.realFix}</div>
                  <Diff files={d.real_fix} />
                </div>
                <div>
                  <div className="mb-1.5 text-xs text-muted-foreground">{attempt.model}</div>
                  {attempt.diff.length ? (
                    <Diff files={attempt.diff} />
                  ) : (
                    <p className="rounded-lg border border-border px-3 py-2 text-xs text-muted-foreground">
                      {copy.drawer.noEdit}
                    </p>
                  )}
                </div>
              </div>
            </section>

            <section>
              <h3 className="text-sm font-semibold">{copy.drawer.steps}</h3>
              <div className="mt-2 rounded-xl border border-border bg-card">
                <div className="flex justify-between border-b border-border px-4 py-2.5 text-xs text-muted-foreground">
                  <span>{copy.drawer.step}</span>
                  <span className="flex gap-10">
                    <span>{copy.drawer.time}</span>
                    <span>{copy.drawer.tokens}</span>
                  </span>
                </div>
                <ol>
                  {attempt.steps.map((s) => (
                    <li
                      key={`${s.depth}:${s.text}:${s.time ?? ''}`}
                      className="flex items-center gap-2.5 border-b border-border px-4 py-2 text-[13px] last:border-b-0"
                    >
                      <span
                        className="flex flex-1 items-center gap-2"
                        style={{ paddingLeft: `${s.depth * 22}px` }}
                      >
                        {s.depth ? (
                          <CornerDownRight aria-hidden className="size-3.5 text-muted-foreground" />
                        ) : (
                          <Play aria-hidden className="size-3.5 text-muted-foreground" />
                        )}
                        <span
                          className={cn(
                            s.tone === 'warn' && 'text-warning',
                            s.tone === 'ok' && 'text-success',
                          )}
                        >
                          {s.text}
                        </span>
                      </span>
                      <span className="w-20 text-right text-muted-foreground tabular-nums">
                        {s.time ?? ''}
                      </span>
                      <span className="w-16 text-right text-muted-foreground tabular-nums">
                        {s.tokens ?? ''}
                      </span>
                    </li>
                  ))}
                </ol>
              </div>
            </section>

            <section>
              <h3 className="text-sm font-semibold">{copy.drawer.cost}</h3>
              <div className="mt-2 flex flex-wrap items-center justify-between gap-3 rounded-xl border border-border bg-card px-5 py-4">
                <dl className="grid grid-cols-[auto_1fr] gap-x-3.5 gap-y-1 text-[13px]">
                  <dt className="text-muted-foreground">{copy.drawer.input}</dt>
                  <dd>{copy.drawer.tokensN(attempt.input_tokens.toLocaleString('en-US'))}</dd>
                  <dt className="text-muted-foreground">{copy.drawer.output}</dt>
                  <dd>{copy.drawer.tokensN(attempt.output_tokens.toLocaleString('en-US'))}</dd>
                  <dt className="text-muted-foreground">{copy.drawer.cost}</dt>
                  <dd>{copy.drawer.fromRouter(usd(attempt.cost))}</dd>
                  <dt className="text-muted-foreground">{copy.drawer.time}</dt>
                  <dd>{attempt.time}</dd>
                </dl>
                <Link to="/sessions" {...asButton({ size: 'sm', variant: 'outline' })}>
                  <ExternalLink aria-hidden />
                  {copy.drawer.openTrace}
                </Link>
              </div>
            </section>
          </div>
        )}
      </SheetContent>
    </Sheet>
  )
}

function Outcome({ a }: { a: Attempt }) {
  const why =
    a.outcome === 'regression' && a.broke
      ? copy.broke(a.broke)
      : a.outcome
        ? copy.outcome[a.outcome]
        : ''
  return (
    <section>
      <h3 className="text-sm font-semibold">
        {copy.drawer.result(a.solved ? copy.drawer.solvedResult : copy.drawer.notSolvedResult(why))}
      </h3>
      <div className="mt-2.5 grid gap-3 sm:grid-cols-2">
        <div className="rounded-xl border border-border bg-card px-5 py-4">
          <div className="flex items-center justify-between gap-2 text-sm">
            {copy.drawer.newTests}
            <Chip tone={a.new_tests.passed === a.new_tests.total ? 'ok' : 'bad'}>
              {copy.drawer.pass(a.new_tests.passed, a.new_tests.total)}
            </Chip>
          </div>
          <p className="mt-2 text-xs text-muted-foreground">{a.new_tests.names.join(' · ')}</p>
        </div>
        <div className="rounded-xl border border-border bg-card px-5 py-4">
          <div className="flex items-center justify-between gap-2 text-sm">
            {copy.drawer.existingTests}
            <Chip tone={a.existing.broke.length ? 'bad' : 'ok'}>
              {copy.drawer.pass(a.existing.passed, a.existing.total)}
            </Chip>
          </div>
          {a.existing.broke.length ? (
            <p className="mt-2 text-xs">
              {copy.drawer.broke}{' '}
              {a.existing.broke.map((t, i) => (
                <span key={t}>
                  {i ? ', ' : ''}
                  <code className="font-mono">{t}</code>
                </span>
              ))}
            </p>
          ) : null}
        </div>
      </div>
    </section>
  )
}

function Diff({ files }: { files: DiffFile[] }) {
  return (
    <div className="overflow-auto rounded-lg border border-border bg-card font-mono text-xs leading-relaxed">
      {files.map((f) => (
        <div key={f.file}>
          <div className="border-b border-border bg-muted/60 px-3 py-1.5 whitespace-nowrap text-muted-foreground">
            {f.file}
          </div>
          {f.lines.map((l) => (
            <div
              key={`${l.op}:${l.text}`}
              className={cn(
                'px-3 whitespace-pre',
                l.op === '+' && 'bg-success/10 text-success',
                l.op === '-' && 'bg-destructive/10 text-destructive',
              )}
            >
              {`${l.op}${l.text.slice(1)}`}
            </div>
          ))}
        </div>
      ))}
    </div>
  )
}
