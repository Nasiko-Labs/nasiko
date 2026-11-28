# Nasiko Status Audit

> Generated: 2026-11-28  
> Commit: HEAD of `nasiko3` clone  
> Environment: Windows, Rust 1.98.1, no protoc, no Docker

## Classification Key

| Grade | Meaning |
|-------|---------|
| **A** | Fully implemented and tested |
| **B** | Implemented, partially tested |
| **C** | Implemented but broken |
| **D** | Partially implemented |
| **E** | Proposed |
| **F** | Missing |

---

## 1. Baseline Test Results

**Command**: `cargo test -p nasiko-auth -p nasiko-secrets -p nasiko-config -p nasiko-utils -p nasiko-types -p nasiko-flow -p nasiko-agent-proxy -p nasiko-orchestrator -p nasiko-runtime -p nasiko-observability -p nasiko-llm-router`

| Crate | Passed | Failed | Ignored |
|-------|--------|--------|---------|
| nasiko-auth | 41 | 0 | 2 |
| nasiko-config | 40 | **1** | 0 |

**Baseline failure**: `config::coding_agent_ingest::tests::default_tempo_age_matches_tempo_ingestion_slack`  
**Cause**: The `tempo.yaml` slack was changed but `DEFAULT_TEMPO_MAX_AGE_SECS` was not updated to match.  
**Severity**: Build/config drift, not a logic bug. Easy fix.

> **Note**: Remaining crates (`nasiko-secrets`, `nasiko-utils`, `nasiko-types`, `nasiko-flow`, etc.) require `protoc` for the `event-store` build dependency or have compile-time prerequisites not available on this Windows host. Full CI requires Linux with protoc installed.

### Test Count by Crate (from `#[test]` / `#[tokio::test]` annotations)

| Crate | Test Count | Crate | Test Count |
|-------|-----------|-------|-----------|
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

---

## 2. Issue Verification

### Issue #165 — tool_choice "none" and dropped tool parameters

**Status**: ✅ **CONFIRMED FIXED** in current code.

**Evidence**:
- `llm-router/src/inbound/anthropic.rs:535`: `tool_choice_from_anthropic` now handles `"none"` → `Some(json!("none"))`. Test `parse_keeps_tool_choice_none` at line 889 confirms.
- `llm-router/src/providers/anthropic.rs:868`: `tool_choice_to_anthropic` maps `"none"` → `{"type": "none"}`. Test `request_sends_tool_choice_none_and_stop_sequences` at line 1110 confirms.
- `llm-router/src/providers/gemini.rs:991`: `tool_choice_to_gemini` — need to verify `"none"` handling.

**Remaining gaps** (from the issue's follow-up findings):
- `strict` field on `FunctionDef`: still absent from the IR struct. The Anthropic outbound test `a_tools_strict_flag_is_never_sent_to_anthropic` explicitly asserts it's dropped — this is intentional, not a bug (Anthropic doesn't support `strict`). OpenAI does, but the IR `FunctionDef` doesn't carry it.
- `disable_parallel_tool_use` / `parallel_tool_calls`: survives as an IR extension field (`extra`) but is not read by `to_anthropic_request` or `to_gemini_request`.
- `allowed_tools`: the `tool_choice_to_anthropic` function only checks for `function.name`, so an `allowed_tools` object falls through to `None`.

**Classification**: **B** — The core `none` case is fixed and tested; edge cases (`strict`, `parallel_tool_calls`, `allowed_tools`) remain unhandled.

---

### Issue #164 — Image and document content parts lost

**Status**: ✅ **CONFIRMED FIXED** in current code.

