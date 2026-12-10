/**
 * External agent: an A2A agent already running elsewhere, added by its card's URL (nasiko-cloud-rs
 * `catalog/external.rs`). Three steps on one card: check the URL (a dry run that writes nothing), add it, then set what
 * the agent needs from Open Runtime (its credential, if its card asks for one, and its connection settings).
 */
import { Link } from '@tanstack/react-router'
import { AlertTriangle, Dot } from 'lucide-react'
import { useId, useState } from 'react'
import { displayStatus } from '@nasiko/features/agents/status'
import { StatusBadge } from '@nasiko/features/agents/components/bits'
import { Alert, AlertDescription } from '@nasiko/ui/primitives/alert'
import { Button, asButton } from '@nasiko/ui/primitives/button'
import { Card } from '@nasiko/ui/primitives/card'
import { Field, FieldDescription, FieldLabel } from '@nasiko/ui/primitives/field'
import { Input } from '@nasiko/ui/primitives/input'
import { copy } from './copy'
import { ConnectSettings, CredentialForm } from './components/ExternalConnection'
import { ModelKeyNotice } from './components/ModelKeyNotice'
import { type ExternalAgent, refusalText, useAddExternal, useCheckExternal } from './external'

const t = copy.external

export function ExternalTab({ keyNotice = false }: { keyNotice?: boolean }) {
  const ids = useId()
  const check = useCheckExternal()
  const add = useAddExternal()
  const [url, setUrl] = useState('')
  const preview = check.data
  const added = add.data
  const error = check.error ?? add.error

  const restart = () => {
    check.reset()
    add.reset()
    document.getElementById(`${ids}-url`)?.focus()
  }

  return (
    <div className="@container/external">
      <div className="grid grid-cols-1 gap-4 @[768px]/external:grid-cols-[minmax(0,3fr)_minmax(0,2fr)] @[768px]/external:items-start">
        <Card data-tour="deploy-external" className="gap-4 p-4">
          <form
            noValidate
            className="flex flex-col gap-4"
            onSubmit={(e) => {
              e.preventDefault()
              if (!url.trim() || preview) return
              add.reset()
              check.mutate(url.trim())
            }}
          >
            <Field className="gap-1">
              <FieldLabel htmlFor={`${ids}-url`}>{t.url}</FieldLabel>
              <Input
                id={`${ids}-url`}
                value={url}
                readOnly={!!preview}
                placeholder={t.placeholder}
                autoComplete="off"
                spellCheck={false}
                className="font-mono"
                onChange={(e) => setUrl(e.target.value)}
                aria-invalid={!!error}
                aria-describedby={`${ids}-url-hint`}
              />
              <FieldDescription
                id={`${ids}-url-hint`}
                className={error ? 'text-xs text-destructive' : 'text-xs'}
              >
                {error ? refusalText(error) : t.hint}
              </FieldDescription>
            </Field>
            {preview ? null : (
              <Button
                type="submit"
                className="w-full pointer-coarse:min-h-11"
                disabled={!url.trim() || check.isPending}
              >
                {check.isPending ? t.checking : t.check}
              </Button>
            )}
          </form>

          {preview && !added ? (
            <Preview
              agent={preview}
              adding={add.isPending}
              onAdd={() => add.mutate(url.trim())}
              onAnother={restart}
            />
          ) : null}
          {added ? <Added agent={added} onAnother={restart} /> : null}
        </Card>
        <div className="flex flex-col gap-4 @max-[768px]/external:order-first">
          {keyNotice ? <ModelKeyNotice /> : null}
          <Card className="gap-2 p-4">
            <h2 className="text-sm font-semibold">{t.needs}</h2>
            <ul className="divide-y">
              {t.items.map((item) => (
                <li key={item} className="flex gap-3 py-2 text-sm">
                  <Dot aria-hidden className="mt-0.5 size-4 shrink-0 text-muted-foreground" />
                  {item}
                </li>
              ))}
            </ul>
          </Card>
        </div>
      </div>
    </div>
  )
}

