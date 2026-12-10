/** Every user-facing string of a coding session's side panel (Files, Preview). */
import { fmtBytes } from '@nasiko/ui/lib/format'

export const copy = {
  /** The panel itself (an `aside`, or the sheet's title). */
  label: 'Session files',
  tabs: { files: 'Files', preview: 'Preview' },
  /** The header's button that shows and hides the panel. */
  toggle: { show: 'Show files', hide: 'Hide files', unsaved: 'Files, unsaved changes' },
  close: 'Close panel',
  resize: 'Resize the files panel',
  preview: {
    title: 'App preview is coming',
    body: 'When the agent runs a web app in this session, you will be able to try it here.',
  },
  /** The workspace as a whole. */
  workspace: {
    root: 'Workspace',
    tree: 'Files in the session',
    refresh: 'Refresh files',
    newFile: 'New file',
    loading: 'Loading files',
    asleep: 'This session is asleep',
    asleepBody:
      'Its sandbox was suspended while idle. Wake it to browse and edit its files; it goes back to sleep when idle again.',
    wake: 'Wake session',
    waking: 'Waking…',
    starting: "Starting the session's sandbox…",
    startingBody: 'This usually takes a few seconds.',
    stopping: 'The session is going to sleep',
    stoppingBody: 'Wait a moment, then wake it to browse its files.',
    gone: 'This session no longer exists.',
    unreachable: "Couldn't reach the session's sandbox",
    unreachableBody: 'It may be busy or restarting.',
    tryAgain: 'Try again',
    checking: 'Checking…',
    outdated: "This session's files can't be shown here",
    outdatedBody:
      'Its sandbox was started before the Files panel existed. Sessions you start now have it.',
    empty: 'No files yet',
    emptyBody: 'Ask the agent to create some, or add one with New file.',
    awake: 'The session is awake. Its files are listed.',
  },
  /** Why a Wake didn't start the sandbox (`errors.ts` `wakeProblem`). */
  wakeProblem: {
    starting: "It's already starting.",
    stopping: 'It is going to sleep. Wake it again in a moment.',
    busy: 'The session is busy starting or stopping. Try again in a moment.',
    disabled: 'Coding sessions are switched off on this server.',
    gone: 'This session no longer exists.',
    failed: "Couldn't wake the session. Try again.",
  },
  /** Rows the tree draws in place of a folder's entries. */
  notes: {
    loading: 'Loading…',
    empty: 'Empty folder',
    failed: "Couldn't load this folder. Press Enter to retry.",
    gone: 'This folder no longer exists',
    truncated: 'Only the first 2,000 entries are shown',
  },
  entry: {
    outside: 'Link outside the workspace: not opened here',
    other: 'Not a regular file',
    folder: (name: string) => `Folder ${name}`,
  },
  /** New file (`NewFileForm.tsx`). */
  newFile: {
    label: 'New file path',
    placeholder: 'src/notes.md',
    hint: 'Folders in the path are created too.',
    create: 'Create',
    creating: 'Creating…',
    cancel: 'Cancel',
    created: (path: string) => `Created ${path}`,
    exists: 'A file with that name already exists.',
    open: 'Open it',
    folder: 'A folder has that name.',
    failed: "Couldn't create the file. Try again.",
    problem: {
      empty: 'Type a file name.',
      folder: 'End the path with a file name.',
      escapes: 'The path must stay inside the workspace.',
      home: "Files in home/ belong to the coding agent and can't be created here.",
      tooLong: 'That path is too long.',
    },
  },
  /** The open file (`FileView.tsx`). */
  file: {
    back: 'Back to files',
    closeFile: 'Close file',
    unsaved: 'Unsaved changes',
    save: 'Save',
    saving: 'Saving…',
    saveShortcut: 'Save (⌘S / Ctrl+S)',
    download: 'Download',
    downloadName: (name: string) => `Download ${name}`,
    viewChanges: 'View changes',
    hideChanges: 'Back to editing',
    opening: (name: string) => `Opening ${name}`,
    editorLabel: (name: string) => `Edit ${name}`,
    editorLoading: 'Loading the editor',
    editorFailed: "Couldn't load the editor.",
    binary: "This file isn't text",
    binaryBody: (size: number) => `${fmtBytes(size)}. Download it to open it on your computer.`,
    tooLarge: 'This file is too large to edit here',
    tooLargeBody: (size: number) =>
      `${fmtBytes(size)}. Files over 1 MB open as a download instead.`,
    notFound: 'This file no longer exists.',
    notAFile: 'This is a folder, not a file.',
    forbidden: "This file belongs to the coding agent and can't be opened here.",
    failed: "Couldn't open the file.",
    working: 'The agent is working. Your save may conflict with its edits.',
    stale:
      'This file changed in the workspace since you opened it. Saving will ask which version to keep.',
    saved: (name: string) => `Saved ${name}`,
    changesExcerpt:
      'Showing only the changed parts: the file has moved on since the agent changed it.',
    changesTruncated: 'Showing only the changed parts: the diff was too long to send whole.',
    changesLabel: (name: string) => `Changes to ${name}`,
  },
  /** Why a save didn't write (`errors.ts` `saveProblem`). */
  saveProblem: {
    tooLarge: "Too large to save: files over 8 MB can't be saved here.",
    asleep: 'The session went to sleep. Wake it, then save again; your edits are kept.',
    forbidden: "This file belongs to the coding agent and can't be saved.",
    failed: "Couldn't save. Your edits are kept; try again.",
  },
  /** A save refused because the file changed since it was read (`409 file_changed`). */
  conflict: {
    title: 'This file changed since you opened it',
    body: 'Probably the agent. Choose which version to keep.',
    goneTitle: 'This file was deleted since you opened it',
    goneBody: 'Save yours to create it again, or discard your edits.',
    folderTitle: 'A folder now has this name',
    folderBody: 'Your edits are still here: copy them somewhere else before you close the file.',
    compare: 'Compare',
    reload: 'Reload theirs',
    overwrite: 'Overwrite with mine',
    recreate: 'Save as new file',
    discard: 'Discard my edits',
    comparing: 'Comparing: theirs on the left, yours on the right (you can edit yours).',
    keepTheirs: 'Keep theirs',
    saveMine: 'Save mine',
    backToEditing: 'Back to editing',
    reloaded: (name: string) => `Reloaded ${name}`,
    compareLabel: (name: string) => `Compare versions of ${name}`,
  },
  /** Leaving unsaved edits: another file, closing this one, or the page. */
  discard: {
    title: 'Discard unsaved changes?',
    body: (name: string) => `Your edits to ${name} haven't been saved.`,
    keep: 'Keep editing',
    discard: 'Discard',
    leaveTitle: 'Leave without saving?',
  },
}
