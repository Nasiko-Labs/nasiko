/**
 * The model (and, in a coding session, the effort) of a chat, picked under the chat box beside the session mode.
 * What a person may pick comes from the server (`GET /api/chat/sessions/{id}/model`): `ChatModelControl` draws that
 * view and reports a pick, `ChatModelSlot` is the connected one for a chat that exists, and `NewChatModelSlot` holds
 * the pick of a chat that does not exist yet.
 *
 * A pick is read at the chat's next turn. Like the mode picker, a save shows at once, is put back with a toast when the
 * server refuses it, and is spoken through the page's one live region (`useAnnounce`).
 */
import { ChevronDown } from 'lucide-react'
import { toast } from 'sonner'
import { ApiError } from '@nasiko/data-access/client'
import { AnnounceContext, useAnnounce } from '@nasiko/ui/composites/announce'
import { cn } from '@nasiko/ui/lib/utils'
import { Badge } from '@nasiko/ui/primitives/badge'
import { Button } from '@nasiko/ui/primitives/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuGroup,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@nasiko/ui/primitives/dropdown-menu'
import { announce } from '../announce'
import { useChatModel, useSetChatModel, type ChatModelView, type ModelChange } from '../api'
import { copy } from '../copy'

/** The view as it will read once `change` is saved. */
export function withChange(view: ChatModelView, change: ModelChange): ChatModelView {
  return {
    ...view,
    pick: {
      model: change.model === undefined ? view.pick.model : change.model,
      effort: change.effort === undefined ? view.pick.effort : change.effort,
      model_available: change.model === undefined ? view.pick.model_available : true,
    },
  }
}

const effortName = (effort: string) => copy.effort[effort] ?? effort

/** What a screen reader hears after a pick: the trigger's text changes too, but nothing says it was saved. */
export function savedText(view: ChatModelView, change: ModelChange): string {
  if (change.model !== undefined)
    return copy.modelSaved(change.model ?? view.default?.model ?? copy.useDefault)
  return copy.effortSaved(change.effort ? effortName(change.effort) : copy.effortDefault)
}

const TRIGGER =
  'max-w-full min-w-0 gap-1.5 rounded-full px-2.5 font-normal pointer-coarse:min-h-11'

export function ChatModelControl({
  view,
  saving = false,
  keepsOwn = false,
  onPick,
}: {
  view: ChatModelView
  /** A pick is being saved: further picks wait for it. */
  saving?: boolean
  /** No agent is chosen (the orchestrator picks one per message): say that an agent with its own access keeps it. */
  keepsOwn?: boolean
  onPick(change: ModelChange): void
}) {
  if (view.decided_by === 'none' && view.efforts.length === 0) return null
  const pick = (change: ModelChange) => {
    if (!saving) onPick(change)
  }
  const stale = view.pick.model !== null && !view.pick.model_available
  return (
    <div className="flex min-w-0 flex-col gap-1">
      <div className="flex min-w-0 flex-wrap items-center gap-1.5">
        {view.decided_by === 'you' ? (
          <ModelMenu view={view} saving={saving} keepsOwn={keepsOwn} onPick={pick} />
        ) : (
          <ModelReason view={view} />
        )}
        {view.efforts.length > 0 ? (
          <EffortMenu view={view} saving={saving} onPick={pick} />
        ) : null}
      </div>
      {stale ? (
        <p data-testid="chat-model-unavailable" className="text-xs text-muted-foreground">
          {copy.pickUnavailable}
        </p>
      ) : null}
    </div>
  )
}

/** The agent's own model access settles the model: nothing to pick, only who decides. */
function ModelReason({ view }: { view: ChatModelView }) {
  if (view.decided_by !== 'agent') return null
  return (
    <p
      data-testid="chat-model-reason"
      className="flex min-w-0 flex-wrap items-center gap-x-1.5 text-xs text-muted-foreground"
    >
      {view.default ? (
        <span className="font-medium text-foreground">{view.default.model}</span>
      ) : null}
      <span>{copy.agentDecides}</span>
    </p>
  )
}

