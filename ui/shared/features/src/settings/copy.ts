/**
 * Every user-facing string on Settings and Secrets (plans/feat-settings.md). Worded as nasiko-cloud-rs `43833316`
 * ui/common/pages/settings-page.js, secrets-page.js and features/secrets-manager.js say it, except where the legacy
 * copy was wrong about the server (marked).
 */
import type { SettingsGroup } from '@nasiko/app-core/edition/edition'
import type { SecretNameProblem } from './logic'

export const copy = {
  title: 'Organization settings',
  // The account menu's Settings (/account): Appearance and Password.
  accountTitle: 'Account settings',
  nav: {
    label: 'Settings sections',
    // By job (SettingsGroup): the order is the layout's.
    groups: {
      // Not 'General': the group's first row is General.
      general: 'Workspace',
      ai: 'AI behavior',
      runtime: 'Runtime',
      integrations: 'Integrations',
      security: 'Security',
      personal: 'Yours',
    } satisfies Record<SettingsGroup, string>,
    account: 'Account',
  },
  save: 'Save changes',
  saving: 'Saving…',
  unsaved: 'Unsaved changes',
  discard: 'Discard',
  // SettingSwitch: a switch's state, in words beside it.
  switchOn: 'On',
  switchOff: 'Off',
  saved: 'Settings saved',
  saveFailed: (reason: string) => `Could not save settings: ${reason}`,
  loadWhat: 'settings',
  loading: 'Loading settings',

  // Account settings → Appearance (/account/appearance): every user, stored in this browser only (theme.ts).
  appearance: {
    label: 'Appearance',
    sub: 'How Nasiko looks in this browser.',
    mode: 'Mode',
    modeHint: 'System follows your device’s light or dark setting.',
    theme: 'Theme',
    themeHint: 'The color of buttons, links and the current page. Sign in always uses Carbon.',
  },

  // Settings → Workspace → Optimization tiers (/settings/optimization-tiers): its words are in features/optimization.
  optimizationTiers: { label: 'Optimization tiers' },
  // Account settings → Keyboard shortcuts (/account/shortcuts): every key the app answers, by where it works. `Mod` is
  // ⌘ on a Mac, Ctrl elsewhere. Keep in step with the handlers (lib/keys.ts, TourHost, Composer, Waterfall, Swimlane…).
  shortcuts: {
    label: 'Keyboard shortcuts',
    sub: 'Keys Nasiko answers. Letter keys do nothing while you type in a field.',
    groups: [
      {
        title: 'Everywhere',
        rows: [
          { action: 'Take this page’s tour', keys: [['?']] },
          { action: 'Collapse or expand the sidebar', keys: [['Mod', 'B']] },
        ],
      },
      {
        title: 'Detail pages',
        hint: 'Where the page shows “3 of 18” with ↑ ↓ arrows: agents, chats, sessions, flows and workflows.',
        rows: [
          { action: 'Next item', keys: [['J']] },
          { action: 'Previous item', keys: [['K']] },
        ],
      },
      {
        title: 'Search and chat',
        rows: [
          { action: 'Focus search', where: 'Agent and MCP catalogs', keys: [['/']] },
          { action: 'Focus the message box', where: 'Chat', keys: [['/']] },
          { action: 'Send the message', where: 'Chat', keys: [['Enter']] },
          { action: 'New line', where: 'Chat', keys: [['Shift', 'Enter']] },
          { action: 'Start or stop dictation', where: 'Chat', keys: [['F8'], ['Alt', 'R']] },
          { action: 'Discard the recording', where: 'Chat, while dictating', keys: [['Esc']] },
          { action: 'Stop the running turn', where: 'Coding sessions', keys: [['Esc']] },
          {
            action: 'Pick a command',
            where: 'Coding sessions, after typing /',
            keys: [['↑'], ['↓'], ['Enter'], ['Tab']],
          },
          { action: 'Close the chat filter', where: 'Chat history, when empty', keys: [['Esc']] },
        ],
      },
      {
        title: 'Traces and flows',
        rows: [
          { action: 'Move between spans', where: 'Trace waterfall', keys: [['↑'], ['↓']] },
          { action: 'Expand or collapse', where: 'Trace waterfall', keys: [['→'], ['←']] },
          { action: 'Open a span', where: 'Trace waterfall', keys: [['Enter'], ['Space']] },
          {
            action: 'Move between calls',
            where: 'Flow swimlane',
            keys: [['←'], ['→'], ['↑'], ['↓']],
          },
          { action: 'First or last', where: 'Waterfall and swimlane', keys: [['Home'], ['End']] },
          { action: 'Clear the selection', where: 'Flow swimlane', keys: [['Esc']] },
        ],
      },
      {
        title: 'Other',
        rows: [
          { action: 'Next or previous tour step', where: 'Tours', keys: [['→'], ['←']] },
          {
            action: 'Move a step up or down',
            where: 'Workflow editor, on a step’s handle',
            keys: [['↑'], ['↓']],
          },
        ],
      },
    ] as {
      title: string
      hint?: string
      rows: { action: string; where?: string; keys: string[][] }[]
    }[],
  },

  // Account settings → Password (/account/password), worded as nasiko-cloud-rs `43833316`
  // ui/common/features/change-password-modal.js.
  password: {
    label: 'Password',
    sub: 'The password you sign in with. Changing it signs out your other sessions.',
    current: 'Current password',
    currentPlaceholder: 'the password you sign in with now',
    next: 'New password',
    nextPlaceholder: 'a new, unused password',
    confirm: 'Confirm new password',
    confirmPlaceholder: 'retype the new password',
    show: (field: string) => `Show ${field.toLowerCase()}`,
    policy: (min: number, max: number) =>
      `${min}-${max} characters, with an uppercase letter, a lowercase letter, a digit and a symbol.`,
    submit: 'Change password',
    submitting: 'Changing…',
    currentRequired: 'Enter your current password',
    nextRequired: 'Enter a new password',
    problem: {
      bytes: 'Password must be at most 72 bytes',
      short: (min: number) => `Password must be at least ${min} characters`,
      long: (max: number) => `Password must be at most ${max} characters`,
      lowercase: 'Password must contain a lowercase letter',
      uppercase: 'Password must contain an uppercase letter',
      digit: 'Password must contain a digit',
      symbol: 'Password must contain a symbol',
    },
    same: 'New password must differ from the current one',
    mismatch: 'New passwords do not match',
    changed: 'Password changed. Your other sessions have been signed out.',
    failed: 'Could not change password',
    unreachable: 'Could not reach the server. Try again.',
  },

  sections: {
    general: { label: 'General', sub: 'Routing defaults and platform behavior.' },
    limits: { label: 'Flow limits', sub: 'Cascade guards applied to every inter-agent call.' },
    registry: { label: 'Registry', sub: 'External OCI registry used for agent images.' },
    mcp: {
      label: 'MCP toolkits',
      sub: 'The Composio key and which toolkits people can connect to.',
    },
  },

  // Settings → Workspace → MCP toolkits (`?section=mcp`): the Composio key and the toolkit picker.
  composio: {
    loadWhat: 'MCP toolkit settings',
    loading: 'Loading MCP toolkit settings',
    key: {
      label: 'Composio API key',
      placeholderSet: 'Type a new key to replace it',
      placeholderUnset: 'ak_…',
      status: {
        ui: 'A key saved here is in use. It is encrypted and never shown again.',
        env: 'The key from the server’s COMPOSIO_API_KEY setting is in use. Save one here to override it.',
        none: 'No key yet. Add one to offer Composio toolkits.',
      },
      removeUi: 'Remove saved key',
      keepUi: 'Keep saved key',
      removing:
        'The saved key will be removed on save. The server’s COMPOSIO_API_KEY, if set, applies again.',
      unreadable:
        'A key was saved here but can no longer be decrypted, so it is being ignored. Save it again, or remove it.',
      differentProject:
        'A key from a different Composio project moves the registered toolkits into that project, and people who connected them will need to connect again.',
    },
    toolkits: {
      label: 'Toolkits',
      hint: 'Tick the toolkits people can connect to. Unticking hides one without deleting it, so connections and permissions come back if you tick it again.',
      searchLabel: 'Search toolkits',
      searchPlaceholder: 'Search toolkits',
      selectAll: 'Select all',
      clear: 'Clear',
      count: (on: number, total: number) => `${on} of ${total} on`,
      none: 'No toolkit matches.',
      needsKey: 'Add a Composio API key before switching toolkits on.',
    },
    saved: 'MCP toolkit settings saved',
    savedPartly: (failed: number) =>
      `Saved, but ${failed} toolkit${failed === 1 ? '' : 's'} could not be registered.`,
    failedTitle: 'Could not register',
    saveFailed: (reason: string) => `Could not save MCP toolkit settings: ${reason}`,
  },

  // Settings → Workspace → MCP toolkits: the built-in remote MCP servers, listed for everyone without a Composio key.
  builtinMcp: {
    loadWhat: 'popular MCP servers',
    loading: 'Loading popular MCP servers',
    label: 'Popular servers',
    hint: 'Well-known remote MCP servers everyone can connect to with their own sign-in or key, no Composio key needed. Switching one off hides it from the catalog; connections and agent permissions come back if you switch it on again.',
    auth: { none: 'No sign-in', bearer: 'Own API key', oauth2: 'Own sign-in' } as Record<
      string,
      string
    >,
    switchLabel: (name: string) => `Offer ${name}`,
    tools: (n: number) => `${n} tool${n === 1 ? '' : 's'}`,
    offTitle: (name: string) => `Switch off ${name}?`,
    offBody: (agents: number) =>
      `${agents} agent${agents === 1 ? ' has' : 's have'} this server switched on and will lose its tools. Connections and permissions are kept if you switch it on again.`,
    offConfirm: 'Switch off',
    switchedOn: (name: string) => `${name} is on`,
    switchedOff: (name: string) => `${name} is off`,
    switchFailed: (name: string, reason: string) => `Could not change ${name}: ${reason}`,
  },

  // Read-only: what the server runs, from its environment (OPENAI_MODEL, ROUTER_MODEL, DEFAULT_PROVIDER, NASIKO_FLOW_*).
  running: {
    orchestrator_model: {
      label: 'Orchestrator model',
      hint: 'Answers and picks agents in chat, and writes each workflow step’s prompt and the final output.',
    },
    router_model: {
      label: 'Workflow routing model',
      hint: 'Picks the agent for each workflow step.',
    },
    default_provider: {
      label: 'Default provider',
      hint: 'Used when an agent has no LLM config of its own and its request names no provider.',
    },
    max_flow_depth: {
      label: 'Max call depth',
      hint: "How many agent-to-agent hops one flow may chain before it's rejected.",
    },
    max_flow_fan_out: {
      label: 'Max fan-out',
      hint: 'Maximum agents a single flow may call in total.',
    },
    max_flow_tokens: {
      label: 'Token budget per flow',
      hint: 'Combined prompt + completion tokens a flow may spend.',
    },
    flow_timeout_secs: {
      label: 'Flow timeout (seconds)',
      hint: 'Wall-clock limit for a whole flow.',
    },
    // ServerValues' header: said once for the block, not under every value.
    title: 'Set by the server',
    description:
      'These come from the server’s environment variables, so they can’t be changed here.',
    setBy: 'Set by',
    unknown: 'Not reported',
    notReported: 'This server doesn’t report the limits it runs.',
  },
  // The models spend the caller's OpenAI key when they saved one.
  models: {
    keyBefore: 'Uses your OpenAI key from the ',
    router: 'LLM router',
    keyAfter: ', or the server’s own if you haven’t added one.',
  },

  fields: {
    catalog_tabs: {
      label: 'Agent catalog tabs',
      hint: "Comma-separated agent tags pinned as the catalog's filter tabs. Leave empty to derive tabs from the most common tags across agents.",
      placeholder: 'e.g. devops, finance, support',
    },
    registry_url: {
      label: 'OCI registry URL',
      // Legacy: "Where imported agent images are pulled from." The server adds this URL's host to the registry
      // import's allow list (catalog/import.rs effective_allowed_hosts), live.
      hint: 'Registry imports accept this registry as well as the built-in ones. Only the host counts.',
      placeholder: 'https://registry.example.com',
      invalid: 'Enter a registry host or URL, like https://registry.example.com.',
    },
  },
  providerKeys: {
    label: 'Provider API keys',
    before:
      "Keys aren't stored here — each routing config references one of your encrypted secrets. Manage them on the ",
    router: 'LLM router',
    and: ' and ',
    secrets: 'Secrets',
    after: ' pages.',
  },
  registryCredentials: {
    label: 'Registry credentials',
    body: 'Per-agent pull credentials are issued by the platform, and the cluster-wide build credential comes from BUILD_PUSH_TOKEN — neither is configured from this page.',
  },

  secrets: {
    title: 'Secrets',
    sub: 'Your own API keys and other credentials. Your agents and router configs use them at runtime.',
    // NAS-1489: who uses them, how to change them, when a change applies.
    howTitle: 'How secrets work',
    howHint: 'Who uses them, how to change one, when a change applies',
    how: {
      // NAS-1458. agent_secrets.rs `resolve_secret_env`: these first, an agent's own secrets on top.
      agents: {
        title: 'Your agents get them',
        detail:
          'Every agent you own gets these as environment variables. A secret of the same name on an agent’s Settings tab overrides one here, for that agent only; that tab lists which of these the agent gets.',
      },
      // secrets/routes.rs `create_secret` upserts (ON CONFLICT … DO UPDATE).
      change: {
        title: 'Add, change or remove',
        detail:
          'Add a secret with the row below. To change a value, add it again under the same name. Show, Copy and Delete are on each row.',
      },
      // llm-router resolver: the config is TTL-cached, the key (`resolve_api_key`) is read on every call. An agent's env
      // is built only on restart or deploy; a parked agent's wake is scale(1), which keeps the env it had.
      apply: {
        title: 'When a change applies',
        detail:
          'Router configs use it on their next model call. Agents read secrets when they start, so restart or redeploy an agent to apply a change.',
      },
    },
    agentsLink: 'Your agents',
    // Legacy: "Keys are write only … never read back", beside a list that reveals them. The owner can read their own.
    note: 'Values are encrypted at rest. Only you can read your own secrets back, one at a time.',
    empty: 'No secrets yet',
    emptyText: 'Add one below; agents and router configs reference secrets by name.',
    loadWhat: 'your secrets',
    loading: 'Loading secrets',
    masked: '••••••••',
    updated: (when: string) => `Updated ${when}`,
    show: (n: string) => `Show the value of ${n}`,
    hide: (n: string) => `Hide the value of ${n}`,
    copy: (n: string) => `Copy the value of ${n}`,
    delete: (n: string) => `Delete secret ${n}`,
    confirm: 'Delete this secret?',
    usedBy: (configs: string) => `${configs} will lose its provider key.`,
    cancel: 'Cancel',
    confirmDelete: 'Delete',
    name: 'Name',
    namePlaceholder: 'API_KEY',
    value: 'Value',
    valuePlaceholder: 'sk-…',
    add: 'Add secret',
    adding: 'Adding…',
    nameProblem: {
      required: 'Enter a secret name.',
      length: 'Use at most 128 characters.',
      pattern: 'Use A–Z, 0–9 and _ only, starting with a letter or _ — e.g. API_KEY.',
      reserved: 'This name is reserved: it would change how an agent’s container runs.',
    } satisfies Record<SecretNameProblem, string>,
    valueRequired: 'Enter a value.',
    saved: (n: string) => `${n} saved.`,
    saveFailed: (n: string, reason: string) => `Could not save ${n}: ${reason}`,
    deleted: (n: string) => `${n} deleted.`,
    deleteFailed: (n: string, reason: string) => `Could not delete ${n}: ${reason}`,
    readFailed: (n: string, reason: string) => `Could not read ${n}: ${reason}`,
    copied: (n: string) => `${n} copied.`,
    copyFailed: (n: string, reason: string) => `Could not copy ${n}: ${reason}`,
    needsSecureContext: 'Copying needs HTTPS or localhost.',
  },
}
