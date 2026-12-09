/**
 * The MCP seed (plans/feat-mcp.md §8): one description read by the mock (`mcp.ts`) and by `seed:live`
 * (`scripts/seed-trace-usage.ts`), so a recorded fixture's ids are the ids the mock answers with. Like `seed.ts` it
 * stays import-free, erasable-only TypeScript that Node runs directly.
 *
 * `live: false` rows exist only in the mock: the live seed has one user (the superuser), no Composio tool sync and no
 * credential encryption key, so servers owned by other people, a build in progress and a stored credential can't be
 * written there. Connector ids are `5eed000e-*`, build ids `5eed000f-*`.
 */

interface McpSeedTool {
  name: string
  description: string
}

export interface McpSeedConnector {
  n: number
  name: string
  display_name: string
  description: string
  provider: 'composio' | 'mcp_server' | 'system'
  url: string | null
  auth_type: 'none' | 'bearer' | 'basic' | 'oauth2' | 'url_param' | null
  credential_header_name: string | null
  source_kind: 'external_url' | 'uploaded_build' | 'system'
  /** `admin` is the superuser; the others are harness seed users (mock only). */
  owner: 'admin' | 'other0' | 'other1' | null
  public: boolean
  /** A user grant to the admin (on a server someone else owns) or to `other0` (on the admin's). */
  sharedWith: 'admin' | 'other0' | null
  daysAgo: number
  tools: McpSeedTool[]
  /** The tool count the server reports, where the seed lists fewer tools (or none) than it has. */
  toolCount?: number
  /** One of the platform's built-in External servers (`builtin_catalog.rs`). */
  builtin?: boolean
  /** Listed by the MCP pages only: the Overview's tools stay the seed's own (its plots and tests are sized to them). */
  catalogOnly?: boolean
  /** Uploads: the latest build. A failed one follows a successful `prior` (a failed first upload is deleted). */
  build: {
    version: string
    status: 'running' | 'failed' | 'building'
    prior: string | null
    error: string | null
  } | null
  live: boolean
}

const pad = (n: number) => String(n).padStart(12, '0')
export const mcpConnectorId = (n: number) => `5eed000e-0000-4000-8000-${pad(n)}`
export const mcpBuildId = (n: number) => `5eed000f-0000-4000-8000-${pad(n)}`

const t = (...pairs: [string, string][]): McpSeedTool[] =>
  pairs.map(([name, description]) => ({ name, description }))

const base = {
  display_name: '',
  url: null,
  auth_type: 'none',
  credential_header_name: null,
  source_kind: 'external_url',
  owner: 'admin',
  public: false,
  sharedWith: null,
  build: null,
  live: true,
} as const

const toolkit = (
  n: number,
  name: string,
  display: string,
  description: string,
  tools: McpSeedTool[],
  toolCount?: number,
) =>
  ({
    ...base,
    n,
    name,
    display_name: display,
    description,
    provider: 'composio',
    auth_type: null,
    owner: null,
    daysAgo: 30,
    tools,
    toolCount,
  }) satisfies McpSeedConnector

/**
 * What a fresh local server lists beside the seed above, so mock mode shows the same catalog: the rest of
 * `KNOWN_TOOLKITS` (`oss/server/src/seed.rs`), the built-in External servers (`oss/mcp-gateway/src/builtin_catalog.rs`,
 * owned by the superuser) and the platform's own `system` servers. Names, text and tool counts are the server's. Mock
 * only: a live server seeds these itself. Tools are not listed, only counted (`toolCount`).
 */
