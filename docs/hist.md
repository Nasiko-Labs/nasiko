# Nasiko Platform — Implementation History & Status Tracker

> Last Updated: 2026-11-28  
> Maintainer: Audit Session  
> Repository: `nasiko3` (Rust monorepo, 37 crates)

---

## Legend

| Symbol | Meaning |
|--------|---------|
| ✅ | Implemented and working |
| ⚠️ | Implemented but has known issues |
| 🔧 | Partially implemented / in progress |
| ❌ | Not implemented |
| 🧪 | Has tests |
| 🚫 | No tests |

---

## 1. CORE INFRASTRUCTURE

### 1.1 Server (`server/`) — 2514 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Axum HTTP server | ✅ | 🧪 | Main control plane at `server/src/main.rs` |
| API routing | ✅ | 🧪 | RESTful + A2A endpoints |
| Agent CRUD | ✅ | 🧪 | Create, read, update, delete agents |
| Agent upload/deploy | ✅ | 🧪 | Zip/tar.gz with AgentCard.json + Dockerfile |
| Agent version immutability | ✅ | 🧪 | Version re-upload blocked; 5+ tests |
| Session management | ✅ | 🧪 | Chat sessions with turn tracking |
| Session reaping | ✅ | 🧪 | Background task with configurable timeout |
| Catalog import | ✅ | 🧪 | Import agents from archives |
| GitHub clone & deploy | ✅ | 🧪 | Clone repo → extract → deploy |
| MAF (Multi-Agent Framework) | ✅ | 🧪 | Execution queue with attempt counting |
| HITL dispatcher | ✅ | 🧪 | Human-in-the-loop with crash recovery |
| Coding session lifecycle | ✅ | 🧪 | Turn states: running → completed/interrupted |
| OpenAPI/Swagger docs | ✅ | 🧪 | Via utoipa + swagger-ui |
| Agent proxy routes | ✅ | 🧪 | Forward requests to agent endpoints |
| Harness turn E2E | ✅ | 🧪 | End-to-end harness session tests |
| Error reporting (Sentry) | ✅ | 🚫 | Conditional on `SENTRY_DSN` env var |
| Background task timeout handling | ⚠️ | 🧪 | Config exists; edge cases under review |
| Rate limiting | ❌ | 🚫 | No per-user/per-agent rate limiting |
| Webhook notifications | ❌ | 🚫 | No webhook on deploy/session events |

### 1.2 Auth (`auth/`) — 83 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| JWT issue/validate | ✅ | 🧪 22 tests | Round-trip proven, expiry checked |
| Agent JWT tokens | ✅ | 🧪 | Separate `encode_agent_jwt` path |
| Password hashing (bcrypt) | ✅ | 🧪 19 tests | Cost-12, async-safe |
| Password policy (NIST SP 800-63B) | ✅ | 🧪 | Unicode-aware, length bounds, class checks |
| Login lockout mechanism | ⚠️ | 🧪 | **BUG**: Non-atomic counter — race condition under concurrent logins. Threshold=3, lockout=15min |
| Constant-time unknown-name rejection | ✅ | 🧪 | DUMMY_HASH ensures same bcrypt cost |
| OAuth upsert (GitHub SSO) | ✅ | 🧪 | Finds by provider_id → verified email → creates |
| Deactivated account rejection | ✅ | 🧪 | OAuth + password paths both check `is_active` |
| Soft-delete safety | ✅ | 🧪 | `deleted_at IS NULL` checked everywhere |
| Token revocation (single) | ✅ | 🧪 | By JTI hash |
| Token revocation (all user) | ✅ | 🧪 | By user_id |
| Token revocation (all agent) | ✅ | 🧪 | By agent_id |
| Token revocation (global) | ✅ | 🧪 | All live tokens |
| Delegated tokens | ✅ | 🧪 | Scoped, TTL-limited, parent-chained |
| CSRF protection | ✅ | 🧪 | `auth/src/csrf.rs` |
| Sharing/grants (OSS) | ✅ | 🧪 | User + public grants; team grants EE-only |
| Admin role check | ✅ | 🧪 | DB-read at check time, not from token |
| Multi-factor auth | ❌ | 🚫 | Not implemented |
| API key authentication | ❌ | 🚫 | Only JWT-based auth |

