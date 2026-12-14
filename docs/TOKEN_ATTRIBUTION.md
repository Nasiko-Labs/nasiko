# Token Attribution via `traceparent`

How the platform answers "which user burned these tokens?" for every LLM call, across
any agent language. Developer-facing contract lives in
[AGENT_LIFECYCLE.md](AGENT_LIFECYCLE.md); this is the design.

## The identity model

Two identities ride on every agent→LLM call; neither is optional — a call that
cannot present both is **rejected**, not served (see "Strict enforcement" below):

| Identity | Carrier | Set by |
|---|---|---|
| **Agent** | `Authorization: Bearer <jwt>` — minted at deploy, injected as `OPENAI_API_KEY` | platform |
| **User/session** | `traceparent` header — W3C trace context whose **trace_id is the flow id** | agent (forwarded from its inbound request) |

The LLM router verifies the JWT to know *which agent* is calling. The `traceparent`
trace_id names a row in the `flows` table — written synchronously by the agent proxy
**before** the request reaches the agent — which carries `user_id` and
`metadata.context_id`. Joining the two yields per-user, per-session token usage with no
agent cooperation beyond header forwarding.

```
user ──► /api/orchestrator/a2a ──► agent_proxy writes flows row (user_id, context_id)
                                        │  forwards request + traceparent
                                        ▼
                                     agent ──► LLM router (JWT + traceparent)
                                        │        │
                                        │        ▼
                                        │   attribution::resolve:
                                        │     trace_id → flows row → user_id, context_id
                                        ▼
                                   token_usage row (user_id, session_id, attribution source)
```

## Attribution resolution (`llm-router/src/routing/attribution.rs`)

Calls that authenticate with a session token (interactive coding-agent sessions, whose CLIs
forward no `traceparent`) bill the token's user and take their flow from the session: the
`traceparent`'s flow when it belongs to the token's session, that user owns it and the token's agent
is a participant, else the session's newest such flow, else the flow the token was minted with.

For agent calls there is exactly one path — **`traceparent`, resolved, or rejected**:

1. The header's trace_id is looked up in `flows`. Billing:
   `token_usage.user_id` = the flow's **caller** (`flows.user_id`), never the
   agent's owner — an agent serving another user's traffic bills that user.
2. The JWT-authenticated agent must be a **participant** of that flow (the flow was
   dispatched to it). This binds the two identities: without it, agent A could name
   agent B's flow and drain another user's token budget or misbill them.
3. Anything else — header absent, malformed, trace_id with no live `flows` row, or a
   flow the calling agent is not part of — is rejected with `403` (see below).

The caller also decides **whose config and keys** the call runs on. The owner on their own agent
keeps the agent's attached config, else their default; when that finds no key (`GatewayError::NoApiKey`),
the deployment's payer may cover the call with `Payer::Platform`, which runs it on the platform's default
model and own key with no config, pin or requested model read (`resolver::ConfigSubject::Platform`), or
refuse it with the `429` below. The default payer never does. Anyone else, a user the agent is shared
with, runs on *their own* config and `user_secrets` (`resolver::ConfigSubject::SharedUser`): the
config they chose for this agent (`PUT /api/agents/{id}/my-llm-config`), else their default. The
agent's attached config, its model pin and the owner's keys are not read for them, unless the
deployment's `payer::SharedCallPayer` answers `Owner` for a caller with no choice; the default
(`CallerPays`) never does. A shared caller with no config of their own is refused with `400`
"Connect a model in LLM router to chat with this agent…" (`GatewayError::NoSharedUserConfig`), or
`429` with `Retry-After` when the payer said the owner's allowance for them is spent. Session-token
(coding-agent) calls and coding-agent integrations are unchanged: they resolve on the agent owner.

A deployment can also give the caller a key that is not theirs to use for a call
(`grants::KeyGrants`, asked once the call is attributed and before its configuration is resolved;
the default grants nothing, so every call resolves as described). The seam is told the model the
call names. A count-tokens request is asked too, with no flow: for the session's user, else the
token's owner. A granted call runs on the key, provider and
model the grant names, and on nothing from the caller's own configuration: not the agent's attached
config or its model pin, not the caller's default or keys, no tier routing and no fallback to
another provider. A refusal answers `403` with a `code` and an `on` (`"agent"` or `"caller"`, whose
grant it is). Replay-eval attempts are never asked, for a model call or a token count.