const SERVER_TOOLKITS: [name: string, display: string, description: string, toolCount: number][] = [
  ['airtable', 'Airtable', 'Read and write records in Airtable bases.', 28],
  ['asana', 'Asana', 'Create and manage tasks, projects, and workspaces in Asana.', 247],
  [
    'bitbucket',
    'Bitbucket',
    'Manage repositories, pull requests, and pipelines on Bitbucket.',
    124,
  ],
  ['clickup', 'Clickup', 'Manage tasks, spaces, and goals in ClickUp.', 165],
  ['confluence', 'Confluence', 'Create and manage pages, spaces, and content in Confluence.', 75],
  ['discord', 'Discord', 'Send messages, manage channels, and interact with Discord servers.', 28],
  ['dropbox', 'Dropbox', 'Upload, download, and manage files in Dropbox.', 178],
  ['gitlab', 'Gitlab', 'Manage repositories, merge requests, and CI/CD pipelines on GitLab.', 317],
  ['googlecalendar', 'Googlecalendar', 'List, create, and manage events in Google Calendar.', 50],
  ['googledrive', 'Googledrive', 'Upload, download, and manage files in Google Drive.', 105],
  ['googlesheets', 'Googlesheets', 'Read, write, and manage spreadsheets in Google Sheets.', 58],
  ['hubspot', 'Hubspot', 'Manage contacts, deals, and marketing in HubSpot.', 355],
  ['intercom', 'Intercom', 'Manage conversations, contacts, and messages in Intercom.', 138],
  ['jira', 'Jira', 'Create, update, and search Jira issues and sprints.', 172],
  ['monday', 'Monday', 'Manage boards, items, and workflows in monday.com.', 126],
  [
    'pagerduty',
    'Pagerduty',
    'Manage incidents, schedules, and escalation policies in PagerDuty.',
    368,
  ],
  ['salesforce', 'Salesforce', 'Query, create, and update records in Salesforce CRM.', 595],
  ['sentry', 'Sentry', 'Monitor errors, manage issues, and track releases in Sentry.', 212],
  ['stripe', 'Stripe', 'Manage payments, customers, and subscriptions in Stripe.', 435],
  ['trello', 'Trello', 'Manage boards, lists, and cards in Trello.', 336],
  ['zendesk', 'Zendesk', 'Create and manage support tickets in Zendesk.', 484],
]

const SERVER_EXTERNAL: [
  name: string,
  display: string,
  description: string,
  auth: 'none' | 'bearer' | 'oauth2',
  url: string,
  toolCount: number,
][] = [
  [
    'anakin',
    'Anakin External',
    'Live web data for AI agents: scrape pages and run structured data extraction.',
    'oauth2',
    'https://mcp.anakin.io/mcp',
    22,
  ],
  [
    'atlassian',
    'Atlassian External',
    'Work with Jira issues and Confluence pages from your agents.',
    'oauth2',
    'https://mcp.atlassian.com/v2/mcp',
    24,
  ],
  [
    'context7',
    'Context7 External',
    'Up-to-date, version-specific documentation and code examples for libraries and frameworks. No sign-in needed.',
    'none',
    'https://mcp.context7.com/mcp',
    2,
  ],
  [
    'deepwiki',
    'DeepWiki External',
    'Ask questions about any public GitHub repository and read its generated documentation. No sign-in needed.',
    'none',
    'https://mcp.deepwiki.com/mcp',
    3,
  ],
  [
    'exa',
    'Exa External',
    'Web search built for AI agents: search the web, find code and company information, and read pages.',
    'none',
    'https://mcp.exa.ai/mcp',
    2,
  ],
  [
    'firecrawl',
    'Firecrawl External',
    'Gives AI agents live web data: search the web (including code, government and research sources), scrape any page into clean markdown or structured data, and parse uploaded files. With your own API key it can also crawl whole sites, map all URLs on a site, interact with pages, and run multi-source research that returns structured results.',
    'bearer',
    'https://mcp.firecrawl.dev/v2/mcp',
    35,
  ],
  [
    'github',
    'GitHub External',
    'Read repositories, issues and pull requests, and search code on GitHub. Each user enters their own personal access token.',
    'bearer',
    'https://api.githubcopilot.com/mcp/',
    46,
  ],
  [
    'linear',
    'Linear External',
    'Find, create and update Linear issues, projects and comments from your agents.',
    'oauth2',
    'https://mcp.linear.app/mcp',
    90,
  ],
  [
    'neon',
    'Neon External',
    'Manage Neon Postgres projects and branches, run SQL and prepare schema migrations.',
    'oauth2',
    'https://mcp.neon.tech/mcp',
    143,
  ],
  [
    'notion',
    'Notion External',
    'Search, read and write Notion pages and databases in your workspace.',
    'oauth2',
    'https://mcp.notion.com/mcp',
    77,
  ],
  [
    'sentry',
    'Sentry External',
    'Look into Sentry issues, events and projects to find and understand production errors.',
    'oauth2',
    'https://mcp.sentry.dev/mcp',
    79,
  ],
  [
    'stripe',
    'Stripe External',
    'Manage Stripe customers, products, invoices and payments, and search the Stripe documentation.',
    'oauth2',
    'https://mcp.stripe.com',
    11,
  ],
  [
    'supabase',
    'Supabase External',
    'Manage Supabase projects, run SQL, apply migrations and inspect logs.',
    'oauth2',
    'https://mcp.supabase.com/mcp',
    37,
  ],
  [
    'tavily',
    'Tavily External',
    'Web search, page extraction and crawling tuned for AI agents.',
    'oauth2',
    'https://mcp.tavily.com/mcp',
    5,
  ],
]