/** The card as the dry run read it: what will be added, and anything the owner should know first. */
function Preview({
  agent,
  adding,
  onAdd,
  onAnother,
}: {
  agent: ExternalAgent
  adding: boolean
  onAdd: () => void
  onAnother: () => void
}) {
  const skills = agent.card.skills ?? []
  return (
    <section aria-label={t.preview} className="flex flex-col gap-3" data-testid="external-preview">
      <div className="flex flex-col gap-1">
        <h2 className="text-base font-semibold">{agent.card.name}</h2>
        {agent.card.description ? (
          <p className="text-sm text-muted-foreground">{agent.card.description}</p>
        ) : null}
        <p className="text-sm">
          <span className="text-muted-foreground">{t.endpoint} </span>
          <code className="font-mono text-xs break-all">{agent.endpoint}</code>
        </p>
        {skills.length ? (
          <p className="text-xs text-muted-foreground">
            {t.skills(skills.length)}:{' '}
            {skills
              .map((s) => s.name ?? s.id)
              .filter(Boolean)
              .join(', ')}
          </p>
        ) : null}
      </div>
      <Notes agent={agent} />
      <div className="flex flex-wrap gap-2">
        <Button type="button" onClick={onAdd} disabled={adding} className="pointer-coarse:min-h-11">
          {adding ? t.adding : agent.agent_id ? t.update : t.add}
        </Button>
        <Button
          type="button"
          variant="outline"
          onClick={onAnother}
          disabled={adding}
          className="pointer-coarse:min-h-11"
        >
          {t.another}
        </Button>
      </div>
    </section>
  )
}

function Notes({ agent }: { agent: ExternalAgent }) {
  const notes = [
    agent.agent_id && agent.name ? t.already(agent.name) : null,
    agent.status === 'unreachable' ? t.notAnswering : null,
    agent.auth ? t.authNeeded(agent.auth.header) : null,
    agent.auth_unsupported.length ? t.authUnsupported(agent.auth_unsupported.join(', ')) : null,
  ].filter((n): n is string => !!n)
  if (!notes.length) return null
  return (
    <Alert className="gap-y-1 border-warning/40 bg-warning/5 [&>svg]:text-warning">
      <AlertTriangle aria-hidden />
      <AlertDescription>
        <ul className="space-y-1">
          {notes.map((n) => (
            <li key={n}>{n}</li>
          ))}
        </ul>
      </AlertDescription>
    </Alert>
  )
}

/** Added: its status, then what it needs from Open Runtime. */
function Added({ agent, onAnother }: { agent: ExternalAgent; onAnother: () => void }) {
  const agentId = agent.agent_id ?? ''
  return (
    <section
      aria-label={agent.created ? t.added(agent.card.name) : t.updated(agent.card.name)}
      className="flex flex-col gap-4"
      data-testid="external-added"
    >
      <div className="flex flex-wrap items-center gap-2">
        <h2 role="status" className="text-base font-semibold">
          {agent.created ? t.added(agent.card.name) : t.updated(agent.card.name)}
        </h2>
        <StatusBadge display={displayStatus(agent.status, false, true)} raw={agent.status} />
      </div>
      {agent.status === 'unreachable' ? (
        <p className="text-sm text-muted-foreground">{t.notAnswering}</p>
      ) : null}
      {agent.auth ? (
        <CredentialForm agentId={agentId} auth={agent.auth} initiallySet={agent.credential_set} />
      ) : null}
      {agent.auth_unsupported.length ? (
        <p className="text-sm text-muted-foreground">
          {t.authUnsupported(agent.auth_unsupported.join(', '))}
        </p>
      ) : null}
      <ConnectSettings agentId={agentId} />
      <div className="flex flex-wrap gap-2">
        <Link
          to="/agents/$agentId"
          params={{ agentId }}
          search={{}}
          {...asButton({ variant: 'outline', size: 'sm', className: 'pointer-coarse:min-h-11' })}
        >
          {t.openAgent}
        </Link>
        <Button
          type="button"
          variant="ghost"
          size="sm"
          onClick={onAnother}
          className="pointer-coarse:min-h-11"
        >
          {t.another}
        </Button>
      </div>
    </section>
  )
}