### 1.3 Config (`config/`) — 89 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Environment-based config | ✅ | 🧪 | All `NASIKO_*` vars |
| Seed agents from env | ✅ | 🧪 | Parse SEED_AGENTS JSON |
| Sandbox provider selection | ✅ | 🧪 | Docker, runsc, off |
| Park window / idle TTL | ✅ | 🧪 | Floor enforcement, grace period |
| Startup budget clamping | ✅ | 🧪 | Out-of-range values clamped with warning |
| Storage provider (S3/local) | ✅ | 🧪 | S3 credentials validated |
| Registry aliases | ✅ | 🧪 | Blank/self aliases dropped |
| Base URL normalization | ✅ | 🧪 | Trailing `/v1` stripped |
| Identity key derivation | ✅ | 🧪 | Dedicated key > prefixed JWT secret > fallback |
| Tempo ingestion config | ⚠️ | 🧪 | **FAILING TEST**: `default_tempo_age_matches_tempo_ingestion_slack` — config constant out of sync with tempo.yaml |
| Tiering config | ✅ | 🧪 | Requires explicit cold path |
| Trace usage window | ✅ | 🧪 | Must exceed overlap |

### 1.4 Secrets (`secrets/`) — 26 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| AES-256-GCM encryption | ✅ | 🧪 | Encrypt/decrypt round-trip |
| HKDF-SHA256 per-scope key derivation | ✅ | 🧪 | Scope-isolated keys |
| Key validation | ✅ | 🧪 | Base64, 32-byte length checked |

---

## 2. LLM ROUTING & PROXY

