/**
 * The message box (plan §6.5, §7.7; v1c §5.5): a card holding an auto-growing textarea, with the target
 * chip, the key hint and Send inside it. Locked means Send is disabled; the textarea stays editable and
 * Enter keeps the draft. IME composition Enter is ignored. While a turn streams, Stop receiving takes
 * Send's slot (direct chats only; a turn that takes messages keeps Send beside it). While a request is pending, Go to request and Start a new chat show
 * inside the card. `/` focuses the box when nothing else takes typing. Where the browser can record, a mic beside Send
 * dictates into the box at the cursor (DictateButton).
 *
 * A coding session's composer (`commands`) opens the "/" menu while the draft starts with "/" and the caret is in its
 * first word (`commands.ts`): ArrowUp/ArrowDown move, Enter or Tab puts "/name " in place of the typed word without
 * sending, Esc closes the menu only. With the menu closed, Enter sends as ever, "/" or not. While its turn runs, Esc in
 * the box is Stop (`mode.escape`), except while dictation records (Esc discards that) or a menu or dialog is open; Stop
 * then reads "Stopping…", held until the turn ends (`mode.stopping`), and a second press inside STOP_DEBOUNCE_MS is the
 * same press.
 */
import { ArrowUp, Paperclip, Square } from 'lucide-react'
import {
  useEffect,
  useImperativeHandle,
  useLayoutEffect,
  useRef,
  useState,
  type ClipboardEvent,
  type DragEvent,
  type KeyboardEvent,
  type ReactNode,
  type Ref,
} from 'react'
import { Button } from '@nasiko/ui/primitives/button'
import { Input } from '@nasiko/ui/primitives/input'
import { Textarea } from '@nasiko/ui/primitives/textarea'
import { fmtBytes } from '@nasiko/ui/lib/format'
import { cn } from '@nasiko/ui/lib/utils'
import type { PendingFile } from '../attachments'
import type { AvailableCommand } from '../coding/types'
import { commandName, insertCommand, matchCommands, slashQuery } from '../commands'
import { copy, type ErrorKey } from '../copy'
import { dictationErrorText, insertAt } from '../dictation'
import { tuning } from '../tuning'
import { AttachmentStrip } from './Attachments'
import { CommandMenu, type CommandMenuIds } from './CommandMenu'
import { DictateButton } from './DictateButton'
import { CHAT_COLUMN } from './turnStyles'

export type ComposerMode =
  | { kind: 'ready' }
  /**
   * `blocked`: Send stays focusable and `aria-disabled`, and activating it (or Enter) calls this instead
   * of sending: the no-target new chat opens the TargetPicker (DS3), a stopped agent announces why (E16).
   */
  | { kind: 'locked'; reason?: string; newChat?: boolean; blocked?(): void }
  /**
   * `stopLabel`: what Stop says, "Stop receiving" unless set (a coding turn's Stop ends the turn itself). `stopping`: Stop
   * was pressed and the turn is winding down, so it reads "Stopping…" and is held. `escape`: Esc in the box is Stop.
   * `steer`: Send stays beside Stop, for a message to the running turn.
   */
  | { kind: 'streaming'; stopLabel?: string; stopping?: boolean; escape?: boolean; steer?: boolean }
  | { kind: 'paused' }

export interface ComposerHandle {
  focus(): void
}

/**
 * The composer's attachments (§7.7). The view owns the list — it survives a failed send, and the
 * previews are its to revoke — so this only reports what the user chose and what they removed.
 */
export interface ComposerAttachments {
  files: readonly PendingFile[]
  onAdd(files: readonly File[]): void
  onRemove(id: string): void
}

/** An open dialog, sheet, menu or list owns the keyboard (shadcn's, found by role). */
const popupOpen = () =>
  !!document.querySelector(
    '[role=dialog][data-open], [role=alertdialog], [role=menu], [role=listbox]',
  )

