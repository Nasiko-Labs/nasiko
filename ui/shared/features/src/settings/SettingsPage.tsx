/**
 * Workspace settings (plans/feat-settings.md §1.1), as nasiko-cloud-rs `43833316` ui/common/pages/settings-page.js
 * shows them: General, Flow limits and Registry are sections of ONE form with one Save changes, so an edit in one
 * section survives a switch to another and is saved with the rest. A layer's section (EE: Single sign-on) renders
 * instead, with the form kept mounted (hidden) so its edits survive that switch too.
 * Admins only (the route redirects everyone else to Secrets); a section the caller may not open (`allowedSections`)
 * shows General instead, as an unknown one does.
 */
import { zodResolver } from '@hookform/resolvers/zod'
import { useQuery } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { useId, useState } from 'react'
import { useForm } from 'react-hook-form'
import { toast } from 'sonner'
import { z } from 'zod'
import { useSlots } from '@nasiko/app-core/edition/edition-context'
import { LeaveGuard } from '@nasiko/app-core/leave-guard'
import { PageHeader } from '@nasiko/ui/composites/page-header'
import { PageLoader } from '@nasiko/ui/composites/page-loader'
import { PanelError } from '@nasiko/ui/composites/panel'
import { Input } from '@nasiko/ui/primitives/input'
import { meQuery } from '@nasiko/data-access/auth'
import { ApiError } from '@nasiko/data-access/client'
import { useSaveSettings, useSettings } from './api'
import { BuiltinMcpSection } from './BuiltinMcpSection'
import { ComposioSection } from './ComposioSection'
import {
  SaveBar,
  ServerValues,
  SettingNote,
  SettingRow,
  SettingRows,
} from './components/SettingRow'
import { copy } from './copy'
import { allowedSections, registryProblem, valuesOf, type SettingsValues } from './logic'
import { CORE_SECTIONS, type CoreSection, type SettingsSearch } from './search'
import { SETTINGS_FIELDS, type RunningField, type Settings, type SettingsField } from './types'

type Kind = 'text' | 'url'
interface Spec {
  key: SettingsField
  kind: Kind
}

/** Every control maps to a `SettingsUpdate` field (the legacy page's rule: serde drops unknown keys silently). */
const FIELDS: Record<CoreSection, Spec[]> = {
  general: [{ key: 'catalog_tabs', kind: 'text' }],
  limits: [],
  registry: [{ key: 'registry_url', kind: 'url' }],
  // Its own form and Save (ComposioSection), not part of this one.
  mcp: [],
}

/** The environment variable behind each value the server runs (oss/config/src/lib.rs, llm-router config.rs). */
const SOURCE: Record<RunningField, string> = {
  orchestrator_model: 'OPENAI_MODEL',
  router_model: 'ROUTER_MODEL',
  default_provider: 'DEFAULT_PROVIDER',
  max_flow_depth: 'NASIKO_FLOW_MAX_DEPTH',
  max_flow_fan_out: 'NASIKO_FLOW_MAX_FAN_OUT',
  max_flow_tokens: 'NASIKO_FLOW_MAX_TOKENS',
  flow_timeout_secs: 'NASIKO_FLOW_TIMEOUT_SECS',
}

/** What the server runs, shown read-only under each section's fields. */
const RUNNING: Record<CoreSection, readonly RunningField[]> = {
  general: ['orchestrator_model', 'router_model', 'default_provider'],
  limits: ['max_flow_depth', 'max_flow_fan_out', 'max_flow_tokens', 'flow_timeout_secs'],
  registry: [],
  mcp: [],
}

const sectionOf = (k: SettingsField): CoreSection =>
  CORE_SECTIONS.find((s) => FIELDS[s].some((f) => f.key === k)) ?? 'general'

// z.object, not z.record: zod is one shared chunk, and an API no other page uses would land in the shell budget.
const fieldsSchema = z.object(
  Object.fromEntries(SETTINGS_FIELDS.map((k) => [k, z.string()])) as Record<
    SettingsField,
    z.ZodString
  >,
)
const schema = fieldsSchema.superRefine((v, ctx) => {
  if (registryProblem(v.registry_url ?? ''))
    ctx.addIssue({
      code: 'custom',
      path: ['registry_url'],
      message: copy.fields.registry_url.invalid,
    })
})

export function SettingsPage({
  search,
  setSearch,
}: {
  search: SettingsSearch
  setSearch: (patch: Partial<SettingsSearch>) => void
}) {
  const { settingsSections } = useSlots()
  const me = useQuery(meQuery)
  const allowed = allowedSections(me.data, settingsSections)
  const settings = useSettings()
  // A saved form is replaced by a fresh one on the saved row: under the React Compiler a reset() form stops
  // reaching its fields (plans/feat-settings.md §3).
  const [saves, setSaves] = useState(0)
  const open = search.section && allowed.has(search.section) ? search.section : undefined
  const layer = settingsSections.find((s) => s.key === open)
  const section: CoreSection = (CORE_SECTIONS as readonly string[]).includes(open ?? '')
    ? (open as CoreSection)
    : 'general'
  const head = copy.sections[section]
  return (
    <div className="flex flex-col gap-6">
      {layer ? <layer.Section /> : <PageHeader title={head.label} description={head.sub} />}
      {!layer && section === 'mcp' ? (
        <>
          <BuiltinMcpSection />
          <ComposioSection />
        </>
      ) : null}
      <div hidden={!!layer || section === 'mcp'}>
        {settings.isPending ? (
          <PageLoader label={copy.loading} />
        ) : settings.isError ? (
          <PanelError
            error={settings.error}
            what={copy.loadWhat}
            onRetry={() => void settings.refetch()}
          />
        ) : (
          <SettingsForm
            key={saves}
            settings={settings.data}
            section={section}
            onSaved={() => setSaves((n) => n + 1)}
            onDiscard={() => setSaves((n) => n + 1)}
            onInvalidIn={(s) => setSearch({ section: s === 'general' ? undefined : s })}
          />
        )}
      </div>
    </div>
  )
}

