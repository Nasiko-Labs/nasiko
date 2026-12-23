/**
 * Settings (plans/feat-mcp.md §5, whoever manages it): display name, description, server URL (registered servers; an
 * upload's URL is its container's; only its owner or a superuser changes it, `can_change_url`) and Active. `PATCH` sends only changed fields: the server leaves the rest as they
 * are. The form remounts after a save (`key`), never `reset()` (the React Compiler rule in CLAUDE.md).
 */
import { useId, useState } from 'react'
import { useForm } from 'react-hook-form'
import { toast } from 'sonner'
import { Button } from '@nasiko/ui/primitives/button'
import { Field, FieldDescription, FieldGroup, FieldLabel } from '@nasiko/ui/primitives/field'
import { Input } from '@nasiko/ui/primitives/input'
import { Switch } from '@nasiko/ui/primitives/switch'
import { Textarea } from '@nasiko/ui/primitives/textarea'
import { Section } from '@nasiko/features/agents/components/bits'
import { useUpdateConnector } from '../api'
import { SendResourceField } from '../components/SendResourceField'
import { copy, reason } from '../copy'
import { oauthPatch, sendResourceChoice, type SendResource } from '../logic'
import type { ConnectorDetail } from '../types'

type Values = {
  display_name: string
  description: string
  url: string
  is_active: boolean
  oauth_scopes: string
  oauth_send_resource: SendResource
}

export function SettingsTab({ connector }: { connector: ConnectorDetail }) {
  const [generation, setGeneration] = useState(0)
  return (
    <SettingsForm
      key={`${connector.updated_at ?? ''}-${generation}`}
      connector={connector}
      onSaved={() => setGeneration((g) => g + 1)}
    />
  )
}

function SettingsForm({
  connector: c,
  onSaved,
}: {
  connector: ConnectorDetail
  onSaved: () => void
}) {
  const id = useId()
  const update = useUpdateConnector(c.connector_id)
  const uploaded = c.source_kind === 'uploaded_build'
  const urlLocked = c.can_change_url === false
  // A URL change by anyone but the owner drops every user's saved sign-in (the server's rule).
  const resetsSignIns = !c.is_owner && !urlLocked
  const initial: Values = {
    display_name: c.display_name ?? '',
    description: c.description ?? '',
    url: c.url ?? '',
    is_active: c.is_active,
    oauth_scopes: c.oauth_scopes ?? '',
    oauth_send_resource: sendResourceChoice(c.oauth_send_resource),
  }
  const oauth = c.auth_type === 'oauth2'
  const form = useForm<Values>({ defaultValues: initial })
  const [active, setActive] = useState(c.is_active)

  const submit = form.handleSubmit((v) => {
    const patch: Record<string, string | boolean | null> = {}
    for (const k of ['display_name', 'description', 'url'] as const)
      if (v[k].trim() !== initial[k] && !(k === 'url' && (uploaded || urlLocked)))
        patch[k] = v[k].trim()
    if (active !== initial.is_active) patch.is_active = active
    if (oauth) Object.assign(patch, oauthPatch(initial, v))
    if (!Object.keys(patch).length) {
      toast(copy.nothingChanged)
      return
    }
    update.mutate(patch, {
      onSuccess: () => {
        toast.success(copy.saved)
        onSaved()
      },
    })
  })

  return (
    <Section title={copy.settingsTitle}>
      <form onSubmit={(e) => void submit(e)} noValidate className="max-w-xl space-y-4">
        <FieldGroup className="gap-4">
          <Field className="gap-1.5">
            <FieldLabel htmlFor={`${id}-dn`}>{copy.fields.display_name.label}</FieldLabel>
            <Input
              id={`${id}-dn`}
              autoComplete="off"
              placeholder={copy.fields.display_name.placeholder}
              {...form.register('display_name')}
            />
          </Field>
          <Field className="gap-1.5">
            <FieldLabel htmlFor={`${id}-desc`}>{copy.fields.description.label}</FieldLabel>
            <Textarea
              id={`${id}-desc`}
              rows={3}
              placeholder={copy.fields.description.placeholder}
              {...form.register('description')}
            />
          </Field>
          {uploaded ? null : (
            <Field className="gap-1.5">
              <FieldLabel htmlFor={`${id}-url`}>{copy.fields.url.label}</FieldLabel>
              <Input
                id={`${id}-url`}
                type="url"
                autoComplete="off"
                placeholder={copy.fields.url.placeholder}
                readOnly={urlLocked}
                aria-describedby={
                  urlLocked ? `${id}-url-locked` : resetsSignIns ? `${id}-url-reset` : undefined
                }
                {...form.register('url')}
              />
              {urlLocked ? (
                <FieldDescription id={`${id}-url-locked`}>{copy.urlOwnerOnly}</FieldDescription>
              ) : resetsSignIns ? (
                <FieldDescription id={`${id}-url-reset`}>{copy.urlResetsSignIns}</FieldDescription>
              ) : null}
            </Field>
          )}
          {oauth ? (
            <>
              <Field className="gap-1.5">
                <FieldLabel htmlFor={`${id}-scopes`}>{copy.fields.oauth_scopes.label}</FieldLabel>
                <Input
                  id={`${id}-scopes`}
                  autoComplete="off"
                  placeholder={copy.fields.oauth_scopes.placeholder}
                  {...form.register('oauth_scopes')}
                />
                <FieldDescription>{copy.fields.oauth_scopes.hint}</FieldDescription>
              </Field>
              <SendResourceField control={form.control} id={`${id}-resource`} />
            </>
          ) : null}
          <Field orientation="horizontal" className="gap-3">
            <Switch id={`${id}-active`} checked={active} onCheckedChange={setActive} />
            <div>
              <FieldLabel htmlFor={`${id}-active`}>{copy.active}</FieldLabel>
              <FieldDescription>{copy.activeHint}</FieldDescription>
            </div>
          </Field>
        </FieldGroup>
        {update.isError ? (
          <p role="alert" className="text-sm text-destructive">
            {copy.saveFailed(reason(update.error))}
          </p>
        ) : null}
        <Button type="submit" disabled={update.isPending}>
          {update.isPending ? copy.saving : copy.saveChanges}
        </Button>
      </form>
    </Section>
  )
}
