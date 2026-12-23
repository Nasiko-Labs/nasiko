pub mod api;
pub mod commands;
pub mod config;
pub mod hitl;
pub mod oci;
pub mod session_store;
pub mod skill;
pub mod tool_calls;
pub mod util;
pub mod version_prompt;
pub mod xray_doctor;

use anyhow::Result;
use clap::{Args, Subcommand};

#[derive(Subcommand)]
#[command(next_help_heading = "Create")]
pub enum AgentDevCommands {
    /// Scaffold a new agent project
    #[command(after_help = "Creates: AgentCard.json, Dockerfile, src/")]
    New {
        /// Template name (e.g., openai, claude-sdk). Omit for interactive mode.
        template: Option<String>,
        /// Project directory name
        name: Option<String>,
    },
    /// Build agent Docker image
    #[command(after_help = "Reads: Dockerfile, AgentCard.json (for image tag)")]
    Build {
        /// Agent directory
        #[arg(default_value = ".")]
        directory: String,
        /// Override image tag (default: name:version from AgentCard.json)
        #[arg(long)]
        tag: Option<String>,
        /// Target platform (e.g., linux/amd64)
        #[arg(long)]
        platform: Option<String>,
        /// Explicit version, skipping AgentCard.json and any version prompt
        #[arg(long, short = 'v')]
        version: Option<String>,
        /// Non-interactive: auto-accept the suggested version instead of prompting
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Build + run agent locally
    Run {
        #[arg(default_value = ".")]
        path: String,
        /// Override port
        #[arg(long, default_value = "8000")]
        port: u16,
    },
    /// Check an agent folder with Agent X-ray, the same rules the server runs
    #[command(
        after_help = "Prints the report the server would show, and fails when the agent cannot run on Nasiko. Never changes a file: `nasiko upload` offers Doctor's fixes."
    )]
    Validate {
        /// Agent directory
        #[arg(default_value = ".")]
        directory: String,
        /// The port the agent will be deployed on
        #[arg(long, default_value = "8000")]
        port: u16,
    },
    /// Generate or update AgentCard.json
    #[command(after_help = "Writes: AgentCard.json")]
    Card {
        /// Describe what your agent does (used for LLM generation)
        description: Option<String>,
        /// Agent directory
        #[arg(long, default_value = ".")]
        dir: String,
    },
    /// Manage agent skills (tools)
    Skill {
        #[command(subcommand)]
        command: SkillCommands,
    },
}

