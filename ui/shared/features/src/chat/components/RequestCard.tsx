/**
 * A request that pauses a turn (plan §6.8, EN5, DS7). Buttons render only while the request is
 * pending: `allowed_actions` is static per kind (hitl.rs:256-262), so it can't tell a receipt
 * from a live request. Tool approvals carry no arguments on this server (protocol.rs:700-730).
 * A coding agent's permission request is answered once per call, so its card has no "Always
 * allow" (`isCodingApproval`); in a coding turn whose work log has the call, it is drawn as a row there
 * (`ApprovalRow`, `inLog`) with the same answers. One a subagent asked says which ("Asked by Scout the host"), from the
 * stream's `asked_by` or the question's `subagent`.
 * The typed answer is react-hook-form + zod (plan §2.4). It has no leave guard: the card sits in a
 * live turn, not a page form, and leaving the chat keeps the request pending to answer later.
 */
import { CircleAlert, CircleCheck, KeyRound, ShieldQuestion } from 'lucide-react'
import { zodResolver } from '@hookform/resolvers/zod'
import { useId, useState } from 'react'
import { Controller, useForm } from 'react-hook-form'
import { z } from 'zod'
import { Button, asButton } from '@nasiko/ui/primitives/button'
import { Checkbox } from '@nasiko/ui/primitives/checkbox'
import { Field, FieldLabel, FieldLegend, FieldSet } from '@nasiko/ui/primitives/field'
import { Textarea } from '@nasiko/ui/primitives/textarea'
import { AgentLink } from '@nasiko/features/agents/components/AgentLink'
import { safeHttpUrl } from '@nasiko/features/agents/normalize'
import { ApiError } from '@nasiko/data-access/client'
import { fmtLongDay, fmtUtcTime } from '@nasiko/ui/lib/format'
import type { ResolveBody } from '../api'
import { announce } from '../announce'
import { questionAsker, type CodingApprovalView } from '../codingEvents'
import { copy } from '../copy'
import { isCodingApproval } from '../serverContract'
import type { HitlDto, HitlFrame, HitlOption } from '../types'
import { ApprovalRow } from './ApprovalRow'
import { CodingAction } from './CodingAction'

export interface RequestActions {
  resolve(id: string, body: ResolveBody): Promise<HitlDto>
  cancel(id: string): Promise<HitlDto>
  /** Called once a request is answered or dismissed, to start the resume. */
  onDone(req: HitlDto): void
}

/**
 * A coding tool approval's `action` (server: `coding/permission.rs` `permission_action`)
 * is a normalized summary of what the tool will do — a file diff, a shell command,
 * or raw input — so the approver sees the effect, not just the tool name. Returns the
 * text to show in a code block, or `null` when the question carries none (e.g. an
 * orchestrator MCP approval, which has no arguments).
 */
function actionPreview(action: unknown): string | null {
  if (!action || typeof action !== 'object') return null
  const a = action as Record<string, unknown>
  if (a.type === 'diff' && typeof a.diff === 'string') return a.diff
  if (a.type === 'edit') {
    const oldText = typeof a.oldText === 'string' ? a.oldText : ''
    const newText = typeof a.newText === 'string' ? a.newText : ''
    const minus = oldText ? oldText.split('\n').map((l) => `- ${l}`) : []
    const plus = newText.split('\n').map((l) => `+ ${l}`)
    return [...minus, ...plus].join('\n')
  }
  if (a.type === 'command' && typeof a.command === 'string') return a.command
  if (a.type === 'raw' && a.value !== undefined) return JSON.stringify(a.value, null, 2)
  return null
}