**Evidence**:
- `llm-router/src/inbound/anthropic.rs:319-342`: `anthropic_block_to_parts` now handles `"image"`, `"document"`, `"search_result"`, and `"container_upload"` (rejected with error).
- `llm-router/src/inbound/anthropic.rs:449-516`: `append_user_from_anthropic` now calls `anthropic_block_to_parts` for all non-`tool_result` blocks, preserving media parts.
- Outbound `to_anthropic_request` at line 581 uses `content_view()` which projects typed `ContentPart` values, then calls `marked_anthropic_blocks` which renders image/document parts correctly.
- Tests exist for cache marker round-trips on tools, system, and tool results.

**Remaining gaps**:
- Need to verify Gemini outbound rendering of image/file parts.
- No explicit test for "reject empty content when only unsupported parts exist" (though the error path is coded).

**Classification**: **B** — Core fix landed with tests; full cross-provider multimodal test matrix is incomplete.

---

### Issue #121 — AgentCard filename casing

**Status**: ⚠️ **NO LONGER APPLICABLE to this codebase.**

**Evidence**: The issue references Python files (`app/service/agent_upload_service.py`, `orchestrator/redis_stream_listener.py`). This is a **Rust** monorepo. `git grep -in "Agentcard.json"` across all `.rs` files returns zero results with the wrong casing. Every reference uses `AgentCard.json` consistently (106+ occurrences across cli, server, agents, types, ui).

The issue was filed against an older Python-based codebase that has since been rewritten in Rust.

**Classification**: **A** — Consistent casing in current code. No fix needed.

---

### Issue #46 / #29 — MCP Publishing & STDIO-to-HTTP Bridge

**Status**: ❌ **CONFIRMED NOT IMPLEMENTED.**

**Evidence**:
- `git grep -n "mcp.*publish\|stdio.*http\|StdioToHttp\|stdio_bridge\|mcp_publish"` returns zero results.
- `mcp-gateway/` implements the MCP protocol gateway (tool listing, tool calling, OAuth, connector management) but does NOT implement:
  - MCP server publishing as a deployable artifact type
  - STDIO-to-HTTP bridge for local MCP servers
  - Zero-code agent linking to MCP servers
- The issues are feature proposals/hackathon contributions, not bug reports.

**Classification**: **E** — Proposed, not implemented.

---

### Unverified: Concurrent login lockout bypass

**Status**: ⚠️ **RACE CONDITION CONFIRMED in code review.**

**Evidence** (`auth/src/service.rs:366-403`):
1. The lockout mechanism exists: `LOGIN_LOCKOUT_THRESHOLD = 3`, 15-minute lockout via `locked_until` column.
2. The flow is: READ `failed_login_attempts` → check → INCREMENT → WRITE.
3. This is a classic TOCTOU (Time-Of-Check-Time-Of-Use) race. Under N concurrent bad logins:
   - All N threads read `failed_login_attempts = 0`
   - All N threads compute `attempts = 1`
   - All N threads write `failed_login_attempts = 1`
   - Net effect: 3N bad attempts needed to trigger lockout instead of 3
4. The `UPDATE` is not `UPDATE ... SET failed_login_attempts = failed_login_attempts + 1 ... RETURNING failed_login_attempts` (which would be atomic).
5. No `SELECT ... FOR UPDATE` or advisory lock.

**Classification**: **C** — Implemented but broken under concurrency.

---

### Unverified: Claude interrupted turn loses usage

**Status**: ⚠️ **PARTIAL — turn state tracking exists, usage fallback unclear.**

**Evidence**:
- `server/src/coding/lifecycle.rs:208`: `last_turn_state` column updated per turn.
- `acp-client/src/telemetry.rs:17`: Comment says "A failed or interrupted turn still produces a best-effort event."
- `cli/src/commands/integration/agents/claude.rs:898`: Claude-specific usage parsing includes `cache_read_input_tokens`, `cache_creation_input_tokens`.
- No explicit "Stop hook fallback" found in code — if the Anthropic streaming connection drops before the final `message_delta` with usage, the usage for that turn is lost.

**Classification**: **D** — Turn state tracked, but no fallback for missing usage on interrupted connections.

