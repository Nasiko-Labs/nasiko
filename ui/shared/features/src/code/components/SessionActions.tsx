/**
 * A coding session's ⋯ menu, on its row in "Your sessions" and in the workspace's rail: Suspend (while its sandbox
 * runs), Rename and Delete, the owner's own (both lists hold only theirs). The calls and their outcomes are Chat's
 * (`chat/coding/actions.ts`, as the workspace header uses them; Rename is the chat's own, a session's title being its
 * chat's). What an action came to is said through the page's one live region (`announce()`); a refusal also shows on
 * the row (`onNote`), or in the dialog it came from.
 */
import { useNavigate } from '@tanstack/react-router'
import { Loader2, MoreHorizontal } from 'lucide-react'
import { useState, type FormEvent } from 'react'
import { ApiError } from '@nasiko/data-access/client'
import { cn } from '@nasiko/ui/lib/utils'
import {
  AlertDialog,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from '@nasiko/ui/primitives/alert-dialog'
import { Button } from '@nasiko/ui/primitives/button'
import {
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@nasiko/ui/primitives/dialog'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@nasiko/ui/primitives/dropdown-menu'
import { Input } from '@nasiko/ui/primitives/input'
import { Label } from '@nasiko/ui/primitives/label'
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
      <DropdownMenu>
        <DropdownMenuTrigger
          render={
            <Button
              size="icon-sm"
              variant="ghost"
              aria-label={copy.actions.menu(title)}
              className={cn('shrink-0 pointer-coarse:size-11', className)}
              data-testid="session-actions"
            />
          }
        >
          <MoreHorizontal aria-hidden />
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end" className="w-44">
          {/* Only a running sandbox has anything to put to sleep (HARNESS_SESSIONS.md §4). */}
          {storedState(session) === 'running' ? (
            <DropdownMenuItem
              className="pointer-coarse:min-h-11"
              disabled={suspend.pendingId === id}
              onClick={() => void onSuspend()}
            >
              {sessionActionWords.suspend}
            </DropdownMenuItem>
          ) : null}
          <DropdownMenuItem className="pointer-coarse:min-h-11" onClick={() => setDialog('rename')}>
            {copy.actions.rename}
          </DropdownMenuItem>
          <DropdownMenuSeparator />
          <DropdownMenuItem
            variant="destructive"
            className="pointer-coarse:min-h-11"
            onClick={() => {
              setDeleteRefusal(null)
              setDialog('delete')
            }}
          >
            {copy.actions.delete}
          </DropdownMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>
      {dialog === 'rename' ? (
        <RenameDialog sessionId={id} title={title} onClose={() => setDialog(null)} />
      ) : null}
      <AlertDialog
        open={dialog === 'delete'}
        onOpenChange={(o) => !o && !deleting && setDialog(null)}
      >
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>{sessionActionWords.deleteTitle}</AlertDialogTitle>
            <AlertDialogDescription data-testid="delete-session-body">
              {deleteRefusal ?? sessionActionWords.deleteBody}
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel disabled={deleting}>{copy.actions.cancel}</AlertDialogCancel>
            {/* A plain Button: the dialog stays open until the call answers, with the reason if it is refused. */}
            <Button variant="destructive" disabled={deleting} onClick={() => void onDelete()}>
              {deleting ? (
                <>
                  <Loader2 className="animate-spin motion-reduce:animate-none" aria-hidden />
                  {copy.actions.deleting}
                </>
              ) : (
                copy.actions.delete
              )}
            </Button>
          </AlertDialogFooter>
          <ModalAnnouncer />
        </AlertDialogContent>
      </AlertDialog>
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
    <Dialog open onOpenChange={(o) => !o && !rename.isPending && onClose()}>
      <DialogContent className="sm:max-w-md">
        <form noValidate onSubmit={(e) => void submit(e)} className="flex flex-col gap-4">
          <DialogHeader>
            <DialogTitle>{copy.actions.renameTitle}</DialogTitle>
          </DialogHeader>
          <div className="flex flex-col gap-1.5">
            <Label htmlFor="rename-session-title">{copy.actions.titleLabel}</Label>
            <Input
              id="rename-session-title"
              value={value}
              maxLength={TITLE_MAX}
              aria-invalid={error ? true : undefined}
              aria-describedby={error ? 'rename-session-error' : undefined}
              onChange={(e) => {
                setValue(e.target.value)
                setError(null)
              }}
              className="pointer-coarse:h-11"
            />
            {error ? (
              <p id="rename-session-error" className="text-xs text-destructive">
                {error}
              </p>
            ) : null}
          </div>
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              disabled={rename.isPending}
              onClick={onClose}
              className="pointer-coarse:min-h-11"
            >
              {copy.actions.cancel}
            </Button>
            <Button type="submit" disabled={rename.isPending} className="pointer-coarse:min-h-11">
              {rename.isPending ? copy.actions.saving : copy.actions.save}
            </Button>
          </DialogFooter>
        </form>
        <ModalAnnouncer />
      </DialogContent>
    </Dialog>
  )
}
