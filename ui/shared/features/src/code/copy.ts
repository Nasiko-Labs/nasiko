/** Every user-facing string of Code (`/code`, `/code/$sessionId`). A session's conversation is Chat's, with its words. */
export const copy = {
  title: 'Code',
  subline:
    'Run Codex, Claude Code or OpenCode in a sandbox of its own on Open Runtime. Files stay between sessions.',
  loading: 'Loading Code',
  /** The launcher (`components/Launcher.tsx`). */
  start: {
    region: 'Start a session',
    harness: 'Harness',
    harnessesLoading: 'Loading harnesses',
    harnessesFailed: "Couldn't load the harnesses.",
    /** The catalog is empty: sessions are switched off or not set up (`GET /api/harnesses`). */
    unavailable: "Coding sessions aren't available on this server.",
    unavailableHint:
      "They're switched off or not set up yet. Your past sessions are still listed below.",
    repo: 'Repository',
    optional: '(optional)',
    repoPlaceholder: 'https://github.com/org/repo.git',
    repoHint: 'Private GitHub repositories need GitHub connected. Others are cloned anonymously.',
    message: 'First message',
    messagePlaceholder: (harness: string) => `What should ${harness} do?`,
    needMessage: 'Write what the session should do first.',
    /** The session's mode (`components/ModePick.tsx`). */
    mode: 'Mode',
    modesLoading: 'Loading modes',
    /** Under the modes offered before a first session, Auto held back (`components/ModePick.tsx`). */
    modeHint:
      'Auto isn’t available for a first session: an administrator can allow it for your agent once it exists.',
    submit: 'Start session',
    starting: (harness: string) => `Starting ${harness}…`,
    retry: 'Retry',
  },
  /** "Your sessions" (`components/SessionList.tsx`). */
  list: {
    title: 'Your sessions',
    /** Over the loaded rows: "4 sessions · 1 running", "50+ sessions". */
    count: (n: number, more: boolean, running: number) =>
      `${n}${more ? '+' : ''} ${n === 1 && !more ? 'session' : 'sessions'}${running ? ` · ${running} running` : ''}`,
    empty: 'No sessions yet. Start one above.',
    failed: "Couldn't load your sessions.",
    loadMore: 'Load more',
    loadingMore: 'Loading…',
    loading: 'Loading your sessions',
    noRepo: 'No repository',
    /** Before the screen-reader words of a row's facts. */
    harness: 'Harness:',
    repo: 'Repository:',
    state: 'State:',
    lastActive: 'Last active:',
  },
  /** The workspace's rail (`components/SessionRail.tsx`). */
  rail: {
    label: 'Coding sessions',
    heading: 'Code',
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