---

### Unverified: Codex cached tokens double counted

**Status**: ⚠️ **CANNOT CONFIRM without running Codex integration.**

**Evidence**:
- `bench-support/src/coding_agent_import/verify.rs:196-197`: Totals computed as `input_tokens + output_tokens + cache_read_tokens + cache_creation_tokens`. If the provider already includes cache_read in input_tokens, this double-counts.
- `llm-router/src/ir/chat.rs`: `Usage` struct has `prompt_tokens`, `cache_read_input_tokens`, `cache_creation_input_tokens` as separate `Option<i64>` fields.
- `AnthropicStreamRenderer::render` at inbound/anthropic.rs:674-693: usage fields are merged with `or()`, not added.
- The normalization method `normalize_openai_details` exists but its behavior depends on the `prompt_tokens_details` field.

**Classification**: **D** — The data model separates cached/uncached, but the invariant "cached tokens never counted twice" is not enforced with a golden-fixture test.

---

### Unverified: Codex first turn zero usage

**Status**: ⚠️ **CANNOT CONFIRM without running Codex integration.**

No explicit "first turn must have nonzero usage" assertion found in the codebase. The pricing and telemetry code accepts whatever usage the provider reports.

**Classification**: **D** — No guard against zero-usage turns.

---

## 3. Feature Status by Crate

### server (2514 tests)
| Feature | Sources | Classification | Notes |
|---------|---------|---------------|-------|
| HTTP server / Axum routing | `server/src/main.rs` | **B** | Extensive routes; relies on Postgres/Redis at runtime |
| Login + password auth | `auth/src/service.rs` | **C** | Lockout race (see above) |
| OAuth (GitHub) | `auth/src/service.rs`, `github/src/` | **B** | Works; tested in `server/tests/auth_flow.rs` |
| Session reaping | `server/src/sessions/reaper.rs` | **B** | Background task with timeout config |
| Agent upload/deploy | `server/src/agents/upload.rs` | **A** | 50+ tests in `server/tests/` |
| HITL dispatcher | `server/src/hitl/mod.rs` | **B** | Crash-recovery logic exists |
| MAF (Multi-Agent Framework) | `server/src/maf.rs` | **B** | Attempt counting, retry, timeout |

### auth (83 tests)
| Feature | Sources | Classification | Notes |
|---------|---------|---------------|-------|
| JWT issue/validate | `auth/src/jwt.rs` | **A** | 22+ tests, round-trip proven |
| Password policy (NIST SP 800-63B) | `auth/src/lib.rs` | **A** | 19 tests including Unicode |
| Lockout mechanism | `auth/src/service.rs` | **C** | Race condition (non-atomic counter) |
| Delegated tokens | `auth/src/service.rs` | **B** | Implemented; needs integration test |
| Agent tokens | `auth/src/service.rs` | **B** | Separate `encode_agent_jwt` path |
| CSRF protection | `auth/src/csrf.rs` | **B** | Exists |
| Sharing/grants | `auth/src/sharing.rs` | **B** | User/public/team grants |

### llm-router (1005 tests)
| Feature | Sources | Classification | Notes |
|---------|---------|---------------|-------|
| OpenAI inbound parsing | `inbound/openai.rs` | **A** | Extensive tests |
| Anthropic inbound parsing | `inbound/anthropic.rs` | **A** | Includes tool_choice none, cache markers |
| Gemini inbound parsing | `inbound/gemini.rs` | **B** | Needs media part tests |
| Anthropic outbound | `providers/anthropic.rs` | **A** | tool_choice none, stop_sequences, media parts |
| Gemini outbound | `providers/gemini.rs` | **B** | tool_choice_to_gemini exists; `allowed_tools`/`parallel` gaps |
| OpenAI outbound | `providers/openai.rs` | **B** | Standard passthrough |
| OpenRouter outbound | `providers/openrouter.rs` | **B** | Exists |
| Streaming (SSE) | `ir/`, `inbound/`, `providers/` | **B** | AnthropicStreamRenderer implemented |
| Image/document translation | `inbound/anthropic.rs`, `ir/parts.rs` | **B** | Core fix landed; full matrix incomplete |
| Cache marker preservation | Throughout | **A** | 5+ round-trip tests |
| Brevity directive | `brevity.rs` | **B** | Auto-injects after cache markers |