function SettingsForm({
  settings,
  section,
  onSaved,
  onDiscard,
  onInvalidIn,
}: {
  settings: Settings
  section: CoreSection
  onSaved: () => void
  /** Puts the stored values back (a fresh form, as after a save). */
  onDiscard: () => void
  /** A field outside the open section failed: show its section. */
  onInvalidIn: (s: CoreSection) => void
}) {
  const id = useId()
  const save = useSaveSettings()
  const form = useForm<SettingsValues>({
    resolver: zodResolver(schema),
    defaultValues: valuesOf(settings),
  })
  const { errors, dirtyFields, isDirty, isSubmitting } = form.formState
  const onSubmit = form.handleSubmit(
    (values) => {
      const edited = new Set(Object.keys(dirtyFields) as SettingsField[])
      save.mutate(
        { values, edited },
        {
          onSuccess: () => {
            toast.success(copy.saved)
            onSaved()
          },
          onError: (err) =>
            toast.error(
              copy.saveFailed(
                (err instanceof ApiError && err.serverMessage) || (err as Error).message,
              ),
            ),
        },
      )
    },
    (errs) => {
      const first = Object.keys(errs)[0] as SettingsField | undefined
      if (first && sectionOf(first) !== section) onInvalidIn(sectionOf(first))
    },
  )
  const control = (f: Spec) => {
    const fid = `${id}-${f.key}`
    const c = copy.fields[f.key]
    const common = {
      id: fid,
      'aria-invalid': !!errors[f.key],
      'aria-describedby': `${fid}-hint`,
    }
    const input = (
      <Input
        {...common}
        type="text"
        inputMode={f.kind === 'url' ? 'url' : undefined}
        autoComplete="off"
        spellCheck={false}
        placeholder={c.placeholder}
        {...form.register(f.key)}
      />
    )
    return (
      <SettingRow
        key={f.key}
        htmlFor={fid}
        label={c.label}
        hint={c.hint}
        hintId={`${fid}-hint`}
        error={errors[f.key]?.message}
      >
        {input}
      </SettingRow>
    )
  }
  return (
    <form data-tour="settings-form" onSubmit={(e) => void onSubmit(e)} noValidate>
      {CORE_SECTIONS.map((s) => (
        // Every section stays mounted, like the legacy page's panels: hidden ones keep their inputs registered.
        <div key={s} hidden={s !== section} className="flex flex-col gap-4">
          {FIELDS[s].length ? <SettingRows>{FIELDS[s].map(control)}</SettingRows> : null}
          {s === 'general' ? (
            <SettingNote title={copy.providerKeys.label}>
              {copy.providerKeys.before}
              <Link to="/router" className="text-primary-text underline underline-offset-4">
                {copy.providerKeys.router}
              </Link>
              {copy.providerKeys.and}
              <Link
                to="/settings/secrets"
                className="text-primary-text underline underline-offset-4"
              >
                {copy.providerKeys.secrets}
              </Link>
              {copy.providerKeys.after}
            </SettingNote>
          ) : null}
          {s === 'registry' ? (
            <SettingNote title={copy.registryCredentials.label}>
              {copy.registryCredentials.body}
            </SettingNote>
          ) : null}
          {settings.orchestrator_model ? (
            RUNNING[s].length ? (
              <RunningValues settings={settings} keys={RUNNING[s]} />
            ) : null
          ) : s === 'limits' ? (
            <SettingNote>{copy.running.notReported}</SettingNote>
          ) : null}
        </div>
      ))}
      {/* Flow limits has nothing to edit, but an edit in another section still waiting shows its bar there too. */}
      <SaveBar
        dirty={isDirty}
        pending={save.isPending}
        onDiscard={onDiscard}
        labels={{
          unsaved: copy.unsaved,
          save: copy.save,
          saving: copy.saving,
          discard: copy.discard,
        }}
      />
      <LeaveGuard when={isDirty && !isSubmitting && !save.isPending} samePath />
    </form>
  )
}

/**
 * What the server runs (its models, default provider and flow limits): set by its environment, so shown, not edited.
 * Rendered only when the server sends `orchestrator_model`: an older one (a multi-tenant workspace not yet upgraded)
 * answers these keys from stored columns nothing reads, which must not be shown as what runs.
 */
function RunningValues({ settings, keys }: { settings: Settings; keys: readonly RunningField[] }) {
  const keyHint = (
    <>
      {copy.models.keyBefore}
      <Link to="/router" className="text-primary-text underline underline-offset-4">
        {copy.models.router}
      </Link>
      {copy.models.keyAfter}
    </>
  )
  return (
    <ServerValues
      title={copy.running.title}
      description={copy.running.description}
      setBy={copy.running.setBy}
      unknown={copy.running.unknown}
      values={keys.map((k) => {
        const value = settings[k]
        const model = k === 'orchestrator_model' || k === 'router_model'
        return {
          key: k,
          label: copy.running[k].label,
          hint: model ? (
            <>
              {copy.running[k].hint} {keyHint}
            </>
          ) : (
            copy.running[k].hint
          ),
          value:
            value == null || value === ''
              ? null
              : typeof value === 'number'
                ? value.toLocaleString('en-US')
                : value,
          source: SOURCE[k],
        }
      })}
    />
  )
}