export function RequestCard({
  request,
  frame,
  agentName,
  actions,
  id,
  label,
  coding,
  inLog,
}: {
  request?: HitlDto
  /** The live stream's frame, used until history has the row. */
  frame?: HitlFrame
  agentName: string
  actions: RequestActions
  id?: string
  /** "Request i of N" when a pager shows one of several. */
  label?: string
  /** A harness session's approval joined to its call, from the stream: what the call will do and its risk. */
  coding?: CodingApprovalView
  /**
   * Drawn in the turn's work log at its call's place (`ApprovalRow`), with the session's mode for why it asks. Only a
   * pending coding agent approval whose call `coding` has takes it; any other request stays a card.
   */
  inLog?: { mode: string | null }
}) {
  const kind = request?.kind ?? frame?.kind ?? 'input_required'
  const question = request?.question ?? frame?.question ?? null
  const status = request?.status ?? 'pending'
  const requestId = request?.id ?? frame?.id ?? ''
  const [busy, setBusy] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [note, setNote] = useState<string | null>(null)
  const [authStarted, setAuthStarted] = useState(false)
  const [feedbackOpen, setFeedbackOpen] = useState(false)
  const hintId = useId()

  if (status !== 'pending') {
    const Icon = status === 'resolved' ? CircleCheck : CircleAlert
    const answer =
      request?.human_response && typeof request.human_response === 'object'
        ? (request.human_response as { answer?: unknown }).answer
        : undefined
    return (
      <div
        className="flex items-start gap-2 rounded-md border border-border bg-muted/30 px-3 py-2 text-sm"
        data-testid="request-receipt"
      >
        <Icon className="mt-0.5 size-4 text-muted-foreground" aria-hidden />
        <div>
          <span className="font-medium">{copy.request.receipt[status] ?? status}</span>
          {question?.message ? (
            <span className="text-muted-foreground"> · {question.message}</span>
          ) : null}
          {answer !== undefined ? (
            <div className="text-muted-foreground">
              “{Array.isArray(answer) ? answer.join(', ') : String(answer)}”
            </div>
          ) : null}
        </div>
      </div>
    )
  }

  // Shown on the card and spoken by the page's announcer (the only live region, §8.1).
  const fail = (err: unknown) => {
    const text =
      err instanceof ApiError && err.serverMessage
        ? copy.serverSaid(err.serverMessage)
        : copy.request.submitFailed
    setError(text)
    announce(text)
  }

  // Promise chains, not try/finally: the React Compiler can't compile a finally clause yet.
  const run = (label: string, fn: () => Promise<HitlDto>) => {
    setBusy(label)
    setError(null)
    return new Promise<HitlDto>((ok) => ok(fn()))
      .then((res) => {
        if (res.already_resolved || res.already_canceled) {
          setNote(copy.request.handledElsewhere)
          announce(copy.request.handledElsewhere)
        }
        actions.onDone(res)
      })
      .catch((err: unknown) => {
        if (err instanceof ApiError && (err.status === 409 || err.status === 404)) {
          setNote(copy.request.handledElsewhere)
          announce(copy.request.handledElsewhere)
          actions.onDone({ ...(request as HitlDto), id: requestId, status: 'expired' })
        } else fail(err)
      })
      .finally(() => setBusy(null))
  }
  const resolve = (label: string, body: ResolveBody) =>
    run(label, () => actions.resolve(requestId, body))

  const startAuth = () => {
    if (busy || authStarted) return
    setBusy('start')
    setError(null)
    return new Promise<unknown>((ok) => ok(actions.resolve(requestId, { auth_action: 'start' })))
      .then(() => setAuthStarted(true))
      .catch(fail)
      .finally(() => setBusy(null))
  }

  const options = Array.isArray(question?.options) ? question.options : []
  const multi = question?.multi_select === true
  const allowCustom =
    question?.allow_custom_input === true || (!options.length && kind === 'input_required')
  const tool = typeof question?.tool_name === 'string' ? question.tool_name : copy.request.thisTool
  // An MCP tool's approval can be given for the chat; a coding agent's is answered one call at a time.
  const isCoding = isCodingApproval(request?.execution.origin, question)
  const offersAlwaysAllow = !isCoding
  const provider =
    typeof question?.provider === 'string' ? question.provider : copy.request.theService
  const agentId = request?.execution.agent_id ?? null
  const requestedBy = (
    <>
      {copy.request.requestedBy}{' '}
      <AgentLink id={agentId} name={agentName}>
        {agentName}
      </AgentLink>
    </>
  )
  const authUrl = safeHttpUrl(typeof question?.auth_url === 'string' ? question.auth_url : null)
  const canCancel = !request || request.allowed_actions.includes('cancel')
  // A subagent's call: which one asked, as the stream joined it or the stored question names it.
  const asker = coding?.askedBy ?? questionAsker(question)
  const expires = request?.expires_at ? fmtLongDay(request.expires_at) : ''

  // A coding agent's approval the turn's work log has the call of: a row in the call's place, answered the same way.
  if (inLog && kind === 'tool_approval' && isCoding && coding?.tool)
    return (
      <ApprovalRow
        id={id}
        view={coding}
        tool={coding.tool}
        mode={inLog.mode}
        askedBy={asker}
        preview={actionPreview(question?.action)}
        busy={busy}
        error={error}
        note={note}
        canCancel={canCancel}
        onApprove={() => void resolve('once', { decision: 'approve', scope: 'once' })}
        onDecline={() => void resolve('reject', { decision: 'reject' })}
        onDeclineWithFeedback={() => setFeedbackOpen(true)}
        onDismiss={() => void run('cancel', () => actions.cancel(requestId))}
        feedback={
          feedbackOpen ? (
            <RejectFeedbackForm
              busy={busy}
              onReject={(feedback) =>
                void resolve('reject-feedback', { decision: 'reject', note: feedback })
              }
              onCancel={() => setFeedbackOpen(false)}
            />
          ) : null
        }
      />
    )

  const Icon = kind === 'auth_required' ? KeyRound : ShieldQuestion
  return (
    <section
      id={id}
      tabIndex={-1}
      aria-label={label ? `${copy.request.header} · ${label}` : copy.request.header}
      className="rounded-lg border border-warning/40 bg-warning/5 p-3 text-sm outline-none focus-visible:ring-2 focus-visible:ring-ring"
      data-testid="request-card"
    >
      <div className="flex items-start gap-2">
        <Icon className="mt-0.5 size-4 text-warning" aria-hidden />
        <div className="min-w-0 flex-1 space-y-2">
          {kind === 'tool_approval' ? (
            <>
              <div className="font-mono font-medium">{tool}</div>
              <div className="text-xs text-muted-foreground">
                {requestedBy}
                {request?.created_at ? ` · ${fmtUtcTime(request.created_at)} UTC` : ''}
              </div>
              {asker ? (
                <p className="text-xs text-muted-foreground" data-testid="asked-by">
                  {copy.coding.askedBy(asker.title)}
                </p>
              ) : null}
              {coding ? <CodingAction view={coding} /> : null}
              {coding?.tool?.args
                ? null
                : (() => {
                    // Coding approvals carry the action (file diff / shell command) so
                    // the approver can judge it; orchestrator MCP approvals carry none.
                    // The stream's richer view of the call, when it has one, replaces this.
                    const preview = actionPreview(question?.action)
                    return preview ? (
                      <pre className="max-h-48 overflow-auto rounded-md border bg-muted/40 p-2 font-mono text-xs whitespace-pre-wrap">
                        {preview}
                      </pre>
                    ) : (
                      <p className="text-xs text-muted-foreground">{copy.request.noArguments}</p>
                    )
                  })()}
            </>
          ) : (
            <>
              {question?.header ? <div className="font-medium">{question.header}</div> : null}
              <p>{question?.message ?? copy.request.header}</p>
              <div className="text-xs text-muted-foreground">{requestedBy}</div>
            </>
          )}

          {kind === 'input_required' && options.length && !multi ? (
            <div className="flex flex-wrap gap-2">
              {options.map((o) => (
                <Button
                  key={o.label}
                  size="sm"
                  variant="outline"
                  className="pointer-coarse:min-h-11"
                  disabled={!!busy}
                  onClick={() => void resolve(o.label, { answer: o.label })}
                  title={o.description}
                >
                  {o.label}
                </Button>
              ))}
            </div>
          ) : null}

          {kind === 'input_required' && (multi || allowCustom) ? (
            <AnswerForm
              multi={multi}
              allowCustom={allowCustom}
              options={options}
              legend={question?.message ?? copy.request.header}
              busy={busy}
              onAnswer={(body) => void resolve('submit', body)}
            />
          ) : null}

          {kind === 'tool_approval' ? (
            <div className="flex flex-wrap items-center gap-2">
              <Button
                size="sm"
                className="pointer-coarse:min-h-11"
                disabled={!!busy}
                onClick={() => void resolve('once', { decision: 'approve', scope: 'once' })}
              >
                {copy.request.approveOnce}
              </Button>
              {offersAlwaysAllow ? (
                <Button
                  size="sm"
                  variant="outline"
                  className="pointer-coarse:min-h-11"
                  disabled={!!busy}
                  aria-describedby={hintId}
                  onClick={() => void resolve('session', { decision: 'approve', scope: 'session' })}
                >
                  {copy.request.alwaysAllow(tool)}
                </Button>
              ) : null}
              <Button
                size="sm"
                variant="outline"
                className="pointer-coarse:min-h-11"
                disabled={!!busy}
                onClick={() => void resolve('reject', { decision: 'reject' })}
              >
                {copy.request.reject}
              </Button>
              {isCoding ? (
                <Button
                  size="sm"
                  variant="outline"
                  className="pointer-coarse:min-h-11"
                  disabled={!!busy}
                  aria-expanded={feedbackOpen}
                  onClick={() => setFeedbackOpen((open) => !open)}
                >
                  {copy.request.rejectWithFeedback}
                </Button>
              ) : null}
              {offersAlwaysAllow ? (
                <span id={hintId} className="w-full text-xs text-muted-foreground">
                  {copy.request.alwaysAllowHint}
                </span>
              ) : null}
            </div>
          ) : null}

          {kind === 'tool_approval' && isCoding && feedbackOpen ? (
            <RejectFeedbackForm
              busy={busy}
              onReject={(feedback) =>
                void resolve('reject-feedback', { decision: 'reject', note: feedback })
              }
              onCancel={() => setFeedbackOpen(false)}
            />
          ) : null}

          {kind === 'auth_required' ? (
            authStarted ? (
              <div className="flex flex-wrap items-center gap-2">
                <span className="text-muted-foreground">{copy.request.waitingSignIn}</span>
                <Button
                  size="sm"
                  className="pointer-coarse:min-h-11"
                  disabled={!!busy}
                  onClick={() => void resolve('confirm', { auth_action: 'confirm' })}
                >
                  {copy.request.signedIn}
                </Button>
              </div>
            ) : authUrl ? (
              // A real link: the browser opens it inside the click, so popup blockers leave it alone.
              <div className="flex flex-wrap items-center gap-2">
                <a
                  href={authUrl}
                  target="_blank"
                  rel="noopener noreferrer"
                  onClick={() => void startAuth()}
                  onAuxClick={() => void startAuth()}
                  {...asButton({ size: 'sm', className: 'pointer-coarse:min-h-11' })}
                >
                  {copy.request.signIn(provider)}
                </a>
                <span className="text-xs text-muted-foreground">
                  {copy.request.opensHost(new URL(authUrl).host)}
                </span>
              </div>
            ) : (
              <Button
                size="sm"
                className="pointer-coarse:min-h-11"
                disabled={!!busy}
                onClick={() => void startAuth()}
              >
                {copy.request.signIn(provider)}
              </Button>
            )
          ) : null}

          {canCancel ? (
            <div className="flex flex-wrap items-center gap-2 pt-1">
              <Button
                size="xs"
                variant="ghost"
                className="min-h-8 pointer-coarse:min-h-11"
                disabled={!!busy}
                onClick={() => void run('cancel', () => actions.cancel(requestId))}
              >
                {copy.request.dismiss}
              </Button>
              <span className="text-xs text-muted-foreground">{copy.request.dismissHint}</span>
            </div>
          ) : (
            // quirk: every kind allows cancel at cb3aaf0c; kept for a server that drops it.
            <p className="text-xs text-muted-foreground">{copy.request.noCancel(expires)}</p>
          )}
          {error ? <p className="text-xs text-destructive">{error}</p> : null}
          {note ? <p className="text-xs text-muted-foreground">{note}</p> : null}
        </div>
      </div>
    </section>
  )
}