#[derive(Subcommand)]
#[command(next_help_heading = "Operate")]
pub enum AgentOpsCommands {
    /// Run Claude Code through the Nasiko LLM router
    Claude {
        /// Registered agent name or UUID used for routing identity
        #[arg(long)]
        agent: String,
        /// LLM config name or UUID to attach before launching
        #[arg(long)]
        config: Option<String>,
        /// Arguments passed through to Claude Code
        #[arg(last = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Build + push + deploy to active cluster
    #[command(
        after_help = "Reads: AgentCard.json, Dockerfile\nWrites: .nasiko/agent.json (agent ID binding)"
    )]
    Deploy {
        /// Local Docker image or agent directory
        image: String,
        /// Agent name (defaults to image name before ':')
        #[arg(long)]
        name: Option<String>,
        /// Container port
        #[arg(long, default_value = "8000")]
        port: u16,
        /// Path to .env file with KEY=VALUE pairs
        #[arg(long)]
        env_file: Option<String>,
        /// Environment variable override (can be repeated: -e KEY=VALUE)
        #[arg(short = 'e', long = "env")]
        env: Vec<String>,
        /// Mount a persistent, private-per-agent directory at /workspace —
        /// survives restarts, redeploys, and code updates (see
        /// docs/WRITABLE_STORAGE_FLAG.md)
        #[arg(long)]
        writable: bool,
        /// Mount the persistent directory at this absolute path instead of
        /// /workspace (implies --writable). Pick a dedicated state directory —
        /// the mount hides whatever the image ships at that path
        #[arg(long, value_name = "PATH")]
        writable_path: Option<String>,
        /// Explicit version, skipping AgentCard.json and any version prompt
        #[arg(long, short = 'v')]
        version: Option<String>,
        /// Non-interactive: auto-accept the suggested version instead of prompting
        #[arg(long, short = 'y')]
        yes: bool,
        /// Register as an ACP coding agent (e.g. OpenCode): driven over a stdio
        /// turn instead of HTTP, and deployed port-less with a workspace volume.
        /// Overrides any `workloadKind` in AgentCard.json.
        #[arg(long)]
        coding_agent: bool,
        /// Deprecated / redundant: HITL is ON by default for coding agents, so
        /// each tool call pauses for a decision via the HITL API. Accepted for
        /// back-compat; pass --no-hitl to run the agent unattended instead.
        #[arg(long)]
        hitl: bool,
        /// Opt out of human-approval gating: the coding agent's tool use runs
        /// unattended (autonomous/batch), auto-approving every request. Only
        /// meaningful with --coding-agent; HITL is on by default otherwise.
        #[arg(long, conflicts_with = "hitl")]
        no_hitl: bool,
        /// Let Doctor fix the problems X-ray finds in this folder without asking. Without a
        /// terminal, and without this flag, X-ray only reports them and no file changes
        #[arg(long)]
        fix: bool,
        /// Show what would be deployed (version, image, env keys) without building, pushing,
        /// or deploying anything
        #[arg(long)]
        dry_run: bool,
    },
    /// Push image to cluster OCI registry (without deploying)
    Push {
        /// Local Docker image or agent directory
        image: String,
        /// Agent name (defaults to image name)
        #[arg(long)]
        name: Option<String>,
        /// Explicit version, skipping AgentCard.json and any version prompt
        #[arg(long, short = 'v')]
        version: Option<String>,
        /// Non-interactive: auto-accept the suggested version instead of prompting
        #[arg(long, short = 'y')]
        yes: bool,
        /// Mark the registered agent as an ACP coding agent (e.g. OpenCode).
        /// Overrides any `workloadKind` in AgentCard.json. `push` only registers
        /// the image; `nasiko deploy` then brings it up port-less.
        #[arg(long)]
        coding_agent: bool,
        /// Deprecated / redundant: HITL is ON by default for coding agents.
        /// Accepted for back-compat; pass --no-hitl to register the agent for
        /// unattended (auto-approving) use instead.
        #[arg(long)]
        hitl: bool,
        /// Opt out of human-approval gating: register the coding agent for
        /// unattended use. Only meaningful with --coding-agent; HITL is on by
        /// default otherwise.
        #[arg(long, conflicts_with = "hitl")]
        no_hitl: bool,
    },
    /// Upload source directory or .zip and let the server build + deploy (no local Docker needed)
    #[command(
        after_help = "Reads: AgentCard.json (for name/version defaults)\nSource can be a directory (auto-zipped) or a pre-made .zip file"
    )]
    Upload {
        /// Agent directory or .zip file (defaults to current directory)
        #[arg(default_value = ".")]
        source: String,
        /// Agent name (defaults to 'name' in AgentCard.json, then directory name)
        #[arg(long, short = 'n')]
        name: Option<String>,
        /// Version tag (defaults to 'version' in AgentCard.json, then 0.1.0)
        #[arg(long, short = 'v')]
        version: Option<String>,
        /// Container port
        #[arg(long, default_value = "8000")]
        port: u16,
        /// Path to .env file with KEY=VALUE pairs
        #[arg(long)]
        env_file: Option<String>,
        /// Environment variable override (can be repeated: -e KEY=VALUE)
        #[arg(short = 'e', long = "env")]
        env: Vec<String>,
        /// Mount a persistent, private-per-agent directory at /workspace —
        /// survives restarts, redeploys, and code updates (see
        /// docs/WRITABLE_STORAGE_FLAG.md)
        #[arg(long)]
        writable: bool,
        /// Mount the persistent directory at this absolute path instead of
        /// /workspace (implies --writable). Pick a dedicated state directory —
        /// the mount hides whatever the image ships at that path
        #[arg(long, value_name = "PATH")]
        writable_path: Option<String>,
        /// Register as an ACP coding agent (e.g. OpenCode): built, then deployed
        /// port-less with a workspace volume and driven over a stdio turn.
        /// Overrides any `workloadKind` in AgentCard.json.
        #[arg(long)]
        coding_agent: bool,
        /// Deprecated / redundant: HITL is ON by default for coding agents, so
        /// each tool call pauses for a decision via the HITL API. Accepted for
        /// back-compat; pass --no-hitl to run the agent unattended instead.
        #[arg(long)]
        hitl: bool,
        /// Opt out of human-approval gating: the coding agent's tool use runs
        /// unattended (autonomous/batch), auto-approving every request. Only
        /// meaningful with --coding-agent; HITL is on by default otherwise.
        #[arg(long, conflicts_with = "hitl")]
        no_hitl: bool,
        /// Let Doctor fix the problems X-ray finds in this folder without asking. Without a
        /// terminal, and without this flag, X-ray only reports them and no file changes
        #[arg(long)]
        fix: bool,
    },
    /// Deploy an agent from an OCI/artifact-registry reference
    ///
    /// The registry counterpart of `push` (local image) and `upload` (local
    /// source): the control plane pulls the image itself, so no local Docker
    /// is needed. The reference must include the registry host, which must be
    /// listed in the server's REGISTRY_IMPORT_ALLOWED_HOSTS.
    Import {
        /// `owner/name[:tag]` (resolved against the connected registry, like
        /// `nasiko new`) or a full `registry.host/owner/name[:tag]`
        reference: String,
    },
    /// List running agents
    Ps {
        /// Output as JSON
        #[arg(short = 'j', long, conflicts_with = "watch")]
        json: bool,
        /// Refresh the list every 2s until Ctrl-C
        #[arg(short = 'w', long)]
        watch: bool,
    },
    /// Stream agent container logs
    Logs {
        agent: String,
        #[arg(short = 'n', long, default_value = "50")]
        tail: u32,
        /// Live-tail: stream new log lines as they arrive (SSE)
        #[arg(short = 'f', long)]
        follow: bool,
        /// Only lines at exactly this level (WARN does not include WARNING)
        #[arg(
            long,
            ignore_case = true,
            value_parser = ["DEBUG", "TRACE", "INFO", "WARN", "WARNING", "ERROR", "CRITICAL", "FATAL"]
        )]
        level: Option<String>,
        /// Only lines whose message contains this text (case-insensitive)
        #[arg(long)]
        search: Option<String>,
        /// Only lines from this far back: 30m, 2h, 1d, or an ISO-8601 time. Raw container
        /// output carries no timestamps, so its latest lines are always shown
        #[arg(long, conflicts_with = "follow")]
        since: Option<String>,
    },
    /// Stop agent container
    Stop { agent: String },
    /// Start a stopped agent
    Start { agent: String },
    /// Restart agent container (picks up new secrets/env)
    Restart { agent: String },
    /// Scale agent container to N replicas
    Scale { agent: String, replicas: u32 },
    /// Deployment-level ops (list/inspect/restart) — distinct from the container-level ps/restart above
    Deployments {
        #[command(subcommand)]
        command: DeploymentsCommands,
    },
    /// Re-upload source and rebuild an existing deployed agent
    #[command(
        after_help = "Version resolution order: --version flag → AgentCard.json → pyproject.toml → Cargo.toml → server auto-patch"
    )]
    Reupload {
        /// Agent UUID (use --name to look up by name instead)
        #[arg(long, conflicts_with = "name")]
        id: Option<String>,
        /// Resolve agent by name instead of UUID
        #[arg(long, short = 'n', conflicts_with = "id")]
        name: Option<String>,
        /// Agent directory or .zip file (defaults to current directory)
        #[arg(default_value = ".")]
        source: String,
        /// Explicit version to deploy (semver, e.g. 1.2.0); auto-detected from project files if omitted
        #[arg(long, short = 'v')]
        version: Option<String>,
        /// Optional changelog message for this version
        #[arg(long)]
        changelog: Option<String>,
    },
    /// List version history for a deployed agent
    Versions {
        /// Agent UUID (preferred; use --name to look up by name instead)
        #[arg(conflicts_with = "name")]
        id: Option<String>,
        /// Resolve agent by name instead of UUID
        #[arg(long, short = 'n', conflicts_with = "id")]
        name: Option<String>,
    },
    /// Roll back a deployed agent to a previous version
    Rollback {
        /// Agent UUID (preferred; use --name to look up by name instead)
        #[arg(conflicts_with = "name")]
        id: Option<String>,
        /// Resolve agent by name instead of UUID
        #[arg(long, short = 'n', conflicts_with = "id")]
        name: Option<String>,
        /// Target version to roll back to (omit to roll back to the previous version)
        #[arg(long, short = 't')]
        version: Option<String>,
        /// Optional reason for the rollback (recorded in audit log)
        #[arg(long)]
        reason: Option<String>,
    },
    /// Terminate + deregister agent
    Rm {
        /// Agent name or UUID
        #[arg(required_unless_present = "name", conflicts_with = "name")]
        agent: Option<String>,
        /// Older spelling of the positional argument, kept so existing scripts keep working
        #[arg(long, short = 'n', hide = true)]
        name: Option<String>,
        #[arg(short, long)]
        force: bool,
    },
    /// Send a message via A2A protocol
    Chat {
        /// A2A endpoint URL (uses active cluster if omitted)
        url: Option<String>,
        /// Message (omit for interactive mode)
        message: Option<String>,
        /// Chat directly with a deployed agent by name or ID (resolved via the CP registry)
        #[arg(long, short = 'a')]
        agent: Option<String>,
        /// Launch full-screen TUI (ratatui)
        #[arg(long)]
        tui: bool,
        /// Resume a previous session by ID (TUI mode)
        #[arg(long)]
        resume: Option<String>,
        /// Switch to a specific existing conversation by ID. Omit to continue the
        /// current conversation for this agent (the default); it also becomes the
        /// new current one.
        #[arg(long)]
        session_id: Option<String>,
        /// Start a fresh conversation instead of continuing the current one, and
        /// make it the new current conversation.
        #[arg(long)]
        new: bool,
        /// Assert the target is an ACP coding agent — fail loudly if it isn't.
        /// A guardrail only; the server still drives the turn by the agent's kind.
        #[arg(long)]
        coding_agent: bool,
        /// Chat in a harness session made by `nasiko session new`; the session picks the agent.
        /// It also becomes the current conversation for that agent.
        #[arg(long, conflicts_with_all = ["agent", "session_id", "new", "tui", "resume", "coding_agent"])]
        session: Option<String>,
        /// With `--session`: pick the session's mode before chatting (plan, ask, auto_edit, auto,
        /// or agent:<id>). It takes effect for this turn, and stays for the ones after.
        #[arg(long, requires = "session")]
        mode: Option<String>,
    },
    /// List the coding-agent harnesses a session can run on
    Harnesses,
    /// Harness sessions: a sandboxed coding agent you chat with across turns
    Session {
        #[command(subcommand)]
        command: SessionCommands,
    },
    /// List chat sessions
    Sessions {
        /// A2A endpoint URL (uses active cluster if omitted)
        #[arg(long)]
        endpoint: Option<String>,
        /// Pagination cursor from a previous listing
        #[arg(long)]
        cursor: Option<String>,
        /// Maximum number of sessions to return (default 50)
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Create a new chat session on the active cluster
    #[command(name = "create-session")]
    CreateSession {
        /// Agent name or UUID to associate with the session (omit for the orchestrator)
        #[arg(long)]
        agent: Option<String>,
    },
    /// Show message history for a session
    #[command(name = "history")]
    History {
        /// Session ID
        session_id: String,
    },
    /// Delete a chat session
    #[command(name = "delete-session")]
    DeleteSession {
        /// Session ID
        session_id: String,
        /// Skip confirmation prompt
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// GitHub integration
    Github {
        #[command(subcommand)]
        command: GithubCommands,
    },
    /// Manage and browse agents
    Agents {
        #[command(subcommand)]
        command: AgentsCommands,
    },
    /// Observability: agent stats, distributed traces, FinOps cost dashboard
    Observe {
        #[command(subcommand)]
        command: ObserveCommands,
    },
    /// Manage encrypted secrets
    #[command(after_help = "Secrets are stored on the active cluster (encrypted at rest)")]
    Secrets {
        #[command(subcommand)]
        command: SecretsCommands,
    },
    /// Manage reusable LLM configs and attach them to agents
    #[command(name = "llm-config")]
    LlmConfig {
        #[command(subcommand)]
        command: Box<LlmConfigCommands>,
    },
    /// View or set the platform tier→model registry the smart router resolves against
    #[command(name = "model-registry")]
    ModelRegistry {
        #[command(subcommand)]
        command: ModelRegistryCommands,
    },
    /// Multi-agent flow workflows: chain agents into a pipeline, run it, inspect executions
    Maf {
        #[command(subcommand)]
        command: MafCommands,
    },
}

/// Embedding-routing flags, shared by `llm-config create` and `llm-config update`.
///
/// Grouped rather than spelled out twice: both commands already carry a long parameter
/// list, and these five only ever move together.
#[derive(Args, Clone, Debug, Default)]
pub struct EmbeddingArgs {
    /// Provider for this config's embedding calls (set together with --embedding-model)
    #[arg(long = "embedding-provider")]
    pub embedding_provider: Option<String>,
    /// Embedding model this config routes to (set together with --embedding-provider)
    #[arg(long = "embedding-model")]
    pub embedding_model: Option<String>,
    /// Name of your user-secret holding the embedding provider's API key
    #[arg(long = "embedding-secret-name")]
    pub embedding_secret_name: Option<String>,
    /// Plaintext embedding API key to store under --embedding-secret-name
    #[arg(long = "embedding-secret-value")]
    pub embedding_secret_value: Option<String>,
    /// Let this config's embedding model outrank the model an agent asks for
    #[arg(long = "embedding-model-override")]
    pub embedding_model_override: bool,
}

#[derive(Subcommand)]
pub enum LlmConfigCommands {
    /// Create a reusable LLM config in your library
    Create {
        #[arg(long)]
        name: String,
        #[arg(long)]
        provider: String,
        #[arg(long)]
        model: String,
        /// Fallback model, repeatable: --fallback a --fallback b
        #[arg(long = "fallback")]
        fallback: Vec<String>,
        #[arg(long)]
        temperature: Option<f64>,
        #[arg(long = "max-tokens")]
        max_tokens: Option<i64>,
        /// Name of your user-secret holding the provider API key
        #[arg(long = "api-key-secret")]
        api_key_secret: Option<String>,
        /// Plaintext API key to store under --api-key-secret when it doesn't exist yet
        #[arg(long = "secret-value")]
        secret_value: Option<String>,
        /// Pin routing so the smart router never re-selects
        #[arg(long)]
        pin: bool,
        /// Model to pin to (defaults to --model when --pin is set)
        #[arg(long = "pinned-model")]
        pinned_model: Option<String>,
        /// Model for the HIGH tier, complex queries (tier1_model); used when not pinned
        #[arg(long, value_name = "MODEL")]
        high: Option<String>,
        /// Model for the MID tier (tier2_model); used when not pinned
        #[arg(long, value_name = "MODEL")]
        mid: Option<String>,
        /// Model for the LOW tier, simple queries (tier3_model); used when not pinned
        #[arg(long, value_name = "MODEL")]
        low: Option<String>,
        /// Mark this as your default config
        #[arg(long)]
        default: bool,
        #[command(flatten)]
        embedding: EmbeddingArgs,
    },
    /// Update an existing config in your library (only the flags you pass change)
    Update {
        /// Config name or ID
        config: String,
        /// Rename the config
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// Replace the fallback list, repeatable: --fallback a --fallback b
        #[arg(long = "fallback")]
        fallback: Vec<String>,
        /// Empty the fallback list
        #[arg(long = "clear-fallbacks")]
        clear_fallbacks: bool,
        #[arg(long)]
        temperature: Option<f64>,
        #[arg(long = "max-tokens")]
        max_tokens: Option<i64>,
        /// Name of your user-secret holding the provider API key
        #[arg(long = "api-key-secret")]
        api_key_secret: Option<String>,
        /// Plaintext API key to store under --api-key-secret when it doesn't exist yet
        #[arg(long = "secret-value")]
        secret_value: Option<String>,
        /// Pin routing so the smart router never re-selects
        #[arg(long)]
        pin: bool,
        /// Unpin routing so the smart router can re-select again
        #[arg(long = "no-pin")]
        no_pin: bool,
        /// Model to pin to (defaults to --model / the current model when pinned)
        #[arg(long = "pinned-model")]
        pinned_model: Option<String>,
        /// Reset the pinned model to null (pin falls back to the config's model)
        #[arg(long = "clear-pinned-model")]
        clear_pinned_model: bool,
        /// Model for the HIGH tier, complex queries (tier1_model); used when not pinned
        #[arg(long, value_name = "MODEL")]
        high: Option<String>,
        /// Model for the MID tier (tier2_model); used when not pinned
        #[arg(long, value_name = "MODEL")]
        mid: Option<String>,
        /// Model for the LOW tier, simple queries (tier3_model); used when not pinned
        #[arg(long, value_name = "MODEL")]
        low: Option<String>,
        #[command(flatten)]
        embedding: EmbeddingArgs,
        /// Unset the embedding provider and model (embedding calls fall through to the
        /// organization default, which is a different vector space — needs --yes)
        #[arg(long = "clear-embedding-model")]
        clear_embedding_model: bool,
        /// Confirm an embedding provider/model change up front, for non-interactive use
        #[arg(short = 'y', long = "yes")]
        yes: bool,
    },
    /// Delete a config from your library (must be detached from all agents first)
    #[command(alias = "rm")]
    Delete {
        /// Config name or ID
        config: String,
        /// Skip the confirmation prompt
        #[arg(short, long)]
        force: bool,
    },
    /// List the LLM configs in your library
    #[command(alias = "ls")]
    List {
        #[arg(long)]
        json: bool,
    },
    /// Mark one of your configs as your default
    SetDefault {
        /// Config name or ID
        config: String,
    },
    /// Attach one of your configs to an agent you own
    Attach {
        /// Agent name or ID
        agent: String,
        /// Config name or ID
        config: String,
        /// SDK format the agent's code speaks: openai | anthropic | gemini
        #[arg(long = "inbound-format")]
        inbound_format: Option<String>,
    },
    /// Detach the config from an agent (falls back to your default, if any)
    Detach {
        /// Agent name or ID
        agent: String,
    },
    /// Show an agent's resolved LLM routing config
    Get {
        /// Agent name or ID
        agent: String,
        #[arg(long)]
        json: bool,
    },
    /// List the provider/model catalog (valid values for `create`)
    Providers {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum ModelRegistryCommands {
    /// List all configured (provider, tier) → model mappings
    #[command(alias = "list")]
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Upsert one (provider, tier) → model mapping (superuser only)
    Set {
        #[arg(long)]
        provider: String,
        /// Model strength tier: 1 = strongest … 3 = smallest
        #[arg(long)]
        tier: i16,
        #[arg(long)]
        model: String,
    },
}

#[derive(Subcommand)]
pub enum MafCommands {
    /// Manage MAF workflows: create/list/get/update/delete/run, list their executions
    Workflow {
        #[command(subcommand)]
        command: Box<MafWorkflowCommands>,
    },
    /// Inspect MAF executions (across all workflows, or one by id)
    Execution {
        #[command(subcommand)]
        command: MafExecutionCommands,
    },
    /// Run one instruction end to end and report every stage
    #[command(
        after_help = "Does in one command what `workflow create --instruction`, \
`workflow run --wait` and `execution get` do in three: sends the sentence to the MAF planner, \
shows how it was split and which agent each step was given, runs it while reporting each \
step as it finishes, then prints the result with its token breakdown.\n\n\
The workflow is kept by default so it can be re-run or inspected; pass --cleanup to delete it \
once the run finishes."
    )]
    Trace {
        /// The compound instruction to plan into a workflow and run
        instruction: String,
        /// Run-time data folded into step 0's task before planning
        #[arg(long)]
        content: Option<String>,
        /// Delete the workflow once the run finishes
        #[arg(long)]
        cleanup: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum MafWorkflowCommands {
    /// List your MAF workflows
    #[command(alias = "ls")]
    List {
        #[arg(long)]
        json: bool,
    },
    /// Create a workflow from one or more steps, or from one compound instruction
    #[command(
        after_help = "Steps run in the order given. Pass --agent once per --step to pin \
an agent (name or UUID) to that step, or \"-\" to auto-assign it; omit --agent entirely to \
auto-assign every step via the routing engine.\n\n\
--instruction is mutually exclusive with --step/--agent: it sends the whole sentence to the \
MAF planner (the same one the web UI uses), which splits it into steps and picks each step's \
agent. --name/--description, when given, replace the planner's own.\n\n\
--draft saves the result as a draft instead of deploying it live — review it with `workflow \
get`, change it with `workflow update`, then `workflow promote` when it's ready."
    )]
    Create {
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        description: Option<String>,
        /// A workflow step's task description. Repeat in order: --step "..." --step "..."
        #[arg(long = "step", conflicts_with = "instruction")]
        steps: Vec<String>,
        /// Agent (name or UUID) for the step at the same position, or "-" to auto-assign
        #[arg(long = "agent", conflicts_with = "instruction")]
        agents: Vec<String>,
        /// One compound instruction to split into steps via the MAF planner
        #[arg(long, conflicts_with_all = ["steps", "agents"])]
        instruction: Option<String>,
        /// Save as a draft instead of deploying it live
        #[arg(long)]
        draft: bool,
    },
    /// Show a workflow's steps and metadata
    Get {
        /// Workflow name or UUID
        workflow: String,
        #[arg(long)]
        json: bool,
    },
    /// Replace a workflow's name, description, and/or steps — or add/edit one step in place
    #[command(after_help = "Three ways to change steps, pick one:\n\
  --step (repeatable, with --agent) replaces the ENTIRE step list.\n\
  --add-step (repeatable, with --add-agent) appends new step(s) after the existing ones.\n\
  --edit-step <step_id-or-1-based-position> --edit-description/--edit-agent changes just \
that one step; every other step is left exactly as-is.\n\
--add-step and --edit-step are CLI-side convenience (fetch, splice, resend) — there is no \
server-side patch API, so behind the scenes this still sends the full step list.")]
    Update {
        /// Workflow name or UUID
        workflow: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        description: Option<String>,
        /// Clear the description (mutually exclusive with --description)
        #[arg(long = "clear-description", conflicts_with = "description")]
        clear_description: bool,
        /// Replaces all steps when given (repeatable, see `create --help`)
        #[arg(long = "step")]
        steps: Vec<String>,
        #[arg(long = "agent")]
        agents: Vec<String>,
        /// Append a new step's task description after the existing steps (repeatable)
        #[arg(long = "add-step")]
        add_steps: Vec<String>,
        /// Agent for the step at the same position among --add-step (name/UUID, or "-" to auto-assign)
        #[arg(long = "add-agent")]
        add_agents: Vec<String>,
        /// Which existing step to edit: its step_id, or its 1-based position from `workflow get`
        #[arg(long = "edit-step")]
        edit_step: Option<String>,
        /// New task description for the step targeted by --edit-step
        #[arg(long = "edit-description")]
        edit_description: Option<String>,
        /// New agent for the step targeted by --edit-step (name/UUID, or "-" to auto-assign)
        #[arg(long = "edit-agent")]
        edit_agent: Option<String>,
    },
    /// Delete a workflow (soft-delete)
    #[command(alias = "rm")]
    Delete {
        /// Workflow name or UUID
        workflow: String,
        #[arg(short, long)]
        force: bool,
    },
    /// List your MAF drafts (unfinished or unpromoted workflows)
    Drafts {
        #[arg(long)]
        json: bool,
    },
    /// Deploy a draft: flips it live with no other change
    Promote {
        /// Draft name or UUID
        workflow: String,
    },
    /// Queue a run of a workflow
    Run {
        /// Workflow name or UUID
        workflow: String,
        /// Poll until the execution finishes and print its result
        #[arg(long)]
        wait: bool,
        /// Run-time data for this execution only — folded into step 0's task
        /// description before planning, so the same saved workflow can be
        /// re-run against different content each time
        #[arg(long)]
        content: Option<String>,
    },
    /// List executions of one workflow
    Executions {
        /// Workflow name or UUID
        workflow: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum MafExecutionCommands {
    /// List every execution you've run, across all workflows
    #[command(alias = "ls")]
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show one execution by its UUID
    Get {
        execution_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Show one execution's result by its UUID
    Result {
        execution_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Stop executions that haven't finished, by UUID or every one of a workflow
    #[command(
        after_help = "A queued run never starts, a running one is cut short where it is (its \
spend so far is still recorded), and a paused one's open question is withdrawn. Runs that \
already finished are left as they are and listed. Only runs of your own workflows can be stopped."
    )]
    Stop {
        /// Execution UUIDs
        #[arg(conflicts_with = "workflow")]
        execution_ids: Vec<String>,
        /// Stop every unfinished run of this workflow (name or UUID)
        #[arg(long)]
        workflow: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum AgentsCommands {
    /// Discover coding agents installed and A2A agents running on this machine
    Discover,
    /// Install session reporting for a local coding agent (now: `connect <agent> --reporting`)
    #[command(hide = true)]
    Install {
        /// Agent to install (e.g. claude or opencode)
        agent: String,
        /// Sync usage only (tokens, cost, latency, models, tools and subagents), never chat history
        #[arg(long)]
        no_content: bool,
    },
    /// Remove session reporting for a local coding agent (now: `disconnect <agent> --reporting`)
    #[command(hide = true)]
    Uninstall {
        /// Agent to uninstall (e.g. claude or opencode)
        agent: String,
    },
    /// Validate and deliver queued coding-agent events
    Sync {
        /// Queue the turns that were set aside again, then deliver them
        #[arg(long)]
        retry_rejected: bool,
    },
    /// Connect every coding agent on this computer and import its past sessions, newest first
    Setup {
        /// No longer needed (setup doesn't ask); accepted for older scripts
        #[arg(long, short = 'y', hide = true)]
        yes: bool,
        /// Connect the agents but don't import their past sessions
        #[arg(long)]
        no_import: bool,
        /// Import in this terminal and return when done, instead of in the background
        #[arg(long)]
        wait: bool,
    },
    /// Import the past sessions of the coding agents already connected
    Import,
    /// Show how the coding-agent import is going and what is still waiting to send
    Status,
    /// Run the import `agents setup` starts in the background.
    #[command(hide = true)]
    ImportWorker,
    /// Export one session's new turns. Invoked by installed hooks.
    #[command(hide = true)]
    Report {
        #[arg(long)]
        agent: String,
    },
    /// List all deployed agents
    #[command(alias = "list")]
    Ls,
    /// Get details for a specific agent by name or ID
    Get {
        #[arg(long = "agent-id")]
        agent_id: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, short = 'f', default_value = "details")]
        format: String,
    },
    /// Deploy an agent from a .zip file or directory
    Deploy {
        source: String,
        #[arg(long, short = 'n')]
        name: Option<String>,
    },
    /// Search the public Nasiko Artifact Registry
    Search {
        query: Option<String>,
        #[arg(long, short = 't')]
        artifact_type: Option<String>,
        #[arg(long, short = 'f')]
        framework: Option<String>,
        #[arg(long)]
        tags: Option<String>,
        #[arg(long, short = 'o')]
        owner: Option<String>,
        #[arg(long, short = 'l', default_value = "50")]
        limit: usize,
    },
    /// Get details for a specific artifact from the registry
    Info {
        name: String,
        #[arg(long, short = 'o', default_value = "nasiko")]
        owner: String,
        #[arg(long, short = 'v')]
        version: Option<String>,
    },
    /// List available frameworks in the artifact registry
    Frameworks,
    /// List agents uploaded by the current user
    #[command(name = "list-uploaded")]
    ListUploaded,
    /// Chat directly with a locally running agent
    Chat {
        #[arg(long, short = 'u', default_value = "http://localhost:8000")]
        url: String,
        message: Option<String>,
        #[arg(long, short = 's')]
        session_id: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum SessionCommands {
    /// Open a session on a harness
    #[command(after_help = "Examples:\n  nasiko session new --harness opencode\n  \
        nasiko session new --harness opencode --repo https://github.com/acme/app.git")]
    New {
        /// Harness id (see `nasiko harnesses`)
        #[arg(long)]
        harness: String,
        /// Git URL to clone into the session workspace
        #[arg(long)]
        repo: Option<String>,
        /// Start in this mode: plan, ask, auto_edit or auto (see `nasiko session mode`)
        #[arg(long)]
        mode: Option<String>,
        /// Print the raw session object as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show a session's mode, or pick one (it takes effect at the next turn)
    #[command(after_help = "Examples:\n  nasiko session mode <id>\n  \
        nasiko session mode <id> plan\n  nasiko session mode <id> agent:acceptEdits")]
    Mode {
        /// Session id
        id: String,
        /// plan, ask, auto_edit, auto, or agent:<id>; omit to show the current mode
        mode: Option<String>,
        /// Print the raw object as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show a session's state, sandbox, last turn, suspension and repo
    Show {
        /// Session id
        id: String,
        /// Print the raw session object as JSON
        #[arg(long)]
        json: bool,
    },
    /// Suspend a session's sandbox (chatting again resumes it)
    Suspend {
        /// Session id
        id: String,
    },
    /// List your sessions, newest activity first
    #[command(alias = "list")]
    Ls {
        /// Only sessions on this harness
        #[arg(long)]
        harness: Option<String>,
        /// Only sessions in this state (parked, starting, running, stopping)
        #[arg(long)]
        state: Option<String>,
        /// Fetch every page, not just the first 50
        #[arg(long)]
        all: bool,
        /// Print the raw session objects as JSON
        #[arg(long)]
        json: bool,
    },
    /// Delete a session: release its sandbox and remove it
    Rm {
        /// Session id
        id: String,
        /// Skip the confirmation prompt
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum DeploymentsCommands {
    /// List all deployments (crash reason, restart count, etc.)
    #[command(alias = "list")]
    Ls,
    /// Show the current deployment for an agent
    Get {
        /// Agent name or ID
        agent: String,
    },
    /// Restart a specific deployment by its deployment ID (see `deployments ls`)
    Restart { deployment_id: String },
}

#[derive(Subcommand)]
pub enum GithubCommands {
    /// Show GitHub connection status
    Status,
    /// List accessible GitHub repositories
    Repos,
    /// Connect GitHub account via OAuth
    Connect,
    /// Disconnect GitHub
    Disconnect,
    /// Clone a GitHub repo and deploy as an agent
    Clone {
        /// Repository (owner/repo). Omit for interactive picker.
        repo: Option<String>,
        /// Branch to clone
        #[arg(long, default_value = "main")]
        branch: String,
    },
}

#[derive(Subcommand)]
pub enum ObserveCommands {
    /// List sessions across all agents (ObservabilityService / Tempo)
    Sessions {
        /// ISO-8601 start of the reporting window (default: 7 days ago)
        #[arg(long)]
        start_time: Option<String>,
        /// Output the raw API response as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show full detail for a session (traces, tokens, cost)
    Session {
        /// Session ID (trace ID)
        session_id: String,
        /// Output the raw API response as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show per-turn tokens + cost for a session (from the billing ledger)
    Turns {
        /// Session ID (ses_...)
        session_id: String,
        /// Output the raw API response as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show span tree and costs for a trace (ObservabilityService)
    #[command(name = "trace-detail")]
    TraceDetail {
        /// Trace ID
        trace_id: String,
        /// Output the raw API response as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show detail for a single span including prompt/completion content
    Span {
        /// Trace ID
        trace_id: String,
        /// Span ID
        span_id: String,
        /// Output the raw API response as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show project-level stats for an agent (ObservabilityService)
    #[command(name = "project-stats")]
    ProjectStats {
        /// Agent ID (name or UUID)
        agent_id: String,
        /// ISO-8601 start of the reporting window (default: 24 h ago)
        #[arg(long)]
        start_time: Option<String>,
        /// Output the raw API response as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show FinOps cost dashboard (ObservabilityService)
    #[command(name = "finops-dashboard")]
    FinopsDashboard {
        /// ISO-8601 start of the cost window (default: 24 h ago)
        #[arg(long)]
        start_time: Option<String>,
        /// Output the raw API response as JSON
        #[arg(long)]
        json: bool,
    },
    /// Fetch AI-powered cost insights (calls finops-dashboard then LLM)
    Insights {
        /// ISO-8601 start of the cost window (default: 24 h ago)
        #[arg(long)]
        start_time: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum SecretsCommands {
    /// Set a secret (vault-wide, or agent-specific with --agent)
    Set {
        key: String,
        value: String,
        /// Target a specific agent (otherwise sets in your vault)
        #[arg(long)]
        agent: Option<String>,
    },
    /// Get a secret value
    Get {
        key: String,
        /// Target a specific agent
        #[arg(long)]
        agent: Option<String>,
    },
    /// List secrets
    Ls {
        /// Target a specific agent (otherwise lists your vault)
        #[arg(long)]
        agent: Option<String>,
    },
    /// Remove a secret
    Rm {
        key: String,
        /// Target a specific agent
        #[arg(long)]
        agent: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum SkillCommands {
    /// Add a skill to the current agent project
    Add {
        /// Skill name (e.g., web-search)
        name: String,
        /// Agent project directory
        #[arg(long, default_value = ".")]
        dir: String,
    },
    /// Remove a skill from the current project
    Remove {
        /// Skill name
        name: String,
        /// Agent project directory
        #[arg(long, default_value = ".")]
        dir: String,
    },
    /// List skills in current project
    List {
        /// Agent project directory
        #[arg(long, default_value = ".")]
        dir: String,
    },
    /// Search available skills
    Search {
        /// Search query
        query: Option<String>,
        /// Filter by framework
        #[arg(long)]
        framework: Option<String>,
    },
    /// Show skill details
    Info {
        /// Skill name
        name: String,
    },
}

/// `nasiko eval` subcommands: replay evals the cluster runs (`/api/evals/*`). An eval is the
/// tasks built from your sessions, and its runs on your models.
#[derive(Subcommand)]
pub enum EvalSubCommands {
    /// Your newest Claude Code sessions: can each become a task, and is it in an eval
    Sessions {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(short = 'j', long)]
        json: bool,
    },
    /// Build an eval from sessions (repositories come from the sessions; GitHub must be connected)
    New {
        /// Session ids (repeatable); default: the newest sessions ready to become tasks
        #[arg(long = "session")]
        sessions: Vec<String>,
        /// How many of the newest ready sessions, when no --session is given
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Default: the repository and the day
        #[arg(long)]
        name: Option<String>,
        /// The model (or LLM config name) that rewrites requests as issues
        #[arg(long)]
        rewriter: Option<String>,
        /// Models (or LLM config names) that judge each task (repeatable)
        #[arg(long = "reviewer")]
        reviewers: Vec<String>,
        /// Runs of each test set-up, to catch flaky tests
        #[arg(long)]
        gate_runs: Option<i32>,
        /// Wait until its tasks are ready
        #[arg(long)]
        wait: bool,
    },
    /// Your evals
    Ls,
    /// One eval: its build, tasks and runs
    Show {
        id: String,
        #[arg(short = 'j', long)]
        json: bool,
    },
    /// Replay an eval's tasks on models
    Run {
        id: String,
        /// Task ids (repeatable); default: every task ready to run
        #[arg(long = "task")]
        tasks: Vec<String>,
        /// Models to test, by name (or LLM config name) (repeatable)
        #[arg(long = "model", required = true)]
        models: Vec<String>,
        #[arg(long, default_value_t = 1)]
        attempts: i32,
        /// Wait until the run is done, then print its report
        #[arg(long)]
        wait: bool,
    },
    /// A run's report (default: the eval's newest run)
    Report {
        id: String,
        #[arg(long)]
        run: Option<String>,
        /// text, json or md
        #[arg(long, default_value = "text")]
        format: String,
    },
    /// One task: the request and each model's attempt, step by step
    Task {
        id: String,
        task: String,
        #[arg(long)]
        run: Option<String>,
        #[arg(short = 'j', long)]
        json: bool,
    },
    /// Rename an eval
    Rename { id: String, name: String },
    /// Build a task (or a session that gave none) again after it failed for a reason that may pass
    Retry { id: String, task: String },
    /// Decide a task yourself (scores 0 = good … 3 = bad); your verdict overrides the models'
    Review {
        id: String,
        task: String,
        #[arg(long)]
        clarity: u8,
        #[arg(long)]
        validity: u8,
        /// `<15 min fix`, `15 min - 1 hour`, `1-4 hours` or `>4 hours`
        #[arg(long)]
        effort: String,
        /// Anything else wrong with the task (repeatable)
        #[arg(long = "problem")]
        problems: Vec<String>,
    },
    /// Stop a run: no new attempt starts
    Cancel { id: String, run: String },
    /// Delete an eval and its runs
    Rm { id: String },
    /// The pipeline on this machine: local Claude Code logs, local git and Docker
    Local {
        #[command(subcommand)]
        command: EvalLocalCommands,
    },
}

/// `nasiko eval local` subcommands: the pipeline run on this machine (local git, Docker, `~/.nasiko/eval`).
#[derive(Subcommand)]
pub enum EvalLocalCommands {
    /// Create ~/.nasiko/eval/ and a default config.json
    Init,
    /// Turn finished Claude Code sessions of a repo into candidate tasks
    Harvest {
        /// The repository (any folder inside it)
        #[arg(long, default_value = ".")]
        repo: std::path::PathBuf,
        /// Only sessions started on or after this date (YYYY-MM-DD)
        #[arg(long)]
        since: Option<chrono::NaiveDate>,
        /// Claude Code's log folder (default ~/.claude/projects)
        #[arg(long)]
        log_dir: Option<std::path::PathBuf>,
        /// Look again at sessions an earlier harvest already looked at
        #[arg(long)]
        redo: bool,
    },
    /// Turn a repo's commits that change code with its tests into candidate tasks, with no
    /// sessions: each commit's message is the request
    HarvestCommits {
        /// The repository (any folder inside it)
        #[arg(long, default_value = ".")]
        repo: std::path::PathBuf,
        /// Only commits made on or after this date (YYYY-MM-DD)
        #[arg(long)]
        since: Option<chrono::NaiveDate>,
        /// Look at no more than this many commits, newest first
        #[arg(long)]
        limit: Option<usize>,
        /// Look again at commits an earlier harvest already looked at
        #[arg(long)]
        redo: bool,
    },
    /// Build and test settings per repository
    Spec {
        #[command(subcommand)]
        command: EvalSpecCommands,
    },
    /// Build each candidate task's Docker image and run its tests to fill FAIL_TO_PASS / PASS_TO_PASS
    Build {
        /// Only these task ids (default: every candidate task)
        #[arg(long)]
        only: Vec<String>,
        /// Runs of each set-up, to catch flaky tests
        #[arg(long, default_value_t = 3)]
        runs: u32,
    },
    /// Rewrite each task's request as an issue (prompt P1), through the Nasiko router
    Rewrite {
        /// Only these task ids (default: every task not yet rewritten)
        #[arg(long)]
        only: Vec<String>,
    },
    /// Screen reproducible tasks with the reviewer models (prompt P3), SWE-bench Verified style
    Screen,
    /// Review, as a person, the tasks no reviewer model could judge
    Review,
    /// Freeze every verified task into a new dataset version
    Freeze {
        /// Dataset name
        #[arg(long)]
        name: String,
    },
    /// Print a frozen dataset as SWE-bench JSONL (NAME or NAME@VERSION)
    Export { dataset: String },
    /// Replay a frozen dataset with opencode on one or more models, and grade every attempt
    Run {
        /// Dataset (NAME or NAME@VERSION)
        #[arg(long)]
        dataset: String,
        /// Model short names from config.json (repeatable); the configured control runs first
        #[arg(long = "model")]
        models: Vec<String>,
        /// Attempts per task
        #[arg(long, default_value_t = 1)]
        attempts: u32,
        /// Parallel attempts (default: "workers" in config.json)
        #[arg(long)]
        workers: Option<u32>,
        /// Also test models that rewrote or screened the dataset (marked in the report)
        #[arg(long)]
        allow_builder: bool,
    },
    /// Show a run's results
    Report {
        run: String,
        /// text, json or md
        #[arg(long, default_value = "text")]
        format: String,
    },
    /// Re-read a run's costs from the Nasiko router (e.g. after adding a missing price)
    Costs { run: String },
    /// Remove leftover eval containers and networks
    Clean {
        /// Only those of this run or task label
        #[arg(long)]
        label: Option<String>,
    },
    /// List tasks and their status
    Tasks {
        /// Only tasks with this status (candidate, reproducible, verified, rejected)
        #[arg(long, value_parser = parse_task_status)]
        status: Option<nasiko_evals::TaskStatus>,
        /// Output as JSON
        #[arg(short = 'j', long)]
        json: bool,
    },
}

/// `nasiko eval spec` subcommands.
#[derive(Subcommand)]
pub enum EvalSpecCommands {
    /// Propose and save the build/test commands of a repository
    Detect {
        /// The repository (any folder inside it)
        #[arg(long, default_value = ".")]
        repo: std::path::PathBuf,
    },
}

fn parse_task_status(s: &str) -> std::result::Result<nasiko_evals::TaskStatus, String> {
    serde_json::from_value(serde_json::Value::String(s.to_lowercase())).map_err(|_| {
        format!("unknown status {s:?}: use candidate, reproducible, verified or rejected")
    })
}

#[derive(Subcommand)]
pub enum RegistrySubCommands {
    /// Connect to an artifact registry
    Connect { url: String },
    /// Disconnect from the artifact registry
    Disconnect,
    /// Show connected registry, and who you're signed in as
    Status,
    /// Sign in to the connected registry with a publishing token
    ///
    /// Mint a token in the registry's web UI, then paste it when prompted. With
    /// a token, search and list see your private artifacts too.
    Login {
        /// Read the token from stdin instead of prompting (for CI)
        #[arg(long)]
        token_stdin: bool,
    },
    /// Forget the stored registry token on this machine
    Logout,
    /// Show which registry account the CLI is acting as
    Whoami,
    /// Semantically discover artifacts by natural-language query
    #[command(alias = "discover")]
    Search {
        /// Natural-language query (e.g. "nutrition planning")
        query: Option<String>,
        /// Filter by type (agent, skill, tool)
        #[arg(short = 't', long = "type")]
        artifact_type: Option<String>,
        /// Filter by framework
        #[arg(short = 'f', long)]
        framework: Option<String>,
        /// Max results to return
        #[arg(long, default_value_t = 10)]
        top: u32,
        /// Minimum relevance score (0.0-1.0) for semantic matches
        #[arg(long)]
        min_score: Option<f32>,
        /// Output as JSON
        #[arg(short = 'j', long)]
        json: bool,
    },
    /// List all artifacts in the registry
    List {
        /// Filter by type (agent, skill, tool)
        #[arg(short = 't', long = "type")]
        artifact_type: Option<String>,
        /// Output as JSON
        #[arg(short = 'j', long)]
        json: bool,
    },
}

pub fn dispatch_agent_dev(cmd: AgentDevCommands) -> Result<()> {
    match cmd {
        AgentDevCommands::New { template, name } => match template {
            Some(t) => commands::scaffold::new_agent(&t, name.as_deref().unwrap_or(&t)),
            None => commands::scaffold::new_agent_interactive(name.as_deref()),
        },
        AgentDevCommands::Build {
            directory,
            tag,
            platform,
            version,
            yes,
        } => commands::build::build_with_version_flags(
            &directory,
            tag.as_deref(),
            platform.as_deref(),
            version_prompt::VersionFlags {
                version: version.as_deref(),
                yes,
            },
        ),
        AgentDevCommands::Run { path, port } => commands::dev::run(&path, port),
        AgentDevCommands::Validate { directory, port } => {
            commands::validate::validate(&directory, port)
        }
        AgentDevCommands::Card { description, dir } => {
            commands::card::card(&dir, description.as_deref())
        }
        AgentDevCommands::Skill { command } => match command {
            SkillCommands::Add { name, dir } => commands::skill::add(&name, &dir),
            SkillCommands::Remove { name, dir } => commands::skill::remove(&name, &dir),
            SkillCommands::List { dir } => commands::skill::list(&dir),
            SkillCommands::Search { query, framework } => {
                commands::skill::search(query.as_deref(), framework.as_deref())
            }
            SkillCommands::Info { name } => commands::skill::info(&name),
        },
    }
}

pub fn dispatch_agent_ops(cmd: AgentOpsCommands) -> Result<()> {
    match cmd {
        AgentOpsCommands::Claude {
            agent,
            config,
            args,
        } => commands::claude::run(&agent, config.as_deref(), &args),
        AgentOpsCommands::Deploy {
            image,
            name,
            port,
            env_file,
            env,
            writable,
            writable_path,
            version,
            yes,
            coding_agent,
            hitl: _,
            no_hitl,
            fix,
            dry_run,
        } => commands::deploy::deploy_with_version_flags(
            &image,
            name.as_deref(),
            port,
            env_file.as_deref(),
            &env,
            version_prompt::VersionFlags {
                version: version.as_deref(),
                yes,
            },
            writable,
            writable_path.as_deref(),
            coding_agent,
            // HITL is on by default for coding agents; --no-hitl opts out.
            coding_agent && !no_hitl,
            fix,
            dry_run,
        ),
        AgentOpsCommands::Push {
            image,
            name,
            version,
            yes,
            coding_agent,
            hitl: _,
            no_hitl,
        } => commands::push::push_with_version_flags(
            &image,
            name.as_deref(),
            version_prompt::VersionFlags {
                version: version.as_deref(),
                yes,
            },
            coding_agent,
            // HITL is on by default for coding agents; --no-hitl opts out.
            coding_agent && !no_hitl,
        ),
        AgentOpsCommands::Upload {
            source,
            name,
            version,
            port,
            env_file,
            env,
            writable,
            writable_path,
            coding_agent,
            hitl,
            no_hitl,
            fix,
        } => commands::upload::upload(
            &source,
            name.as_deref(),
            version.as_deref(),
            port,
            env_file.as_deref(),
            &env,
            writable,
            writable_path.as_deref(),
            coding_agent,
            // Tri-state: only send an explicit choice; otherwise None lets the
            // server apply the kind's default (HITL on for a coding agent).
            // --hitl is a back-compat no-op but honored if passed.
            if no_hitl {
                Some(false)
            } else if hitl {
                Some(true)
            } else {
                None
            },
            fix,
        ),
        AgentOpsCommands::Import { reference } => commands::import::from_registry(&reference),
        AgentOpsCommands::Ps { json, watch } => commands::agents::ps(json, watch),
        AgentOpsCommands::Logs {
            agent,
            tail,
            follow,
            level,
            search,
            since,
        } => commands::agents::logs(
            &agent,
            tail,
            follow,
            &commands::agents::LogFilters {
                level,
                search,
                since,
            },
        ),
        AgentOpsCommands::Stop { agent } => commands::agents::stop(&agent),
        AgentOpsCommands::Start { agent } => commands::agents::start(&agent),
        AgentOpsCommands::Restart { agent } => commands::agents::restart(&agent),
        AgentOpsCommands::Scale { agent, replicas } => commands::agents::scale(&agent, replicas),
        AgentOpsCommands::Deployments { command } => match command {
            DeploymentsCommands::Ls => commands::deployments::ls(),
            DeploymentsCommands::Get { agent } => commands::deployments::get(&agent),
            DeploymentsCommands::Restart { deployment_id } => {
                commands::deployments::restart(&deployment_id)
            }
        },
        AgentOpsCommands::Reupload {
            id,
            name,
            source,
            version,
            changelog,
        } => commands::agents::reupload(
            id.as_deref(),
            name.as_deref(),
            &source,
            version.as_deref(),
            changelog.as_deref(),
        ),
        AgentOpsCommands::Versions { id, name } => {
            commands::agents::versions(id.as_deref(), name.as_deref())
        }
        AgentOpsCommands::Rollback {
            id,
            name,
            version,
            reason,
        } => commands::agents::rollback(
            id.as_deref(),
            name.as_deref(),
            version.as_deref(),
            reason.as_deref(),
        ),
        AgentOpsCommands::Rm { agent, name, force } => {
            // Parsing guarantees exactly one of the two is set.
            let agent = agent.or(name).unwrap_or_default();
            commands::agents::rm(&agent, force)
        }
        AgentOpsCommands::Chat {
            url,
            message,
            agent,
            tui,
            resume,
            session_id,
            new,
            coding_agent,
            session,
            mode,
        } => {
            if let Some(session) = session {
                return commands::session::chat(session.as_str(), mode.as_deref(), url, message);
            }
            // `nasiko chat "some message"` — a lone positional *containing
            // whitespace* is a natural-language message for the orchestrator,
            // not a resolvable target. Targets (a URL, an agent UUID/name,
            // or "orchestrator") are always a single token, so checking
            // for whitespace — not "isn't an http(s) URL" — is what
            // actually distinguishes the two: the old check reclassified
            // *any* non-URL positional (including a bare agent name) as
            // the message, so `nasiko chat my-agent` sent "my-agent" as
            // the message to the orchestrator instead of resolving it as
            // the chat target.
            // When `--agent` is explicitly given, the target is already known,
            // so a lone positional is unconditionally the message — even a
            // single word like "hello" — otherwise it fell through to the
            // dispatch below as a target and silently discarded `--agent`.
            let (url, mut message) = match (url, message) {
                (Some(u), None) if agent.is_some() || u.contains(char::is_whitespace) => {
                    (None, Some(u))
                }
                other => other,
            };
            // `nasiko chat hello`: one word, nothing else. It is tried as a target first (an agent
            // name is one word too); if no agent has that name it was a message, so it goes to the
            // orchestrator instead of failing. Not with the TUI, which takes no message.
            let lone_word =
                url.is_some() && message.is_none() && agent.is_none() && !tui && resume.is_none();
            // Prefer `--agent`, else the positional target (URL or agent
            // name/id) if one was given — both round-trip through
            // `resolve_chat_target`/`resolve_agent_id` below, so reusing
            // either as the label lets the printed resume hint
            // ("nasiko chat <label> --session-id ...") land back on the same
            // agent instead of falling through to the orchestrator's
            // `(None, None)` branch (see below) with no target at all.
            let mut target_label = agent
                .as_deref()
                .or(url.as_deref())
                .unwrap_or("")
                .to_string();
            let orchestrator = || -> Result<(String, Option<String>)> {
                let base = config::active_url()?;
                Ok((
                    format!("{}/api/orchestrator/a2a", base.trim_end_matches('/')),
                    None,
                ))
            };
            // Resolve to (endpoint, workload_kind). `resolve_chat_target_with_kind`
            // accepts a full URL, an agent UUID/name, or "orchestrator"; the kind
            // is `None` for a URL / the orchestrator (neither is one catalog agent).
            let (resolved, kind) = match (url, agent) {
                (Some(u), _) => match commands::agents::resolve_chat_target_with_kind(&u) {
                    Err(e) if lone_word && e.is::<commands::agents::AgentNotFound>() => {
                        eprintln!("No agent named '{u}': sent to the orchestrator as a message.");
                        message = Some(u);
                        target_label.clear();
                        orchestrator()?
                    }
                    resolved => resolved?,
                },
                (None, Some(a)) => commands::agents::resolve_chat_target_with_kind(&a)?,
                (None, None) => orchestrator()?,
            };
            // `--coding-agent` guardrail: assert the resolved target really is an
            // ACP coding agent, so a wrong name/id fails loudly instead of silently
            // chatting the wrong (or a normal) agent. It changes nothing on the wire
            // — the server drives the turn by the agent's stored `workload_kind`.
            if coding_agent && kind.as_deref() != Some("acp_coding_agent") {
                let got = kind.as_deref().unwrap_or("unknown (URL/orchestrator)");
                anyhow::bail!(
                    "--coding-agent was given but '{target_label}' resolves to a '{got}' target, \
                     not an ACP coding agent. Drop the flag, or check the name with `nasiko ps`."
                );
            }
            if tui || resume.is_some() {
                commands::tui::run_tui(&resolved, resume.as_deref(), &target_label)
            } else {
                commands::chat::chat(
                    &resolved,
                    message.as_deref(),
                    session_id.as_deref(),
                    new,
                    &target_label,
                    kind.as_deref(),
                    "--session-id",
                )
            }
        }
        AgentOpsCommands::Harnesses => commands::harnesses::list(),
        AgentOpsCommands::Session { command } => match command {
            SessionCommands::New {
                harness,
                repo,
                mode,
                json,
            } => commands::session::new(&harness, repo.as_deref(), mode.as_deref(), json),
            SessionCommands::Mode { id, mode, json } => {
                commands::session::mode(&id, mode.as_deref(), json)
            }
            SessionCommands::Show { id, json } => commands::session::show(&id, json),
            SessionCommands::Suspend { id } => commands::session::suspend(&id),
            SessionCommands::Ls {
                harness,
                state,
                all,
                json,
            } => commands::session::ls(&commands::session::ListQuery {
                harness: harness.as_deref(),
                state: state.as_deref(),
                all,
                json,
            }),
            SessionCommands::Rm { id, yes } => commands::session::rm(&id, yes),
        },
        AgentOpsCommands::Sessions {
            endpoint,
            cursor,
            limit,
        } => commands::tui::list_sessions(endpoint.as_deref(), cursor.as_deref(), limit),
        AgentOpsCommands::CreateSession { agent } => {
            commands::tui::create_session(agent.as_deref())
        }
        AgentOpsCommands::History { session_id } => commands::tui::session_history(&session_id),
        AgentOpsCommands::DeleteSession { session_id, yes } => {
            commands::tui::delete_session(&session_id, yes)
        }
        AgentOpsCommands::Github { command } => match command {
            GithubCommands::Status => commands::github::status(),
            GithubCommands::Repos => commands::github::repos(),
            GithubCommands::Connect => commands::github::connect(),
            GithubCommands::Disconnect => commands::github::disconnect(),
            GithubCommands::Clone { repo, branch } => {
                commands::github::clone(repo.as_deref(), Some(branch.as_str()))
            }
        },
        AgentOpsCommands::Agents { command } => match command {
            AgentsCommands::Discover => {
                commands::integration::discover(commands::local_agents::cli_name())
            }
            AgentsCommands::Install { agent, no_content } => {
                install_reporting_renamed("agents", &agent, no_content)
            }
            AgentsCommands::Uninstall { agent } => uninstall_reporting_renamed("agents", &agent),
            AgentsCommands::Sync { retry_rejected } => commands::integration::sync(retry_rejected),
            AgentsCommands::Setup {
                yes,
                no_import,
                wait,
            } => commands::integration::setup(commands::integration::SetupOptions {
                yes,
                no_import,
                wait,
            }),
            AgentsCommands::Import => commands::integration::import(),
            AgentsCommands::Status => commands::integration::import_status(),
            AgentsCommands::ImportWorker => commands::integration::import_worker(),
            AgentsCommands::Report { agent } => commands::integration::report(&agent),
            AgentsCommands::Ls => commands::agents::cmd_ls(),
            AgentsCommands::Get {
                agent_id,
                name,
                format,
            } => commands::agents::cmd_get(agent_id.as_deref(), name.as_deref(), &format),
            AgentsCommands::Deploy { source, name } => {
                commands::agents::cmd_deploy(&source, name.as_deref())
            }
            AgentsCommands::Search {
                query,
                artifact_type,
                framework,
                tags,
                owner,
                limit,
            } => commands::agents::cmd_search(
                query.as_deref(),
                artifact_type.as_deref(),
                framework.as_deref(),
                tags.as_deref(),
                owner.as_deref(),
                limit,
            ),
            AgentsCommands::Info {
                name,
                owner,
                version,
            } => commands::agents::cmd_info(&name, &owner, version.as_deref()),
            AgentsCommands::Frameworks => commands::agents::cmd_frameworks(),
            AgentsCommands::ListUploaded => commands::agents::cmd_list_uploaded(),
            AgentsCommands::Chat {
                url,
                message,
                session_id,
            } => commands::chat::agent_chat(&url, message.as_deref(), session_id.as_deref()),
        },
        AgentOpsCommands::Observe { command } => match command {
            ObserveCommands::Sessions { start_time, json } => {
                commands::observe::sessions(start_time.as_deref(), json)
            }
            ObserveCommands::Session { session_id, json } => {
                commands::observe::session_detail(&session_id, json)
            }
            ObserveCommands::Turns { session_id, json } => {
                commands::observe::turns(&session_id, json)
            }
            ObserveCommands::TraceDetail { trace_id, json } => {
                commands::observe::trace_detail(&trace_id, json)
            }
            ObserveCommands::Span {
                trace_id,
                span_id,
                json,
            } => commands::observe::span_detail(&trace_id, &span_id, json),
            ObserveCommands::ProjectStats {
                agent_id,
                start_time,
                json,
            } => commands::observe::project_stats(&agent_id, start_time.as_deref(), json),
            ObserveCommands::FinopsDashboard { start_time, json } => {
                commands::observe::finops_dashboard(start_time.as_deref(), json)
            }
            ObserveCommands::Insights { start_time } => {
                commands::observe::insights(start_time.as_deref())
            }
        },
        AgentOpsCommands::Secrets { command } => match command {
            SecretsCommands::Set { key, value, agent } => {
                commands::secrets::set(&key, &value, agent.as_deref())
            }
            SecretsCommands::Get { key, agent } => commands::secrets::get(&key, agent.as_deref()),
            SecretsCommands::Ls { agent } => commands::secrets::ls(agent.as_deref()),
            SecretsCommands::Rm { key, agent } => commands::secrets::rm(&key, agent.as_deref()),
        },
        AgentOpsCommands::LlmConfig { command } => match *command {
            LlmConfigCommands::Create {
                name,
                provider,
                model,
                fallback,
                temperature,
                max_tokens,
                api_key_secret,
                secret_value,
                pin,
                pinned_model,
                high,
                mid,
                low,
                default,
                embedding,
            } => commands::llm_config::create(
                &name,
                &provider,
                &model,
                fallback,
                temperature,
                max_tokens,
                api_key_secret,
                secret_value,
                pin,
                pinned_model,
                commands::llm_config::TierModels { high, mid, low },
                default,
                embedding,
            ),
            LlmConfigCommands::Update {
                config,
                name,
                provider,
                model,
                fallback,
                clear_fallbacks,
                temperature,
                max_tokens,
                api_key_secret,
                secret_value,
                pin,
                no_pin,
                pinned_model,
                clear_pinned_model,
                high,
                mid,
                low,
                embedding,
                clear_embedding_model,
                yes,
            } => commands::llm_config::update(
                &config,
                name,
                provider,
                model,
                fallback,
                clear_fallbacks,
                temperature,
                max_tokens,
                api_key_secret,
                secret_value,
                pin,
                no_pin,
                pinned_model,
                clear_pinned_model,
                commands::llm_config::TierModels { high, mid, low },
                commands::llm_config::EmbeddingUpdate {
                    args: embedding,
                    clear: clear_embedding_model,
                    confirmed: yes,
                },
            ),
            LlmConfigCommands::Delete { config, force } => {
                commands::llm_config::delete(&config, force)
            }
            LlmConfigCommands::List { json } => commands::llm_config::list(json),
            LlmConfigCommands::SetDefault { config } => commands::llm_config::set_default(&config),
            LlmConfigCommands::Attach {
                agent,
                config,
                inbound_format,
            } => commands::llm_config::attach(&agent, &config, inbound_format),
            LlmConfigCommands::Detach { agent } => commands::llm_config::detach(&agent),
            LlmConfigCommands::Get { agent, json } => commands::llm_config::get(&agent, json),
            LlmConfigCommands::Providers { json } => commands::llm_config::providers(json),
        },
        AgentOpsCommands::ModelRegistry { command } => match command {
            ModelRegistryCommands::Ls { json } => commands::model_registry::ls(json),
            ModelRegistryCommands::Set {
                provider,
                tier,
                model,
            } => commands::model_registry::set(&provider, tier, &model),
        },
        AgentOpsCommands::Maf { command } => match command {
            MafCommands::Workflow { command } => match *command {
                MafWorkflowCommands::List { json } => commands::maf::workflow_list(json),
                MafWorkflowCommands::Create {
                    name,
                    description,
                    steps,
                    agents,
                    instruction,
                    draft,
                } => commands::maf::workflow_create(
                    name.as_deref(),
                    description.as_deref(),
                    &steps,
                    &agents,
                    instruction.as_deref(),
                    draft,
                ),
                MafWorkflowCommands::Get { workflow, json } => {
                    commands::maf::workflow_get(&workflow, json)
                }
                MafWorkflowCommands::Update {
                    workflow,
                    name,
                    description,
                    clear_description,
                    steps,
                    agents,
                    add_steps,
                    add_agents,
                    edit_step,
                    edit_description,
                    edit_agent,
                } => commands::maf::workflow_update(
                    &workflow,
                    name,
                    description,
                    clear_description,
                    &steps,
                    &agents,
                    &add_steps,
                    &add_agents,
                    edit_step,
                    edit_description,
                    edit_agent,
                ),
                MafWorkflowCommands::Delete { workflow, force } => {
                    commands::maf::workflow_delete(&workflow, force)
                }
                MafWorkflowCommands::Drafts { json } => commands::maf::workflow_drafts(json),
                MafWorkflowCommands::Promote { workflow } => {
                    commands::maf::workflow_promote(&workflow)
                }
                MafWorkflowCommands::Run {
                    workflow,
                    wait,
                    content,
                } => commands::maf::workflow_run(&workflow, wait, content.as_deref()),
                MafWorkflowCommands::Executions { workflow, json } => {
                    commands::maf::workflow_executions(&workflow, json)
                }
            },
            MafCommands::Execution { command } => match command {
                MafExecutionCommands::List { json } => commands::maf::execution_list(json),
                MafExecutionCommands::Get { execution_id, json } => {
                    commands::maf::execution_get(&execution_id, json)
                }
                MafExecutionCommands::Stop {
                    execution_ids,
                    workflow,
                    json,
                } => commands::maf::execution_stop(&execution_ids, workflow.as_deref(), json),
                MafExecutionCommands::Result { execution_id, json } => {
                    commands::maf::execution_result(&execution_id, json)
                }
            },
            MafCommands::Trace {
                instruction,
                content,
                cleanup,
                json,
            } => commands::maf::trace(&instruction, content.as_deref(), cleanup, json),
        },
    }
}

pub fn dispatch_eval(cmd: EvalSubCommands) -> Result<()> {
    use commands::eval::remote;
    match cmd {
        EvalSubCommands::Sessions { limit, json } => remote::sessions(limit, json),
        EvalSubCommands::New {
            sessions,
            limit,
            name,
            rewriter,
            reviewers,
            gate_runs,
            wait,
        } => remote::create(&remote::NewEval {
            sessions,
            limit,
            name,
            rewriter,
            reviewers,
            gate_runs,
            wait,
        }),
        EvalSubCommands::Ls => remote::list_evals(),
        EvalSubCommands::Show { id, json } => remote::show(&id, json),
        EvalSubCommands::Run {
            id,
            tasks,
            models,
            attempts,
            wait,
        } => remote::run(&id, &tasks, &models, attempts, wait),
        EvalSubCommands::Report { id, run, format } => remote::report(&id, run.as_deref(), &format),
        EvalSubCommands::Task {
            id,
            task,
            run,
            json,
        } => remote::task(&id, &task, run.as_deref(), json),
        EvalSubCommands::Rename { id, name } => remote::rename(&id, &name),
        EvalSubCommands::Retry { id, task } => remote::retry(&id, &task),
        EvalSubCommands::Review {
            id,
            task,
            clarity,
            validity,
            effort,
            problems,
        } => remote::review(&id, &task, clarity, validity, &effort, problems),
        EvalSubCommands::Cancel { id, run } => remote::cancel(&id, &run),
        EvalSubCommands::Rm { id } => remote::delete(&id),
        EvalSubCommands::Local { command } => dispatch_eval_local(command),
    }
}

pub fn dispatch_eval_local(cmd: EvalLocalCommands) -> Result<()> {
    use commands::eval;
    match cmd {
        EvalLocalCommands::Init => eval::init(),
        EvalLocalCommands::Harvest {
            repo,
            since,
            log_dir,
            redo,
        } => eval::harvest(&eval::HarvestArgs {
            repo,
            since: since
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .map(|t| t.and_utc()),
            log_dir,
            redo: if redo {
                eval::Redo::All
            } else {
                eval::Redo::Skip
            },
        }),
        EvalLocalCommands::HarvestCommits {
            repo,
            since,
            limit,
            redo,
        } => eval::harvest_commits(&eval::CommitHarvestArgs {
            repo,
            since: since
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .map(|t| t.and_utc()),
            limit,
            redo: if redo {
                eval::Redo::All
            } else {
                eval::Redo::Skip
            },
        }),
        EvalLocalCommands::Tasks { status, json } => eval::tasks(status, json),
        EvalLocalCommands::Spec {
            command: EvalSpecCommands::Detect { repo },
        } => eval::spec_detect(&repo),
        EvalLocalCommands::Build { only, runs } => eval::build(&eval::BuildArgs { only, runs }),
        EvalLocalCommands::Clean { label } => eval::clean(label.as_deref()),
        EvalLocalCommands::Rewrite { only } => eval::rewrite(&only),
        EvalLocalCommands::Screen => eval::screen_tasks(),
        EvalLocalCommands::Review => eval::review(),
        EvalLocalCommands::Freeze { name } => eval::freeze(&name),
        EvalLocalCommands::Export { dataset } => eval::export(&dataset),
        EvalLocalCommands::Run {
            dataset,
            models,
            attempts,
            workers,
            allow_builder,
        } => eval::run(&eval::run::RunArgs {
            dataset,
            models,
            attempts,
            workers,
            builders: if allow_builder {
                eval::run::BuilderPolicy::AllowAndMark
            } else {
                eval::run::BuilderPolicy::Refuse
            },
        }),
        EvalLocalCommands::Report { run, format } => {
            let format = match format.as_str() {
                "text" => eval::report::Format::Text,
                "json" => eval::report::Format::Json,
                "md" | "markdown" => eval::report::Format::Markdown,
                other => anyhow::bail!("unknown format {other:?}: use text, json or md"),
            };
            eval::report_run(&run, format)
        }
        EvalLocalCommands::Costs { run } => eval::costs(&run),
    }
}

pub fn dispatch_registry(cmd: RegistrySubCommands) -> Result<()> {
    match cmd {
        RegistrySubCommands::Connect { url } => commands::registry::connect(&url),
        RegistrySubCommands::Disconnect => commands::registry::disconnect(),
        RegistrySubCommands::Status => commands::registry::status(),
        RegistrySubCommands::Login { token_stdin } => commands::registry::login(token_stdin),
        RegistrySubCommands::Logout => commands::registry::logout(),
        RegistrySubCommands::Whoami => commands::registry::whoami(),
        RegistrySubCommands::Search {
            query,
            artifact_type,
            framework,
            top,
            min_score,
            json,
        } => commands::registry::search(
            query.as_deref(),
            artifact_type.as_deref(),
            framework.as_deref(),
            top,
            min_score,
            json,
        ),
        RegistrySubCommands::List {
            artifact_type,
            json,
        } => commands::registry::list(artifact_type.as_deref(), json),
    }
}

// ─── Coding-agent integrations ──────────────────────────────────────────────

/// `agents install` / `integration install`, now `connect <agent> --no-routing --reporting`:
/// runs exactly the command the note names. The old command reported prompt and response text
/// unless `--no-content`, so the new one says which explicitly.
/// `old` is the group the caller used (`agents` or `integration`), for the note.
pub fn install_reporting_renamed(old: &str, agent: &str, no_content: bool) -> Result<()> {
    let content = if no_content {
        " --no-content"
    } else {
        " --content"
    };
    commands::local_agents::note_renamed(
        &format!("{old} install"),
        &format!("connect {agent} --no-routing --reporting{content} -y"),
    );
    // Exactly the command the note names, so the two never behave differently.
    commands::local_agents::connect(
        Some(agent),
        &commands::local_agents::ConnectOptions {
            no_routing: true,
            reporting: true,
            content: !no_content,
            no_content,
            yes: true,
            ..Default::default()
        },
    )
}

/// `agents uninstall` / `integration uninstall`, now `disconnect <agent> --reporting`.
pub fn uninstall_reporting_renamed(old: &str, agent: &str) -> Result<()> {
    commands::local_agents::note_renamed(
        &format!("{old} uninstall"),
        &format!("disconnect {agent} --reporting"),
    );
    commands::integration::uninstall(agent)
}

#[derive(Subcommand)]
pub enum IntegrationSubCommands {
    /// Show which coding agents are on this machine and their reporting status
    Status,
    /// Register a coding agent and start reporting its sessions to Nasiko
    Install {
        /// Agent to install (e.g. claude or opencode)
        agent: String,
        /// Sync usage only (tokens, cost, latency, models, tools and subagents), never chat history
        #[arg(long)]
        no_content: bool,
    },
    /// Stop reporting a coding agent's sessions and remove its hook
    Uninstall {
        /// Agent to uninstall (e.g. claude or opencode)
        agent: String,
    },
    /// Export one session's new turns. Invoked by the installed hook, not by hand.
    #[command(hide = true)]
    Report {
        #[arg(long)]
        agent: String,
    },
    /// Validate and deliver queued coding-agent events
    Sync,
}

pub fn dispatch_integration(cmd: IntegrationSubCommands) -> Result<()> {
    match cmd {
        IntegrationSubCommands::Status => {
            commands::local_agents::note_renamed("integration status", "status");
            commands::local_agents::print_overview()
        }
        IntegrationSubCommands::Install { agent, no_content } => {
            install_reporting_renamed("integration", &agent, no_content)
        }
        IntegrationSubCommands::Uninstall { agent } => {
            uninstall_reporting_renamed("integration", &agent)
        }
        IntegrationSubCommands::Report { agent } => commands::integration::report(&agent),
        IntegrationSubCommands::Sync => commands::integration::sync(false),
    }
}

// ─── MCP Gateway ────────────────────────────────────────────────────────────

#[derive(Subcommand)]
pub enum McpSubCommands {
    /// Browse connectable services (Composio toolkits + custom MCP servers)
    Catalog {
        #[arg(short = 'j', long)]
        json: bool,
    },
    /// Connect to a connector — by ID, by toolkit/service name, or by a URL you already registered
    Connect {
        /// Connect to an existing connector by its ID
        #[arg(long)]
        connector_id: Option<String>,
        /// Connect to a Composio toolkit (or a custom connector) by name
        #[arg(long)]
        toolkit: Option<String>,
        /// Connect to a connector you already registered at this URL (does
        /// NOT register one — use `connector register` for that)
        #[arg(long)]
        url: Option<String>,
        /// Credential value (bearer token / API key / basic value). Prompted (hidden) if needed and omitted.
        #[arg(long)]
        value: Option<String>,
        #[arg(long)]
        redirect_url: Option<String>,
    },
    /// List your own connections
    Connections {
        #[arg(short = 'j', long)]
        json: bool,
    },
    /// Disconnect from a connector
    Disconnect { connector_id: String },
    /// Manage Composio toolkit auth-configs (admin)
    Toolkit {
        #[command(subcommand)]
        command: McpToolkitCommands,
    },
    /// Manage custom MCP server connectors
    Connector {
        #[command(subcommand)]
        command: Box<McpConnectorCommands>,
    },
    /// Manage a per-connector stored credential
    Credential {
        #[command(subcommand)]
        command: McpCredentialCommands,
    },
    /// Manage a connector's OAuth 2.1 authorization
    Oauth {
        #[command(subcommand)]
        command: McpOauthCommands,
    },
    /// Manage per-agent connector access + tool permissions
    #[command(name = "agent-tools")]
    AgentTools {
        #[command(subcommand)]
        command: McpAgentToolsCommands,
    },
    /// Search users to share a connector with
    #[command(name = "share-targets")]
    ShareTargets {
        /// Search query (username prefix or display name)
        query: String,
        #[arg(short = 'j', long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum McpToolkitCommands {
    /// List registered Composio toolkits
    List {
        #[arg(short = 'j', long)]
        json: bool,
    },
    /// Register a Composio toolkit auth-config
    Register {
        toolkit: String,
        #[arg(long)]
        client_id: Option<String>,
        #[arg(long)]
        client_secret: Option<String>,
        #[arg(long = "scope")]
        scopes: Vec<String>,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long)]
        logo_url: Option<String>,
    },
    /// Update a toolkit's metadata
    Update {
        connector_id: String,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long)]
        logo_url: Option<String>,
        #[arg(long)]
        description: Option<String>,
    },
    /// Delete a toolkit auth-config
    Delete {
        connector_id: String,
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum McpConnectorCommands {
    /// List connectors visible to you
    List {
        #[arg(short = 'j', long)]
        json: bool,
    },
    /// Detect a URL's auth type before registering
    Probe {
        url: String,
        #[arg(long)]
        json: bool,
    },
    /// Register a custom MCP server
    Register {
        name: String,
        url: String,
        #[arg(long, default_value = "streamable_http")]
        transport: String,
        /// none | bearer | basic | oauth2 | url_param
        #[arg(long, default_value = "none")]
        auth_type: String,
        #[arg(long)]
        url_param_name: Option<String>,
        #[arg(long)]
        credential_header_name: Option<String>,
        /// Extra header to send, "Key: Value" (repeatable)
        #[arg(long = "header")]
        headers: Vec<String>,
        #[arg(long)]
        basic_username: Option<String>,
        #[arg(long)]
        basic_password: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long)]
        logo_url: Option<String>,
        /// OAuth client ID (for providers that don't support Dynamic Client Registration)
        #[arg(long)]
        oauth_client_id: Option<String>,
        /// OAuth client secret
        #[arg(long)]
        oauth_client_secret: Option<String>,
        /// OAuth scope to request, space separated (overrides automatic selection, offline_access is still added when the server offers it; empty string on update clears it)
        #[arg(long)]
        oauth_scopes: Option<String>,
        /// Send the RFC 8707 resource parameter on authorize: true, false, or auto to let discovery decide (set false for Entra ID behind a proxy)
        #[arg(long, value_enum)]
        oauth_send_resource: Option<commands::mcp::SendResourceArg>,
    },
    /// Edit a connector's fields (owner/admin only)
    Update {
        connector_id: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        transport: Option<String>,
        #[arg(long)]
        auth_type: Option<String>,
        #[arg(long)]
        url_param_name: Option<String>,
        #[arg(long)]
        credential_header_name: Option<String>,
        #[arg(long = "header")]
        headers: Vec<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long)]
        logo_url: Option<String>,
        #[arg(long)]
        active: Option<bool>,
        /// OAuth scope to request, space separated (overrides automatic selection, offline_access is still added when the server offers it; empty string on update clears it)
        #[arg(long)]
        oauth_scopes: Option<String>,
        /// Send the RFC 8707 resource parameter on authorize: true, false, or auto to let discovery decide (set false for Entra ID behind a proxy)
        #[arg(long, value_enum)]
        oauth_send_resource: Option<commands::mcp::SendResourceArg>,
    },
    /// Delete a connector (owner/admin only)
    Delete {
        connector_id: String,
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Manage sharing for a connector you own
    Share {
        #[command(subcommand)]
        command: McpConnectorShareCommands,
    },
    /// Upload your own MCP server's source (a .zip) — the platform builds and
    /// deploys it into a container the same way agent uploads work, then
    /// polls until it's live. See docs/MCP_UPLOAD_ITERATION_PLAN.md for the
    /// full pipeline (validation → build → hardened deploy → readiness check).
    Upload {
        /// Connector name (shown in `nasiko mcp connector list`)
        #[arg(long)]
        name: String,
        /// Build version tag, shown on the connector's build history
        #[arg(long, visible_alias = "version", default_value = "v1")]
        version_tag: String,
        /// Path to a .zip containing your MCP server's source (must include a
        /// Dockerfile; the server must read $PORT and mount its Streamable
        /// HTTP endpoint at /mcp — see the upload plan doc for the full contract)
        #[arg(long)]
        zip: std::path::PathBuf,
        /// Secret env var for the uploaded server itself, "KEY=VALUE"
        /// (repeatable) — encrypted at rest, injected into the container only
        /// at deploy time. Distinct from a connector's own auth credential
        /// (`nasiko mcp credential set`), which authenticates the GATEWAY to
        /// the server, not the server to some third-party API it wraps.
        #[arg(long = "env")]
        env: Vec<String>,
    },
    /// Same as `upload`, but builds from a GitHub repo instead of a local zip
    /// — the server clones it (HTTPS + host-allowlisted, same validation
    /// `nasiko deploy`'s GitHub source uses) rather than receiving a file.
    UploadGithub {
        /// Connector name (shown in `nasiko mcp connector list`)
        #[arg(long)]
        name: String,
        /// Build version tag, shown on the connector's build history
        #[arg(long, visible_alias = "version", default_value = "v1")]
        version_tag: String,
        /// HTTPS GitHub URL of the MCP server's source repo
        #[arg(long)]
        github_url: String,
        /// Secret env var for the uploaded server itself, "KEY=VALUE"
        /// (repeatable) — same semantics as `upload --env`
        #[arg(long = "env")]
        env: Vec<String>,
    },
    /// Check an uploaded connector's build status (one-shot, no polling) —
    /// `pending` | `building` | `running` (live) | `failed`
    BuildStatus {
        connector_id: String,
        #[arg(short = 'j', long)]
        json: bool,
    },
    /// Show an uploaded connector's container logs (stdout/stderr) — the
    /// same `ContainerRuntime::logs` call the agent logs route already
    /// exposes, just scoped to this connector's container
    Logs {
        connector_id: String,
        /// Number of trailing log lines to fetch (capped server-side at 10000)
        #[arg(long, default_value_t = 200)]
        tail: u32,
    },
    /// List agents and users consuming this connector (owner/admin only)
    Consumers {
        connector_id: String,
        #[arg(short = 'j', long)]
        json: bool,
    },
    /// Pin a connector for quick access
    Pin { connector_id: String },
    /// Unpin a connector
    Unpin { connector_id: String },
    /// List your pinned connectors
    Pinned {
        #[arg(short = 'j', long)]
        json: bool,
    },
    /// List recently used connectors
    Recent {
        #[arg(short = 'j', long)]
        json: bool,
    },
    /// Grant connector access to a specific agent (owner/admin only)
    #[command(name = "grant-agent")]
    GrantAgent {
        connector_id: String,
        /// Agent name or ID
        agent: String,
    },
    /// Revoke connector access from a specific agent (owner/admin only)
    #[command(name = "revoke-agent")]
    RevokeAgent {
        connector_id: String,
        /// Agent name or ID
        agent: String,
    },
}

#[derive(Subcommand)]
pub enum McpConnectorShareCommands {
    /// List current grants
    List {
        connector_id: String,
        #[arg(short = 'j', long)]
        json: bool,
    },
    /// Grant access to a user, or publicly
    Add {
        connector_id: String,
        #[arg(long, short = 'u')]
        user: Option<String>,
        #[arg(long)]
        public: bool,
    },
    /// Revoke access
    Remove {
        connector_id: String,
        #[arg(long, short = 'u')]
        user: Option<String>,
        #[arg(long)]
        public: bool,
    },
}

#[derive(Subcommand)]
pub enum McpCredentialCommands {
    /// Store a credential for a connector (prompts hidden if value omitted)
    Set {
        connector_id: String,
        value: Option<String>,
    },
    /// Show connection/credential status
    Status {
        connector_id: String,
        #[arg(short = 'j', long)]
        json: bool,
    },
    /// Remove a stored credential
    Delete {
        connector_id: String,
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum McpOauthCommands {
    /// Begin an OAuth 2.1 authorization flow
    Authorize {
        connector_id: String,
        #[arg(long)]
        client_id: Option<String>,
        #[arg(long)]
        redirect_url: Option<String>,
    },
    /// Show OAuth token status
    Status {
        connector_id: String,
        #[arg(short = 'j', long)]
        json: bool,
    },
    /// Revoke the stored OAuth token
    Revoke {
        connector_id: String,
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum McpAgentToolsCommands {
    /// List connectors visible to an agent (enabled/disabled, connected)
    Connectors {
        /// Agent name or ID
        agent: String,
        #[arg(short = 'j', long)]
        json: bool,
    },
    /// Enable a connector for an agent
    Enable { agent: String, connector_id: String },
    /// Disable a connector for an agent
    Disable { agent: String, connector_id: String },
    /// Show a connector's synced tool catalog + current stance for an agent
    Tools {
        agent: String,
        connector_id: String,
        #[arg(short = 'j', long)]
        json: bool,
    },
    /// List all per-agent tool rules
    Rules {
        agent: String,
        #[arg(short = 'j', long)]
        json: bool,
    },
    /// Set (or update) one tool-pattern rule for a connector on an agent
    #[command(name = "set-rule")]
    SetRule {
        agent: String,
        connector_id: String,
        /// Glob pattern, e.g. "SEND_*" or an exact tool name
        pattern: String,
        /// allow | ask | block
        stance: String,
    },
    /// Reset an agent back to full default-allow
    Reset {
        agent: String,
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

pub fn dispatch_mcp(cmd: McpSubCommands) -> Result<()> {
    match cmd {
        McpSubCommands::Catalog { json } => commands::mcp::catalog(json),
        McpSubCommands::Connect {
            connector_id,
            toolkit,
            url,
            value,
            redirect_url,
        } => commands::mcp::connect(
            connector_id.as_deref(),
            toolkit.as_deref(),
            url.as_deref(),
            value.as_deref(),
            redirect_url.as_deref(),
        ),
        McpSubCommands::Connections { json } => commands::mcp::connections(json),
        McpSubCommands::Disconnect { connector_id } => commands::mcp::disconnect(&connector_id),
        McpSubCommands::Toolkit { command } => match command {
            McpToolkitCommands::List { json } => commands::mcp::toolkit_list(json),
            McpToolkitCommands::Register {
                toolkit,
                client_id,
                client_secret,
                scopes,
                display_name,
                logo_url,
            } => commands::mcp::toolkit_register(
                &toolkit,
                client_id.as_deref(),
                client_secret.as_deref(),
                &scopes,
                display_name.as_deref(),
                logo_url.as_deref(),
            ),
            McpToolkitCommands::Update {
                connector_id,
                display_name,
                logo_url,
                description,
            } => commands::mcp::toolkit_update(
                &connector_id,
                display_name.as_deref(),
                logo_url.as_deref(),
                description.as_deref(),
            ),
            McpToolkitCommands::Delete { connector_id, yes } => {
                commands::mcp::toolkit_delete(&connector_id, yes)
            }
        },
        McpSubCommands::Connector { command } => match *command {
            McpConnectorCommands::List { json } => commands::mcp::connector_list(json),
            McpConnectorCommands::Probe { url, json } => commands::mcp::connector_probe(&url, json),
            McpConnectorCommands::Register {
                name,
                url,
                transport,
                auth_type,
                url_param_name,
                credential_header_name,
                headers,
                basic_username,
                basic_password,
                description,
                display_name,
                logo_url,
                oauth_client_id,
                oauth_client_secret,
                oauth_scopes,
                oauth_send_resource,
            } => commands::mcp::connector_register(
                &name,
                &url,
                &transport,
                &auth_type,
                url_param_name.as_deref(),
                credential_header_name.as_deref(),
                &headers,
                basic_username.as_deref(),
                basic_password.as_deref(),
                description.as_deref(),
                display_name.as_deref(),
                logo_url.as_deref(),
                oauth_client_id.as_deref(),
                oauth_client_secret.as_deref(),
                oauth_scopes.as_deref(),
                oauth_send_resource,
            ),
            McpConnectorCommands::Update {
                connector_id,
                name,
                url,
                transport,
                auth_type,
                url_param_name,
                credential_header_name,
                headers,
                description,
                display_name,
                logo_url,
                active,
                oauth_scopes,
                oauth_send_resource,
            } => commands::mcp::connector_update(
                &connector_id,
                name.as_deref(),
                url.as_deref(),
                transport.as_deref(),
                auth_type.as_deref(),
                url_param_name.as_deref(),
                credential_header_name.as_deref(),
                &headers,
                description.as_deref(),
                display_name.as_deref(),
                logo_url.as_deref(),
                active,
                oauth_scopes.as_deref(),
                oauth_send_resource,
            ),
            McpConnectorCommands::Delete { connector_id, yes } => {
                commands::mcp::connector_delete(&connector_id, yes)
            }
            McpConnectorCommands::Share { command } => match command {
                McpConnectorShareCommands::List { connector_id, json } => {
                    commands::mcp::share_list(&connector_id, json)
                }
                McpConnectorShareCommands::Add {
                    connector_id,
                    user,
                    public,
                } => commands::mcp::share_add(&connector_id, user.as_deref(), public),
                McpConnectorShareCommands::Remove {
                    connector_id,
                    user,
                    public,
                } => commands::mcp::share_remove(&connector_id, user.as_deref(), public),
            },
            McpConnectorCommands::Upload {
                name,
                version_tag,
                zip,
                env,
            } => commands::mcp::connector_upload(&zip, &name, &version_tag, &env),
            McpConnectorCommands::UploadGithub {
                name,
                version_tag,
                github_url,
                env,
            } => commands::mcp::connector_upload_github(&name, &version_tag, &github_url, &env),
            McpConnectorCommands::BuildStatus { connector_id, json } => {
                commands::mcp::connector_build_status(&connector_id, json)
            }
            McpConnectorCommands::Logs { connector_id, tail } => {
                commands::mcp::connector_logs(&connector_id, tail)
            }
            McpConnectorCommands::Consumers { connector_id, json } => {
                commands::mcp::connector_consumers(&connector_id, json)
            }
            McpConnectorCommands::Pin { connector_id } => {
                commands::mcp::connector_pin(&connector_id)
            }
            McpConnectorCommands::Unpin { connector_id } => {
                commands::mcp::connector_unpin(&connector_id)
            }
            McpConnectorCommands::Pinned { json } => commands::mcp::connector_pinned(json),
            McpConnectorCommands::Recent { json } => commands::mcp::connector_recent(json),
            McpConnectorCommands::GrantAgent {
                connector_id,
                agent,
            } => commands::mcp::connector_grant_agent(&connector_id, &agent),
            McpConnectorCommands::RevokeAgent {
                connector_id,
                agent,
            } => commands::mcp::connector_revoke_agent(&connector_id, &agent),
        },
        McpSubCommands::Credential { command } => match command {
            McpCredentialCommands::Set {
                connector_id,
                value,
            } => commands::mcp::credential_set(&connector_id, value.as_deref()),
            McpCredentialCommands::Status { connector_id, json } => {
                commands::mcp::credential_status(&connector_id, json)
            }
            McpCredentialCommands::Delete { connector_id, yes } => {
                commands::mcp::credential_delete(&connector_id, yes)
            }
        },
        McpSubCommands::Oauth { command } => match command {
            McpOauthCommands::Authorize {
                connector_id,
                client_id,
                redirect_url,
            } => commands::mcp::oauth_authorize(
                &connector_id,
                client_id.as_deref(),
                redirect_url.as_deref(),
            ),
            McpOauthCommands::Status { connector_id, json } => {
                commands::mcp::oauth_status(&connector_id, json)
            }
            McpOauthCommands::Revoke { connector_id, yes } => {
                commands::mcp::oauth_revoke(&connector_id, yes)
            }
        },
        McpSubCommands::ShareTargets { query, json } => commands::mcp::share_targets(&query, json),
        McpSubCommands::AgentTools { command } => match command {
            McpAgentToolsCommands::Connectors { agent, json } => {
                commands::mcp::agent_tools_connectors(&agent, json)
            }
            McpAgentToolsCommands::Enable {
                agent,
                connector_id,
            } => commands::mcp::agent_tools_enable(&agent, &connector_id),
            McpAgentToolsCommands::Disable {
                agent,
                connector_id,
            } => commands::mcp::agent_tools_disable(&agent, &connector_id),
            McpAgentToolsCommands::Tools {
                agent,
                connector_id,
                json,
            } => commands::mcp::agent_tools_tools(&agent, &connector_id, json),
            McpAgentToolsCommands::Rules { agent, json } => {
                commands::mcp::agent_tools_rules(&agent, json)
            }
            McpAgentToolsCommands::SetRule {
                agent,
                connector_id,
                pattern,
                stance,
            } => commands::mcp::agent_tools_set_rule(&agent, &connector_id, &pattern, &stance),
            McpAgentToolsCommands::Reset { agent, yes } => {
                commands::mcp::agent_tools_reset(&agent, yes)
            }
        },
    }
}
