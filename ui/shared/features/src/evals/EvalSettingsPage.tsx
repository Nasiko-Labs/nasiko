/**
 * `/evals/settings`, admins only (PRD "Eval settings"): who sees whose sessions, which providers may receive each
 * repository's code, spending, the provider log and notices to engineers. Every control is a platform policy decision;
 * this page shows where it lives. Each change saves at once.
 */
import { Download, Mail } from 'lucide-react'
import { toast } from 'sonner'
import { PageHeader } from '@nasiko/ui/composites/page-header'
import { PageLoader } from '@nasiko/ui/composites/page-loader'
import { StateCard } from '@nasiko/ui/composites/state-card'
import { Button } from '@nasiko/ui/primitives/button'
import { Input } from '@nasiko/ui/primitives/input'
import { Label } from '@nasiko/ui/primitives/label'
import { RadioGroup, RadioGroupItem } from '@nasiko/ui/primitives/radio-group'
import { Switch } from '@nasiko/ui/primitives/switch'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@nasiko/ui/primitives/table'
import { useEvalList, useEvalSettings, useEvalsContext, useSaveSettings } from './api'
import { Choice } from './Choice'
import { copy } from './copy'
import { shortDate, usdWhole } from './logic'
import { Callout, EvalsError, Page } from './parts'
import { PROVIDERS, type EvalSettings } from './types'

const t = copy.settingsPage