/** Platform-run servers: no owner, no display name or description, served by the control plane itself. */
const SERVER_SYSTEM: [name: string, path: string, toolCount: number][] = [
  ['platform-control', '/api/mcp/servers/platform-control', 2],
  ['weave-investigate', '/api/mcp/servers/weave/investigate', 3],
  ['weave-operate', '/api/mcp/servers/weave/operate', 4],
  ['weave-optimize', '/api/mcp/servers/weave/optimize', 3],
  ['weave-signals', '/api/mcp/servers/weave/signals', 4],
  ['workspace', '/api/mcp/servers/workspace', 12],
]

const fromServer: McpSeedConnector[] = [
  ...SERVER_TOOLKITS.map(([name, display, description, toolCount], i) => ({
    ...toolkit(101 + i, name, display, description, [], toolCount),
    catalogOnly: true,
    live: false,
  })),
  ...SERVER_EXTERNAL.map(([name, display_name, description, auth_type, url, toolCount], i) => ({
    ...base,
    n: 201 + i,
    name,
    display_name,
    description,
    provider: 'mcp_server' as const,
    url,
    auth_type,
    builtin: true,
    daysAgo: 30,
    tools: [],
    toolCount,
    catalogOnly: true,
    live: false,
  })),
  ...SERVER_SYSTEM.map(([name, path, toolCount], i) => ({
    ...base,
    n: 301 + i,
    name,
    description: '',
    provider: 'system' as const,
    url: `http://127.0.0.1:8081${path}`,
    source_kind: 'system' as const,
    owner: null,
    daysAgo: 30,
    tools: [],
    toolCount,
    catalogOnly: true,
    live: false,
  })),
]

