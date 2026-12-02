/**
 * A coding session's ⋯ menu, on its row in "Your sessions" and in the workspace's rail: Suspend (while its sandbox
 * runs), Rename and Delete, the owner's own (both lists hold only theirs). The calls and their outcomes are Chat's
 * (`chat/coding/actions.ts`, as the workspace header uses them; Rename is the chat's own, a session's title being its
 * chat's). What an action came to is said through the page's one live region (`announce()`); a refusal also shows on
 * the row (`onNote`), or in the dialog it came from. The menu and the dialogs are the Nasiko UI Design System's
 * (`NdsMenu`, `NdsDialog`, `NdsAlertDialog`).
 */
import { useNavigate } from '@tanstack/react-router'
import { Loader2, MoreHorizontal } from 'lucide-react'
import { useState, type FormEvent } from 'react'
import { ApiError } from '@nasiko/data-access/client'
import { cn } from '@nasiko/ui/lib/utils'
import { NdsButton } from '@nasiko/ui/nasiko/button'
import {
  NdsAlertDialog,
  NdsAlertDialogCancel,
  NdsAlertDialogContent,
  NdsAlertDialogDescription,
  NdsAlertDialogTitle,
  NdsDialog,
  NdsDialogContent,
  NdsDialogFooter,
  NdsDialogHeader,
  NdsDialogTitle,
} from '@nasiko/ui/nasiko/dialog'
import { NdsInput } from '@nasiko/ui/nasiko/field'
import {
  NdsMenu,
  NdsMenuContent,
  NdsMenuItem,
  NdsMenuSeparator,
  NdsMenuTrigger,
} from '@nasiko/ui/nasiko/menu'
import { announce } from '@nasiko/features/chat/announce'
import { useRenameChat } from '@nasiko/features/chat/api'
import type { CodingSession } from '@nasiko/features/chat/coding/api'
import {
  sessionActionWords,
  useDeleteCodingSession,
  useSuspendCodingSession,
} from '@nasiko/features/chat/coding/actions'
import { ModalAnnouncer } from '@nasiko/features/chat/components/StatusAnnouncer'
import { copy } from '../copy'
import { storedState } from '../logic'
import type { CodeSessionSearch } from '../search'

/** The chat header's cap on a title (the server caps nothing). */
const TITLE_MAX = 80

