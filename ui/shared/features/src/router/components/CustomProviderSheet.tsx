/**
 * Add (anyone) or edit (its creator, a superuser or a workspace admin, `can_manage`) a custom provider (plan §4.6). Test posts the typed base URL and key (the server's test
 * endpoint takes them, not a provider id), so testing a saved provider needs its key typed again. The key is
 * write-only; the base URL must be http(s); test output renders as text only (eng #12). The endpoint type (`kind`) is
 * chosen on a create only: the server can't change it later. Azure also needs its `api-version`.
 */
import { zodResolver } from '@hookform/resolvers/zod'
import { useQuery } from '@tanstack/react-query'
import { meQuery } from '@nasiko/data-access/auth'
import { useEffect, useId, useState } from 'react'
import { Controller, useForm, useWatch } from 'react-hook-form'
import { z } from 'zod'
import { Button } from '@nasiko/ui/primitives/button'
import { Checkbox } from '@nasiko/ui/primitives/checkbox'
import { Field, FieldDescription, FieldLabel } from '@nasiko/ui/primitives/field'
import { Input } from '@nasiko/ui/primitives/input'
import { InputGroup, InputGroupAddon, InputGroupInput } from '@nasiko/ui/primitives/input-group'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@nasiko/ui/primitives/select'
import {
  Sheet,
  SheetContent,
  SheetDescription,
  SheetFooter,
  SheetHeader,
  SheetTitle,
} from '@nasiko/ui/primitives/sheet'
import { safeHttpUrl } from '@nasiko/features/agents/normalize'
import { CircleCheck, KeyRound, Link2, Plug, PlugZap } from 'lucide-react'
import { useAnnounce } from '../announce'
import { useReturnFocus } from '../focus'
import { useSaveCustomProvider, useTestCustomProvider } from '../api'
import { copy } from '../copy'
import { routerError } from '../errors'
import { fieldErrors } from '../form'
import type {
  CustomProvider,
  ProviderCatalog,
  ProviderKind,
  TestCustomProviderResult,
} from '../types'
import { LeaveGuard } from '@nasiko/app-core/leave-guard'
import { LinkButton, ProviderMark, Warn } from './bits'

export type CustomMode = { kind: 'create' } | { kind: 'edit'; provider: CustomProvider }

const KINDS = ['openai', 'azure-openai', 'bedrock-converse'] as const satisfies ProviderKind[]
const URL_PLACEHOLDER: Record<ProviderKind, string> = {
  openai: 'https://llm.example.com/v1',
  'azure-openai': 'https://my-resource.openai.azure.com',
  'bedrock-converse': 'https://bedrock-runtime.us-west-2.amazonaws.com',
}

/** The providers the server prices from their own model list; the host is how it recognises them. */
const PRESETS = [
  { name: 'Together AI', url: 'https://api.together.xyz/v1' },
  { name: 'Fireworks', url: 'https://api.fireworks.ai/inference/v1' },
  { name: 'Novita', url: 'https://api.novita.ai/openai/v1' },
  { name: 'Mistral', url: 'https://api.mistral.ai/v1' },
]

const origin = (v: string) => safeHttpUrl(v.trim()) && new URL(v.trim()).origin

/**
 * The provider form, for a create or for an edit of `src`. The key is required on a create, and on an edit that moves
 * the base URL to a new host: the server keeps the stored key on a PATCH without one (COALESCE), so the new host would
 * receive it unseen. Someone who didn't create it (`foreign`) needs the key for any base URL change
 * (`400 api_key_required`). A default model once set can't be cleared (COALESCE again), nor can an Azure api-version.
 */
