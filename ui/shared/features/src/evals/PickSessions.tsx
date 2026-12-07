/**
 * New eval, Step 1 for engineers (PRD "Step 1, pick sessions"): tick sessions while the sticky bar shows build time
 * and expected yield; nothing is built until the button. Quick picks, search, Ready / All, a paged table with no
 * scrollbar of its own, and "Can it become a task?" on every row.
 */
import { useNavigate } from '@tanstack/react-router'
import { AlertTriangle, Info } from 'lucide-react'
import { useState } from 'react'
import { toast } from 'sonner'
import { SearchInput } from '@nasiko/ui/composites/search-input'
import { cn } from '@nasiko/ui/lib/utils'
import { Button } from '@nasiko/ui/primitives/button'
import { Checkbox } from '@nasiko/ui/primitives/checkbox'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@nasiko/ui/primitives/table'
import { Segmented } from '@nasiko/features/tokenops/components/Segmented'
import { useCreateEval, useEvalList } from './api'
import { Choice } from './Choice'
import { copy } from './copy'
import { buildEstimate, dateTime, minutes, usd } from './logic'
import { ActionBar, Callout, Chip, EvalSteps } from './parts'
import { SetupNotices } from './Setup'
import type { EvalSession } from './types'

const PAGE = 10
const ALL = '*'
const LONG_TURNS = 60