export function EvalSettingsPage() {
  const ctx = useEvalsContext()
  const settings = useEvalSettings()
  const evals = useEvalList()
  const save = useSaveSettings()
  if (ctx.isPending || settings.isPending)
    return (
      <Page trail={[t.title]}>
        <PageLoader label={copy.loading} />
      </Page>
    )
  if (ctx.isError || settings.isError)
    return (
      <Page trail={[t.title]}>
        <EvalsError error={ctx.error ?? settings.error} retry={() => void settings.refetch()} />
      </Page>
    )
  if (ctx.data.role !== 'admin')
    return (
      <Page trail={[t.title]}>
        <StateCard title={t.adminsOnly} />
      </Page>
    )
  const s = settings.data
  const set = (v: Partial<EvalSettings>) =>
    save.mutate(v, { onSuccess: () => toast.success(t.saved) })
  // The log: the platform's own record when it has one, else each eval this admin can see.
  const log = s.log.length
    ? s.log
    : (evals.data ?? [])
        .filter((e) => e.status === 'done')
        .map((e) => ({
          date: e.created_at,
          eval: e.name.split(' · ')[0] ?? e.name,
          repo: e.repos > 1 ? `${e.repos} repositories` : e.repo,
          providers: ['Anthropic', 'Nebius Token Factory'],
        }))
  return (
    <Page trail={[t.title]}>
      <div className="mx-auto flex w-full max-w-4xl flex-col gap-4">
        <PageHeader title={t.title} description={t.description} />

        <Card title={t.visibility}>
          <RadioGroup
            value={s.visibility}
            onValueChange={(v) => set({ visibility: v as EvalSettings['visibility'] })}
            className="mt-3"
          >
            {(['scoped', 'leads_all', 'own'] as const).map((v) => (
              <Label key={v} className="flex items-center gap-2.5 text-sm font-normal">
                <RadioGroupItem value={v} />
                {t.vis[v]}
              </Label>
            ))}
          </RadioGroup>
        </Card>

        <Card title={t.providers} hint={t.providersHint}>
          <div className="mt-3 overflow-hidden rounded-lg border border-border">
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead className="pl-4">{copy.pick.repository}</TableHead>
                  {PROVIDERS.map((p) => (
                    <TableHead key={p}>{t.providerNames[p]}</TableHead>
                  ))}
                </TableRow>
              </TableHeader>
              <TableBody>
                {s.providers.map((row) => (
                  <TableRow key={row.repo}>
                    <TableCell className="pl-4">{row.repo}</TableCell>
                    {PROVIDERS.map((p) => (
                      <TableCell key={p}>
                        <Switch
                          checked={!!row.allowed[p]}
                          aria-label={t.allow(t.providerNames[p], row.repo)}
                          onCheckedChange={(on) =>
                            set({
                              providers: s.providers.map((r) =>
                                r.repo === row.repo
                                  ? { ...r, allowed: { ...r.allowed, [p]: on } }
                                  : r,
                              ),
                            })
                          }
                        />
                      </TableCell>
                    ))}
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </div>
        </Card>

        <Card title={t.spending}>
          <div className="mt-3 grid gap-4 sm:grid-cols-3">
            <Money label={t.budget} value={s.budget} onSave={(budget) => set({ budget })} />
            <Money
              label={t.leadLimit}
              value={s.lead_limit}
              onSave={(lead_limit) => set({ lead_limit })}
            />
            <div className="flex flex-col gap-1.5">
              <span className="text-xs font-medium text-muted-foreground">{t.over}</span>
              <Choice
                label={t.over}
                value={s.over_limit}
                onChange={(over_limit) => set({ over_limit })}
                className="h-9 text-sm"
                options={[
                  { value: 'approval', label: t.overOptions.approval },
                  { value: 'blocked', label: t.overOptions.blocked },
                ]}
              />
            </div>
          </div>
          <p className="mt-3 text-xs text-muted-foreground">
            {t.used(usdWhole(s.used), usdWhole(s.budget))}
          </p>
        </Card>

        <Card
          title={t.log}
          action={
            <Button size="sm" variant="outline" onClick={() => toast(t.export)}>
              <Download aria-hidden />
              {t.export}
            </Button>
          }
        >
          <div className="mt-3 overflow-hidden rounded-lg border border-border">
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead className="pl-4">{t.date}</TableHead>
                  <TableHead>{t.eval}</TableHead>
                  <TableHead>{copy.pick.repository}</TableHead>
                  <TableHead>{t.providersCol}</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {log.map((r) => (
                  <TableRow key={`${r.date}-${r.eval}`}>
                    <TableCell className="pl-4 whitespace-nowrap">{shortDate(r.date)}</TableCell>
                    <TableCell>{r.eval}</TableCell>
                    <TableCell>{r.repo}</TableCell>
                    <TableCell>{r.providers.join(', ')}</TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </div>
        </Card>

        <Card title={t.notify}>
          <Label className="mt-3 flex items-center gap-2.5 text-sm font-normal">
            <Switch checked={s.notify} onCheckedChange={(notify) => set({ notify })} />
            {t.notifySwitch}
          </Label>
          <Callout icon={Mail} className="mt-3 text-xs">
            {t.preview}
          </Callout>
        </Card>
      </div>
    </Page>
  )
}

function Card({
  title,
  hint,
  action,
  children,
}: {
  title: string
  hint?: string
  action?: React.ReactNode
  children: React.ReactNode
}) {
  return (
    <section className="rounded-xl border border-border bg-card px-5 py-4">
      <div className="flex items-center justify-between gap-3">
        <h2 className="text-base font-semibold">{title}</h2>
        {action}
      </div>
      {hint ? <p className="mt-1 text-xs text-muted-foreground">{hint}</p> : null}
      {children}
    </section>
  )
}

function Money({
  label,
  value,
  onSave,
}: {
  label: string
  value: number
  onSave: (v: number) => void
}) {
  const id = `money-${label}`
  return (
    <div className="flex flex-col gap-1.5">
      <Label htmlFor={id} className="text-xs text-muted-foreground">
        {label}
      </Label>
      <Input
        id={id}
        defaultValue={`$${value}`}
        inputMode="decimal"
        onBlur={(e) => {
          const v = Number(e.target.value.replace(/[^0-9.]/g, ''))
          if (Number.isFinite(v) && v !== value) onSave(v)
        }}
      />
    </div>
  )
}
