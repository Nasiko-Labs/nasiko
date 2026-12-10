/**
 * What an external agent's owner does after adding it (nasiko-cloud-rs `catalog/external_auth.rs`,
 * `external_connect.rs`, `external_sync.rs`): set the credential its card asks for, take the connection settings, and
 * Sync it when it moves. Shared by the Deploy page's External agent tab and the agent's Overview.
 */
import { AlertTriangle } from 'lucide-react'
import { useId, useState } from 'react'
import { CopyButton } from '@nasiko/ui/composites/copy-button'
import { Alert, AlertDescription } from '@nasiko/ui/primitives/alert'
import { Button } from '@nasiko/ui/primitives/button'
import { Card } from '@nasiko/ui/primitives/card'
import { Field, FieldDescription, FieldLabel } from '@nasiko/ui/primitives/field'
import { Input } from '@nasiko/ui/primitives/input'
import { copy } from '../copy'
import {
  type AuthScheme,
  refusalText,
  useConnectExternal,
  useCredential,
  useSyncExternal,
} from '../external'

const t = copy.external

/** The credential the card asks for: set or replace it, or remove it. The value is never shown back. */
export function CredentialForm({
  agentId,
  auth,
  initiallySet,
}: {
  agentId: string
  auth: AuthScheme
  /** Whether one is stored, when known (registration says; the agent page doesn't). */
  initiallySet?: boolean
}) {
  const id = useId()
  const m = useCredential(agentId)
  const [value, setValue] = useState('')
  const isSet = m.data ? m.data.credential_set : initiallySet
  return (
    <form
      noValidate
      className="flex flex-col gap-2"
      onSubmit={(e) => {
        e.preventDefault()
        if (!value.trim()) return
        m.mutate(value, { onSuccess: () => setValue('') })
      }}
    >
      <h3 className="text-sm font-semibold">{t.credential.title}</h3>
      <Field className="gap-1">
        <FieldLabel htmlFor={`${id}-value`}>
          {t.credential.label(auth.header, auth.kind)}
        </FieldLabel>
        <Input
          id={`${id}-value`}
          type="password"
          autoComplete="off"
          value={value}
          onChange={(e) => setValue(e.target.value)}
          aria-describedby={`${id}-hint`}
          aria-invalid={m.isError}
        />
        <FieldDescription id={`${id}-hint`} className="text-xs">
          {m.isError
            ? refusalText(m.error)
            : isSet === undefined
              ? t.credential.hint
              : `${isSet ? t.credential.isSet : t.credential.notSet} ${t.credential.hint}`}
        </FieldDescription>
      </Field>
      <div className="flex flex-wrap gap-2">
        <Button type="submit" size="sm" disabled={!value.trim() || m.isPending}>
          {t.credential.save}
        </Button>
        {isSet !== false ? (
          <Button
            type="button"
            size="sm"
            variant="outline"
            disabled={m.isPending}
            onClick={() => m.mutate(null)}
          >
            {t.credential.remove}
          </Button>
        ) : null}
      </div>
      <p role="status" className="text-xs text-muted-foreground">
        {m.isSuccess ? (m.data.credential_set ? t.credential.saved : t.credential.removed) : ''}
      </p>
    </form>
  )
}

/** Issues the env block the agent runs with. Each click mints new keys, shown only here and only now. */
export function ConnectSettings({ agentId }: { agentId: string }) {
  const m = useConnectExternal(agentId)
  return (
    <section aria-label={t.connect.title} className="flex flex-col gap-2">
      <h3 className="text-sm font-semibold">{t.connect.title}</h3>
      <p className="text-xs text-muted-foreground">{t.connect.intro}</p>
      <div>
        <Button
          type="button"
          size="sm"
          variant={m.data ? 'outline' : 'default'}
          disabled={m.isPending}
          onClick={() => m.mutate()}
        >
          {m.isPending ? t.connect.loading : m.data ? t.connect.again : t.connect.show}
        </Button>
      </div>
      {m.isError ? <p className="text-xs text-destructive">{refusalText(m.error)}</p> : null}
      {m.data ? (
        <div className="flex flex-col gap-1" data-testid="connect-env">
          <div className="flex items-center justify-end">
            <CopyButton text={m.data.env_file} label={t.connect.copy} />
          </div>
          <pre className="max-h-72 overflow-auto rounded bg-muted p-3 font-mono text-xs whitespace-pre select-all">
            {m.data.env_file}
          </pre>
          <p className="text-xs text-muted-foreground">{t.connect.mcpNote}</p>
        </div>
      ) : null}
    </section>
  )
}

/**
 * The agent page's panel for an external agent: where its card is, why it is unreachable (when it is), Sync (with a
 * new URL when it moved), its credential and its connection settings. For its owner only, not a superuser.
 */
export function ExternalAgentPanel({
  agentId,
  metadata,
}: {
  agentId: string
  metadata: Record<string, unknown>
}) {
  const id = useId()
  const sync = useSyncExternal(agentId)
  const [url, setUrl] = useState('')
  const cardUrl = typeof metadata.card_url === 'string' ? metadata.card_url : null
  const reason =
    typeof metadata.status_reason === 'string' && !sync.data ? metadata.status_reason : null
  const auth = sync.data
    ? sync.data.auth
    : ((metadata.auth as AuthScheme | null | undefined) ?? null)
  const outcome = sync.data
    ? sync.data.status === 'unreachable'
      ? t.sync.unreachable
      : sync.data.card_changed
        ? t.sync.doneChanged
        : t.sync.done
    : ''
  return (
    <Card className="gap-4 p-4" aria-label={t.sync.title}>
      <h2 className="text-sm font-semibold">{t.sync.title}</h2>
      {cardUrl ? (
        <p className="text-sm">
          <span className="text-muted-foreground">{t.sync.cardUrl}: </span>
          <code className="font-mono text-xs break-all">{cardUrl}</code>
        </p>
      ) : null}
      {reason ? (
        <Alert className="border-warning/40 bg-warning/5 [&>svg]:text-warning">
          <AlertTriangle aria-hidden />
          <AlertDescription>{reason}</AlertDescription>
        </Alert>
      ) : null}
      <form
        noValidate
        className="flex flex-col gap-2"
        onSubmit={(e) => {
          e.preventDefault()
          sync.mutate(url.trim() || undefined)
        }}
      >
        <Field className="gap-1">
          <FieldLabel htmlFor={`${id}-url`}>{t.sync.moved}</FieldLabel>
          <Input
            id={`${id}-url`}
            value={url}
            placeholder={t.placeholder}
            autoComplete="off"
            spellCheck={false}
            className="font-mono"
            onChange={(e) => setUrl(e.target.value)}
            aria-describedby={`${id}-url-hint`}
            aria-invalid={sync.isError}
          />
          <FieldDescription id={`${id}-url-hint`} className="text-xs">
            {sync.isError ? refusalText(sync.error) : t.sync.movedHint}
          </FieldDescription>
        </Field>
        <div>
          <Button type="submit" size="sm" disabled={sync.isPending}>
            {sync.isPending ? t.sync.syncing : t.sync.button}
          </Button>
        </div>
        <p role="status" className="text-xs text-muted-foreground">
          {outcome}
        </p>
      </form>
      {auth ? <CredentialForm agentId={agentId} auth={auth} /> : null}
      <ConnectSettings agentId={agentId} />
    </Card>
  )
}