export function PickSessions({
  sessions,
  preset,
}: {
  sessions: EvalSession[]
  preset: readonly string[]
}) {
  const navigate = useNavigate()
  const list = useEvalList()
  const create = useCreateEval()
  const [sel, setSel] = useState<ReadonlySet<string>>(() => new Set(preset))
  const [show, setShow] = useState<'ready' | 'all'>(() =>
    preset.some((id) => sessions.find((s) => s.id === id)?.label !== 'ready') ? 'all' : 'ready',
  )
  const [repo, setRepo] = useState(ALL)
  const [quick, setQuick] = useState<'last30' | 'expensive' | null>(null)
  const [query, setQuery] = useState('')
  const [page, setPage] = useState(0)

  const sorted = [...sessions].sort((a, b) => b.started_at.localeCompare(a.started_at))
  const matching = sorted.filter(
    (s) =>
      (show === 'all' || s.label === 'ready') &&
      (repo === ALL || s.repo === repo) &&
      (!query || s.title.toLowerCase().includes(query.toLowerCase())),
  )
  const pages = Math.max(1, Math.ceil(matching.length / PAGE))
  const at = Math.min(page, pages - 1)
  const rows = matching.slice(at * PAGE, at * PAGE + PAGE)
  const repos = [...new Set(sessions.map((s) => s.repo))]

  const picked = sessions.filter((s) => sel.has(s.id))
  const ready = picked.filter((s) => s.label === 'ready')
  const others = picked.filter((s) => !rows.includes(s)).length
  const est = buildEstimate(ready.length)
  const firstVisit = list.isSuccess && list.data.length === 0

  const toggle = (id: string, on: boolean) => {
    setQuick(null)
    setSel((prev) => {
      const next = new Set(prev)
      if (on) next.add(id)
      else next.delete(id)
      return next
    })
  }
  const allShown = rows.length > 0 && rows.every((s) => sel.has(s.id))
  const toggleShown = (on: boolean) => {
    setQuick(null)
    setSel((prev) => {
      const next = new Set(prev)
      for (const s of rows) {
        if (on) next.add(s.id)
        else next.delete(s.id)
      }
      return next
    })
  }
  const pickQuick = (k: 'last30' | 'expensive') => {
    if (quick === k) {
      setQuick(null)
      setSel(new Set())
      return
    }
    setQuick(k)
    setShow('ready')
    const readyAll = sessions.filter((s) => s.label === 'ready')
    const month = Date.now() - 30 * 86_400_000
    setSel(
      new Set(
        k === 'last30'
          ? readyAll.filter((s) => Date.parse(s.started_at) >= month).map((s) => s.id)
          : [...readyAll]
              .sort((a, b) => b.cost - a.cost)
              .slice(0, 5)
              .map((s) => s.id),
      ),
    )
    setPage(0)
  }
  const build = () =>
    create.mutate(
      { session_ids: ready.map((s) => s.id), email_me: true },
      {
        onSuccess: ({ id }) => void navigate({ to: '/evals/$evalId', params: { evalId: id } }),
        onError: () => toast.error(copy.failed),
      },
    )

  return (
    <>
      <h1 className="text-2xl font-semibold tracking-tight">{copy.newEval}</h1>
      <EvalSteps
        scoped={false}
        active={0}
        details={[copy.steps.selected(sel.size), copy.steps.perSession, copy.steps.compared]}
      />

      {firstVisit ? (
        <Callout icon={Info} tone="info">
          {copy.pick.explainer}
        </Callout>
      ) : null}

      <div className="mt-2">
        <h2 className="text-lg font-semibold">{copy.pick.title}</h2>
        <p className="text-sm text-muted-foreground">{copy.pick.hint}</p>
      </div>
      <SetupNotices />

      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex flex-wrap items-center gap-2">
          <span className="text-xs text-muted-foreground">{copy.pick.quick}</span>
          <QuickPick on={quick === 'last30'} onClick={() => pickQuick('last30')}>
            {copy.pick.last30}
          </QuickPick>
          <QuickPick on={quick === 'expensive'} onClick={() => pickQuick('expensive')}>
            {copy.pick.expensive}
            <AlertTriangle
              aria-hidden
              className={cn('size-3.5', quick !== 'expensive' && 'text-warning')}
            />
          </QuickPick>
          <Choice
            label={copy.pick.oneRepo}
            value={repo}
            onChange={(v) => {
              setRepo(v)
              setPage(0)
            }}
            options={[
              { value: ALL, label: copy.pick.oneRepo },
              ...repos.map((r) => ({ value: r, label: r })),
            ]}
            className="rounded-full"
          />
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <SearchInput
            aria-label={copy.pick.search}
            placeholder={copy.pick.search}
            value={query}
            onChange={(e) => {
              setQuery(e.target.value)
              setPage(0)
            }}
            className="h-8 w-56"
          />
          <Segmented
            label={copy.pick.show}
            value={show}
            onChange={(v) => {
              setShow(v)
              setPage(0)
            }}
            options={[
              { value: 'ready', label: copy.pick.ready },
              { value: 'all', label: copy.pick.all },
            ]}
          />
        </div>
      </div>
      {quick === 'expensive' ? (
        <p className="-mt-2 flex items-center gap-1.5 text-xs text-muted-foreground">
          <AlertTriangle aria-hidden className="size-3.5 text-warning" />
          {copy.pick.expensiveNote}
        </p>
      ) : null}

      <div className="overflow-hidden rounded-xl border border-border bg-card">
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead className="w-11 pl-4">
                <Checkbox
                  checked={allShown}
                  onCheckedChange={(v) => toggleShown(!!v)}
                  aria-label={copy.pick.selectAll}
                />
              </TableHead>
              <TableHead>{copy.pick.session}</TableHead>
              <TableHead>{copy.pick.repository}</TableHead>
              <TableHead>{copy.pick.started}</TableHead>
              <TableHead className="text-right">{copy.pick.turns}</TableHead>
              <TableHead className="text-right">{copy.pick.estCost}</TableHead>
              <TableHead className="pr-4">{copy.pick.canBecome}</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {rows.length ? (
              rows.map((s) => (
                <TableRow key={s.id} data-state={sel.has(s.id) ? 'selected' : undefined}>
                  <TableCell className="pl-4">
                    <Checkbox
                      checked={sel.has(s.id)}
                      onCheckedChange={(v) => toggle(s.id, !!v)}
                      aria-label={copy.pick.select(s.title)}
                    />
                  </TableCell>
                  <TableCell className="max-w-0 min-w-64 whitespace-normal">
                    <div className="font-medium">{s.title}</div>
                    {s.turns >= LONG_TURNS ? (
                      <div className="mt-0.5 flex items-center gap-1 text-xs text-warning">
                        <AlertTriangle aria-hidden className="size-3.5" />
                        {copy.pick.long}
                      </div>
                    ) : null}
                  </TableCell>
                  <TableCell className="text-muted-foreground">{s.repo}</TableCell>
                  <TableCell className="text-muted-foreground">{dateTime(s.started_at)}</TableCell>
                  <TableCell className="text-right tabular-nums">{s.turns}</TableCell>
                  <TableCell className="text-right tabular-nums">{usd(s.cost)}</TableCell>
                  <TableCell className="pr-4">
                    <Chip tone={s.label === 'ready' ? 'ok' : 'muted'}>{copy.label[s.label]}</Chip>
                  </TableCell>
                </TableRow>
              ))
            ) : (
              <TableRow>
                <TableCell colSpan={7} className="py-6 text-center text-muted-foreground">
                  {copy.pick.noMatch}
                </TableCell>
              </TableRow>
            )}
          </TableBody>
        </Table>
      </div>
      <div className="flex items-center justify-between text-sm text-muted-foreground">
        <span>
          {show === 'ready'
            ? copy.pick.showingReady(rows.length, matching.length)
            : copy.pick.showingAll(rows.length, matching.length)}
        </span>
        <span className="flex gap-2">
          <Button size="sm" variant="outline" disabled={at === 0} onClick={() => setPage(at - 1)}>
            {copy.pick.previous}
          </Button>
          <Button
            size="sm"
            variant="outline"
            disabled={at >= pages - 1}
            onClick={() => setPage(at + 1)}
          >
            {copy.pick.next}
          </Button>
        </span>
      </div>

      <ActionBar
        step={copy.steps.stepOf(1, 3)}
        summary={
          <>
            <div>
              {!sel.size ? (
                <span className="text-muted-foreground">{copy.pick.noneSelected}</span>
              ) : !ready.length ? (
                copy.pick.noneCan(sel.size)
              ) : (
                <Summary
                  text={copy.pick.summary(
                    sel.size,
                    others,
                    ready.length,
                    minutes(est.minutes),
                    est.lo,
                    est.hi,
                  )}
                  bold={copy.steps.selected(sel.size)}
                />
              )}
            </div>
            {sel.size > 20 ? (
              <div className="mt-0.5 flex items-center gap-1.5 text-xs text-warning">
                <AlertTriangle aria-hidden className="size-3.5" />
                {copy.pick.warnLong(minutes(est.minutes))}
              </div>
            ) : null}
          </>
        }
      >
        <Button
          variant="ghost"
          onClick={() => {
            setSel(new Set())
            setQuick(null)
          }}
        >
          {copy.pick.clear}
        </Button>
        <Button disabled={!ready.length || create.isPending} onClick={build}>
          {copy.pick.build(ready.length)}
        </Button>
      </ActionBar>
    </>
  )
}

/** The summary with its count in bold, the rest of the line as written. */
export function Summary({ text, bold }: { text: string; bold: string }) {
  return text.startsWith(bold) ? (
    <>
      <b className="font-semibold">{bold}</b>
      {text.slice(bold.length)}
    </>
  ) : (
    <>{text}</>
  )
}

function QuickPick({
  on,
  onClick,
  children,
}: {
  on: boolean
  onClick: () => void
  children: React.ReactNode
}) {
  return (
    <Button
      size="sm"
      variant="outline"
      aria-pressed={on}
      onClick={onClick}
      className={cn(
        'rounded-full',
        on &&
          'border-foreground bg-foreground text-background hover:bg-foreground/90 hover:text-background',
      )}
    >
      {children}
    </Button>
  )
}