### 2.1 LLM Router (`llm-router/`) — 1005 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| OpenAI inbound parsing | ✅ | 🧪 | Full tool/message/streaming support |
| Anthropic inbound parsing | ✅ | 🧪 | system, tools, tool_choice, cache markers |
| Gemini inbound parsing | ✅ | 🧪 | Exists; needs media part tests |
| tool_choice `"none"` handling | ✅ | 🧪 | **Fixed** (#165). Inbound + outbound both handle `none` |
| tool_choice `"auto"` / `"required"` | ✅ | 🧪 | Bidirectional mapping |
| tool_choice `"tool"` (specific) | ✅ | 🧪 | Maps function name |
| Image content parts | ✅ | 🧪 | **Fixed** (#164). base64 + URL sources |
| Document content parts | ✅ | 🧪 | **Fixed** (#164). PDF, text, content documents |
| Search result parts | ✅ | 🧪 | Rendered as text |
| Cache marker preservation | ✅ | 🧪 5+ tests | Round-trip through inbound → IR → outbound |
| Cache marker auto-injection | ✅ | 🧪 | Anthropic: 5-min ephemeral on last block |
| Brevity directive | ✅ | 🧪 | Auto-injects after cache markers |
| Anthropic outbound rendering | ✅ | 🧪 | system field, tools, tool_choice, media blocks |
| Gemini outbound rendering | ✅ | 🧪 | tool_choice_to_gemini exists |
| OpenAI outbound passthrough | ✅ | 🧪 | Near-passthrough with extra field preservation |
| OpenRouter outbound | ✅ | 🧪 | Exists |
| Streaming SSE (OpenAI shape) | ✅ | 🧪 | IR chunk → SSE rendering |
| Streaming SSE (Anthropic shape) | ✅ | 🧪 | AnthropicStreamRenderer |
| Usage normalization (OpenAI) | ✅ | 🧪 | `prompt_tokens_details.cached_tokens` → flat field |
| Usage normalization (Anthropic) | ✅ | 🧪 | Flat fields preserved; no double-subtraction |
| Usage normalization (Gemini) | ✅ | 🧪 | Adapter subtracts cached at mapping site |
| Droppable param detection | ✅ | 🧪 | Anthropic 400 → retry without deprecated param |
| `strict` on FunctionDef | ✅ | 🧪 | Preserved in IR; intentionally not sent to Anthropic |
| `parallel_tool_calls` preservation | ⚠️ | 🚫 | In IR `extra` but not read by outbound providers |
| `allowed_tools` preservation | ⚠️ | 🚫 | Falls through to `None` in outbound |
| `disable_parallel_tool_use` | ⚠️ | 🚫 | In IR `extra` but not forwarded |
| Provider fallback / retry | 🔧 | 🧪 | Fallback models configured; retry on droppable params |
| Multi-modal round-trip tests | 🔧 | 🧪 | Anthropic done; Gemini/OpenAI incomplete |
| container_upload blocks | ⚠️ | 🧪 | Rejected with error (intentional — no sandbox) |

### 2.2 Agent Proxy (`agent-proxy/`) — 48 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Endpoint resolution | ✅ | 🧪 | Resolves agent to target URL |
| Request forwarding | ✅ | 🧪 | Proxies HTTP requests |
| Header preservation | ✅ | 🧪 | Auth headers forwarded |

### 2.3 Compress (`compress/`) — 145 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Payload compression | ✅ | 🧪 | Well tested |
| Zstd support | ✅ | 🧪 | Via zstd crate |

### 2.4 Tool Compact (`tool-compact/`) — 45 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Tool schema compaction | ✅ | 🧪 | Reduces tool definition size |

---

## 3. AGENT RUNTIME & MANAGEMENT

### 3.1 Runtime (`runtime/`) — 235 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| ContainerRuntime trait | ✅ | 🧪 | Pluggable runtime interface |
| Docker provider | ✅ | 🧪 | Full lifecycle; needs Docker daemon |
| Simulated runtime | ✅ | 🧪 | Used by bench; in-process |
| Sandbox management | ✅ | 🧪 | Create, start, stop, remove |
| Leftover cleanup | ✅ | 🧪 | Removes containers from interrupted attempts |
| gVisor (runsc) support | ✅ | 🧪 | Config option; needs runsc binary |
| Resource limits | 🔧 | 🚫 | No fine-grained CPU/memory limits documented |

### 3.2 Agents (`agents/`) — 60 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Coding agent | ✅ | 🧪 | Main agent; session discovery, usage reporting |
| Assistant agent (Rust) | ✅ | 🧪 | Embeds AgentCard.json |
| Nutrition agent | ✅ | 🧪 | Embeds AgentCard.json |
| DevOps agent | ✅ | 🧪 | Infrastructure management |
| Docs agent | ✅ | 🧪 | Documentation generation |
| Finance agent | ✅ | 🧪 | Financial analysis |
| HR agent | ✅ | 🧪 | HR operations |
| Infra agent | ✅ | 🧪 | Infrastructure monitoring |
| Legal agent | ✅ | 🧪 | Legal document review |
| Paper agent | ✅ | 🧪 | Research paper analysis |
| Repo-watch agent | ✅ | 🧪 | Repository monitoring |
| AgentCard.json casing | ✅ | 🧪 | **Fixed** (#121). Consistent `AgentCard.json` everywhere (106+ refs) |

### 3.3 Coding Policy (`coding-policy/`) — 18 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Policy enforcement | ✅ | 🧪 | Exists |

---

## 4. ORCHESTRATION & FLOW

### 4.1 Orchestrator (`orchestrator/`) — 194 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Semantic routing | ✅ | 🧪 | Shortlisting + reranking |
| Agent selection | ✅ | 🧪 | Exists |
| MAF worker | ✅ | 🧪 | Attempt counting, retry logic |

### 4.2 Flow (`flow/`) — 75 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Depth limits | ✅ | 🧪 | Maximum call depth enforced |
| Fan-out limits | ✅ | 🧪 | Maximum concurrent branches |
| Budget enforcement | ✅ | 🧪 | Token/cost budgets |
| Cycle detection | ✅ | 🧪 | Prevents infinite loops |

### 4.3 HITL (`hitl/`) — 117 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Request lifecycle | ✅ | 🧪 | Pending → approved/denied |
| Crash-interrupted recovery | ✅ | 🧪 | Tested for interrupted attempts |
| Authorization model | ✅ | 🧪 | Per-request auth |

---

## 5. MCP & PROTOCOLS

### 5.1 MCP Gateway (`mcp-gateway/`) — 389 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| MCP tool listing | ✅ | 🧪 | Lists available tools |
| MCP tool calling | ✅ | 🧪 | Executes tool calls |
| OAuth for connectors | ✅ | 🧪 | OAuth2 flow |
| Connector management | ✅ | 🧪 | CRUD operations |
| MCP server publishing | ❌ | 🚫 | **NOT IMPLEMENTED** (#46/#29) |
| STDIO-to-HTTP bridge | ❌ | 🚫 | **NOT IMPLEMENTED** (#46/#29) |
| Zero-code agent linking | ❌ | 🚫 | **NOT IMPLEMENTED** (#46/#29) |
| Tool permissions (fine-grained) | 🔧 | 🚫 | Basic; no attestation model |

### 5.2 Types (`types/`) — 161 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| A2A protocol types | ✅ | 🧪 | AgentCard, Task, Message, etc. |
| Transport path extraction | ✅ | 🧪 | From AgentCard JSON |
| Build send request helper | ✅ | 🧪 | Used by bench |

### 5.3 ACP Client (`acp-client/`) — 31 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| ACP protocol client | ✅ | 🧪 | Agent Client Protocol SDK |
| Telemetry events | ✅ | 🧪 | Best-effort events on interrupted turns |
| Private CA WebSocket | ✅ | 🧪 | Custom rustls config with private root |

### 5.4 Harness Shim (`harness-shim/`) — 100 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| In-sandbox ACP shim | ✅ | 🧪 | Bridges sandbox ↔ ACP |

---

## 6. PRICING, SAVINGS & USAGE

### 6.1 Pricing (`pricing/`) — 63 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Model price book | ✅ | 🧪 6 tests | Lookup by model name |
| Cost computation | ✅ | 🧪 11 tests | Per-token costs with cache rates |
| Model canonicalization | ✅ | 🧪 9 tests | Normalize model names |
| Quote generation | ✅ | 🧪 11 async tests | Async pricing quotes |
| Golden-fixture tests for costs | ❌ | 🚫 | **MISSING**: No fixture files; costs computed from live data only |

### 6.2 Savings (`savings/`) — 6 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Token savings ledger | ✅ | 🧪 | Minimal tests |

---

## 7. CLI & INTEGRATIONS

### 7.1 CLI (`cli/`) — 849 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Agent discovery (Claude Code) | ✅ | 🧪 | Discovers local Claude Code sessions |
| Agent discovery (Codex) | ✅ | 🧪 | Discovers Codex sessions |
| Agent discovery (OpenCode) | ✅ | 🧪 | Discovers OpenCode sessions |
| Cursor CLI support | ❌ | 🚫 | **NOT IMPLEMENTED** |
| Session data collection | ✅ | 🧪 | Per-agent adapters |
| HITL commands | ✅ | 🧪 | Interactive prompt with SIGINT guard |
| Connect/disconnect flow | ✅ | 🧪 | Agent lifecycle |
| Agent build command | ✅ | 🧪 | Local agent building |
| Agent deploy command | ✅ | 🧪 | Push to server |
| Agent scaffold command | ✅ | 🧪 | Generate project template |
| Agent validate command | ✅ | 🧪 | Validate AgentCard.json |
| Skill management | ✅ | 🧪 | Add/remove skills |
| Version prompt | ✅ | 🧪 | Interactive version selection |
| Eval router usage | ✅ | 🧪 | Collect + display router usage |
| Completions (shell) | ✅ | 🧪 | bash/zsh/fish completions |
| Man page generation | ✅ | 🧪 | Via clap_mangen |

### 7.2 GitHub (`github/`) — 57 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| GitHub OAuth flow | ✅ | 🧪 | Authorization + token exchange |
| Repo import | ✅ | 🧪 | Clone + extract + deploy |

### 7.3 Session Token (`session-token/`) — 13 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Session-bound tokens | ✅ | 🧪 | Short-lived, session-scoped |

---

## 8. OBSERVABILITY & INFRA

### 8.1 Observability (`observability/`) — 160 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| OpenTelemetry tracing setup | ✅ | 🧪 | Well tested |
| Metrics API | ✅ | 🧪 | Via opentelemetry metrics |
| Log pipeline | ✅ | 🧪 | Tracing subscriber with env-filter |

### 8.2 Redis (`redis/`) — 2 tests

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Redis connection pool | ✅ | 🧪 | Connection manager |

### 8.3 Leader (`leader/`) — 1 test

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Leader election | ✅ | 🧪 | Single test |

### 8.4 Event Store (`event-store/`) — 53 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Event ingestion | ✅ | 🧪 | Lance columnar storage |
| Drain batch recovery | ✅ | 🧪 | Interrupted batch completion |
| **Requires protoc** | ⚠️ | — | Cannot compile without protoc in PATH |

### 8.5 OCI (`oci/`) — 33 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| OCI / S3 storage | ✅ | 🧪 | Object store for agent artifacts |

### 8.6 SPA (`spa/`) — 15 tests

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Embedded frontend | ✅ | 🧪 | Rust-embedded SPA assets |

---

## 9. BENCHMARKING & EVALUATION

### 9.1 Bench (`bench/`) — **0 tests** 🚫

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Goose load generator | ✅ | 🚫 | 4 HTTP scenarios: catalog_list, agent_proxy_chat, orchestrator_a2a, agent_crud |
| Harness sessions mode | ✅ | 🚫 | In-process, self-seeding |
| Manifest reader | ✅ | 🚫 | Pre-signed JWTs + agent IDs |
| Task-based evaluation | ❌ | 🚫 | **NOT A TASK EVALUATOR** — it's a load generator |
| Isolated worktrees | ❌ | 🚫 | Not implemented |
| Independent build/test | ❌ | 🚫 | Not implemented |
| Git patch capture | ❌ | 🚫 | Not implemented |
| Hidden test sets | ❌ | 🚫 | Not implemented |
| Tamper detection | ❌ | 🚫 | Not implemented |
| Variance measurement | ❌ | 🚫 | Not implemented |

### 9.2 Bench-Support (`bench-support/`) — 12 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Mock LLM server | ✅ | 🚫 | Echo server; OpenAI-compatible, streaming + flat |
| Coding agent import client | ✅ | 🧪 3 tests | Fetches session history |
| History parser | ✅ | 🧪 3 tests | JSONL with cache tokens |
| Import verifier | ✅ | 🧪 | Verifies against DB totals |
| Session probe | ✅ | 🧪 1 test | Probes for sessions |
| Simulated sandbox | ✅ | 🧪 3 tests | For testing without Docker |
| Server builder | ✅ | 🚫 | Builds test AppState |
| Config builder | ✅ | 🚫 | Builds bench-specific Config |
| Seed utility | ✅ | 🚫 | Seeds users/agents for bench |
| Fixture recorder/replayer | ❌ | 🚫 | **NOT IMPLEMENTED** — Phase 0 deliverable |
| Fake provider server (fixture-driven) | ❌ | 🚫 | **NOT IMPLEMENTED** — Phase 0 deliverable |

### 9.3 Evals (`evals/`) — 90 tests 🧪

| Feature | Status | Tests | Notes |
|---------|--------|-------|-------|
| Evaluation framework | ✅ | 🧪 | Exists |

---

## 10. KNOWN BUGS & ISSUES

### 10.1 Confirmed Bugs

| ID | Description | Location | Severity | Status |
|----|-------------|----------|----------|--------|
| BUG-1 | Login lockout race condition (non-atomic counter) | `auth/src/service.rs:366-403` | **HIGH** | Open |
| BUG-2 | Config tempo constant out of sync | `config/src/coding_agent_ingest.rs:75` | LOW | Open |

### 10.2 Tracked GitHub Issues

| Issue | Title | Status in Code | Notes |
|-------|-------|---------------|-------|
| #165 | tool_choice none + dropped params | ✅ **FIXED** | `none` handled; `parallel_tool_calls`/`allowed_tools` gaps remain |
| #164 | Image and document parts lost | ✅ **FIXED** | Anthropic block → ContentPart translation works |
| #121 | AgentCard filename casing | ✅ **N/A** | Old Python issue; Rust code is consistent |
| #46 | MCP Server Publishing | ❌ **NOT STARTED** | Feature proposal |
| #29 | STDIO-to-HTTP bridge | ❌ **NOT STARTED** | Feature proposal |

### 10.3 Unverified Concerns (from issue tracker)

| Concern | Evidence | Verdict |
|---------|----------|---------|
| Claude interrupted turn loses usage | Turn state tracked (`last_turn_state`); no fallback for missing final `message_delta` | **Plausible** — no stop-hook fallback |
| Codex cached tokens double counted | `bench-support` sums `input + output + cache_read + cache_creation`; if provider includes cache_read in input, it's counted twice | **Plausible** — no golden-fixture test |
| Codex first turn zero usage | No assertion against zero-usage turns | **Plausible** — no guard |
| Concurrent login bypass | Non-atomic READ→WRITE in lockout | **Confirmed** — race condition |

---

## 11. DOCUMENTATION STATUS

| File | Exists | Current |
|------|--------|---------|
| `README.md` | ✅ | Architecture overview, getting started |
| `CONTRIBUTING.md` | ✅ | Build reqs, test workflow |
| `docs/A2A_PROTOCOL.md` | ✅ | A2A protocol spec |
| `docs/A2A_REGISTRY_DESIGN.md` | ✅ | Registry design |
| `docs/AGENT_LIFECYCLE.md` | ✅ | Agent lifecycle states |
| `docs/AGENT_STORAGE.md` | ✅ | Storage design |
| `docs/API_CONVENTIONS.md` | ✅ | API conventions |
| `docs/CLEAN_CODE_GUIDE.md` | ✅ | Code style |
| `docs/CLI_DESIGN.md` | ✅ | CLI architecture |
| `docs/CLI_INSTALL.md` | ✅ | Installation |
| `docs/EVALS.md` | ✅ | Evaluation design |
| `docs/HARNESS_SESSIONS.md` | ✅ | Harness sessions |
| `docs/INCIDENT_RESPONSE.md` | ✅ | Incident procedures |
| `docs/MCP_GATEWAY_DESIGN.md` | ✅ | MCP gateway |
| `docs/ORGANIZATION.md` | ✅ | Crate organization |
| `docs/ROUTING_ENGINE.md` | ✅ | Routing engine |
| `docs/THREAT_MODEL.md` | ✅ | Security threats |
| `docs/TOKEN_ATTRIBUTION.md` | ✅ | Token attribution |
| `docs/status.md` | ✅ | Audit report (this session) |
| `docs/hist.md` | ✅ | This file |
| ADR (Architecture Decision Records) | ❌ | None found |

---

## 12. CI/CD STATUS

| Item | Status | Notes |
|------|--------|-------|
| `.github/workflows/notify-private.yml` | ✅ | Exists (private notification) |
| `.github/workflows/ci.yml` | ❌ | **NOT IMPLEMENTED** — Phase 0 deliverable |
| Linux CI | ❌ | Not in repo |
| Windows CI | ❌ | Not in repo |
| macOS CI | ❌ | Not in repo |
| `cargo fmt --check` gate | ❌ | Not automated |
| `cargo clippy` gate | ❌ | Not automated |
| Automated test run | ❌ | Not in CI |

---

## 13. ENVIRONMENT CONSTRAINTS

| Requirement | Available | Notes |
|-------------|-----------|-------|
| Rust 1.98.1 | ✅ | Installed |
| Cargo 1.98.1 | ✅ | Installed |
| protoc | ❌ | Required for event-store (Lance/protobuf) |
| Docker | ❌ | Required for runtime tests |
| PostgreSQL | ❌ | Required for server integration tests |
| Redis | ❌ | Required for server integration tests |
| Node.js | ❓ | For SPA/UI builds |

---

## 14. ROADMAP PHASES

| Phase | Focus | Status |
|-------|-------|--------|
| **Phase 0** | Test Infrastructure (fixtures, fake provider, CI) | 🔧 **IN PROGRESS** |
| Phase 1 | Reliability (lockout fix, usage model, proxy fidelity) | ❌ Not started |
| Phase 2 | Agent Compatibility (adapter interface, Cursor, conformance) | ❌ Not started |
| Phase 3 | Independent Evaluation (task-based eval, isolated worktrees) | ❌ Not started |
| Phase 4 | Languages (Rust, Python, TS, JS, Go, Java adapters) | ❌ Not started |
| Phase 5 | Platform (MCP publish, STDIO bridge, attestation, trust) | ❌ Not started |

---

## 15. TEST INVENTORY SUMMARY

| Crate | Tests | Crate | Tests |
|-------|-------|-------|-------|
| server | 2514 | flow | 75 |
| llm-router | 1005 | pricing | 63 |
| cli | 849 | agents | 60 |
| mcp-gateway | 389 | github | 57 |
| runtime | 235 | event-store | 53 |
| orchestrator | 194 | agent-proxy | 48 |
| types | 161 | tool-compact | 45 |
| observability | 160 | oci | 33 |
| compress | 145 | acp-client | 31 |
| hitl | 117 | secrets | 26 |
| harness-shim | 100 | coding-policy | 18 |
| react-agent | 96 | spa | 15 |
| evals | 90 | session-token | 13 |
| config | 89 | bench-support | 12 |
| utils | 87 | savings | 6 |
| auth | 83 | redis | 2 |
| | | leader | 1 |
| | | **bench** | **0** |
| | | **TOTAL** | **~6,900+** |
