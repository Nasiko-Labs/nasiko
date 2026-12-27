// The one linter (plan §2.5, §8 Phase 4). `npm run lint` runs it with --max-warnings 0.
import js from '@eslint/js'
import eslintReact from '@eslint-react/eslint-plugin'
import jsxA11y from 'eslint-plugin-jsx-a11y'
import reactHooks from 'eslint-plugin-react-hooks'
import reactRefresh from 'eslint-plugin-react-refresh'
import globals from 'globals'
import { existsSync, readdirSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import tseslint from 'typescript-eslint'

/**
 * Each feature's public modules: what another feature may import from it. Anything else is internal.
 * Add a module here in the PR that first needs it from outside, so the shared surface stays visible.
 */
const PUBLIC = {
  agents: [
    'api',
    // The Harnesses page's Token optimization switch names itself as the agent's does.
    'copy',
    'types',
    'format',
    'normalize',
    'status',
    'components/AgentCard',
    'components/AgentLink',
    'components/bits',
    'components/dialogs',
    'tuning',
  ],
  chat: [
    'components/OpenChatLink',
    'components/Markdown',
    'components/RequestCard',
    'api',
    // The Overview's canvas chat box hands its question to a new routed chat as that chat's draft.
    'drafts',
    'identity',
    'rememberTarget',
    'types',
    'waiting',
    // The harness session ledger maps recorded tool calls (plans/feat-agent-centric.md eng PUBLIC adds for PR1b) and
    // finds its chat past the rail's loaded pages.
    'recorded',
    'sessionLookup',
    // Home's try-a-run card sends one real turn to the agent it offers.
    'runOnce',
    // The Overview's recent chats name a coding session for its harness from the catalog, as the rail does.
    'coding/api',
    // Code (features/code), coding sessions' one home: it starts sessions with Chat's start flow, shows their state and
    // repository as the chat header does, renders a session's conversation as Chat renders it, and speaks through
    // Chat's one live region.
    'coding/start',
    'coding/session',
    'CodingConversation',
    'components/StatusAnnouncer',
    'announce',
    // A coding session's Suspend and Delete, the same calls and words in Code's lists as in the workspace header.
    'coding/actions',
    // Code's list status: a session's pending approvals and this tab's running turns.
    'coding/signals',
    // Code's rail draws its rows as Chat's rail does.
    'components/turnStyles',
    // Code's launcher is Chat's query box.
    'components/Composer',
    // Code's Files panel: the files a session's turns changed, and whether a turn runs there now.
    'coding/changes',
  ],
  // Code: the shell's `_app` layout runs its nav rule; Home's card, Coding harnesses' button and the starting guide's
  // link show only while it does (`useCodeHarnesses`).
  code: ['nav'],
  // The onboarding guide's Coding harnesses step shows the CLI installer the CLI guide does.
  // Every guide that hands out the CLI connects it to this server first (`commands`).
  cli: ['copy', 'commands'],
  deploy: [
    'AgentBuildsTab',
    'components/DeployAgentButton',
    'components/BuildToasts',
    // The Marketplace install panel shows build logs with the same renderer as the Builds tab.
    'components/BuildLogView',
    'copy',
    'follower',
    // The onboarding guide's Bring an agent step hosts the Deploy tabs themselves.
    'UploadTab',
    'GithubTab',
    'RegistryTab',
    'search',
    // Its prebuilt deploys show progress as the Registry tab's import does: stage icons and clock (NAS-1450).
    'components/StageList',
    // The guide follows the deploys its own tabs start, from the same in-flight state they show (NAS-1450).
    'uploads',
    'steps',
    // The agent hub's deploy markers (plans/feat-agent-centric.md eng): the agent's builds read and its record type.
    'api',
    'types',
    // An external agent's page offers Sync, its credential and its connection settings as the Deploy tab does.
    'components/ExternalConnection',
    // Evals reads sessions' repositories through GitHub, and connects it the way the GitHub tab does.
    'github',
  ],
  // Flows (plans/feat-flows.md): the call model and its duration format (the flow narrative), and "Open flow" (F19).
  // The agent hub's Flows list reads the list query (plans/feat-agent-centric.md eng PUBLIC adds).
  flows: ['calls', 'precision', 'components/OpenFlowLink', 'paused', 'api'],
  // Monitor's note while the desktop imports coding agents.
  harnesses: [
    'types',
    'rollup',
    'copy',
    'api',
    'constants',
    'liveIndividual',
    'components/ImportNotice',
  ],
  // The agent hub (plans/feat-agent-centric.md PR1a): the agent detail's Overview hosts its timeline.
  // The home's last change links a marker on the hub inside the hub's default window (PR2b).
  hub: ['components/HubTimeline', 'events', 'search'],
  // The agent hub's Tools card counts connectors and blocked tools (plans/feat-agent-centric.md PR1c).
  mcp: [
    'components/AgentMcpTab',
    'components/SharedMcpTab',
    'api',
    // Chat's "Works with" row and reply Connect (chat/components/AgentApps.tsx) connect an app in place.
    'components/ConnectControl',
    'oauth',
    'logic',
    'types',
  ],
  narrative: ['tokenops', 'trace', 'harness', 'overview', 'flows', 'agentHub', 'home'],
  // Coding harnesses' empty state shows the guide's own harness step.
  onboarding: ['api', 'GuideCard', 'GuideHost', 'HarnessSetup', 'index', 'logic', 'types'],
  // The product tour (shared/features/src/tour): the shell's `_app` route mounts its host.
  tour: ['TourHost'],
  // Context optimization (plans/feat-context-optimization.md eng D1): its rules, copy, the trace's Optimization block
  // (M2) and the /optimization Workspace row (T7). TokenOps' own savings panel is main's (PR #28, /finops/savings).
  optimization: [
    'api',
    'copy',
    'logic',
    'types',
    'components/ContextBlock',
    // The team-name tooltip (B12), on the agent Settings tab's Token optimization title too.
    'components/Codename',
    // The Workspace footer's row, so a layer's slot rows (EE Organization policy) line up with the core's.
    'components/WorkspaceRow',
  ],
  // The agent hub rates one agent with the Overview's own rules (plans/feat-agent-centric.md eng PUBLIC adds).
  // The scoped home (PR2) keeps the Overview's Needs you, first run and Setup guide, its window and its tuning.
  overview: [
    'api',
    'copy',
    'health',
    'search',
    'tuning',
    'components/NeedsYou',
    'components/FirstRun',
    'components/SetupGuide',
    // EE's Budget burn panel draws the Overview's quiet card when nothing is spent.
    'components/Card',
  ],
  // Agents word a 503 with `unconfigured` too, so only the missing trace store reads as a missing TEMPO_URL.
  observability: [
    'StateCard',
    'tuning',
    'types',
    'spans',
    'copy',
    'sessions',
    'limiter',
    'unconfigured',
  ],
  // Budgets (plans/feat-budget-burn.md eng D1) build their sheet from the router's generic sheet parts.
  router: [
    'components/RoutingCard',
    'api',
    'types',
    'routing',
    'copy',
    'errors',
    'form',
    'focus',
    'components/bits',
    'components/SectionError',
  ],
  // Budgets (plans/feat-budget-burn.md eng D1): R-L10 + burn. Home, Needs you and the hub read budgets through these.
  budgets: [
    'api',
    'types',
    'budgets',
    'copy',
    'tuning',
    'errors',
    'components/BudgetSheet',
    'components/BudgetsSection',
    // Whether this server has budgets (F11): the router's Budgets tab, later Home and the hub.
    'availability',
    // Home's Budget burn panel (F10, B4), lazy-loaded by the home.
    'components/BudgetBurnPanel',
    // The hub's Budget section (B5), lazy-loaded by the hub.
    'components/AgentBudgetSection',
    // The session ledger's budget (B5, F9), lazy-loaded by the ledger.
    'components/SessionBurn',
    // Who reads budgets and which scopes (B6): Home and Needs you follow /budgets' viewer.
    'scope',
    'useBudgetsViewer',
    // The budget's sentence and whether it needs its reader: the hub's Needs you row (B5).
    'sentence',
    // The projection rule (§4.6): Needs you rates the viewer's own budget the way At risk ranks the rest (B4 review).
    'projection',
  ],
  // The hairline rows every Settings page is built from (EE uses them too).
  settings: ['components/SettingRow', 'components/Chosen', 'components/tileStyles'],
  // Evals' entry points: Observe › Sessions picks sessions to test, Monitor shows the Claude Code spend card.
  evals: ['EntryPoints', 'picker'],
  sessions: ['api', 'search', 'LogDrawer'],
  tokenops: [
    'api',
    'types',
    'window',
    'stats',
    'forecast',
    'optimisation',
    'csv',
    'attribution',
    'series',
    // The budget burn's Table view shares the chart panels' table shell (plans/feat-budget-burn.md F1).
    'components/ChartTable',
    // Evals' sort and filter switches (docs/superpowers/specs/2026-11-27-evals-redesign.md).
    'components/Segmented',
  ],
  // The session ledger (PR1b) shares the session pages' breadcrumb.
  trace: ['api', 'Waterfall', 'Crumbs'],
  // The Overview's setup steps ask whether any workflow exists (the list page's own query).
  workflows: ['api'],
  // The chat's composer mounts the session-mode picker for a conversation with a harness agent.
  // Code's launcher offers the harness catalog's modes before a first session, when there is no agent to ask
  // (`ModeSelector`, `logic`); the coding-session catalog types name a harness's modes (`types`).
  'session-modes': [
    'SessionModePicker',
    'nextTurn',
    'NewSessionModePicker',
    'ModeSelector',
    'logic',
    'copy',
    'types',
  ],
}

/** Raw controls outside components/ui (Phase 1 guard): shadcn primitives or shared composites instead. */
const RAW = 'button|table|details|input|select|textarea'
/** ARIA widget roles a primitive already implements. */
const ROLES =
  'tab|tablist|tabpanel|menu|menuitem|menubar|radiogroup|radio|listbox|option|switch|checkbox|combobox|dialog|grid|gridcell|tree|treeitem|table|row|cell|columnheader|rowheader'

const noRawElements = [
  {
    selector: `JSXOpeningElement[name.name=/^(${RAW})$/]`,
    message: 'Use the shadcn primitive (components/ui) or a shared composite, not a raw control.',
  },
  {
    selector: `JSXAttribute[name.name='role'][value.value=/^(${ROLES})$/]`,
    message: 'Hand-rolled ARIA widget: use the shadcn primitive that implements this role.',
  },
]

const banned = [
  // Codex's `testing-only-in-tests` and `mocks-stay-dev-only`: the test kit and the mock world reach no shipped module
  // except through the mock boot's dynamic import (app-shell's mount). Tests, mocks and fixtures turn this rule off.
  {
    selector: 'ImportDeclaration[source.value=/^@nasiko\\/(testing|mocks)(\\/|$)/]',
    message:
      'Only tests and mock code import @nasiko/testing or @nasiko/mocks (the mock boot loads mocks dynamically).',
  },
  {
    selector: "JSXAttribute[name.name='dangerouslySetInnerHTML']",
    message: 'No raw HTML: render React nodes (agent markdown goes through components/Markdown).',
  },
  {
    selector: "CallExpression[callee.name='fetch']",
    message: 'Use apiFetch/apiData (shared/data-access/src/client.ts), not bare fetch.',
  },
  {
    selector: "MemberExpression[object.name=/^(window|globalThis)$/][property.name='history']",
    message: 'Navigate with the router (useNavigate / Link), not history.*.',
  },
  {
    selector:
      "MemberExpression[object.type='MemberExpression'][object.object.type='MetaProperty'][object.property.name='env'][property.name!=/^(DEV|MODE|PROD|NASIKO_[A-Z]+_COMPILED_IN)$/]",
    message: 'Read configuration through src/lib/env.ts, not import.meta.env.',
  },
  {
    selector:
      'Literal[value=/(^|[\\s"\'`:])text-primary(?![-\\w])/], TemplateElement[value.raw=/(^|[\\s"\'`:])text-primary(?![-\\w])/]',
    message:
      'Accent-coloured text is text-primary-text (contrast on every theme), never bare text-primary.',
  },
]

/** The core (and the OSS app) never imports an edition layer: EE code must not reach an OSS build (plan §10.1). */
const NO_LAYERS = {
  group: ['@nasiko-ee/*', '@mt/*'],
  message:
    'The core never imports an edition layer; add a slot (shared/app-core/src/edition/edition.ts) instead.',
}

/** Codex's `features-below-shell`: a feature renders inside the shell and never imports it. */
const BELOW_SHELL = {
  group: ['@nasiko/app-shell', '@nasiko/app-shell/*'],
  message:
    'A feature never imports the shell (shared/app-shell); what pages share with it lives in app-core/shell.',
}

const restrictedImports = (...patterns) => [
  'error',
  {
    paths: [{ name: 'framer-motion', message: 'Import from motion/react.' }],
    patterns: [
      { group: ['@radix-ui/*'], message: 'Import from the radix-ui meta-package.' },
      NO_LAYERS,
      ...patterns,
    ],
  },
]
/** A layer's own code may import itself (`@nasiko-ee/*`) and any core module; the core still never imports it. */
const layerImports = [
  'error',
  {
    paths: [{ name: 'framer-motion', message: 'Import from motion/react.' }],
    patterns: [
      { group: ['@radix-ui/*'], message: 'Import from the radix-ui meta-package.' },
      { group: ['@mt/*'], message: 'EE never imports the multi-tenant layer (it stacks on EE).' },
    ],
  },
]

const featureRule = (name) => {
  const others = Object.keys(PUBLIC).filter((f) => f !== name)
  return {
    files: [`shared/features/src/${name}/**/*.{ts,tsx}`],
    ignores: ['**/*.test.{ts,tsx}'],
    rules: {
      'no-restricted-imports': restrictedImports(
        BELOW_SHELL,
        ...others.map((f) => ({
          regex: `^@nasiko/features/${f}/(?!(${PUBLIC[f].join('|')})$)`,
          message: `Internal to ${f}. Import one of its public modules (eslint.config.js PUBLIC.${f}) or move the code to a foundation package (shared/ui, shared/app-core).`,
        })),
      ),
    },
  }
}

const ROOT = dirname(fileURLToPath(import.meta.url))
/**
 * A layer's own lint rules: `<layer>/eslint.layer.js`, whose default export takes this file's helpers and returns
 * config objects. Found by folder, so this file names no layer and a checkout without one loads nothing.
 */
async function layerRules(helpers) {
  const rules = []
  const folders = readdirSync(ROOT, { withFileTypes: true })
    .filter(
      (entry) =>
        entry.isDirectory() && entry.name !== 'node_modules' && !entry.name.startsWith('.'),
    )
    .map((entry) => entry.name)
    .sort()
  for (const folder of folders) {
    const file = join(ROOT, folder, 'eslint.layer.js')
    if (existsSync(file)) rules.push(...(await import(pathToFileURL(file).href)).default(helpers))
  }
  return rules
}

export default tseslint.config(
  {
    ignores: [
      '**/dist/',
      'coverage/',
      'public/',
      '.claude/',
      // The design playground (plans/feat-design-playground.md §5): dev-only tooling, never shipped, and its
      // shell is raw elements by design.
      'design/',
      'ee/features/enterprise/src/genui/lang/',
      '**/routeTree.gen.ts',
      'shared/data-access/src/schema.gen.ts',
      '**/*.js',
    ],
  },
  js.configs.recommended,
  tseslint.configs.recommended,
  reactHooks.configs.flat.recommended,
  jsxA11y.flatConfigs.recommended,
  {
    files: ['**/*.{ts,tsx}'],
    languageOptions: {
      globals: globals.browser,
      parserOptions: { projectService: true, tsconfigRootDir: import.meta.dirname },
    },
    plugins: { 'react-refresh': reactRefresh, '@eslint-react': eslintReact },
    rules: {
      '@typescript-eslint/no-unused-vars': [
        'error',
        { argsIgnorePattern: '^_', varsIgnorePattern: '^_', ignoreRestSiblings: true },
      ],
      // Async code (chat streams, session sync, sign-out) is where a dropped promise hides a bug.
      '@typescript-eslint/no-floating-promises': 'error',
      '@typescript-eslint/no-misused-promises': [
        'error',
        { checksVoidReturn: { attributes: false } },
      ],
      '@typescript-eslint/await-thenable': 'error',
      '@typescript-eslint/no-non-null-assertion': 'error',
      '@eslint-react/no-array-index-key': 'error',
      'react-refresh/only-export-components': ['error', { allowConstantExport: true }],
      'no-console': ['error', { allow: ['warn', 'error'] }],
      // The global only: a local named `history` (a query result) is fine.
      'no-restricted-globals': [
        'error',
        {
          name: 'history',
          message: 'Navigate with the router (useNavigate / Link), not history.*.',
        },
      ],
      'no-restricted-imports': restrictedImports(),
      'no-restricted-syntax': ['error', ...banned, ...noRawElements],
    },
  },
  // Layers (codex's): the foundations never reach into a feature, the shell or the mocks; a feature never imports the
  // shell and only uses another feature's public modules.
  {
    files: ['shared/ui/src/**', 'shared/app-core/src/**', 'shared/data-access/src/**'],
    ignores: ['**/*.test.{ts,tsx}'],
    rules: {
      'no-restricted-imports': restrictedImports({
        group: [
          '@nasiko/features/*',
          '@nasiko/app-shell',
          '@nasiko/app-shell/*',
          '@nasiko/mocks/*',
        ],
        message:
          'A foundation (ui, app-core, data-access) never imports a feature, the shell or the mocks.',
      }),
    },
  },
  ...Object.keys(PUBLIC).map(featureRule),
  // The EE layer builds on the core: any core module (a feature's internals included) and its own `@nasiko-ee/*`.
  { files: ['ee/**/*.{ts,tsx}'], rules: { 'no-restricted-imports': layerImports } },
  // Codex's `registry-is-independent`: the registry is its own product on the shared foundations, so it never imports
  // the workspace's features, shell or mocks, nor the EE layer.
  {
    files: ['ee/registry/**/*.{ts,tsx}'],
    ignores: ['**/*.test.{ts,tsx}'],
    rules: {
      'no-restricted-imports': restrictedImports({
        group: [
          '@nasiko/features/*',
          '@nasiko/app-shell',
          '@nasiko/app-shell/*',
          '@nasiko/mocks/*',
          '@nasiko-ee/*',
        ],
        message: 'The registry composes the shared foundations only (ui, app-core, data-access).',
      }),
    },
  },
  ...(await layerRules({ restrictedImports, banned })),
  // shadcn primitives: the raw elements live here, and upstream owns their compiler-rule findings.
  {
    files: ['shared/ui/src/primitives/**'],
    rules: {
      'no-restricted-syntax': ['error', ...banned],
      'react-refresh/only-export-components': 'off',
      'react-hooks/purity': 'off',
      'react-hooks/set-state-in-effect': 'off',
      '@eslint-react/no-array-index-key': 'off',
      'jsx-a11y/click-events-have-key-events': 'off',
      'jsx-a11y/no-noninteractive-element-interactions': 'off',
      'jsx-a11y/anchor-has-content': 'off',
    },
  },
  // The two ARIA widgets shadcn has no equivalent for (plan §8 Phase 1 exceptions).
  {
    files: [
      'shared/features/src/tokenops/components/MonthHero.tsx',
      'shared/features/src/trace/Waterfall.tsx',
    ],
    rules: { 'no-restricted-syntax': ['error', ...banned, noRawElements[0]] },
  },
  // The one fetch wrapper. Streams (SSE bodies need the raw Response) go through its `fetchApi`, so they resolve
  // against the same API base.
  {
    files: ['shared/data-access/src/client.ts'],
    rules: {
      'no-restricted-syntax': [
        'error',
        ...banned.filter((b) => !b.selector.includes("'fetch'")),
        ...noRawElements,
      ],
    },
  },
  {
    files: ['shared/app-core/src/env.ts', '**/mobile/app/src/env.ts'],
    rules: { 'no-restricted-syntax': 'off' },
  },
  {
    files: ['shared/app-shell/src/routes/**', '*/*/src/routes/**', '*/*/*/src/routes/**'],
    rules: { 'react-refresh/only-export-components': 'off' },
  },
  // Tests, mocks and Node scripts: assertions and fixtures may use what app code may not.
  {
    files: [
      '**/*.test.{ts,tsx}',
      'shared/testing/src/**',
      'shared/mocks/src/**',
      '**/src/test/**',
      '**/src/mocks/**',
      '**/src/mocks.ts',
      '**/testKit.ts',
    ],
    rules: {
      '@typescript-eslint/no-non-null-assertion': 'off',
      'no-restricted-syntax': 'off',
      'no-console': 'off',
      'react-refresh/only-export-components': 'off',
      '@eslint-react/no-array-index-key': 'off',
    },
  },
  // Node scripts aren't in a tsconfig program: syntax rules only.
  { files: ['scripts/**', '*/*/scripts/**'], ...tseslint.configs.disableTypeChecked },
  {
    files: ['scripts/**', '*/*/scripts/**'],
    rules: { '@typescript-eslint/no-non-null-assertion': 'off' },
  },
  {
    files: [
      'scripts/**',
      '*/scripts/**',
      '*/*/scripts/**',
      'vite.shared.ts',
      'vitest.config.ts',
      '**/vite.config.ts',
      'shared/testing/src/live/**',
    ],
    languageOptions: { globals: globals.node },
    rules: { 'no-console': 'off', 'no-restricted-syntax': 'off' },
  },
)