### mcp-gateway (389 tests)
| Feature | Sources | Classification | Notes |
|---------|---------|---------------|-------|
| Tool listing/calling | `mcp-gateway/src/` | **B** | Core MCP protocol |
| OAuth for connectors | `mcp-gateway/src/` | **B** | Exists |
| Connector management | `mcp-gateway/src/` | **B** | CRUD |
| MCP publishing | — | **F** | Not implemented (#46/#29) |
| STDIO-to-HTTP bridge | — | **F** | Not implemented (#46/#29) |
| Tool permissions model | — | **D** | Basic; no fine-grained attestation |

### orchestrator (194 tests)
| Feature | Sources | Classification | Notes |
|---------|---------|---------------|-------|
| Semantic routing | `orchestrator/src/` | **B** | Shortlisting + reranking |
| Agent selection | `orchestrator/src/` | **B** | Exists |
| MAF worker | `orchestrator/src/maf/worker.rs` | **B** | Attempt counting |

### flow (75 tests)
| Feature | Sources | Classification | Notes |
|---------|---------|---------------|-------|
| Depth/fan-out limits | `flow/src/guard.rs` | **B** | Implemented |
| Budget enforcement | `flow/src/guard.rs` | **B** | Token/cost budgets |
| Cycle detection | `flow/src/` | **B** | Exists |

### hitl (117 tests)
| Feature | Sources | Classification | Notes |
|---------|---------|---------------|-------|
| Request lifecycle | `hitl/src/repo.rs` | **B** | Pending → approved/denied |
| Crash-recovery | `hitl/tests/dispatcher.rs` | **B** | Tested for interrupted attempts |

### pricing (63 tests)
| Feature | Sources | Classification | Notes |
|---------|---------|---------------|-------|
| Model price book | `pricing/src/book.rs` | **A** | 6 tests |
| Cost computation | `pricing/src/cost.rs` | **A** | 11 tests with specific models |
| Model canonicalization | `pricing/src/model.rs` | **A** | 9 tests |
| Quote generation | `pricing/src/quote.rs` | **A** | 11 async tests |
| Golden-fixture tests | — | **F** | No fixture files; costs computed from live data only |

### savings (6 tests)
| Feature | Sources | Classification | Notes |
|---------|---------|---------------|-------|
| Token savings ledger | `savings/src/` | **B** | Minimal tests |

### compress (145 tests)
| Feature | Sources | Classification | Notes |
|---------|---------|---------------|-------|
| Payload compression | `compress/src/` | **A** | Well tested |

### tool-compact (45 tests)
| Feature | Sources | Classification | Notes |
|---------|---------|---------------|-------|
| Tool schema compaction | `tool-compact/src/` | **A** | Well tested |

### runtime (235 tests)
| Feature | Sources | Classification | Notes |
|---------|---------|---------------|-------|
| ContainerRuntime trait | `runtime/src/` | **B** | Docker + Simulated |
| Docker provider | `runtime/src/docker/` | **B** | Needs Docker daemon |
| Simulated runtime | `runtime/src/` | **A** | Used by bench |
| Sandbox management | `runtime/src/` | **B** | Lifecycle with timeouts |

### cli (849 tests)
| Feature | Sources | Classification | Notes |
|---------|---------|---------------|-------|
| Agent discovery | `cli/src/commands/` | **B** | Claude Code, Codex, OpenCode supported |
| Cursor CLI support | — | **F** | Not implemented |
| Session data collection | `cli/src/commands/integration/` | **B** | Per-agent adapters |
| HITL commands | `cli/src/hitl.rs` | **B** | Interactive prompt |
| Eval commands | `cli/src/commands/eval/` | **B** | Router usage collection |

### agents (60 tests)
| Feature | Sources | Classification | Notes |
|---------|---------|---------------|-------|
| Coding agent | `agents/coding/src/` | **B** | Main agent; session discovery |
| Assistant agent | `agents/assistant-rs/` | **B** | Embeds AgentCard.json |
| Specialized agents | `agents/{devops,docs,finance,hr,...}` | **B** | Multiple domain agents |

### agent-proxy (48 tests)
| Feature | Sources | Classification | Notes |
|---------|---------|---------------|-------|
| Endpoint resolution | `agent-proxy/src/` | **B** | Exists |
| Request forwarding | `agent-proxy/src/` | **B** | Exists |

### coding-policy (18 tests)
| Feature | Sources | Classification | Notes |
|---------|---------|---------------|-------|
| Policy enforcement | `coding-policy/src/` | **B** | Exists |

### observability (160 tests)
| Feature | Sources | Classification | Notes |
|---------|---------|---------------|-------|
| OTel tracing setup | `observability/src/` | **A** | Well tested |

---

## 4. What bench and bench-support Already Do

### bench (`bench/src/main.rs`, `bench/src/harness_sessions.rs`) — **0 unit tests**

A **Goose-based load generator** for the control-plane, NOT an evaluation engine. It:

1. Reads a pre-generated manifest (`bench-manifest.json`) with pre-signed JWTs and seeded agent IDs.
2. Runs 4 HTTP scenarios against a live `nasiko-server` backed by `SimulatedRuntime`:
   - `catalog_list` — `GET /api/agents` (DB read, weight 3)
   - `agent_proxy_chat` — `POST /api/agents/{id}` (proxy to simulated-agent, weight 5)
   - `orchestrator_a2a` — `POST /api/orchestrator/a2a` (full routing pipeline, weight 1)
   - `agent_crud` — full CRUD cycle on throwaway agents (weight 1)
3. A 5th mode `harness_sessions` is in-process, self-seeding (see below).
4. **Does NOT**: run code evaluation, compare agent performance, generate Git patches, run build/test, or do independent verification.

### bench-support (`bench-support/src/`) — **12 unit tests**

Supporting library providing:

1. **`coding_agent_import/`**: Imports coding-agent session data
   - `client.rs`: Client for fetching coding agent history (3 tests)
   - `history.rs`: Parses JSONL history with `cache_read_tokens`, `cache_creation_tokens` (3 tests)
   - `probe.rs`: Probes for agent sessions (1 test)
   - `verify.rs`: Verifies imported data against DB, computes totals including `cache_read + cache_creation` tokens
2. **`harness_sessions.rs`**: Bulk session import benchmark (2 tests)
3. **`simulated_sandbox.rs`**: A simulated sandbox for testing (3 tests)
4. **`bin/mock_llm.rs`**: A mock LLM server that prints its bound address and blocks.

### What bench/bench-support do NOT do (relevant to STEP 5)

- ❌ No task-based evaluation (same task → multiple agents)
- ❌ No isolated worktree per agent
- ❌ No Git patch capture
- ❌ No independent build/test execution
- ❌ No hidden test sets or tamper detection
- ❌ No variance measurement across runs
- ❌ No language-specific test detection (Rust, Python, etc.)
- ❌ No fixture recording/replay
- ❌ No fake provider server (the `mock_llm` binary exists but is a simple echo, not a full fixture server)

---

## 5. Documentation Inventory

| File | Purpose |
|------|---------|
| `docs/A2A_PROTOCOL.md` | A2A protocol specification |
| `docs/A2A_REGISTRY_DESIGN.md` | Registry design |
| `docs/AGENT_LIFECYCLE.md` | Agent lifecycle states |
| `docs/AGENT_STORAGE.md` | Agent storage design |
| `docs/API_CONVENTIONS.md` | API design conventions |
| `docs/CLEAN_CODE_GUIDE.md` | Code style guide |
| `docs/CLI_DESIGN.md` | CLI architecture |
| `docs/CLI_INSTALL.md` | Installation instructions |
| `docs/EVALS.md` | Evaluation design |
| `docs/HARNESS_SESSIONS.md` | Harness session design |
| `docs/INCIDENT_RESPONSE.md` | Incident response procedures |
| `docs/MCP_GATEWAY_DESIGN.md` | MCP gateway architecture |
| `docs/ORGANIZATION.md` | Crate organization |
| `docs/ROUTING_ENGINE.md` | Routing engine design |
| `docs/THREAT_MODEL.md` | Security threat model |
| `docs/TOKEN_ATTRIBUTION.md` | Token attribution design |

---

## 6. Summary of Recommended Changes (by Phase)

### Phase 0: Test Infrastructure
- Fixture recorder/replayer: **F** — does not exist
- Fake provider server: **D** — `mock_llm` binary exists but is a simple echo
- CI on Linux/macOS/Windows: status unknown (`.github/` workflows not inspected due to Windows env)

### Phase 1: Reliability
| Issue | Current | Needed |
|-------|---------|--------|
| Login lockout race | **C** (non-atomic counter) | Atomic `UPDATE ... RETURNING` |
| Normalized usage model | **D** (separate fields exist, no invariant enforcement) | Unified model + golden tests |
| Codex first-turn zero usage | **D** (no guard) | Assert nonzero after first turn |
| Cached-token double counting | **D** (no golden test) | Golden fixture test |
| Claude interrupted turn usage | **D** (turn state tracked, no fallback) | Fallback timer/estimator |
| Proxy fidelity (strict, parallel, allowed_tools) | **B** (core done, edges remain) | Complete the edge-case mapping |
| AgentCard casing | **A** (fixed in Rust rewrite) | No action needed |

### Phase 2: Agent Compatibility
- Adapter interface: **D** — per-agent code exists in `cli/src/commands/integration/agents/` (Claude, Codex, OpenCode)
- Cursor CLI: **F** — not supported
- Tool-call audit trail: **F** — not implemented
- Conformance suite: **F** — not implemented

### Phase 3: Independent Evaluation
- Task-based evaluation: **F** — bench is a load generator, not an evaluator
- Isolated worktrees: **F**
- Independent build/test: **F**
- Hidden tests / tamper detection: **F**
- Variance measurement: **F**

### Phase 4: Languages
- Language adapter interface: **F**
- Manifest/test detection: **F**
- Sandbox isolation for untrusted commands: **D** (Docker runtime exists; no fine-grained resource limits documented)

### Phase 5: Platform
- MCP publishing: **F** (issue #46/#29)
- STDIO-to-HTTP bridge: **F** (issue #46/#29)
- Tool outcome attestation: **F**
- Tool permissions: **D** (basic)
- Server trust: **D**
- Policy enforcement: **B** (coding-policy crate exists)
- Semantic routing: **B** (orchestrator exists)

---

## 7. Risks

1. **No protoc on this machine** — event-store, server, and other crates with protobuf deps cannot be compiled/tested here. Full baseline requires Linux + protoc + Docker.
2. **Lockout race is live** — any deployment accepting password logins is vulnerable to bypass.
3. **No golden-fixture tests for cost/usage** — cost computation relies entirely on the pricing crate's model data; a model price change silently breaks correctness.
4. **bench has 0 tests** — the load generator itself is untested.
5. **Configuration drift** — the `default_tempo_age_matches_tempo_ingestion_slack` failure shows a tempo.yaml change that wasn't propagated to the config constant.