const schemaFor = (src: CustomProvider | null, foreign: boolean) =>
  z
    .object({
      name: z.string().refine((v) => !!v.trim(), copy.required),
      kind: z.enum(KINDS),
      apiVersion: z.string(),
      baseUrl: z
        .string()
        .refine((v) => !!v.trim(), copy.required)
        .refine((v) => !!safeHttpUrl(v.trim()), copy.cpBaseUrlBad),
      key: z.string(),
      defaultModel: z.string().refine((v) => !src?.default_model || !!v.trim(), copy.cantClear),
      sync: z.boolean(),
    })
    .superRefine((f, ctx) => {
      if (
        !f.key &&
        (!src || hostChanged(src, f.baseUrl) || (foreign && urlChanged(src, f.baseUrl)))
      )
        ctx.addIssue({ code: 'custom', path: ['key'], message: copy.required })
      if (f.kind === 'azure-openai' && !f.apiVersion.trim())
        ctx.addIssue({ code: 'custom', path: ['apiVersion'], message: copy.required })
    })
type Form = z.infer<ReturnType<typeof schemaFor>>

const hostChanged = (src: CustomProvider, baseUrl: string) =>
  !!baseUrl.trim() && !!safeHttpUrl(baseUrl.trim()) && origin(baseUrl) !== origin(src.base_url)

const urlChanged = (src: CustomProvider, baseUrl: string) => baseUrl.trim() !== src.base_url

const testText = (r: TestCustomProviderResult) =>
  r.chat_error
    ? `${copy.cpTest}: ${r.chat_error}`
    : r.chat_ok
      ? copy.cpTestOk(r.models.length)
      : copy.cpTestModels(r.models.length)

export function CustomProviderSheet({
  mode,
  onClose,
  catalog,
  onUse,
}: {
  mode: CustomMode | null
  onClose: () => void
  /** The catalog, for what a just-added provider offers (re-read after the add). */
  catalog: readonly ProviderCatalog[] | undefined
  /** Close the sheet and start a config on the new provider and its default model. */
  onUse: (provider: string, model: string) => void
}) {
  const returnFocus = useReturnFocus(!!mode)
  return (
    <Sheet
      open={!!mode}
      onOpenChange={(o) => {
        if (!o) onClose()
      }}
    >
      <SheetContent className="w-full gap-0 sm:max-w-sheet-lg" onCloseAutoFocus={returnFocus}>
        {mode ? (
          <Body
            key={mode.kind === 'edit' ? mode.provider.id : 'new'}
            mode={mode}
            onClose={onClose}
            catalog={catalog}
            onUse={onUse}
          />
        ) : null}
      </SheetContent>
    </Sheet>
  )
}

