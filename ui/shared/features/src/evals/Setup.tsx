/**
 * What New eval needs before a build can start, said where the person picks sessions: a server that runs evals, and
 * their GitHub connected (tasks are built from the sessions' repositories, read through it). The server tells both in
 * `GET /api/evals/context`; a server that doesn't say shows nothing.
 */
import { useQueryClient } from '@tanstack/react-query'
import { AlertTriangle, Plug } from 'lucide-react'
import { useEffect, useRef } from 'react'
import { Button } from '@nasiko/ui/primitives/button'
import { useGithubConnect } from '@nasiko/features/deploy/github'
import { evalsKeys, useEvalsContext } from './api'
import { copy } from './copy'
import { Callout } from './parts'

export function SetupNotices() {
  const ctx = useEvalsContext()
  if (!ctx.data) return null
  return (
    <>
      {ctx.data.runner_available === false ? (
        <Callout icon={AlertTriangle} tone="warn">
          {copy.setup.notRunning}
        </Callout>
      ) : null}
      {ctx.data.github_connected === false ? <GithubNotice /> : null}
    </>
  )
}

function GithubNotice() {
  const qc = useQueryClient()
  const { state, connect } = useGithubConnect()
  // The connection is made in a popup: once the wait for it ends, the sessions' labels may have changed.
  const waited = useRef(false)
  useEffect(() => {
    if (state.kind === 'waiting') waited.current = true
    else if (waited.current) {
      waited.current = false
      void qc.invalidateQueries({ queryKey: evalsKeys.all })
    }
  }, [state.kind, qc])
  return (
    <Callout icon={Plug} tone="info">
      <div className="flex flex-col items-start gap-2">
        <span>
          <b className="font-semibold">{copy.setup.github.title}</b> {copy.setup.github.body}
        </span>
        {state.kind === 'blocked' ? (
          <span>
            {copy.setup.github.blocked}{' '}
            <a href={state.url} target="_blank" rel="noreferrer" className="underline">
              {copy.setup.github.openIt}
            </a>
          </span>
        ) : null}
        {state.kind === 'failed' ? <span role="alert">{copy.setup.github.failed}</span> : null}
        <Button size="sm" disabled={state.kind === 'waiting'} onClick={() => void connect()}>
          {state.kind === 'waiting' ? copy.setup.github.waiting : copy.setup.github.action}
        </Button>
      </div>
    </Callout>
  )
}
