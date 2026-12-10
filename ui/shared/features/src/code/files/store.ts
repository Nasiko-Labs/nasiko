/**
 * The Files panel's state for one workspace page: which folders are open, which file is open and the text being
 * edited, how it is shown (the editor, the turn's changes, or a conflict's compare), and a leave that waits for the
 * person's answer. It lives with the workspace (`CodeSessionPage`), not the panel, so hiding the panel, moving it into
 * the phone's sheet or switching to Preview never loses an edit; the page asks before it leaves with one unsaved.
 * Memory only: file text never touches storage.
 */
import { createContext, use } from 'react'
import { useStore } from 'zustand'
import { createStore, type StoreApi } from 'zustand/vanilla'

/** The open text file: what it was read as and what the editor holds now. */
interface Buffer {
  path: string
  /** The version the edit is made against: what Save sends. */
  version: string
  /** The text at `version`. */
  base: string
  /** The text in the editor. */
  draft: string
}

/** A save refused because the file changed (`409 file_changed`), until the person picks what to keep. */
export interface Conflict {
  /** The file's version now: `""` when it is gone, null when a folder has its name. */
  currentVersion: string | null
  /** Their text, read for Compare. */
  theirs: { content: string; version: string } | null
}

/** How the open file is shown: the editor, the turn's changes to it, or a conflict's two versions. */
export type FileMode = 'edit' | 'changes' | 'compare'

/** A step that would drop an unsaved edit, held until the person answers. */
type PendingLeave = { kind: 'open'; path: string } | { kind: 'close' }

export interface FilesState {
  tab: 'files' | 'preview'
  /** The folders open in the tree. */
  expanded: readonly string[]
  openPath: string | null
  buffer: Buffer | null
  mode: FileMode
  conflict: Conflict | null
  pending: PendingLeave | null
}

const initial = (): FilesState => ({
  tab: 'files',
  expanded: [],
  openPath: null,
  buffer: null,
  mode: 'edit',
  conflict: null,
  pending: null,
})

export type FilesStore = StoreApi<FilesState>

export const createFilesStore = (): FilesStore => createStore<FilesState>(initial)

/** Whether the open file has an edit Save hasn't written. */
export const isDirty = (s: Pick<FilesState, 'buffer'>) =>
  !!s.buffer && s.buffer.draft !== s.buffer.base

/** The state's changes, as plain functions on a store (handlers and effects call them). */
export const filesActions = (store: FilesStore) => {
  const set = (change: Partial<FilesState> | ((s: FilesState) => Partial<FilesState>)) =>
    store.setState(change)
  /** Open `path` now, dropping whatever was open. */
  const openNow = (path: string) =>
    set({ openPath: path, buffer: null, mode: 'edit', conflict: null, pending: null })
  return {
    reset: () => store.setState(initial(), true),
    setTab: (tab: FilesState['tab']) => set({ tab }),
    setExpanded: (path: string, open: boolean) =>
      set((s) => ({
        expanded: open
          ? s.expanded.includes(path)
            ? s.expanded
            : [...s.expanded, path]
          : s.expanded.filter((p) => p !== path),
      })),
    /** Open a file, or ask first when the open one has an unsaved edit. */
    open: (path: string) => {
      const s = store.getState()
      if (s.openPath === path) return
      if (isDirty(s)) set({ pending: { kind: 'open', path } })
      else openNow(path)
    },
    /** Close the open file, or ask first when it has an unsaved edit. */
    close: () => {
      const s = store.getState()
      if (isDirty(s)) set({ pending: { kind: 'close' } })
      else set({ openPath: null, buffer: null, mode: 'edit', conflict: null })
    },
    /** Close the open file and drop its edit without asking (the person chose Discard in a conflict). */
    closeNow: () =>
      set({ openPath: null, buffer: null, mode: 'edit', conflict: null, pending: null }),
    /** The person's answer to a held leave: drop the edit and go on, or keep editing. */
    answerPending: (discard: boolean) => {
      const { pending } = store.getState()
      if (!pending || !discard) return set({ pending: null })
      if (pending.kind === 'open') openNow(pending.path)
      else set({ openPath: null, buffer: null, mode: 'edit', conflict: null, pending: null })
    },
    /**
     * The open file as the server answered it. A new read replaces the text only while nothing is edited (an unsaved
     * edit stays; its save then meets the conflict), or when `force` (Reload theirs).
     */
    loaded: (path: string, content: string, version: string, force = false) =>
      set((s) => {
        if (s.openPath !== path) return {}
        // While a conflict is open the person decides what the editor holds.
        if (s.conflict && !force) return {}
        if (s.buffer?.path === path && s.buffer.version === version && !force) return {}
        if (s.buffer?.path === path && isDirty(s) && !force) return {}
        return {
          buffer: { path, version, base: content, draft: content },
          ...(force ? { conflict: null, mode: 'edit' as const } : {}),
        }
      }),
    edit: (draft: string) => set((s) => (s.buffer ? { buffer: { ...s.buffer, draft } } : {})),
    /** A save wrote `content` at `version`; edits made while it ran stay unsaved. */
    saved: (path: string, content: string, version: string) =>
      set((s) =>
        s.buffer?.path === path
          ? {
              buffer: { ...s.buffer, base: content, version },
              conflict: null,
              mode: s.mode === 'compare' ? 'edit' : s.mode,
            }
          : {},
      ),
    setMode: (mode: FileMode) => set({ mode }),
    setConflict: (conflict: Conflict | null) =>
      set({ conflict, ...(conflict ? {} : { mode: 'edit' as const }) }),
    compareWith: (theirs: { content: string; version: string }) =>
      set((s) =>
        s.conflict
          ? {
              conflict: { currentVersion: theirs.version, theirs },
              mode: 'compare',
            }
          : {},
      ),
  }
}

export type FilesActions = ReturnType<typeof filesActions>

export const FilesContext = createContext<{ store: FilesStore; actions: FilesActions } | null>(null)

function useFilesContext() {
  const ctx = use(FilesContext)
  if (!ctx) throw new Error('The Files panel needs its workspace store (FilesContext).')
  return ctx
}

/** A slice of the panel's state; re-renders when it changes. */
export function useFiles<T>(select: (s: FilesState) => T): T {
  return useStore(useFilesContext().store, select)
}

export const useFilesActions = () => useFilesContext().actions