/**
 * What a person may tell the agent when rejecting. The server keeps up to 8 KB, but the agent is
 * shown the first 1,000 characters of each note, so the field stops there.
 */
const FEEDBACK_MAX = 1000
const feedbackSchema = z.object({ feedback: z.string().trim().min(1).max(FEEDBACK_MAX) })
type Feedback = z.infer<typeof feedbackSchema>

/** Why a coding agent's tool call was rejected: sent as the rejection's note. */
function RejectFeedbackForm({
  busy,
  onReject,
  onCancel,
}: {
  busy: string | null
  onReject(feedback: string): void
  onCancel(): void
}) {
  const hintId = useId()
  const {
    register,
    handleSubmit,
    formState: { isValid },
  } = useForm<Feedback>({
    resolver: zodResolver(feedbackSchema),
    mode: 'onChange',
    defaultValues: { feedback: '' },
  })
  const submit = handleSubmit(({ feedback }) => onReject(feedback.trim()))
  return (
    <form className="space-y-2" onSubmit={(e) => void submit(e)}>
      <Field>
        <Textarea
          aria-label={copy.request.feedbackLabel}
          aria-describedby={hintId}
          placeholder={copy.request.feedbackPlaceholder}
          rows={2}
          maxLength={FEEDBACK_MAX}
          {...register('feedback')}
        />
        <span id={hintId} className="text-xs text-muted-foreground">
          {copy.request.feedbackHint}
        </span>
      </Field>
      <div className="flex flex-wrap items-center gap-2">
        <Button
          size="sm"
          type="submit"
          className="pointer-coarse:min-h-11"
          disabled={!!busy || !isValid}
        >
          {busy === 'reject-feedback' ? copy.loading : copy.request.feedbackSubmit}
        </Button>
        <Button
          size="sm"
          type="button"
          variant="ghost"
          className="pointer-coarse:min-h-11"
          disabled={!!busy}
          onClick={onCancel}
        >
          {copy.request.feedbackCancel}
        </Button>
      </div>
    </form>
  )
}

