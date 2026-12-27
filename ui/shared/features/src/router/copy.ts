/**
 * Every user-facing string of the LLM router page (plan §4). UI copy never cites R-L ids:
 * it states the reason and the way out; the ids live in docs/router.md and code comments.
 */
import { CONFIG_CACHE_SECONDS, SPEND_DAYS } from './tuning'

export const copy = {
  title: 'LLM router',
  sub: 'Which model and key each of your agents uses, and who pays',
  loading: 'Loading the LLM router',
  howItWorks: 'How routing works',
  howTitle: 'How a call is routed',
  howSteps: [
    {
      title: 'Agent calls the router',
      detail: 'Every call from a routed agent or coding harness.',
    },
    {
      title: 'A config is chosen',
      detail: 'The agent’s own config, else your default, else none.',
    },
    {
      title: 'A model is picked',
      detail:
        'An override or a pin wins; then a model picked by how hard the request is, if the config sets that up, else its one model.',
    },
    { title: 'The provider is called', detail: 'With your saved key, or the platform key.' },
    { title: 'If the call fails', detail: 'Each fallback model is tried in order.' },
  ],
  howClose: 'Hide how routing works',
  howShowDefaults: 'Show them',
  howCounts: (onDefault: string, total: string, name?: string) =>
    `${onDefault} of your ${total} agents use your default${name ? `, ${name}` : ''}.`,
  configuredNote:
    'Configured routing. Calls in flight may use the previous routing for up to an hour.',

  // Summary strip
  summaryLabel: 'Filter agents by routing',
  atLeast: (n: number) => `at least ${n}`,
  summaryAgents: (n: string) => `${n} agents`,
  summaryDefault: (n: string, detail: string | null) =>
    `${n} on your default${detail ? ` (${detail})` : ''}`,
  summaryAttached: (n: string) => `${n} with their own config`,
  defaultDetail: (provider: string, yourKey: boolean) =>
    `${provider}, ${yourKey ? 'your key' : 'platform key'}`,
  filterNames: {
    attached: 'Own config',
    default: 'Your default',
    none: 'Not set up',
    shared: 'Shared with you',
  },
  summaryShared: (n: string) => `${n} shared with you`,
  summaryNone: (n: string) => `${n} not set up (platform key)`,
  filterAll: 'All',
  kpiNoDefault: 'No default config',
  kpiAttachedNote: 'A config of their own',
  kpiNoneNote: 'Platform key',
  pageRange: (from: string, to: string, total: string) => `${from} to ${to} of ${total}`,
  searchAgents: 'Search agents',
  searchNone: (q: string) => `No agents match “${q}”`,
  searchNoneText: 'Try another name.',

  // Your agents
  agentsTitle: 'Agents',
  agentsSub:
    'The config each agent’s calls use. Click a row to change it, or tick several to give them one config at once.',
  colOwner: 'Owner',
  ownerYou: 'You',
  colAgent: 'Agent',
  colKey: 'Key',
  colConfig: 'Config',
  colModel: 'Model',
  colPaid: 'Paid with',
  colSpend: `Spend, ${SPEND_DAYS} days`,
  rowOverride: 'Override',
  rowPinned: 'Pinned',
  rowAsks: 'The model it asks for',
  changeShort: 'Change',
  spendCalls: (calls: string) => `${calls} calls`,
  spendTip: `Metered by the router for the last ${SPEND_DAYS} days, calls billed to you. Calls billed to someone else don’t show here.`,
  colActions: 'Actions',
  changeRouting: 'Change routing',
  /** Beside a disabled Change routing on a Cursor agent (the CLI's `llm-config attach` refuses it the same way). */
  routingUnsupported:
    "The LLM router doesn't support Cursor. Claude Code, Codex and OpenCode can be routed.",
  /**
   * Under a coding agent's name, where it runs (user 2026-12-07): one the CLI connected from someone's machine
   * (`isHarness`), or the user's own agent for coding sessions in Nasiko's sandbox (`isSessionAgent`).
   */
  codingHarness: 'Coding harness · your machine',
  codingSessions: 'Coding sessions · in Nasiko',
  readingRouting: 'Reading routing…',
  couldntRead: 'Couldn’t read routing',
  retry: 'Retry',
  noAgents: 'You don’t own any agents yet',
  // Says why shared agents are missing (user feedback, 2026-11-18: "All 0" beside Home's "6 of 6
  // running" read as a contradiction). Not who pays for them: that is the payer's call (payer.rs).
  noAgentsText:
    'Only agents you own are listed here. Agents shared with you, like the workspace agents on Home, are not.',
  toAgents: 'Go to Agents',
  noneInFilter: 'No agents match this filter',
  noneInFilterText: 'None of your agents has this kind of routing.',
  noneShared: 'No agents are shared with you',
  noneSharedText: 'An agent someone shares with you shows here, with your choice of config for it.',
  updatedMarker: (at: string, by: string) => `Updated ${at} · applies by about ${by}`,
  spendNone: 'No routed calls',
  spendFailed: 'Spend unavailable',
  unpricedMark: '*',
  unpricedNote: '* includes calls with no price (counted as $0)',
  partialNote: 'This list may be partial.',
  droppedNote: (n: string) => `${n} calls from deleted or other agents not shown.`,

  // Several agents at once
  selectAll: 'Select all agents on this page',
  selectAgent: (name: string) => `Select ${name}`,
  bulkLabel: 'Selected agents',
  bulkCount: (n: number) => `${n} ${n === 1 ? 'agent' : 'agents'} selected`,
  bulkPick: 'Set config',
  bulkPlaceholder: 'Choose a config',
  bulkDefault: 'Follow my default',
  bulkApply: (n: number) => `Apply to ${n} ${n === 1 ? 'agent' : 'agents'}`,
  bulkClear: 'Clear',
  bulkNote:
    'All of them change, or none does. An override on an agent of yours is removed; for a shared agent it sets your own choice.',
  bulkSaved: (n: number, config: string) =>
    `${config} set for ${n} ${n === 1 ? 'agent' : 'agents'}.`,
  bulkSavedDefault: (n: number) =>
    `${n} ${n === 1 ? 'agent now follows' : 'agents now follow'} your default.`,

  // Sources and badges
  source: {
    attached: 'Own config',
    default: 'Your default',
    ownerDefault: 'Owner’s default',
    none: 'Not set up',
  },
  defaultBadge: 'Default',
  yourKey: (name: string) => `Your key · ${name}`,
  platformKey: 'Platform key',
  providedKey: 'Provided by your organization',

  // Routing sentence (plan §4.7)
  overridden: (model: string) => `Overridden to ${model} (agent) · tiers and fallbacks off`,
  pinnedConfig: (model: string) => `Pinned to ${model} (config) · tiers and fallbacks off`,
  tiered: (models: string, fallbacks: string) => `Picked by difficulty: ${models} · ${fallbacks}`,
  tieredShort: (n: number) => `Picked by difficulty · ${n} models`,
  single: (provider: string, model: string, fallbacks: string) =>
    `${provider} · ${model} · ${fallbacks}`,
  noConfig: 'Not set up: the model the agent asks for, platform key',
  provided: (provider: string, model: string) =>
    `Provided by your organization: ${provider} · ${model}`,
  fallsBack: (n: number) =>
    n === 0 ? 'no fallbacks' : n === 1 ? 'falls back to 1 model' : `falls back to ${n} models`,

  // Your configs
  configsTitle: 'Your configs',
  configsSub:
    'A config is a model, the key that pays for it and what to try if a call fails. Agents without one of their own use your default.',
  editDefault: 'Edit default config',
  newConfig: 'New config',
  setADefault: 'Set a default',
  noConfigs: 'No configs yet',
  noConfigsText:
    'Until you add one, every agent uses the platform key and the model each request names.',
  createFirst: 'Create your first config',
  usedBy: (n: string) => `Used by ${n}`,
  configActions: (name: string) => `Actions for ${name}`,
  edit: 'Edit',
  setDefault: 'Set as default',
  removeDefault: 'Remove default',
  duplicate: 'Duplicate',
  delete: 'Delete',
  cliEquivalent: 'CLI equivalent',
  cliTiered: 'Tier models can’t be set from the CLI yet.',
  cliNoModel: 'This config has no model, so the CLI can’t create it yet.',
  copyCli: 'Copy CLI command',
  // The routing sheet's CLI block (user request 2026-11-13): both commands, and what a change reaches.
  cliAttachLabel: 'To attach a config from the CLI:',
  cliDetachLabel: 'To detach it (back to your default config):',
  copyCliAttach: 'Copy the attach command',
  copyCliDetach: 'Copy the detach command',
  cliAppliesTo: (seconds: number) =>
    `Attaching or detaching applies to all of this agent's sessions, existing and new: its next model call uses it, within about ${seconds} seconds.`,

  paidYourKey: 'Your key',

  // Needs you
  needs: {
    title: (n: number) => `Needs you · ${n}`,
    unusedTitle: (provider: string) => `${provider} is connected, but nothing uses it yet`,
    unusedText: (when: string) =>
      `You added it ${when}. A provider does nothing until a config uses one of its models.`,
    dismiss: 'Dismiss',
    noToolsTitle: (agent: string) => `${agent} is on a model that can’t use tools`,
    noToolsText: (model: string) =>
      `${model} can’t call tools. Any tool the agent calls fails until it uses another model.`,
    pricesTitle: (provider: string) => `${provider} prices are out of date`,
    pricesStale: (when: string) =>
      `The last price update failed, so costs use prices from ${when}. Calls still work; spend may be slightly off until the next update, within a day.`,
    pricesNone:
      'The price update failed and there are no earlier prices, so this provider’s costs are estimates until the next update, within a day.',
    seeProvider: 'See provider',
  },

  // Models
  modelsTitle: 'Models you can use',
  modelsSub:
    'Every model your configs can name, across providers. Prices are in US dollars per 1 million tokens.',
  modelsProviderFilter: 'Filter models by provider',
  modelsToolsOnly: 'Can use tools',
  modelsSearch: 'Search models',
  modelsInput: 'Input price',
  modelsOutput: 'Output price',
  modelsTools: 'Tools',
  modelsToolsYes: 'Yes',
  modelsToolsUnknown: 'Not stated',
  modelsNoTools: 'Can’t use tools',
  modelsNoPrice: 'No confirmed price · cost not tracked',
  modelsUse: 'Use in a config',
  modelsNone: 'No models match',
  modelsNoneText: 'Try another name, or clear the filters.',
  modelsShowing: (shown: number, total: number) => `Showing ${shown} of ${total}.`,
  modelsShowAll: (n: number) => `Show all ${n}`,
  modelsShowFewer: 'Show fewer',

  // Providers
  providersPageTitle: 'Model providers',
  providersPageSub:
    'Where calls can go. Connect a provider, then use one of its models in a config on the LLM router.',
  providersLoading: 'Loading model providers',
  providersTitle: 'Providers',
  providersSummary: (providers: number, models: number, attention: number) =>
    `${providers} ${providers === 1 ? 'provider' : 'providers'} · ${models} ${models === 1 ? 'model' : 'models'} you can use${attention ? ` · ${attention} ${attention === 1 ? 'needs' : 'need'} you` : ''}`,
  noProvidersTitle: 'You haven’t added a provider yet',
  noProvidersText:
    'Add Together AI, Fireworks, Novita, Mistral, Azure OpenAI, AWS Bedrock or your own endpoint to use its models in a config. Calls to it spend the key you save with it.',
  noProvidersAdd: 'Add your first provider',
  managedTitle: 'All providers',
  managedNote:
    'Every provider your members added, to rename, sync or delete. You can manage them, not route your configs through them.',
  managedEmpty: 'No member has added a provider yet.',
  managedColProvider: 'Provider',
  managedColOwner: 'Added by',
  managedColActions: 'Actions',
  managedOwnerUnknown: 'Unknown',
  managedEdit: (name: string) => `Edit ${name}`,
  groups: {
    yours: 'Yours',
    yoursNote: 'Only you can use these. Every call spends the key you saved.',
    shared: 'Shared among superusers',
    sharedNote: 'Added by another superuser. Superusers share theirs with each other.',
    sharedWithYou: 'Shared with you',
    sharedWithYouNote: 'Added by a superuser.',
    builtIn: 'Included with Nasiko',
    builtInNote: 'Ready for everyone. Calls use the platform key, or a key you save.',
  },
  providerModels: (models: number, unpriced: number) =>
    `${models} ${models === 1 ? 'model' : 'models'}${unpriced ? ` · ${unpriced} with no price` : ''}`,
  notUsedBadge: 'Not used yet',
  factConnection: 'Connection',
  factModels: 'Model list',
  factPrices: 'Prices',
  needsAttention: 'Needs attention',
  connection: (host: string, keySaved: boolean) =>
    `${host} · ${keySaved ? 'key saved' : 'no key saved'}`,
  unpricedModels: (n: number) =>
    `${n} ${n === 1 ? 'model has' : 'models have'} no confirmed price.`,
  unpricedWhy:
    'A price is what lets a call’s cost show in spend and count toward a budget. Without one the cost isn’t tracked, and a provider that needs a confirmed price refuses the call.',
  cpReadyUnpriced: (n: number) => (n === 1 ? 'has no confirmed price' : 'have no confirmed price'),
  notUsedYetProvider: 'Not used by any of your configs yet.',
  colProvider: 'Provider',
  colModels: 'Models',
  colPrice: 'In / out per 1M',
  noPrice: 'no price',
  /** Marks a speech model (speech-to-text or text-to-speech) in a provider's model list. */
  voice: 'voice',
  /** What a speech model's price is per, by the API's `price_unit`. */
  priceUnit: { audio_minute: 'audio min', '1m_characters': '1M chars' } as Record<string, string>,
  noModels: 'No models listed yet',
  registryTitle: 'Models used when a config picks by difficulty',
  registryWayOut: 'Workspace admins change these with nasiko model-registry set.',
  registryEmpty: 'None set',
  tierLabels: ['Hard requests', 'Everyday requests', 'Quick requests'] as const,
  catalogFailed: 'Couldn’t load the model list',
  customProviders: 'Custom providers',
  addCustom: 'Add a provider',
  sync: {
    never: 'Not read yet',
    syncing: 'Refreshing…',
    synced: (when: string) => `Refreshed ${when}`,
    failed: (err: string) => `Refresh failed: ${err}`,
  },
  prices: {
    never: 'Not checked yet',
    updated: (when: string, models: number | null | undefined) =>
      `Updated ${when}${models == null ? '' : ` · ${models} ${models === 1 ? 'model' : 'models'}`}`,
    failedStale: (err: string, when: string) => `Update failed: ${err}. Using prices from ${when}.`,
    failedNone: (err: string) => `Update failed: ${err}. Costs for this provider are estimates.`,
  },
  noTools: 'Can’t use tools',
  noToolsWarn: 'This model can’t call tools. Agents that use tools will fail on it.',
  cpReadyTitle: (name: string) => `${name} is ready`,
  cpReadyModels: (n: number) => (n === 1 ? 'model listed' : 'models listed'),
  cpReadyNone: 'No models listed yet. They appear when the model list next refreshes.',
  cpReadyNext: 'Next: put it to use',
  cpReadyNextText: 'A provider does nothing until a config uses one of its models.',
  cpReadyUse: 'Create a config with it',
  cpPresets: 'Provider',
  cpPresetOther: 'Other',
  cpPresetsHint:
    'Picking one fills in its details; Other takes your own endpoint. “Prices checked” means the router calls a model only once its price is confirmed.',
  cpKeyHint: 'Stored encrypted and never shown again.',
  cpDefaultModelHint: 'Optional. With one set, Test also tries a chat call on it.',
  cpTileNotes: {
    priced: 'Prices checked',
    'azure-openai': 'Your Azure resource',
    'bedrock-converse': 'With a Bedrock API key',
    openai: 'Any OpenAI-compatible endpoint',
  },
  cpPrivateNeedsSuperuser: 'A private or local address needs a superuser.',
  cpFilled: 'Filled in for you',
  cpChangeFilled: 'Change name or address',
  syncNow: 'Refresh models',
  syncDone: (name: string, n: number) => `Refreshed ${name}: ${n} models.`,
  keySaved: 'Key saved',

  // Config editor
  editorNew: 'New config',
  editorDescription: 'A model, a key and a fallback that your agents can share.',
  editorEdit: (name: string) => `Edit ${name}`,
  editorDuplicate: (name: string) => `Duplicate of ${name}`,
  fieldName: 'Name',
  fieldNamePlaceholder: 'e.g. Team default',
  fieldProvider: 'Provider',
  fieldModel: 'Which model?',
  modelPlaceholder: 'Pick or type a model',
  tierPlaceholder: 'Optional, else the model above',
  modelHint: 'Choose a model, or set one by difficulty under More options.',
  modelHintTiers: 'With models set by difficulty, this one is the fallback.',
  fieldKey: 'Who pays?',
  keyUseSaved: 'Use a saved key',
  keyAdd: 'Add a key',
  keyPlatform: 'Platform key',
  keyPlatformDesc: 'Billed to the workspace. Nothing to set up.',
  keyProviderDesc: 'The key saved with this provider.',
  keySavedDesc: 'One of the keys you saved earlier.',
  keyAddDesc: 'Paste a new key. It is saved with this config.',
  keyProvider: (provider: string) => `${provider}’s key`,
  providersKey: 'Provider’s key',
  savedWith: (provider: string) => `saved with ${provider}`,
  modelPrice: (input: string, output: string) => `${input} in / ${output} out per 1M tokens`,
  modelCanUseTools: 'can use tools',
  noSavedKeys: 'No saved keys yet',
  secretsFailed: 'Couldn’t load your saved keys. You can still add a key or use the platform key.',
  secretName: 'Secret name',
  secretNameHint: 'Uppercase letters, digits and _ only.',
  secretNamePlaceholder: 'OPENAI_API_KEY',
  keyValue: 'API key',
  keyValuePlaceholder: 'Paste the API key',
  keyReplaces: (name: string) =>
    `Replaces the saved key ${name} for every config and agent that uses it.`,
  keyContainers: 'Saved keys are also available to all your agents’ containers.',
  tierSection: 'Pick a model by difficulty (optional)',
  fallbacksSection: 'If the call fails, try',
  fallbacksHint: 'Optional. Each is tried in order.',
  addFallback: 'Add fallback',
  fallbackPlaceholder: 'provider/model, or a model on the same provider',
  moveUp: (e: string) => `Move ${e} up`,
  moveDown: (e: string) => `Move ${e} down`,
  removeFallback: (e: string) => `Remove ${e}`,
  movedTo: (e: string, pos: number) => `${e} moved to position ${pos}`,
  platformKeyFallback: (provider: string) =>
    `uses the platform key, if the platform has one for ${provider}`,
  notInCatalog: 'Not in this provider’s model list',
  advanced: 'More options',
  temperature: 'Temperature',
  temperaturePlaceholder: 'e.g. 0.7',
  maxTokens: 'Max tokens',
  maxTokensPlaceholder: 'e.g. 4096',
  pinModel: 'Pin model',
  pinModelHint: 'A pinned model turns tier routing and fallbacks off.',
  pinModelRequired: 'Choose the model to pin.',
  cantClear:
    'Open Runtime can’t clear this field yet. Duplicate without this field, or use the CLI.',
  duplicateWithout: 'Duplicate without this field',
  missingKey: (name: string) => `Saved key ${name} not found: add it again`,
  providerGone: 'Provider no longer registered',
  useAsDefault: 'Use as my default',
  useAsDefaultHint: 'Agents without a config of their own will use it.',
  affects: (n: string) => `Affects ${n} of your agents.`,
  affectsDeleteDefault: (n: string) =>
    `Affects ${n} of your agents: they’ll use no config (the platform key and the request’s model).`,
  timing: `Changes apply normally within ${CONFIG_CACHE_SECONDS} seconds; ongoing conversations may keep their current model for up to an hour.`,
  save: 'Save',
  saving: 'Saving…',
  cancel: 'Cancel',
  done: 'Done',
  changedElsewhere: 'Changed elsewhere.',
  reload: 'Reload',
  loadingChoices: 'Loading…',
  notUsedYet: 'Not used by any agent yet.',
  attachAction: 'Attach to an agent',
  duplicateSaved: (n: string) => `Used by 0. The original is used by ${n} agents.`,
  keyMaybeSaved: 'The key may have been saved; the config wasn’t.',
  saved: (name: string) => `Saved ${name}.`,
  required: 'Required.',

  // Delete
  deleteTitle: (name: string) => `Delete ${name}?`,
  deleteBody: 'This can’t be undone here.',
  deleteInUse: (n: string) =>
    `This config is attached to ${n} agents. Change their routing first, then delete it.`,
  deleted: (name: string) => `Deleted ${name}.`,

  // Agent routing sheet
  routingTitle: (name: string) => `Change routing · ${name}`,
  saveBeforeStepping: 'Save or discard your changes first',
  routeWith: 'Route this agent with',
  useMyDefault: 'Use my default',
  useOwnersDefault: 'Use the owner’s default',
  useAConfig: 'Use a config',
  chooseConfig: 'Choose a config',
  overrideSection: 'Override',
  overrideModel: 'Override model',
  overridePlaceholder: 'Model to use for every call',
  removeOverride: 'Remove override',
  overrideWarning: 'Switching config removes this agent’s override.',
  keepOverride: 'Keep the override (re-added after the switch)',
  keepNotOffered: (model: string, provider: string) => `${model} isn’t offered by ${provider}`,
  keepAnyProvider: 'Applies to the provider each request names.',
  cantSeeOwnerConfigs: 'You can’t see this owner’s configs.',
  checkHint: (by: string) =>
    `To check, start a new conversation after ${by}: ongoing ones may keep the old model.`,
  cantConfirm: 'This page can’t confirm routed calls yet.',
  seeSessions: 'See its sessions',
  savedPlan: (name: string) => `Routing saved for ${name}.`,
  partialOverride: (model: string) =>
    `Config attached. The override wasn’t restored: ${model} is no longer pinned.`,
  partialOverrideDefault: (model: string) =>
    `Now on the default. The override wasn’t restored: ${model} is no longer pinned.`,
  pinAgain: 'Pin again',
  midwayFailed: (saved: string) => `Only part of the change was saved: ${saved}.`,
  stepAttach: 'the config was attached',
  stepDetach: 'the agent now uses the default',
  stepPin: 'the override was set',
  stepUnpin: 'the override was removed',
  nothingSaved: 'Nothing was saved.',
  cardTitle: 'LLM routing',
  cardOpenRouter: 'Open LLM router',
  labelSource: 'Source',
  labelProvider: 'Provider',
  labelModel: 'Model',
  labelKey: 'Key',
  labelFallbacks: 'Fallbacks',
  labelOverride: 'Override',
  none: 'Not set',

  // Custom provider sheet
  cpNew: 'Add a provider',
  cpDescription: (shared: boolean) =>
    shared
      ? 'Connect a model provider. You and other superusers can use it, so the platform’s own agents can too. Every call spends the key you save here.'
      : 'Connect a model provider. Only you can use it, and every call spends the key you save here.',
  cpEdit: (name: string) => `Edit ${name}`,
  cpName: 'Name',
  cpNamePlaceholder: 'e.g. my-vllm',
  cpKind: 'Endpoint type',
  cpKinds: {
    openai: 'OpenAI-compatible',
    'azure-openai': 'Azure OpenAI',
    'bedrock-converse': 'AWS Bedrock',
  },
  cpKindHint: {
    openai: 'Speaks the OpenAI chat completions format.',
    'azure-openai':
      'An Azure OpenAI resource. Open Runtime adds the deployment path and api-version.',
    'bedrock-converse': 'Bedrock Runtime’s Converse API, with a Bedrock API key.',
  },
  cpKindLocked: 'The endpoint type can’t change after registering. Add a new provider instead.',
  cpBaseUrl: 'Base URL',
  cpBaseUrlHint: {
    openai: 'The part before /chat/completions.',
    'azure-openai': 'The resource host only, e.g. https://<resource>.openai.azure.com.',
    'bedrock-converse': 'The region’s Bedrock Runtime endpoint.',
  },
  cpApiVersion: 'API version',
  cpBaseUrlBad: 'Use an http:// or https:// URL.',
  cpKey: 'API key',
  cpKeyKeep: 'Leave empty to keep the saved key.',
  cpKeyAgain: 'Changing the URL needs the key again.',
  cpKeyNewHost: 'New host: enter the key again. The saved key isn’t sent to a different host.',
  cpDefaultModel: 'Default model',
  cpDefaultModelPlaceholder: 'e.g. llama-3.1-70b-instruct',
  cpSavedNoModel: (name: string) =>
    `Saved ${name}, but its default model wasn’t set. Edit the provider to set it.`,
  cpSync: 'Keep the model list up to date',
  cpTest: 'Test connection',
  cpTesting: 'Testing…',
  cpTestNeedsKey: 'Enter the key to test.',
  cpTestOk: (n: number) => `Chat ok · ${n} models found`,
  cpTestModels: (n: number) => `${n} models found (chat not tested: no default model)`,
  // The server lists every user's configs on this provider (custom_providers.rs delete), not only the viewer's.
  cpDeleteRefs: (names: string) =>
    `Still used by: ${names}. Some may belong to other users; their owners must repoint them first.`,

  // Errors (errors.ts builds the entries)
  errUnmapped: (text: string, status: number) => `Open Runtime said: ${text} (HTTP ${status})`,
  errDown: 'Open Runtime isn’t answering.',
  errDownFix: 'Check that nasiko-server is running, then retry.',
} as const

/** Retired forms a copy test bans from this page (plan §2). */
export const RETIRED = [
  'effective routing',
  'will use the platform key',
  'Pinned to <model> (agent override)',
  'Ask Orchestrator',
] as const
