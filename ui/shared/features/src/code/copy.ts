/** Every user-facing string of Code (`/code`, `/code/$sessionId`). A session's conversation is Chat's, with its words. */
export const copy = {
  title: 'Coding sessions',
  /** The launcher's heading and what a session is, for someone who has never run one. */
  heading: 'Start a coding session',
  subline:
    'Describe a task and a coding agent works on it in a private sandbox: it reads and edits files and runs commands. Add a repository to work on your own code. Files are kept between sessions.',
  loading: 'Loading coding sessions',
  /** The launcher (`components/Launcher.tsx`): Chat's query box, with the agent, mode and repository as chips. */
  start: {
    region: 'Start a session',
    /** The coding agent chip (a harness: Claude Code, Codex, OpenCode). */
    harness: 'Coding agent',
    harnessChip: (name: string) => `Coding agent: ${name}`,
    harnessesLoading: 'Loading coding agents',
    harnessesFailed: "Couldn't load the coding agents.",
    /** The catalog is empty: sessions are switched off or not set up (`GET /api/harnesses`). */
    unavailable: "Coding sessions aren't available on this server.",
    unavailableHint:
      'An administrator needs to switch them on. Your past sessions are still listed below.',
    /** The repository chip and its popover. */
    repo: 'Repository',
    repoAdd: 'Add a repository',
    repoChip: (label: string) => `Repository: ${label}`,
    repoLabel: 'Repository to work on',
    repoPlaceholder: 'https://github.com/org/repo',
    repoHint:
      'The agent clones it into its sandbox. Private GitHub repositories need GitHub connected. Leave it empty to start in an empty folder.',
    repoDone: 'Done',
    repoClear: 'Remove',
    /** The query box's accessible name and placeholder. */
    message: (harness: string) => `Task for ${harness}`,
    messagePlaceholder: (harness: string) =>
      `Describe the task for ${harness}, e.g. “Add tests for the date helper and fix what fails”`,
    /** The session's mode (`components/ModePick.tsx`). */
    mode: 'Mode',
    modesLoading: 'Loading modes',
    starting: (harness: string) =>
      `Starting ${harness}. The first session can take up to a minute while its sandbox starts.`,
    retry: 'Retry',
  },
  /** "Your sessions" (`components/SessionList.tsx`). */
  list: {
    title: 'Your sessions',
    /** Over the loaded rows: "4 sessions · 1 running", "50+ sessions". */
    count: (n: number, more: boolean, running: number) =>
      `${n}${more ? '+' : ''} ${n === 1 && !more ? 'session' : 'sessions'}${running ? ` · ${running} running` : ''}`,
    empty: 'No sessions yet. Describe a task above to start one.',
    failed: "Couldn't load your sessions.",
    loadMore: 'Load more',
    loadingMore: 'Loading…',
    loading: 'Loading your sessions',
    noRepo: 'No repository',
    /** Before the screen-reader words of a row's facts. */
    harness: 'Coding agent:',
    repo: 'Repository:',
    state: 'State:',
    lastActive: 'Last active:',
  },
  /** The workspace's rail (`components/SessionRail.tsx`). */
  rail: {
    label: 'Coding sessions',
    heading: 'Sessions',
    newSession: 'New session',
    /** The phone's button that opens the rail. */
    open: 'Show coding sessions',
  },
  /**
   * A session's ⋯ menu in the list and the rail (`components/SessionActions.tsx`). Suspend's and Delete's own words and
   * outcomes are Chat's (`chat/coding/actions.ts`), as the workspace header says them.
   */
  actions: {
    /** The ⋯ button's accessible name. */
    menu: (title: string) => `Actions for ${title}`,
    rename: 'Rename',
    delete: 'Delete',
    renameTitle: 'Rename session',
    titleLabel: 'Title',
    save: 'Save',
    saving: 'Saving…',
    cancel: 'Cancel',
    titleEmpty: 'A title needs at least one character.',
    renameFailed: "Couldn't rename this session. Try again.",
    renamed: 'Session renamed.',
    deleting: 'Deleting…',
  },
  retry: 'Retry',
  /** The session's own title until its first message names it (the server's placeholder). */
  untitled: 'Coding session',
}