/** A typed or multi-select answer: some text, or (multi-select) at least one option or some text. */
const answerSchema = z
  .object({ multi: z.boolean(), picked: z.array(z.string()), custom: z.string() })
  .refine((v) => !!v.custom.trim() || (v.multi && v.picked.length > 0))
type Answer = z.infer<typeof answerSchema>

function AnswerForm({
  multi,
  allowCustom,
  options,
  legend,
  busy,
  onAnswer,
}: {
  multi: boolean
  allowCustom: boolean
  options: HitlOption[]
  legend: string
  busy: string | null
  onAnswer(body: ResolveBody): void
}) {
  const base = useId()
  const {
    control,
    register,
    handleSubmit,
    formState: { isValid },
  } = useForm<Answer>({
    resolver: zodResolver(answerSchema),
    mode: 'onChange',
    defaultValues: { multi, picked: [], custom: '' },
  })
  const submit = handleSubmit(({ picked, custom }) => {
    const text = custom.trim()
    onAnswer(
      multi ? { answer: picked, ...(text ? { custom_answer: text } : {}) } : { answer: text },
    )
  })
  return (
    <form className="space-y-2" onSubmit={(e) => void submit(e)}>
      {multi ? (
        <FieldSet className="gap-1">
          <FieldLegend className="sr-only">{legend}</FieldLegend>
          <Controller
            control={control}
            name="picked"
            render={({ field }) => (
              <>
                {options.map((o, i) => (
                  <Field
                    key={o.label}
                    orientation="horizontal"
                    className="gap-2 pointer-coarse:min-h-11"
                  >
                    <Checkbox
                      id={`${base}-${i}`}
                      checked={field.value.includes(o.label)}
                      onCheckedChange={(on) =>
                        field.onChange(
                          on === true
                            ? [...field.value, o.label]
                            : field.value.filter((x) => x !== o.label),
                        )
                      }
                    />
                    <FieldLabel htmlFor={`${base}-${i}`} className="font-normal">
                      {o.label}
                    </FieldLabel>
                  </Field>
                ))}
              </>
            )}
          />
        </FieldSet>
      ) : null}
      {allowCustom ? (
        <Field>
          <Textarea
            aria-label={options.length ? copy.request.somethingElse : legend}
            placeholder={options.length ? copy.request.somethingElse : ''}
            rows={2}
            {...register('custom')}
          />
        </Field>
      ) : null}
      <Button
        size="sm"
        type="submit"
        className="pointer-coarse:min-h-11"
        disabled={!!busy || !isValid}
      >
        {busy === 'submit' ? copy.loading : copy.request.submit}
      </Button>
    </form>
  )
}