export function SessionActions({
  session,
  title,
  open = false,
  carry,
  onNote,
  onRemoved,
  className,
}: {
  session: CodingSession
  /** As the row shows it. */
  title: string
  /** It is the session the workspace shows: deleting it goes back to `/code`. */
  open?: boolean
  carry: CodeSessionSearch
  /** What an action came to, when the row should say it (a refusal, "Already going to sleep"); null clears it. */
  onNote(text: string | null): void
  /** The session is gone from the list (deleted, or found deleted): where focus goes next. */
  onRemoved?(): void
  className?: string
}) {
  const navigate = useNavigate()
  const id = session.session_id
  const [dialog, setDialog] = useState<null | 'rename' | 'delete'>(null)
  const suspend = useSuspendCodingSession()
  const del = useDeleteCodingSession()
  const [deleteRefusal, setDeleteRefusal] = useState<string | null>(null)

  const gone = async () => {
    if (open) await navigate({ to: '/code', search: carry })
    onRemoved?.()
  }
  const onSuspend = async () => {
    onNote(null)
    const outcome = await suspend.suspend(id)
    announce(outcome.text)
    if (outcome.kind === 'gone') await gone()
    else if (outcome.kind === 'refused' || outcome.already) onNote(outcome.text)
  }
  const onDelete = async () => {
    const outcome = await del.remove(id)
    announce(outcome.text)
    if (outcome.kind === 'refused') return setDeleteRefusal(outcome.text)
    setDialog(null)
    await gone()
  }

  const deleting = del.pendingId === id
  return (
    <>
      <NdsMenu>
        <NdsMenuTrigger
          render={
            <NdsButton
              size="icon-sm"
              variant="tertiary"
              aria-label={copy.actions.menu(title)}
              className={cn('shrink-0 pointer-coarse:size-11', className)}
              data-testid="session-actions"
            />
          }
        >
          <MoreHorizontal aria-hidden />
        </NdsMenuTrigger>
        <NdsMenuContent align="end" className="w-48">
          {/* Only a running sandbox has anything to put to sleep (HARNESS_SESSIONS.md §4). */}
          {storedState(session) === 'running' ? (
            <NdsMenuItem
              className="pointer-coarse:min-h-11"
              disabled={suspend.pendingId === id}
              onClick={() => void onSuspend()}
            >
              {sessionActionWords.suspend}
            </NdsMenuItem>
          ) : null}
          <NdsMenuItem className="pointer-coarse:min-h-11" onClick={() => setDialog('rename')}>
            {copy.actions.rename}
          </NdsMenuItem>
          <NdsMenuSeparator />
          <NdsMenuItem
            destructive
            className="pointer-coarse:min-h-11"
            onClick={() => {
              setDeleteRefusal(null)
              setDialog('delete')
            }}
          >
            {copy.actions.delete}
          </NdsMenuItem>
        </NdsMenuContent>
      </NdsMenu>
      {dialog === 'rename' ? (
        <RenameDialog sessionId={id} title={title} onClose={() => setDialog(null)} />
      ) : null}
      <NdsAlertDialog
        open={dialog === 'delete'}
        onOpenChange={(o) => !o && !deleting && setDialog(null)}
      >
        <NdsAlertDialogContent>
          <NdsDialogHeader>
            <NdsAlertDialogTitle>{sessionActionWords.deleteTitle}</NdsAlertDialogTitle>
            <NdsAlertDialogDescription data-testid="delete-session-body">
              {deleteRefusal ?? sessionActionWords.deleteBody}
            </NdsAlertDialogDescription>
          </NdsDialogHeader>
          <NdsDialogFooter>
            <NdsAlertDialogCancel disabled={deleting} className="pointer-coarse:min-h-11">
              {copy.actions.cancel}
            </NdsAlertDialogCancel>
            {/* A plain button: the dialog stays open until the call answers, with the reason if it is refused. */}
            <NdsButton
              variant="destructive"
              disabled={deleting}
              className="pointer-coarse:min-h-11"
              onClick={() => void onDelete()}
            >
              {deleting ? (
                <>
                  <Loader2 className="animate-spin motion-reduce:animate-none" aria-hidden />
                  {copy.actions.deleting}
                </>
              ) : (
                copy.actions.delete
              )}
            </NdsButton>
          </NdsDialogFooter>
          <ModalAnnouncer />
        </NdsAlertDialogContent>
      </NdsAlertDialog>
    </>
  )
}

/** Rename: the chat's own title (`PUT /api/chat/sessions/{id}`). Enter saves; an unchanged title just closes. */
function RenameDialog({
  sessionId,
  title,
  onClose,
}: {
  sessionId: string
  title: string
  onClose(): void
}) {
  const rename = useRenameChat(sessionId)
  const [value, setValue] = useState(title)
  const [error, setError] = useState<string | null>(null)
  const submit = async (e: FormEvent) => {
    e.preventDefault()
    const next = value.trim()
    if (!next) {
      setError(copy.actions.titleEmpty)
      return announce(copy.actions.titleEmpty)
    }
    if (next === title) return onClose()
    try {
      await rename.mutateAsync(next)
    } catch (err) {
      const text =
        err instanceof ApiError && err.status === 404
          ? sessionActionWords.gone
          : copy.actions.renameFailed
      setError(text)
      return announce(text)
    }
    announce(copy.actions.renamed)
    onClose()
  }
  return (
    <NdsDialog open onOpenChange={(o) => !o && !rename.isPending && onClose()}>
      <NdsDialogContent>
        <form noValidate onSubmit={(e) => void submit(e)} className="flex flex-col gap-4">
          <NdsDialogHeader>
            <NdsDialogTitle>{copy.actions.renameTitle}</NdsDialogTitle>
          </NdsDialogHeader>
          <NdsInput
            id="rename-session-title"
            label={copy.actions.titleLabel}
            value={value}
            maxLength={TITLE_MAX}
            error={error}
            onChange={(e) => {
              setValue(e.target.value)
              setError(null)
            }}
          />
          <NdsDialogFooter>
            <NdsButton
              type="button"
              variant="tertiary"
              disabled={rename.isPending}
              onClick={onClose}
              className="pointer-coarse:min-h-11"
            >
              {copy.actions.cancel}
            </NdsButton>
            <NdsButton
              type="submit"
              disabled={rename.isPending}
              className="pointer-coarse:min-h-11"
            >
              {rename.isPending ? copy.actions.saving : copy.actions.save}
            </NdsButton>
          </NdsDialogFooter>
        </form>
        <ModalAnnouncer />
      </NdsDialogContent>
    </NdsDialog>
  )
}