function Body({
  mode,
  onClose,
  catalog,
  onUse,
}: {
  mode: CustomMode
  onClose: () => void
  catalog: readonly ProviderCatalog[] | undefined
  onUse: (provider: string, model: string) => void
}) {
  // After an add: the provider's label, name and default model, for the "is ready" step.
  const [added, setAdded] = useState<{ label: string; name: string; model: string } | null>(null)
  // A superuser's provider is shared with everyone; a member's is theirs alone (custom_providers.rs).
  const me = useQuery(meQuery).data
  const shared = !!me?.is_superuser
  const ids = useId()
  const announce = useAnnounce()
  const save = useSaveCustomProvider()
  const test = useTestCustomProvider()
  const src = mode.kind === 'edit' ? mode.provider : null
  // A manager editing someone else's provider: any base URL change takes the key again (custom_providers.rs).
  const foreign = !!src?.created_by && src.created_by !== me?.sub
  const [schema] = useState(() => schemaFor(src, foreign))
  const {
    control,
    register,
    setValue,
    handleSubmit,
    formState: { isDirty, isSubmitting },
  } = useForm<Form>({
    defaultValues: {
      name: src?.display_name ?? '',
      kind: src?.kind ?? 'openai',
      apiVersion: src?.api_version ?? '',
      baseUrl: src?.base_url ?? '',
      key: '',
      defaultModel: src?.default_model ?? '',
      sync: src?.catalog_sync_enabled ?? true,
    },
    resolver: zodResolver(schema),
  })
  const { name, kind, apiVersion, baseUrl, key, defaultModel, sync } = useWatch({
    control,
  }) as Form
  const [saveError, setSaveError] = useState<unknown>(null)
  const errs = fieldErrors(schema, { name, kind, apiVersion, baseUrl, key, defaultModel, sync })
  const azure = kind === 'azure-openai'
  const preset = PRESETS.find((p) => p.url === baseUrl)
  // A preset fills the name and address in, so they fold into a summary until the viewer asks to change them.
  const [details, setDetails] = useState(false)
  const folded = !src && !!preset && !details
  // Sent only for Azure: the server ignores it elsewhere, and keeps its column null there.
  const version = azure ? { api_version: apiVersion.trim() } : {}
  const urlBad = !!baseUrl && !safeHttpUrl(baseUrl.trim())
  const modelBlocked = !!errs.defaultModel
  const newHost = !!src && hostChanged(src, baseUrl)
  const keyAgain = !!src && foreign && urlChanged(src, baseUrl)
  const invalid = Object.keys(errs).length > 0
  const busy = save.isPending || isSubmitting
  const { reset: resetSave } = save
  const { reset: resetTest } = test
  // Key hygiene (eng #5): nothing with the key survives the sheet.
  useEffect(
    () => () => {
      resetSave()
      resetTest()
    },
    [resetSave, resetTest],
  )

  const submit = () => {
    const body =
      mode.kind === 'create'
        ? {
            mode: 'create' as const,
            body: {
              display_name: name.trim(),
              base_url: baseUrl.trim(),
              kind,
              ...version,
              api_key: key,
              default_model: defaultModel.trim() || null,
              catalog_sync_enabled: sync,
            },
          }
        : {
            mode: 'update' as const,
            id: mode.provider.id,
            body: {
              display_name: name.trim(),
              // Only when it moved: an unchanged URL resent would read as a change to someone else's provider.
              ...(baseUrl.trim() !== mode.provider.base_url ? { base_url: baseUrl.trim() } : {}),
              ...version,
              ...(key ? { api_key: key } : {}),
              ...(defaultModel.trim() ? { default_model: defaultModel.trim() } : {}),
              catalog_sync_enabled: sync,
            },
          }
    setSaveError(null)
    save.mutate(body, {
      onError: (e) => setSaveError(e),
      onSuccess: (out) => {
        setValue('key', '')
        announce(
          out && 'defaultModelSet' in out && !out.defaultModelSet
            ? copy.cpSavedNoModel(name.trim())
            : copy.saved(name.trim()),
        )
        // An add ends on what the provider offers and the way to use it; an edit just closes.
        if (mode.kind === 'create' && out && 'label' in out && typeof out.label === 'string')
          setAdded({ label: out.label, name: name.trim(), model: defaultModel.trim() })
        else onClose()
      },
      onSettled: () => save.reset(),
    })
  }

  const result = test.data
  if (added)
    return (
      <Ready
        added={added}
        group={catalog?.find((g) => g.provider === added.label)}
        onClose={onClose}
        onUse={() => onUse(added.label, added.model)}
      />
    )
  return (
    <>
      <SheetHeader className="border-b border-border">
        <SheetTitle>
          {mode.kind === 'create' ? copy.cpNew : copy.cpEdit(mode.provider.display_name)}
        </SheetTitle>
        <SheetDescription>{copy.cpDescription(shared)}</SheetDescription>
      </SheetHeader>
      <form
        className="flex min-h-0 flex-1 flex-col"
        onSubmit={(e) => {
          if (invalid || busy) e.preventDefault()
          else void handleSubmit(submit)(e)
        }}
        noValidate
      >
        <LeaveGuard when={isDirty && !busy} />
        <div className="min-h-0 flex-1 space-y-3 overflow-y-auto p-4 text-sm">
          {src ? null : (
            <Field className="gap-1">
              <FieldLabel htmlFor={`${ids}-p`}>{copy.cpPresets}</FieldLabel>
              <Select
                value={preset ? preset.name : kind}
                onValueChange={(v) => {
                  const picked = PRESETS.find((x) => x.name === v)
                  if (picked) {
                    setValue('name', picked.name, { shouldDirty: true })
                    setValue('kind', 'openai', { shouldDirty: true })
                    setValue('baseUrl', picked.url, { shouldDirty: true })
                    setDetails(false)
                    return
                  }
                  // Leaving a preset drops what it filled in; a typed name and address are kept.
                  if (preset) {
                    setValue('name', '', { shouldDirty: true })
                    setValue('baseUrl', '', { shouldDirty: true })
                  }
                  setValue('kind', v as ProviderKind, { shouldDirty: true })
                }}
              >
                <SelectTrigger id={`${ids}-p`} className="h-auto w-full py-1.5">
                  <SelectValue>
                    {(v: string) => (
                      <ProviderChoice provider={v} name={choiceName(v)} own={v === 'openai'} />
                    )}
                  </SelectValue>
                </SelectTrigger>
                <SelectContent>
                  {PRESETS.map((x) => (
                    <SelectItem key={x.name} value={x.name}>
                      <ProviderChoice
                        provider={x.name}
                        name={x.name}
                        note={copy.cpTileNotes.priced}
                      />
                    </SelectItem>
                  ))}
                  {(['azure-openai', 'bedrock-converse', 'openai'] as const).map((k) => (
                    <SelectItem key={k} value={k}>
                      <ProviderChoice
                        provider={k}
                        name={choiceName(k)}
                        note={copy.cpTileNotes[k]}
                        own={k === 'openai'}
                      />
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
              <p className="text-xs text-muted-foreground">
                {copy.cpPresetsHint}
                {shared ? null : ` ${copy.cpPrivateNeedsSuperuser}`}
              </p>
            </Field>
          )}
          {folded ? (
            <div className="rounded-lg border border-border p-3">
              <p className="text-xs font-medium">{copy.cpFilled}</p>
              <p className="text-xs text-muted-foreground">
                {copy.cpName}: <span className="text-foreground">{name}</span>
              </p>
              <p className="text-xs break-all text-muted-foreground">
                {copy.cpBaseUrl}: <span className="text-foreground">{baseUrl}</span>
              </p>
              <LinkButton className="mt-1 text-xs" onClick={() => setDetails(true)}>
                {copy.cpChangeFilled}
              </LinkButton>
            </div>
          ) : null}
          <div hidden={folded} className="space-y-3">
            <Field className="gap-1">
              <FieldLabel htmlFor={`${ids}-n`}>{copy.cpName}</FieldLabel>
              <Input
                id={`${ids}-n`}
                placeholder={copy.cpNamePlaceholder}
                {...register('name')}
                maxLength={100}
              />
            </Field>
            <Field className="gap-1" hidden={!src}>
              <FieldLabel htmlFor={`${ids}-t`}>{copy.cpKind}</FieldLabel>
              <Select
                value={kind}
                disabled={!!src}
                onValueChange={(v) => setValue('kind', v as ProviderKind, { shouldDirty: true })}
              >
                <SelectTrigger id={`${ids}-t`} className="w-full pointer-coarse:min-h-11">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {KINDS.map((k) => (
                    <SelectItem key={k} value={k}>
                      {copy.cpKinds[k]}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
              <FieldDescription className="text-xs">
                {src ? copy.cpKindLocked : copy.cpKindHint[kind]}
              </FieldDescription>
            </Field>
            <Field className="gap-1">
              <FieldLabel htmlFor={`${ids}-u`}>{copy.cpBaseUrl}</FieldLabel>
              <InputGroup>
                <InputGroupAddon>
                  <Link2 aria-hidden />
                </InputGroupAddon>
                <InputGroupInput
                  id={`${ids}-u`}
                  {...register('baseUrl')}
                  inputMode="url"
                  placeholder={URL_PLACEHOLDER[kind]}
                  aria-invalid={urlBad}
                />
              </InputGroup>
              {urlBad ? (
                <p role="alert" className="text-xs text-destructive">
                  {copy.cpBaseUrlBad}
                </p>
              ) : (
                <FieldDescription className="text-xs">{copy.cpBaseUrlHint[kind]}</FieldDescription>
              )}
            </Field>
            {azure ? (
              <Field className="gap-1">
                <FieldLabel htmlFor={`${ids}-v`}>{copy.cpApiVersion}</FieldLabel>
                <Input
                  id={`${ids}-v`}
                  {...register('apiVersion')}
                  placeholder="2024-10-21"
                  spellCheck={false}
                />
                {src?.api_version && !apiVersion.trim() ? <Warn>{copy.cantClear}</Warn> : null}
              </Field>
            ) : null}
          </div>
          <Field className="gap-1">
            <FieldLabel htmlFor={`${ids}-k`}>{copy.cpKey}</FieldLabel>
            <InputGroup>
              <InputGroupAddon>
                <KeyRound aria-hidden />
              </InputGroupAddon>
              <InputGroupInput
                id={`${ids}-k`}
                type="password"
                placeholder={copy.keyValuePlaceholder}
                autoComplete="new-password"
                {...register('key')}
                spellCheck={false}
              />
            </InputGroup>
            {!src ? <p className="text-xs text-muted-foreground">{copy.cpKeyHint}</p> : null}
            {newHost ? (
              <Warn>{copy.cpKeyNewHost}</Warn>
            ) : keyAgain || routerError(saveError).field === 'key' ? (
              <Warn>{copy.cpKeyAgain}</Warn>
            ) : src?.api_key_set ? (
              <p className="text-xs text-muted-foreground">
                {copy.keySaved}. {copy.cpKeyKeep}
              </p>
            ) : null}
          </Field>
          <Field className="gap-1">
            <FieldLabel htmlFor={`${ids}-m`}>{copy.cpDefaultModel}</FieldLabel>
            <Input
              id={`${ids}-m`}
              placeholder={copy.cpDefaultModelPlaceholder}
              {...register('defaultModel')}
            />
            <p className="text-xs text-muted-foreground">{copy.cpDefaultModelHint}</p>
            {modelBlocked ? <Warn>{copy.cantClear}</Warn> : null}
          </Field>
          <Controller
            control={control}
            name="sync"
            render={({ field }) => (
              <Field orientation="horizontal" className="gap-2">
                <Checkbox
                  id={`${ids}-s`}
                  ref={field.ref}
                  checked={field.value}
                  onCheckedChange={(c) => field.onChange(c === true)}
                  onBlur={field.onBlur}
                />
                <FieldLabel htmlFor={`${ids}-s`} className="font-normal">
                  {copy.cpSync}
                </FieldLabel>
              </Field>
            )}
          />
          <div className="space-y-1 rounded-md border border-border p-2">
            <Button
              className="pointer-coarse:min-h-11"
              type="button"
              size="sm"
              variant="outline"
              disabled={!key || !baseUrl.trim() || urlBad || !!errs.apiVersion || test.isPending}
              onClick={() =>
                test.mutate(
                  {
                    base_url: baseUrl.trim(),
                    api_key: key,
                    kind,
                    ...version,
                    model: defaultModel.trim() || null,
                  },
                  {
                    onSuccess: (r) => announce(testText(r)),
                    onError: (e) => announce(routerError(e).problem),
                  },
                )
              }
            >
              <PlugZap aria-hidden /> {test.isPending ? copy.cpTesting : copy.cpTest}
            </Button>
            {!key ? <p className="text-xs text-muted-foreground">{copy.cpTestNeedsKey}</p> : null}
            {result ? (
              <p
                className={
                  result.chat_ok || !defaultModel.trim() ? 'text-xs' : 'text-xs text-destructive'
                }
              >
                {testText(result)}
              </p>
            ) : null}
            {result?.models.length ? (
              <p className="font-mono text-xs text-muted-foreground">{result.models.join(', ')}</p>
            ) : null}
            {test.isError ? (
              <p role="alert" className="text-xs text-destructive">
                {routerError(test.error).problem}
              </p>
            ) : null}
          </div>
        </div>
        <SheetFooter className="sticky bottom-0 border-t border-border bg-background">
          {/* A key-field error (`api_key_required`) shows under the key instead. */}
          {saveError && routerError(saveError).field !== 'key' ? (
            <p role="alert" className="text-sm text-destructive">
              {routerError(saveError).problem} {routerError(saveError).cause}
            </p>
          ) : null}
          <div className="flex justify-end gap-2">
            <Button
              className="pointer-coarse:min-h-11"
              type="button"
              variant="ghost"
              onClick={onClose}
            >
              {copy.cancel}
            </Button>
            <Button className="pointer-coarse:min-h-11" type="submit" disabled={invalid || busy}>
              {busy ? copy.saving : copy.save}
            </Button>
          </div>
        </SheetFooter>
      </form>
    </>
  )
}

/** The add's last step: what the new provider offers, and the way to put it to use. */
function Ready({
  added,
  group,
  onClose,
  onUse,
}: {
  added: { name: string }
  group: ProviderCatalog | undefined
  onClose: () => void
  onUse: () => void
}) {
  const offered = group?.models.length ?? 0
  // Listed with no token price: usable where the provider allows it, but its cost isn't tracked.
  const unpriced = group?.models.filter((m) => !m.pricing_available).length ?? 0
  const stat = (n: number, label: string) => (
    <div className="min-w-0 flex-1 basis-32 rounded-lg border border-border p-3">
      <p className="text-2xl font-semibold tabular-nums">{n}</p>
      <p className="text-xs text-muted-foreground">{label}</p>
    </div>
  )
  return (
    <>
      <SheetHeader className="border-b border-border">
        <SheetTitle className="flex items-center gap-2">
          <CircleCheck className="size-5 shrink-0 text-success" aria-hidden />
          {copy.cpReadyTitle(added.name)}
        </SheetTitle>
        <SheetDescription>{copy.cpReadyNextText}</SheetDescription>
      </SheetHeader>
      <div className="flex-1 space-y-4 overflow-y-auto p-4 text-sm">
        {offered ? (
          <>
            <div className="flex flex-wrap gap-2">
              {stat(offered, copy.cpReadyModels(offered))}
              {unpriced ? stat(unpriced, copy.cpReadyUnpriced(unpriced)) : null}
            </div>
            {unpriced ? <p className="text-muted-foreground">{copy.unpricedWhy}</p> : null}
          </>
        ) : (
          <p className="text-muted-foreground">{copy.cpReadyNone}</p>
        )}
      </div>
      <SheetFooter className="sticky bottom-0 border-t border-border bg-background">
        <div className="flex justify-end gap-2">
          <Button variant="outline" className="pointer-coarse:min-h-11" onClick={onClose}>
            {copy.done}
          </Button>
          <Button className="pointer-coarse:min-h-11" onClick={onUse}>
            {copy.cpReadyUse}
          </Button>
        </div>
      </SheetFooter>
    </>
  )
}

/** The picker's name for a choice: a preset's own, a kind's, or "Other" for any OpenAI-compatible endpoint. */
const choiceName = (v: string) =>
  v === 'openai' ? copy.cpPresetOther : v in copy.cpKinds ? copy.cpKinds[v as ProviderKind] : v

/** One provider in the add sheet's picker: its mark and name, and in the list what choosing it means. */
function ProviderChoice({
  provider,
  name,
  note,
  own,
}: {
  /** What picks its mark: a preset's name or a kind. */
  provider: string
  name: string
  note?: string
  /** The viewer's own endpoint: a plug, not the mark of the format it speaks. */
  own?: boolean
}) {
  return (
    <span className="flex min-w-0 items-center gap-2.5 text-left">
      {own ? (
        <span className="flex size-6 shrink-0 items-center justify-center rounded-md bg-muted text-muted-foreground">
          <Plug className="size-3.5" aria-hidden />
        </span>
      ) : (
        <ProviderMark provider={provider} name={name} />
      )}
      <span className="min-w-0">
        <span className="block truncate text-sm">{name}</span>
        {note ? <span className="block text-xs text-muted-foreground">{note}</span> : null}
      </span>
    </span>
  )
}