function ModelMenu({
  view,
  saving,
  keepsOwn,
  onPick,
}: {
  view: ChatModelView
  saving: boolean
  keepsOwn: boolean
  onPick(change: ModelChange): void
}) {
  const { model, model_available: available } = view.pick
  const stale = model !== null && !available
  const picked = model !== null && available
  // The default row stands for "no pick", so a stale pick checks nothing.
  const selected = picked ? model : ''
  const name = picked || stale ? model : (view.default?.model ?? copy.modelLabel)
  const usingDefault = !picked && !stale && view.default !== null
  const label = stale
    ? `${copy.modelLabel}: ${model}. ${copy.pickUnavailable}`
    : `${copy.modelLabel}: ${name}${usingDefault ? ` (${copy.defaultMark})` : ''}`
  return (
    <DropdownMenu>
      <DropdownMenuTrigger
        render={
          <Button
            type="button"
            size="sm"
            variant="outline"
            aria-label={label}
            aria-busy={saving}
            data-testid="chat-model-trigger"
            className={cn('h-8', TRIGGER)}
          />
        }
      >
        <span className={cn('truncate', stale && 'line-through')}>{name}</span>
        {usingDefault ? (
          <span className="shrink-0 text-muted-foreground">({copy.defaultMark})</span>
        ) : null}
        <ChevronDown aria-hidden className="size-3.5 shrink-0 text-muted-foreground" />
      </DropdownMenuTrigger>
      <DropdownMenuContent align="start" className="w-72">
        <DropdownMenuGroup>
          <DropdownMenuRadioGroup value={selected}>
            <DropdownMenuRadioItem
              value=""
              label={copy.useDefault}
              closeOnClick
              onClick={() => onPick({ model: null })}
              data-testid="chat-model-use-default"
              className="pointer-coarse:min-h-11"
            >
              {copy.useDefault}
            </DropdownMenuRadioItem>
            {view.models.map((m) => (
              <DropdownMenuRadioItem
                key={`${m.provider}:${m.model}`}
                value={m.model}
                label={m.model}
                closeOnClick
                onClick={() => onPick({ model: m.model })}
                data-testid={`chat-model-row-${m.model}`}
                className="pointer-coarse:min-h-11"
              >
                <span className="truncate">{m.model}</span>
                {view.default?.model === m.model && view.default.provider === m.provider ? (
                  <Badge variant="muted">{copy.defaultMark}</Badge>
                ) : null}
              </DropdownMenuRadioItem>
            ))}
          </DropdownMenuRadioGroup>
        </DropdownMenuGroup>
        {keepsOwn ? (
          <>
            <DropdownMenuSeparator />
            <p className="px-2 py-1.5 text-xs text-muted-foreground">{copy.agentKeepsOwn}</p>
          </>
        ) : null}
      </DropdownMenuContent>
    </DropdownMenu>
  )
}

function EffortMenu({
  view,
  saving,
  onPick,
}: {
  view: ChatModelView
  saving: boolean
  onPick(change: ModelChange): void
}) {
  const effort = view.pick.effort
  const text = effort ? effortName(effort) : copy.effortDefault
  return (
    <DropdownMenu>
      <DropdownMenuTrigger
        render={
          <Button
            type="button"
            size="sm"
            variant="outline"
            aria-label={`${copy.effortLabel}: ${text}`}
            aria-busy={saving}
            data-testid="chat-effort-trigger"
            className={cn('h-7 text-xs', TRIGGER)}
          />
        }
      >
        <span className="truncate">{text}</span>
        <ChevronDown aria-hidden className="size-3 shrink-0 text-muted-foreground" />
      </DropdownMenuTrigger>
      <DropdownMenuContent align="start" className="w-48">
        <DropdownMenuRadioGroup value={effort ?? ''}>
          <DropdownMenuRadioItem
            value=""
            label={copy.effortDefault}
            closeOnClick
            onClick={() => onPick({ effort: null })}
            data-testid="chat-effort-row-default"
            className="pointer-coarse:min-h-11"
          >
            {copy.effortDefault}
          </DropdownMenuRadioItem>
          {view.efforts.map((e) => (
            <DropdownMenuRadioItem
              key={e}
              value={e}
              label={effortName(e)}
              closeOnClick
              onClick={() => onPick({ effort: e })}
              data-testid={`chat-effort-row-${e}`}
              className="pointer-coarse:min-h-11"
            >
              {effortName(e)}
            </DropdownMenuRadioItem>
          ))}
        </DropdownMenuRadioGroup>
      </DropdownMenuContent>
    </DropdownMenu>
  )
}

/**
 * The control of an open chat. Shows nothing while loading, and nothing when the server has no such read (an older
 * server: a bare 404), so a chat without a choice to make draws no gap; any other failure says so, with a retry.
 * `routed`: the chat has no agent of its own (the orchestrator picks one per message).
 */
export function ChatModelSlot({
  sessionId,
  routed = false,
}: {
  sessionId: string
  routed?: boolean
}) {
  return (
    <AnnounceContext.Provider value={announce}>
      <ExistingChatModel sessionId={sessionId} routed={routed} />
    </AnnounceContext.Provider>
  )
}

function ExistingChatModel({ sessionId, routed }: { sessionId: string; routed: boolean }) {
  const query = useChatModel(sessionId)
  const speak = useAnnounce()
  // An ApiError's message is the server's own `error` text when it sent one.
  const set = useSetChatModel(sessionId, (error) => toast.error(error.message))

  if (query.isPending) return null
  if (query.isError) {
    if (query.error instanceof ApiError && query.error.status === 404) return null
    return (
      <div className="flex items-center gap-2 text-sm">
        {copy.modelLoadFailed}
        <Button
          size="xs"
          variant="outline"
          className="pointer-coarse:min-h-11"
          onClick={() => void query.refetch()}
        >
          {copy.retry}
        </Button>
      </div>
    )
  }

  const view = query.data
  // While a save runs the control shows what was asked; after it (success or failure) the view the server holds decides.
  const shown =
    set.isPending && set.variables !== undefined ? withChange(view, set.variables) : view
  return (
    <ChatModelControl
      view={shown}
      saving={set.isPending}
      keepsOwn={routed}
      onPick={(change) => set.mutate(change, { onSuccess: () => speak(savedText(view, change)) })}
    />
  )
}