const typingTarget = (el: Element | null) =>
  !!el &&
  (el instanceof HTMLInputElement ||
    el instanceof HTMLTextAreaElement ||
    el instanceof HTMLSelectElement ||
    (el as HTMLElement).isContentEditable)

export function Composer({
  agentName,
  label,
  placeholder,
  note,
  inline = false,
  targetSlot,
  attachments,
  textareaClassName,
  commands,
  value,
  onChange,
  onSend,
  onStop,
  onGoToRequest,
  onNewChat,
  mode,
  ref,
}: {
  ref?: Ref<ComposerHandle>
  agentName?: string
  /** Overrides "Message <agent>" (routed: "Ask the Orchestrator", v1c §5.1). */
  label?: string
  placeholder?: string
  /** A note under the card while it applies (the routed hint, §5.2). */
  note?: string
  /** Inside a page body (the new chat's centred layout) rather than docked at the bottom. */
  inline?: boolean
  /** The new chat's target chip, at the card's bottom left (§5.4). */
  targetSlot?: ReactNode
  /** Attachments; omitted where they don't apply, and the paperclip isn't shown (§7.7). */
  attachments?: ComposerAttachments
  /** The box's own size (Code's launcher is taller). */
  textareaClassName?: string
  /** A coding session's slash commands, for the "/" menu; omitted, there is no menu. */
  commands?: readonly AvailableCommand[]
  value: string
  onChange(v: string): void
  onSend(): void
  onStop(): void
  onGoToRequest(): void
  onNewChat(): void
  mode: ComposerMode
}) {
  const box = useRef<HTMLTextAreaElement>(null)
  /** Where the caret goes once the parent has rendered a value set here (dictation, a picked command). */
  const caret = useRef<number | null>(null)
  useImperativeHandle(ref, () => ({ focus: () => box.current?.focus() }), [])

  useEffect(() => {
    const onKey = (e: globalThis.KeyboardEvent) => {
      if (
        e.key !== '/' ||
        e.metaKey ||
        e.ctrlKey ||
        e.altKey ||
        typingTarget(document.activeElement)
      )
        return
      // An open dialog, sheet or menu (shadcn's, found by role) owns the keyboard.
      if (document.querySelector('[role=dialog][data-open], [role=alertdialog], [role=menu]'))
        return
      e.preventDefault()
      box.current?.focus()
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [])

  const tooLong = value.length > tuning.MESSAGE_MAX_CHARS
  // Text is still required with an attachment: the server's dispatch refuses a message with no
  // text part, and on a routed chat that text is what the orchestrator routes on.
  const canSend =
    (mode.kind === 'ready' || (mode.kind === 'streaming' && !!mode.steer)) &&
    !!value.trim() &&
    !tooLong
  const blocked = mode.kind === 'locked' ? mode.blocked : undefined
  const submit = () => {
    if (canSend) onSend()
    else if (blocked) blocked()
  }

  // One press of Stop, however it came (a double click, Esc then a click). The monotonic clock: a wall clock can jump.
  const lastStop = useRef(-Infinity)
  const stop = () => {
    const at = performance.now()
    if (at - lastStop.current < tuning.STOP_DEBOUNCE_MS) return
    lastStop.current = at
    onStop()
  }
  const stopping = mode.kind === 'streaming' && !!mode.stopping
  const [recording, setRecording] = useState(false)

  // The "/" menu (a coding session's): open while the box has focus, the draft starts with "/" and the caret is in its
  // first word, until Esc closes it for what is typed. The caret is kept with the text it was read from, so a draft set
  // from outside (a send clearing it, Edit) counts its caret at the end.
  const [focused, setFocused] = useState(false)
  const [cursor, setCursor] = useState<{ value: string; at: number | null } | null>(null)
  const caretAt = cursor && cursor.value === value ? cursor.at : null
  const query = commands && focused ? slashQuery(value, caretAt) : null
  const [dismissed, setDismissed] = useState<string | null>(null)
  if (query === null && dismissed !== null) setDismissed(null)
  const matches = commands && query !== null ? matchCommands(commands, query) : []
  const menuOpen =
    !!commands && query !== null && dismissed !== query && (!commands.length || !!matches.length)
  const [selection, setSelection] = useState<{ query: string | null; index: number }>({
    query: null,
    index: 0,
  })
  const active =
    selection.query === query ? Math.min(selection.index, Math.max(0, matches.length - 1)) : 0
  const [menuIds, setMenuIds] = useState<CommandMenuIds | null>(null)
  const onMenuIds = (ids: CommandMenuIds | null) =>
    setMenuIds((prev) => (prev?.list === ids?.list && prev?.option === ids?.option ? prev : ids))
  const pick = (command: AvailableCommand) => {
    const next = insertCommand(value, commandName(command))
    setCursor({ value: next.value, at: next.caret })
    if (next.value === value) box.current?.setSelectionRange(next.caret, next.caret)
    else {
      caret.current = next.caret
      onChange(next.value)
    }
  }

  const onKeyDown = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    const composing = e.nativeEvent.isComposing || e.keyCode === 229
    if (menuOpen && !composing) {
      if (e.key === 'Escape') {
        // The menu only: never Stop, never the dictation's discard.
        e.preventDefault()
        e.stopPropagation()
        setDismissed(query)
        return
      }
      const modified = e.altKey || e.ctrlKey || e.metaKey
      if (matches.length && !modified && (e.key === 'ArrowDown' || e.key === 'ArrowUp')) {
        e.preventDefault()
        const step = e.key === 'ArrowDown' ? 1 : -1
        setSelection({ query, index: (active + step + matches.length) % matches.length })
        return
      }
      const chosen = matches[active]
      if (chosen && !modified && !e.shiftKey && (e.key === 'Enter' || e.key === 'Tab')) {
        e.preventDefault()
        pick(chosen)
        return
      }
    }
    if (
      e.key === 'Escape' &&
      mode.kind === 'streaming' &&
      mode.escape &&
      !stopping &&
      !recording &&
      !popupOpen()
    ) {
      e.preventDefault()
      stop()
      return
    }
    if (e.key !== 'Enter' || e.shiftKey || composing) return
    e.preventDefault()
    submit()
  }
  const reason = tooLong ? (
    <span className="text-destructive">{copy.tooLongInline}</span>
  ) : mode.kind === 'locked' && mode.reason ? (
    mode.reason
  ) : null

  // A fresh input per pick, so choosing the same file twice in a row still fires `change`.
  const [pickKey, setPickKey] = useState(0)
  const [over, setOver] = useState(false)
  const picker = useRef<HTMLInputElement>(null)
  const canAttach = !!attachments && mode.kind !== 'streaming'
  const take = (list: FileList | null | undefined) => {
    const files = list ? [...list] : []
    if (files.length && canAttach) attachments.onAdd(files)
  }
  const onDrop = (e: DragEvent) => {
    if (!canAttach) return
    e.preventDefault()
    setOver(false)
    take(e.dataTransfer?.files)
  }
  // A pasted screenshot is a file on the clipboard; pasted text has none, and must still paste.
  const onPaste = (e: ClipboardEvent) => {
    const files = e.clipboardData?.files
    if (!canAttach || !files?.length) return
    e.preventDefault()
    take(files)
  }

  // Dictation (and a picked command) goes in at the cursor; the caret is placed once the parent has rendered the new
  // value.
  const canDictate = typeof MediaRecorder !== 'undefined'
  const [dictationError, setDictationError] = useState<ErrorKey | null>(null)
  const dictated = (text: string) => {
    const el = box.current
    if (!el) return
    const next = insertAt(el.value, el.selectionStart, el.selectionEnd, text)
    caret.current = next.caret
    onChange(next.value)
  }
  useLayoutEffect(() => {
    const at = caret.current
    if (at === null) return
    caret.current = null
    box.current?.focus()
    box.current?.setSelectionRange(at, at)
  }, [value])

  return (
    <form
      className={
        inline ? '' : 'shrink-0 bg-background pt-2 pb-[max(0.75rem,env(safe-area-inset-bottom))]'
      }
      onSubmit={(e) => {
        e.preventDefault()
        submit()
      }}
    >
      <div className={inline ? 'w-full' : CHAT_COLUMN}>
        <label htmlFor="chat-composer" className="sr-only">
          {label ?? copy.composerLabel(agentName)}
        </label>
        <div
          data-tour="chat-composer"
          className={cn(
            'relative rounded-xl border border-border bg-card shadow-xs focus-within:border-ring focus-within:ring-2 focus-within:ring-ring focus-within:ring-offset-2 focus-within:ring-offset-background',
            over && 'border-primary bg-accent',
          )}
          onDragOver={(e) => {
            if (!canAttach) return
            e.preventDefault()
            setOver(true)
          }}
          onDragLeave={() => setOver(false)}
          onDrop={onDrop}
        >
          {over ? (
            <p
              className="pointer-events-none absolute inset-0 z-10 flex items-center justify-center rounded-xl bg-accent/90 text-sm font-medium"
              data-testid="composer-drop-hint"
            >
              {copy.attachDrop}
            </p>
          ) : null}
          {menuOpen ? (
            <CommandMenu
              commands={matches}
              active={active}
              onActive={(index) => setSelection({ query, index })}
              onPick={pick}
              onIds={onMenuIds}
            />
          ) : null}
          <Textarea
            id="chat-composer"
            ref={box}
            value={value}
            placeholder={placeholder ?? label ?? copy.composerLabel(agentName)}
            onChange={(e) => {
              if (commands) setCursor({ value: e.target.value, at: e.target.selectionStart })
              onChange(e.target.value)
            }}
            onSelect={(e) => {
              const el = e.currentTarget
              if (commands) setCursor({ value: el.value, at: el.selectionStart })
            }}
            // Always kept: the box can take focus before the chat is known to be a coding session's.
            onFocus={() => setFocused(true)}
            onBlur={() => setFocused(false)}
            onKeyDown={onKeyDown}
            onPaste={onPaste}
            rows={1}
            aria-autocomplete={commands ? 'list' : undefined}
            aria-controls={menuOpen && menuIds ? menuIds.list : undefined}
            aria-activedescendant={menuOpen && menuIds?.option ? menuIds.option : undefined}
            aria-describedby={
              reason ? 'chat-composer-hint chat-composer-keys' : 'chat-composer-keys'
            }
            aria-invalid={tooLong || undefined}
            className={cn(
              'field-sizing-content max-h-44 min-h-11 resize-none rounded-xl border-0 bg-transparent px-3 pt-3 shadow-none focus-visible:ring-0 focus-visible:ring-offset-0 dark:bg-transparent',
              textareaClassName,
            )}
          />
          {(mode.kind === 'locked' && mode.newChat) || mode.kind === 'paused' ? (
            <div className="flex flex-wrap items-center gap-2 px-3 pt-1">
              {mode.kind === 'paused' ? (
                <Button
                  type="button"
                  size="sm"
                  className="pointer-coarse:min-h-11"
                  onClick={onGoToRequest}
                >
                  {copy.goToRequest}
                </Button>
              ) : null}
              <Button
                type="button"
                size="sm"
                variant="outline"
                className="pointer-coarse:min-h-11"
                onClick={onNewChat}
              >
                {copy.startNewChat}
              </Button>
            </div>
          ) : null}
          {attachments?.files.length ? (
            <div className="px-3 pb-1">
              <AttachmentStrip
                files={attachments.files}
                disabled={mode.kind === 'streaming'}
                onRemove={attachments.onRemove}
              />
            </div>
          ) : null}
          <div className="flex min-h-11 items-center gap-2 px-2 pb-2">
            {attachments ? (
              <>
                <label className="contents">
                  <span className="sr-only">{copy.attach}</span>
                  <Input
                    key={pickKey}
                    ref={picker}
                    type="file"
                    multiple
                    className="sr-only"
                    tabIndex={-1}
                    data-testid="attach-input"
                    disabled={!canAttach}
                    onChange={(e) => {
                      take(e.target.files)
                      setPickKey((k) => k + 1)
                    }}
                  />
                </label>
                <Button
                  type="button"
                  size="icon-sm"
                  variant="ghost"
                  className="shrink-0 pointer-coarse:size-11"
                  disabled={!canAttach}
                  aria-label={copy.attach}
                  title={copy.attachHint(
                    tuning.MAX_ATTACHMENTS,
                    fmtBytes(tuning.ATTACHMENT_LIMITS.image),
                    fmtBytes(tuning.ATTACHMENT_LIMITS.text),
                    fmtBytes(tuning.ATTACHMENT_LIMITS.other),
                  )}
                  onClick={() => picker.current?.click()}
                >
                  <Paperclip aria-hidden />
                </Button>
              </>
            ) : null}
            {targetSlot}
            <span
              id="chat-composer-keys"
              // The first to give way when the row is crowded (a session's mode picker, agent chip and Stop), so the
              // controls keep their words and only the key hint truncates.
              className="ml-auto hidden shrink-100 truncate text-xs text-muted-foreground md:inline"
            >
              {copy.composerHint}
            </span>
            {canDictate ? (
              <span className="ml-auto flex shrink-0 md:ml-0">
                <DictateButton
                  onText={dictated}
                  onError={setDictationError}
                  onRecording={setRecording}
                />
              </span>
            ) : null}
            {mode.kind === 'streaming' ? (
              <Button
                type="button"
                size="sm"
                variant="outline"
                onClick={stop}
                // Held while the stop lands; still focusable, so focus stays where the person left it.
                disabled={stopping}
                focusableWhenDisabled
                aria-keyshortcuts={mode.escape ? 'Escape' : undefined}
                title={mode.escape && !stopping ? copy.stopTitle : undefined}
                className={cn('shrink-0 pointer-coarse:min-h-11', !canDictate && 'ml-auto md:ml-0')}
              >
                <Square aria-hidden />{' '}
                {stopping ? copy.stoppingTurn : (mode.stopLabel ?? copy.stopReceiving)}
              </Button>
            ) : null}
            {mode.kind !== 'streaming' || mode.steer ? (
              // Paused keeps Send in place, disabled (§7.7): sending is blocked, not gone.
              <Button
                type="submit"
                disabled={!canSend && !blocked}
                aria-disabled={!canSend && blocked ? true : undefined}
                aria-label={copy.send}
                className={cn(
                  'size-8 shrink-0 rounded-lg p-0 pointer-coarse:size-11',
                  !canDictate && mode.kind !== 'streaming' && 'ml-auto md:ml-0',
                  !canSend && blocked && 'opacity-50',
                )}
              >
                <ArrowUp aria-hidden />
              </Button>
            ) : null}
          </div>
        </div>
        {reason ? (
          <p id="chat-composer-hint" className="mt-1.5 px-1 text-xs text-muted-foreground">
            {reason}
          </p>
        ) : null}
        {dictationError ? (
          <p className="mt-1.5 px-1 text-xs text-destructive" data-testid="dictation-error">
            {dictationErrorText(dictationError)}
          </p>
        ) : null}
        {note ? (
          <p className="mt-1.5 px-1 text-xs text-muted-foreground" data-testid="composer-note">
            {note}
          </p>
        ) : null}
      </div>
    </form>
  )
}
