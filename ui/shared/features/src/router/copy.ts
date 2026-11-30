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
      detail: 'The agent’s attached config, else your default, else none.',
    },
    {
      title: 'A model is picked',
      detail:
        'An override or a pin wins; then a tier per request if the config has tier models, else its model.',
    },
    { title: 'The provider is called', detail: 'With your saved key, or the platform key.' },
    { title: 'Fallbacks if it fails', detail: 'Each fallback model is tried in order.' },
  ],
  howClose: 'Hide how routing works',
  howShowDefaults: 'Show them',
  howCounts: (onDefault: string, total: string, name?: string) =>
    `${onDefault} of your ${total} agents use your default${name ? `, ${name}` : ''}.`,
  configuredNote:
    'Configured routing. Calls in flight may use the previous routing for up to an hour.',
  anchors: { agents: 'Agents', configs: 'Configs', budgets: 'Budgets', providers: 'Providers' },
  anchorsLabel: 'Sections',

  // Summary strip
  summaryLabel: 'Filter agents by routing',
  atLeast: (n: number) => `at least ${n}`,
  summaryAgents: (n: string) => `${n} agents`,
  summaryDefault: (n: string, detail: string | null) =>
    `${n} on your default${detail ? ` (${detail})` : ''}`,
  summaryAttached: (n: string) => `${n} attached`,
  defaultDetail: (provider: string, yourKey: boolean) =>
    `${provider}, ${yourKey ? 'your key' : 'platform key'}`,
  filterNames: { attached: 'Attached', default: 'Your default', none: 'No config' },
  summaryNone: (n: string) => `${n} no config (platform key)`,
  filterAll: 'All',
  kpiNoDefault: 'No default config',
  kpiAttachedNote: 'A config of their own',
  kpiNoneNote: 'Platform key',
  foldedTitle: (n: string) => `${n} agents on your default`,
  foldedTitleMore: (n: string) => `${n} more on your default`,
  foldedDetail: (config: string, key: string) => `${config} · ${key}`,
  foldedShow: (n: string) => `Show all ${n}`,
  foldedHide: 'Hide',
  foldedSpend: (money: string, calls: string) => `${money} · ${calls} calls in 30 days`,
  searchAgents: 'Search agents',
  searchNone: (q: string) => `No agents match “${q}”`,
  searchNoneText: 'Try another name.',

  // Your agents
  agentsTitle: 'Your agents',
  colAgent: 'Agent',
  colSource: 'Source',
  colRouting: 'Routing',
  colKey: 'Key',
  colSpend: `Spend (${SPEND_DAYS} d, router)`,
  spendTip: `Metered by the router for the last ${SPEND_DAYS} days, calls billed to you. Calls billed to someone else don’t show here.`,
  colActions: 'Actions',
  changeRouting: 'Change routing',
  /** Beside a disabled Change routing on a Cursor agent (the CLI's `llm-config attach` refuses it the same way). */
  routingUnsupported:
    "The LLM router doesn't support Cursor. Claude Code, Codex and OpenCode can be routed.",
  codingHarness: 'Coding harness',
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
  updatedMarker: (at: string, by: string) => `Updated ${at} · applies by about ${by}`,
  spendValue: (money: string, calls: string) => `${money} · ${calls} calls`,
  spendNone: 'No routed calls',
  spendFailed: 'Spend unavailable',
  unpricedMark: '*',
  unpricedNote: '* includes calls with no price (counted as $0)',
  partialNote: 'This list may be partial.',
  droppedNote: (n: string) => `${n} calls from deleted or other agents not shown.`,

  // Sources and badges
  source: {
    attached: 'Attached',
    default: 'Your default',
    ownerDefault: 'Owner’s default',
    none: 'No config',
  },
  defaultBadge: 'Default',
  customBadge: 'Custom',
  yourKey: (name: string) => `Your key · ${name}`,
  platformKey: 'Platform key',

  // Routing sentence (plan §4.7)
  overridden: (model: string) => `Overridden to ${model} (agent) · tiers and fallbacks off`,
  pinnedConfig: (model: string) => `Pinned to ${model} (config) · tiers and fallbacks off`,
  tiered: (models: string, fallbacks: string) => `Tiered: ${models} · ${fallbacks}`,
  tieredShort: (n: number) => `Tiered · ${n} models`,
  single: (provider: string, model: string, fallbacks: string) =>
    `${provider} · ${model} · ${fallbacks}`,
  noConfig: 'No config: the request’s model, platform key',
  fallsBack: (n: number) =>
    n === 0 ? 'no fallbacks' : n === 1 ? 'falls back to 1 model' : `falls back to ${n} models`,

  // Your configs
  configsTitle: 'Your configs',
  configsCount: (n: number) => `${n} ${n === 1 ? 'config' : 'configs'}`,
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

  // Providers
  providersTitle: 'Providers',
  providersCount: (n: number) => `${n} ${n === 1 ? 'provider' : 'providers'}`,
  colProvider: 'Provider',
  colModels: 'Models',
  colPrice: 'In / out per 1M',
  noPrice: 'no price',
  noModels: 'No models synced',
  notRoutable: (p: string) =>
    `The router can’t call ${p}: it isn’t built in or a registered custom provider.`,
  registryTitle: 'Models the router picks per tier',
  registryWayOut: 'Superusers change these with nasiko model-registry set.',
  registryEmpty: 'No tier models set',
  tierLabels: ['Advanced reasoning', 'Balanced', 'Fast responses'] as const,
  catalogFailed: 'Couldn’t load the provider catalog',
  customProviders: 'Custom providers',
  noCustom: 'No custom providers',
  addCustom: 'Add custom provider',
  sync: {
    never: 'Never synced',
    syncing: 'Syncing…',
    synced: (when: string) => `Synced ${when}`,
    failed: (err: string) => `Sync failed: ${err}`,
  },
  prices: {
    never: 'Prices not checked yet',
    updated: (when: string, models: number | null | undefined) =>
      `Prices updated ${when}${models == null ? '' : ` · ${models} ${models === 1 ? 'model' : 'models'}`}`,
    failedStale: (err: string, when: string) =>
      `Price update failed: ${err}. Using prices from ${when}.`,
    failedNone: (err: string) =>
      `Price update failed: ${err}. Costs for this provider are estimates.`,
  },
  hiddenModels: (shown: number, hidden: number) =>
    `Showing ${shown} of ${shown + hidden} models. ${hidden} ${hidden === 1 ? 'has' : 'have'} no verified price, so the router won’t use ${hidden === 1 ? 'it' : 'them'}.`,
  noTools: 'no tools',
  noToolsWarn: 'This model can’t call tools. Agents that use tools will fail on it.',
  notOffered:
    'Not in the catalog. This provider hides models without a verified price, and calls to those are refused.',
  cpPresets: 'Provider',
  cpPresetOther: 'Other',
  cpPresetsHint: 'Pick one to fill in its details, or choose Other to enter your own endpoint.',
  syncNow: 'Sync models',
  syncDone: (name: string, n: number) => `Synced ${name}: ${n} models.`,
  keySaved: 'Key saved',

  // Config editor
  editorNew: 'New config',
  editorDescription: 'A provider, model and key your agents can share.',
  editorEdit: (name: string) => `Edit ${name}`,
  editorDuplicate: (name: string) => `Duplicate of ${name}`,
  fieldName: 'Name',
  fieldNamePlaceholder: 'e.g. Team default',
  fieldProvider: 'Provider',
  fieldModel: 'Model',
  modelPlaceholder: 'Pick or type a model',
  tierPlaceholder: 'Optional, else the model above',
  modelHint: 'Required unless you set a tier model; with tiers it is the fallback model.',
  fieldKey: 'Key',
  keyUseSaved: 'Use a saved key',
  keyAdd: 'Add a key',
  keyPlatform: 'Platform key',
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
  tierSection: 'Tier models (optional)',
  fallbacksSection: 'Fallbacks',
  addFallback: 'Add fallback',
  fallbackPlaceholder: 'provider/model, or a model on the same provider',
  moveUp: (e: string) => `Move ${e} up`,
  moveDown: (e: string) => `Move ${e} down`,
  removeFallback: (e: string) => `Remove ${e}`,
  movedTo: (e: string, pos: number) => `${e} moved to position ${pos}`,
  platformKeyFallback: (provider: string) =>
    `uses the platform key, if the platform has one for ${provider}`,
  notInCatalog: 'Not in the catalog',
  advanced: 'Advanced',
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
  cpNew: 'Add custom provider',
  cpDescription: (shared: boolean) =>
    shared
      ? 'An endpoint the router can call, for your configs and other superusers’, so the platform’s own agents can use it.'
      : 'An endpoint the router can call, for your own configs only. No one else sees it or spends its key.',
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
  cpKeyNewHost: 'New host: enter the key again. The saved key isn’t sent to a different host.',
  cpDefaultModel: 'Default model',
  cpDefaultModelPlaceholder: 'e.g. llama-3.1-70b-instruct',
  cpSavedNoModel: (name: string) =>
    `Saved ${name}, but its default model wasn’t set. Edit the provider to set it.`,
  cpSync: 'Sync the model catalog',
  cpTest: 'Test',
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