export const MCP_CONNECTORS: McpSeedConnector[] = [
  toolkit(
    1,
    'github',
    'Github',
    'Manage repositories, issues, pull requests, and code search on GitHub.',
    t(
      ['create_issue', 'Open an issue in a repository.'],
      ['list_pull_requests', 'List open pull requests.'],
      ['merge_pull_request', 'Merge a pull request.'],
      ['delete_repo', 'Delete a repository.'],
    ),
    1332,
  ),
  toolkit(
    2,
    'gmail',
    'Gmail',
    'Read, send, and manage emails in Gmail.',
    t(['send_email', 'Send an email.'], ['search_threads', 'Search mail threads.']),
    63,
  ),
  toolkit(
    3,
    'slack',
    'Slack',
    'Send messages, read channels, and manage threads in Slack.',
    t(
      ['post_message', 'Post to a channel.'],
      ['list_channels', 'List channels.'],
      ['read_thread', 'Read a thread.'],
    ),
    174,
  ),
  toolkit(
    4,
    'notion',
    'Notion',
    'Create, read, and update pages and databases in Notion.',
    t(['search_pages', 'Search pages.'], ['create_page', 'Create a page.']),
    62,
  ),
  toolkit(
    5,
    'linear',
    'Linear',
    'Manage issues, projects, and cycles in Linear.',
    t(['create_issue', 'Create an issue.'], ['update_issue', 'Update an issue.']),
    48,
  ),
  {
    ...base,
    n: 6,
    name: 'docs-search',
    display_name: 'Docs search',
    description: 'Search and read the internal documentation site.',
    provider: 'mcp_server',
    url: 'https://docs-mcp.example.com/mcp',
    sharedWith: 'other0',
    daysAgo: 14,
    tools: t(
      ['search_docs', 'Full-text search across every space.'],
      ['get_page', 'Read one page as Markdown.'],
      ['list_spaces', 'List documentation spaces.'],
      ['summarize_page', 'Summarize a page in a few sentences.'],
    ),
  },
  {
    ...base,
    n: 7,
    name: 'jira-cloud',
    display_name: 'Jira Cloud',
    description: 'Issues and sprints in Jira, signed in with your Atlassian account.',
    provider: 'mcp_server',
    url: 'https://mcp.atlassian.example.com/v1/mcp',
    auth_type: 'oauth2',
    daysAgo: 13,
    tools: t(
      ['search_issues', 'Search issues with JQL.'],
      ['create_issue', 'Create an issue.'],
      ['transition_issue', 'Move an issue to another status.'],
      ['add_comment', 'Comment on an issue.'],
      ['list_sprints', 'List sprints on a board.'],
      ['get_issue', 'Read one issue.'],
    ),
  },
  {
    ...base,
    n: 8,
    name: 'weather-api',
    display_name: 'Weather',
    description: 'Current conditions and forecasts.',
    provider: 'mcp_server',
    url: 'https://weather-mcp.example.com/mcp',
    auth_type: 'bearer',
    credential_header_name: 'X-Api-Key',
    daysAgo: 12,
    tools: t(
      ['current', 'Current conditions for a place.'],
      ['forecast', 'A 7-day forecast.'],
      ['alerts', 'Active weather alerts.'],
    ),
  },
  {
    ...base,
    n: 9,
    name: 'pdf-tools',
    display_name: 'PDF tools',
    description: 'Extract text, tables and images from PDFs.',
    provider: 'mcp_server',
    url: 'http://mcp-pdf-tools:8080/mcp',
    source_kind: 'uploaded_build',
    daysAgo: 11,
    tools: t(
      ['extract_text', 'Plain text of every page.'],
      ['extract_tables', 'Tables as CSV.'],
      ['page_count', 'How many pages a PDF has.'],
      ['split', 'Split a PDF into page ranges.'],
      ['merge', 'Merge PDFs into one.'],
    ),
    build: { version: 'v2', status: 'running', prior: null, error: null },
  },
  {
    ...base,
    n: 10,
    name: 'sql-runner',
    display_name: 'SQL runner',
    description: 'Read-only queries against the analytics warehouse.',
    provider: 'mcp_server',
    url: 'http://mcp-sql-runner:8080/mcp',
    source_kind: 'uploaded_build',
    daysAgo: 10,
    tools: t(
      ['run_query', 'Run a read-only SQL query.'],
      ['list_tables', 'List warehouse tables.'],
    ),
    build: {
      version: 'v2',
      status: 'failed',
      prior: 'v1',
      error: 'docker build failed: step 4/7 RUN pip install -r requirements.txt exited with 1',
    },
  },
  {
    ...base,
    n: 11,
    name: 'crm-sync',
    display_name: 'CRM sync',
    description: 'Accounts and contacts from the CRM.',
    provider: 'mcp_server',
    source_kind: 'uploaded_build',
    daysAgo: 0,
    tools: t(
      ['find_account', 'Look up an account.'],
      ['list_contacts', 'Contacts of an account.'],
      ['log_activity', 'Log a call or meeting.'],
    ),
    build: { version: 'v1', status: 'building', prior: null, error: null },
    live: false,
  },
  {
    ...base,
    n: 12,
    name: 'finance-ledger',
    display_name: 'Finance ledger',
    description: 'Invoices and ledger entries (finance team).',
    provider: 'mcp_server',
    url: 'https://ledger-mcp.example.com/mcp',
    auth_type: 'bearer',
    owner: 'other0',
    sharedWith: 'admin',
    daysAgo: 8,
    tools: t(
      ['list_invoices', 'Invoices in a period.'],
      ['get_invoice', 'One invoice.'],
      ['ledger_balance', 'Balance of a ledger account.'],
      ['create_journal_entry', 'Post a journal entry.'],
    ),
    live: false,
  },
  {
    ...base,
    n: 13,
    name: 'wiki-reader',
    display_name: 'Wiki reader',
    description: 'Read-only access to the team wiki.',
    provider: 'mcp_server',
    url: 'https://wiki-mcp.example.com/mcp',
    owner: 'other1',
    public: true,
    daysAgo: 7,
    tools: t(['search', 'Search the wiki.'], ['read', 'Read a page.']),
    live: false,
  },
  ...fromServer,
]

/** The admin's connections. A stored credential needs the server's encryption key, so that one is mock only. */
export const MCP_CONNECTIONS: { name: string; credential: string | null; live: boolean }[] = [
  { name: 'github', credential: null, live: true },
  { name: 'docs-search', credential: null, live: true },
  { name: 'weather-api', credential: 'wx-live-key', live: false },
]

/** `mcp_agent_connector_access` rows, by index into the live (not deleted) seed agents. */
export const MCP_ACCESS: {
  agent: number
  name: string
  enabled: boolean
  rules: Record<string, 'allow' | 'ask' | 'block'>
}[] = [
  {
    agent: 0,
    name: 'docs-search',
    enabled: true,
    rules: { get_page: 'allow', summarize_page: 'ask' },
  },
  { agent: 0, name: 'weather-api', enabled: true, rules: {} },
  { agent: 0, name: 'github', enabled: true, rules: { delete_repo: 'block' } },
  { agent: 1, name: 'docs-search', enabled: false, rules: {} },
]