`token_usage.metadata.key_source` records whose key paid: `"user_secret"` (the caller's own key),
`"platform"` (the deployment's key) or `"granted"`. A granted call's row also carries the grant's record
under `metadata.grant`, exactly as the deployment supplied it; the router does not read it. Anything that
charges the platform's key looks only for `"platform"`, so a granted call is never counted as one.

`token_usage.metadata.attribution` records `"traceparent"`, `"session"` or `"claim"` (the last two
only for session-token calls). No unattributed usage rows exist.

Direct-chat flows used to stay `running` forever; `agent_proxy` marks them completed
when the response finishes (`complete_flow` + the SSE tap), so a flow row's liveness
is meaningful.

## Strict enforcement: no flow, no tokens

The router **discards** any LLM call it cannot attribute, rather than serving it with
degraded billing. Rationale: unattributed usage is not just a FinOps gap — flow token
budgets (`NASIKO_FLOW_MAX_TOKENS`) and per-user accounting key off the flow, so an agent that
drops its traceparent would burn tokens outside every cascade limit. The MCP gateway
applies the same rule to `tools/call` for the same reason: user identity resolved from
the flow record is what permissions and budgets are computed from.

Mechanics:

- **Status code is `403`, never `401`.** The agent's credential is valid —
  authentication succeeded; what's missing is authorization context. A `401` would
  send well-behaved clients into credential-refresh loops.
- **Presence is not the check — resolution is.** A random well-formed traceparent
  resolves to no `flows` row and is rejected identically. There is nothing an agent
  can fabricate to pass.
- **The error body must be descriptive** (`"traceparent missing or does not resolve
  to an active flow"` + the received header value, if any). The most common cause is
  the silent Rust gotcha below — a malformed header the W3C propagator drops without
  logging — and a bare 403 there is miserable to debug.
- **Embeddings enforce the same rule** (`/v1/embeddings` previously attempted no
  attribution at all). Consequence, accepted deliberately: an agent cannot embed
  outside a user flow — startup/ingest-time indexing is not currently supported.
  If needed later it becomes an explicit owner-billed mode, not a silent fallback.
- **The `flows` row write is load-bearing on every dispatch path** (agent proxy,
  a2a dispatch, react-agent A2A tool, MAF executor). A path that forgets the write
  is an agent outage under this rule, not a billing gap — integration tests cover
  each path.

The old active-flow fallback (attribute to the agent's sole running flow when no
traceparent arrived) is **removed**, not merely disabled: a fuzzy fallback behind a
strict gate defeats the gate.

## The `traceparent` contract, per language

Forwarding only works if the agent's HTTP stack actually propagates the header:

| Language | Mechanism | Code needed |
|---|---|---|
| Python | OTel auto-instrumentation (`opentelemetry-instrument`) | none |
| Node.js | `@opentelemetry/auto-instrumentations-node` | none |
| Java / .NET | OTel javaagent / auto-instr | none |
| Go | **loongsuite `otel go build`** (compile-time auto-instr of `net/http`) in the Dockerfile | none — do **not** add `otelhttp` deps; loongsuite pins its own OTel version and conflicts |
| Rust | No auto-instrumentation exists | **manual** — see below |

### The Rust gotcha

`Span::current().context()` inside a `#[tracing::instrument]`ed `chat()` is a *fresh
local span*, not the platform-re-homed trace — injecting from it silently produces
nothing. The working pattern in every Rust agent:

1. `execute()` reads the inbound header (`ctx.service_params["traceparent"]`) and
   builds a remote `opentelemetry::Context` (`remote_context_from_traceparent`).
2. That `parent_cx` is **threaded explicitly** into `chat()` / the LLM call.
3. The outbound request injects via `telemetry::traceparent_for_context(parent_cx)`.

Also: W3C validation is strict — a malformed `traceparent` (e.g. wrong span-id length)
is silently discarded by `TraceContextPropagator`. When debugging "no attribution",
check the header bytes first.

## Why `traceparent` and not a custom header

It is the **only** header every OTel auto-instrumentation forwards for free, in every
language, with zero agent code — and it was already carrying the same identity for
distributed tracing. One header, one identity, two consumers (Tempo traces + router
attribution). A2A SDKs propagate no headers by themselves; the platform's agents
extract/inject explicitly where auto-instrumentation doesn't exist.

## Read path (TokenOps / sessions)

- Every usage row is fully attributed by construction — unattributable calls are
  rejected before any tokens are spent, so there is no NULL-user usage to reconcile.
- The finops dashboard (`agent_finops` / `agent_stats`) used to find an agent's traces
  by searching Tempo for `session.id`, which uninstrumented agents never set. It now
  unions Tempo results with the Postgres `session_traces` index (written by the proxy)
  via `SessionIdResolver::traces_for_agent`, and excludes soft-deleted agents so
  redeployed same-name agents don't double-count.
