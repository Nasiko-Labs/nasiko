# MCP Gateway — Technical Design

**Version:** Final architecture (current decided design)
**Scope:** Full system — architecture, data model, request flows, security model, API surface, observability, and rollout status.

---

## Table of Contents

1. Executive Summary
2. Problem Statement
3. Goals & Non-Goals
4. Core Concepts & Terminology
5. High-Level Architecture
6. Module & Crate Layout
7. Identity & Security Model
8. Data Model (Postgres Schema)
9. Request Flows
10. Auth Types & Credential Injection
11. Caching Strategy
12. Permission Model — Deep Dive
13. Composio Integration
14. Observability & Usage Integration
15. Extension Seams
16. Configuration Reference
17. API Surface
18. Security Hardening Summary

---

## 1. Executive Summary

The MCP Gateway is the platform's single tool-calling surface for every deployed agent. It gives an agent one fixed, permanent URL through which it can reach every tool the agent's caller has connected — whether that tool is a pre-built SaaS integration (Composio: Gmail, Slack, GitHub, Google Calendar, …) or a custom, self-hosted MCP server someone on the platform registered.

Adding, removing, sharing, or restricting a tool is a data change, not a code change. No agent is ever redeployed or reconfigured when the set of tools available to its caller changes. The gateway resolves, on every single request, exactly who is calling, what they are allowed to reach, and how to authenticate and forward that call — merging everything into one unified Model Context Protocol (MCP) tool surface.

This document describes the complete, decided architecture: the request-time identity model, the Postgres schema (unified connector registry with owner-controlled sharing), the caching and permission-resolution pipeline, and the security hardening applied to the design after a dedicated audit pass.

---

## 2. Problem Statement

An agent is only as useful as the actions it can take in the outside world — sending an email, searching the web, querying an internal system, calling a company API. Every one of those actions is a distinct **tool**, typically gated behind its own authentication scheme and typically tied to one specific person's account, not the agent's.

Without a centralized gateway, each agent — and each agent's author — would have to solve the same set of problems independently and repeatedly:

- Where do credentials for third-party services live, and how are they kept safe?
- How does a token get refreshed before it expires, without the agent ever noticing?
- Who is allowed to use which tool, and how is that enforced per call, not just per deployment?
- If two different tool backends both happen to define a tool with the same name, how do calls not collide?
- How does a person share a tool they've configured with someone else, without handing over their own login?

Solving these per-agent does not scale, and it is a security liability — credentials scattered across many independently-built, independently-trusted agent containers instead of concentrated in one hardened, auditable service.

**The MCP Gateway exists to make "give this agent a new capability" a configuration action — safe, permissioned, instantaneous, and requiring zero changes to the agent's own code.**

---

## 3. Goals & Non-Goals

### Goals

- **One fixed URL** every agent uses for every tool call, for the lifetime of that agent, regardless of how many tools or providers sit behind it.
- **Two tool-provider kinds, one interface:**
  - *Composio-backed integrations* — pre-built SaaS connectors, OAuth handled by Composio's own infrastructure.
  - *Custom MCP servers* — self-hosted or third-party servers speaking the Model Context Protocol directly, with the platform handling OAuth 2.1 / API key / basic-auth / URL-parameter authentication itself.
- **Per-user credentials, always.** Sharing a tool with someone never shares the underlying login — everyone connects with their own account.
- **Per-agent, per-user, per-tool permission control** — allow, ask-for-approval, or block, expressible down to a single tool via glob patterns.
- **Owner-controlled sharing** of custom MCP servers — by username or platform-wide — mirroring the sharing model the platform already uses for agents.
- **Zero plaintext credentials.** Every stored secret is encrypted at rest with a per-user key.
- **Instant permission propagation.** A permission change must be visible on the very next tool call, not after some cache-expiry delay.

### Non-Goals

- This is not a general-purpose API gateway or reverse proxy — its scope is exclusively the MCP tool-calling surface.
- It does not manage agent deployment, builds, or agent-to-agent orchestration; those are handled by other platform subsystems and are explicitly out of scope here.
- It does not replace the platform's existing agent-to-agent access control (`agent_grants`/`agent_acl`) — it reuses that model's *shape* for a different resource, but does not touch or duplicate it.

---

## 4. Core Concepts & Terminology

A single naming rule governs every table, field, and conversation about this system — it exists specifically to prevent the two provider kinds from being confused with each other:

| Term | Meaning | Never means |
|---|---|---|
| **Toolkit** | A Composio-specific integration (e.g. the Gmail toolkit, the Slack toolkit) | A custom MCP server |
| **MCP server** | A self-hosted or third-party server speaking MCP directly | A Composio integration |
| **Connector** | The neutral umbrella term used only where a table or concept must represent *either* kind | A synonym for "toolkit" |

Every table or API response that uses "connector" always carries an explicit `provider_type` discriminator (`composio`, `mcp_server`, or `system` — a platform-owned backend the control plane serves itself on loopback, never registered by a user) — the ambiguity lives in one column value, never in a name.

**Other core concepts:**

- **Connector** — one row in the registry representing either a Composio integration or a custom MCP server.
- **Ownership** — Composio connectors have no owner (always globally available; every user connects their own account to it). Custom MCP server connectors always have an owner — even one registered by a platform admin — and are private until explicitly shared.
- **Grant** — a record that an owner has shared their connector with a specific user (by username), a specific agent, or everyone on the platform.
- **Connection** — one person's own credential/session state for a connector. Never shared, even when the connector itself is.
- **Permission** — for a given (caller, agent, connector) triple: whether the connector is enabled for that agent at all, and whether any individual tool within it is allowed, blocked, or requires approval.
- **Agent gateway token** — the per-agent credential minted at deploy time and injected into the container env (`MCP_GATEWAY_TOKEN`); the agent presents it as a `Bearer` header on every gateway call to prove *which agent* is calling. It never names a user. MCP clients that can only be handed a URL (no header hook) can instead use the pre-composed `MCP_GATEWAY_CONNECT_URL`, which carries the same credential in the path at `POST /api/mcp/s/{token}` and is subject to identical checks — the header form is preferred where the client supports it.
- **Flow-bound user identity** — the *for whom*: resolved server-side from the request's `traceparent`, whose trace id names the `flows` row (carrying `user_id`) that the platform wrote when it dispatched the flow to this agent. The gateway authorizes a `tools/call` only when the authenticated agent is a recorded `flow_participants` member of that flow.

---

## 5. High-Level Architecture

**This is a single-server design.** All identity validation, agent proxying, and MCP routing run inside one process — the control-plane server. There is no separate edge/proxy service in front of it; the server's own middleware layers are the trust boundary. This is a deliberate simplicity choice: one process to operate, one fewer network hop, one fewer place for a trust decision to be implemented inconsistently.

```mermaid
flowchart TD
    subgraph client [User Surfaces]
        CLI[CLI / Browser UI]
    end

    subgraph server [Control-Plane Server — single process]
        AUTHMW["Session-JWT auth middleware
        (validates the user's own session)"]
        PROXY["Agent-proxy module
        Writes the flows row + flow_participants
        record whenever it dispatches to an agent"]
        MCPMW["Gateway auth (in-handler)
        Bearer MCP_GATEWAY_TOKEN → agent identity
        traceparent → flows row → user identity"]
        MCPROUTES["MCP route handlers
        (thin — identity extraction, ACL, response shaping)"]
        LOGIC["MCP Gateway core logic
        (pure — no web framework, no auth)"]

        AUTHMW --> PROXY
        MCPMW --> MCPROUTES --> LOGIC
    end

    subgraph infra [Infrastructure]
        PG[(Postgres — connector registry,
        grants, connections, permissions)]
        RD[(Redis — session / permission /
        manifest caches)]
    end

    subgraph backends [Tool Backends]
        CO[Composio — Gmail, Slack,
        GitHub, Calendar, …]
        GEN["Custom MCP servers
        (self-hosted / third-party)"]
    end

    subgraph agents [Deployed Agents]
        A1["Agent container
        env: MCP_GATEWAY_URL + MCP_GATEWAY_TOKEN
        forwards traceparent (OTel propagation)"]
    end

    CLI -->|session JWT| AUTHMW
    LOGIC --> PG
    LOGIC --> RD
    LOGIC --> CO
    LOGIC --> GEN
    PROXY -->|invoke agent + traceparent| A1
    A1 -->|"MCP JSON-RPC + Bearer token + traceparent"| MCPMW
```

**Two request paths, both terminating in the same process:**

1. **Agent runtime calls (the hot path).** Agent → the server's `/api/mcp` endpoint with its deploy-time `MCP_GATEWAY_TOKEN` (`Authorization: Bearer`) and the forwarded `traceparent` → the handler authenticates the agent against the stored token hash, then resolves the *user* from the flow record the traceparent names, requiring the agent to be a recorded participant of that flow. This route is deliberately **not** behind the normal session-JWT middleware — an agent never holds a user's real session credential (the agent-proxy module strips `Authorization`/`Cookie` before ever forwarding a request to an agent container, specifically so an agent can never replay a user's platform credentials).
2. **Management / UI calls.** A person's own session JWT → the normal session-auth middleware → MCP management routes (connect, share, configure permissions, browse the catalog) — the same authentication path every other management route on the platform already uses.

**The two-layer *code* split (independent of the single-process deployment above):**

- **A pure logic layer** — a standalone library crate with no knowledge of HTTP, web frameworks, or authentication. It only answers questions like "what can this caller reach" and "how do I format this specific tool call." This is what allows the gateway's behavior to be extended (as the Nasiko enterprise edition does) without copy-pasting business logic.
- **A thin routing layer** on top, inside the server, responsible only for identity extraction, access-control gating, and shaping the HTTP response.

Every function in the logic layer takes plain values (a user id, an agent id) and never a web-framework type — this is what keeps it testable and reusable independent of how a request physically arrived, even though today everything runs in one process.

---

## 6. Module & Crate Layout

```
mcp-gateway/                        ← pure logic crate (no AppState, no axum handlers)
└── src/
    ├── lib.rs                      module declarations + public re-exports
    ├── state.rs                    McpState { db, redis, http_client, providers, config }
    ├── config.rs                   McpConfig::from_config(&Config)
    ├── error.rs                    McpError → JSON-RPC error mapping + HTTP status mapping
    ├── types.rs                    JSON-RPC types, AuthType, Stance, MCPServerConfig
    ├── repo.rs                     every sqlx query against the mcp_* tables
    ├── net.rs                      SSRF guard + DNS-rebinding-hardened resolver
    ├── cache.rs                    Redis get/set/delete primitives
    ├── authorizer.rs               ConnectorAuthorizer trait — the swappable "Layer 1"
    │                               reachability check (owner ∪ user/public grant)
    ├── permissions.rs              permission engine + management view functions
    ├── entitlements.rs             ToolEntitlements trait: per-user tool entitlement, the
    │                               swappable narrowing of Layer 2 (default: unrestricted)
    ├── session.rs                  credential injection + session resolution
    ├── aggregator.rs               tools/list fan-out, namespacing, merge, manifest cache
    ├── router.rs                   route_tool() — name → backend resolution
    ├── protocol.rs                 JSON-RPC handlers (initialize / ping / tools-list / tools-call)
    ├── catalog.rs                  connector catalog view + platform registration
    ├── connectors.rs               MCP connector registration, probe, CRUD
    ├── connect.rs                  unified connect/disconnect orchestration
    ├── credentials.rs              per-user credential store + normalization
    ├── oauth.rs                    OAuth 2.1 discovery, PKCE, signed state, token exchange
    ├── webhooks.rs                 Composio webhook signature verification + processing
    ├── injector.rs                 deploy-time env-var injection (MCP_GATEWAY_URL)
    ├── agent_tokens.rs             per-agent gateway credential: mint (rotate-on-deploy),
    │                               hashed storage, bearer authentication, revoke-on-destroy
    └── provider/
        ├── mod.rs                  ToolProvider trait + provider registry
        ├── composio.rs              Composio v3/v3.1 HTTP client
        └── generic.rs               streamable-HTTP MCP client (5 auth types)

server/                              ← the single control-plane binary — everything runs here
└── src/
    ├── auth/middleware.rs          session-JWT auth middleware (require_auth) — for every
    │                               management route, including MCP management routes
    ├── agent_proxy.rs               forwards requests to agent containers; strips the caller's
    │                               real credentials; writes the flows row + flow_participants
    │                               record that binds the traceparent to (user, agent)
    └── mcp/                        ← thin MCP route layer (uses AppState, Claims, ACL)
        ├── mod.rs                  router assembly
        ├── service.rs              thin wrappers forwarding extracted identity + plain
        │                           values into the mcp-gateway crate
        └── handlers/
            ├── mod.rs              shared ApiError, identity helpers
            ├── gateway.rs          POST /api/mcp and POST /api/mcp/s/{token} — bearer-token +
            │                       flow-participant auth, JSON-RPC entry point (not behind
            │                       require_auth; nor are the signed-state/HMAC public routes:
            │                       /api/mcp/oauth/callback, /api/mcp/webhooks/composio,
            │                       and the root /oauth/callback)
            ├── catalog.rs          catalog + auth-config management routes
            ├── connectors.rs       MCP connector management routes
            ├── sharing.rs          connector share/list/revoke routes
            ├── connect.rs          connect/disconnect/oauth-callback routes
            ├── credentials.rs      credential management routes
            ├── oauth.rs            OAuth authorize/callback/status/revoke routes
            ├── permissions.rs      per-agent connector/tool permission routes
            └── webhooks.rs         Composio webhook receiver route
```

**The governing rule for the crate/route split:** a function belongs in the crate unless it specifically needs a session JWT, an access-control check, usage tracking, or flow-event publishing — in which case, and only in which case, it stays in the thin route layer inside `server`. Every route handler reduces to: extract identity → check access → call into the crate → shape the response.

---

## 7. Identity & Security Model

### 7.1 The core constraint

An agent is **untrusted, user-authored code**. It is deployed once but serves requests from many different users over its lifetime. Identity therefore cannot be baked into the agent at deploy time — it must be established **per request**. And an agent must never be able to impersonate a different user, or borrow a different agent's tool permissions.

### 7.2 Two factors: agent credential + flow-bound user identity

The server solves this with two independent factors that each travel for free:

- **Agent identity** — a per-agent gateway credential minted at deploy time and injected into the container env as `MCP_GATEWAY_TOKEN` (alongside `MCP_GATEWAY_URL`). Only its SHA-256 hash is stored (`agent_gateway_tokens`); the plaintext exists solely in the container env. Every redeploy rotates it; destroying the agent tombstones it. The agent configures its MCP client **once at startup** with `Authorization: Bearer $MCP_GATEWAY_TOKEN` — no per-request plumbing.
- **User identity** — resolved server-side from the request's `traceparent`: its trace id names the `flows` row (carrying `user_id`) the platform wrote synchronously when it dispatched the flow, and the `flow_participants` record proves the flow was actually dispatched *to this agent*. The caller's real session credential (`Authorization`, `Cookie`) is still stripped before any request reaches an agent container — an agent can never replay a user's platform credentials.

Authorization rules, in order, all failing **closed**:

1. Bearer token missing / unknown / revoked → `401`.
2. `tools/list` (and `initialize`/`ping`) → allowed with **agent-only** identity: read-only metadata, so agents can discover tools at startup, outside any flow.
3. `tools/call` with no `traceparent`, an unknown trace id, or a flow no longer live → `403`. Presence is not the check — resolution is; there is nothing an agent can fabricate to pass.
4. `tools/call` where the authenticated agent is **not** a recorded participant of the flow → `403`.
5. Identity store unreachable → `403` — fail closed.
6. Otherwise: resolve `user_id` from the flow record and evaluate permissions exactly as before — the intersection of the user's grants and the agent's connector access.

```mermaid
sequenceDiagram
    participant U as User (session JWT)
    participant S as Server — dispatch (proxy / a2a)
    participant A as Agent Container
    participant M as Server — /api/mcp route

    U->>S: Invoke agent (Bearer session JWT)
    S->>S: Validate JWT, resolve user identity
    S->>S: Write flows row (user_id) + flow_participants += agent
    S->>A: Forward invocation + traceparent<br/>(caller's real session credential stripped; no per-request token)
    A->>M: POST /api/mcp (tools/call) + Bearer MCP_GATEWAY_TOKEN + traceparent
    M->>M: hash(token) → agent identity (401 if unknown/revoked)
    M->>M: traceparent → live flows row → user identity<br/>(403 unless agent ∈ flow_participants)
    M-->>A: Result, filtered by user grants ∩ agent connector access
```

**Why this is safe:** both designs' trust root is the server asserting the (user, agent) pair at dispatch time — this one carries the assertion in server-side state only the control plane can write, instead of a bearer JWT. A leaked traceparent is useless without the agent credential; a leaked agent credential only opens `tools/list` on the agent's own grants plus `tools/call` for flows actively routed through that agent — and it is instantly revocable (`DELETE /api/agents/{id}/mcp-token`, or complete the flow). A redeploy also rotates it, but the superseded credential keeps working for a 15-minute grace window (`ROTATION_GRACE_SECS`) so a rollout does not 401 the still-serving old container — use the revoke endpoint when containment matters.

### 7.3 Encryption at rest

Every credential the gateway ever stores — API keys, OAuth access tokens, refresh tokens — is encrypted before it reaches the database, using a key derived per-user. Nothing is ever stored in plaintext, and credential fields are write-only at the API level: no endpoint ever returns a stored credential's value, only its presence/status.

### 7.4 SSRF protection

A user can register a custom MCP server at an arbitrary URL. Two protections apply before the platform will ever make a request to it:

1. **Registration-time validation** — the URL is resolved and checked against private, loopback, link-local, and metadata-endpoint address ranges before the server is ever saved.
2. **Connect-time pinning** — the actual outbound HTTP client used for custom-server traffic resolves DNS itself and rejects any address that fails the same check *at the moment of connection*, not just at registration. This closes the DNS-rebinding gap where a hostname could legitimately resolve to a public address at registration time and a private one later.

Two kinds of connector are exempt and use an unguarded client, because their addresses never come from a user and are necessarily internal: an **uploaded MCP server** the platform built and deployed itself (its address comes from the container runtime), and a **`system` connector** the control plane serves on loopback. The exemption (`trusted`) is computed in one place from the connector's `source_kind`/`provider_type` columns and is never accepted as input (`mcp-gateway/src/net.rs`).

### 7.4a Private networks

When Nasiko runs inside a company's own network, the MCP servers worth connecting are often there too, on addresses the guard above refuses. `MCP_PRIVATE_NETWORKS` lets the operator open exactly those: a comma-separated list of `CIDR:PORT` entries (`[CIDR]:PORT` for IPv6), each opening one range on one port, for example `10.20.0.0/16:443,10.30.4.17:8080`. Unset, the gateway reaches public addresses only, as before.

- **What can never be opened.** An entry that overlaps loopback, link-local (and so the cloud metadata address), `0.0.0.0/8`, multicast, or the other always-denied ranges fails startup. So does a port of `0`. The addresses of the platform's own Postgres, Redis and Kubernetes API are resolved at startup and carved out of every opened range, so an entry wide enough to cover them never reaches them (`mcp-gateway/src/egress.rs`).
- **Who may add one.** Only a superuser or a user whose role is `admin` may register, probe, or change the URL of a connector that resolves into an opened range. Anyone else gets the `400` an address outside every opened range gets, so the probe cannot be used to map which internal hosts and ports are opened. The URL is classified when it is saved, and every address it resolves to must be either public or opened on the URL's port; one disallowed address refuses the whole URL. A hostname is accepted only when its addresses fall inside an opened range: there is no separate list of hostnames.
- **What is stored.** The connector is marked `private_network` (migration `0138`), and its DTOs carry the flag. A connector that resolves only to public addresses stays an ordinary one.
- **The private client.** A private connector's traffic, its OAuth discovery and token exchange included, goes through a third HTTP client of its own. Its resolver admits public addresses and opened ones and refuses the rest at every connect, as the public client's does. It follows a redirect only to the same scheme, host and port. It keeps no idle connections, so a closed range takes effect on the next call. It also trusts the extra CA certificates in `MCP_EXTRA_CA_BUNDLE`, for servers whose certificates come from an internal CA.
- **What the resolver cannot see.** A resolver is never told the port, and an IP-literal URL is never resolved at all. So before every call the gateway checks a private connector's saved URL again against the current `MCP_PRIVATE_NETWORKS` (`net::private_url_still_open`). Its port must still be opened, and an IP literal must still be reachable on it. A connector that fails is left out of the caller's tools, as if it were not configured. OAuth endpoints are checked with their port before each request.

One limit remains. The resolver admits an address opened on any port, and the per-call check admits a port opened for any range. So a hostname that the network's own DNS later points at a different opened address could pair that address with another entry's port. Keep entries narrow, and treat the internal DNS as trusted.

Network policy is the outer wall. The gateway's checks decide which requests it makes, but a cluster's egress rules should allow the server's pods to reach the same ranges and ports and nothing more.

### 7.5 Least-privilege default

Nothing is visible, connected, or usable by default. A custom MCP server is invisible to everyone but its owner until an explicit grant exists. Ownership and grants gate *visibility* before any tool-level permission is even consulted — a two-layer check, described fully in §12.

---

## 8. Data Model (Postgres Schema)

### 8.1 Design principles

- **Reuse the platform's existing identity tables.** Every reference to "who" or "which agent" is a foreign key into the platform's existing `users` and `agents` tables — nothing about identity is duplicated anywhere in this schema.
- **One registry, not two.** Composio integrations and custom MCP servers live in a single table, distinguished by a `provider_type` discriminator. This is a deliberate fix over an earlier two-table design: a single downstream reference column cannot cleanly point at two different parent tables, and a shared registry avoids that structural problem entirely.
- **Cascading cleanup, deliberate exceptions.** Deleting a connector automatically removes every dependent row (grants, connections, tool catalog entries, permission overrides). Deleting the *owner* of a still-shared connector is the one deliberate exception — it is blocked, not cascaded, because silently destroying a resource other people are actively using must never be a side effect of an unrelated action.
- **Default-allow, not default-insert.** Nowhere in this schema does "no row" mean "no access." A missing permission-override row means fully allowed; a row only ever exists to *restrict*. This is what makes sharing take effect on all of a grantee's agents immediately, with zero rows written at share time.

### 8.2 Entity-relationship overview

```mermaid
erDiagram
    USERS ||--o{ MCP_CONNECTORS : owns
    USERS ||--o{ MCP_CONNECTOR_GRANTS : "grants (as owner)"
    USERS ||--o{ MCP_USER_CONNECTIONS : connects
    USERS ||--o| MCP_COMPOSIO_SESSIONS : has
    USERS ||--o{ MCP_AGENT_CONNECTOR_ACCESS : configures
    AGENTS ||--o{ MCP_AGENT_CONNECTOR_ACCESS : "scoped to"
    MCP_CONNECTORS ||--o{ MCP_CONNECTOR_GRANTS : "shared via"
    MCP_CONNECTORS ||--o{ MCP_CONNECTOR_TOOLS : exposes
    MCP_CONNECTORS ||--o{ MCP_USER_CONNECTIONS : "connected via"
    MCP_CONNECTORS ||--o{ MCP_AGENT_CONNECTOR_ACCESS : "access governed by"
```

### 8.3 Table specifications

#### `mcp_connectors` — the unified registry

One row per Composio integration or custom MCP server. `provider_type` says which; provider-specific columns are populated only for the matching type.

```sql
CREATE TABLE mcp_connectors (
    id                          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    provider_type               TEXT NOT NULL CHECK (provider_type IN ('composio', 'mcp_server', 'system')),
    owner_id                    UUID REFERENCES users(id) ON DELETE RESTRICT,
    name                        TEXT NOT NULL,           -- display label only, NOT the tool-routing key
    display_name                TEXT,
    logo_url                    TEXT,
    description                 TEXT,

    -- Composio-only fields (NULL when provider_type = 'mcp_server')
    auth_config_id              TEXT,
    auth_scheme                 TEXT DEFAULT 'OAUTH2',
    use_composio_managed        BOOLEAN,

    -- MCP-server-only fields (NULL when provider_type = 'composio')
    url                          TEXT,
    transport                    TEXT DEFAULT 'streamable_http',
    auth_type                    TEXT CHECK (auth_type IN ('none','bearer','basic','oauth2','url_param')),
    url_param_name                TEXT,
    credential_header_name        TEXT DEFAULT 'Authorization',
    headers                       JSONB,
    is_active                     BOOLEAN DEFAULT true,
    oauth_authorization_endpoint  TEXT,
    oauth_token_endpoint          TEXT,
    oauth_client_id               TEXT,
    oauth_client_secret            TEXT,   -- encrypted at rest; only for confidential clients
    oauth_scopes                  TEXT,   -- explicit space-separated scope; replaces automatic selection when set
    oauth_send_resource           BOOLEAN, -- RFC 8707 `resource` on authorize: NULL = discovery decides, true/false = forced

    created_at                  TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at                  TIMESTAMPTZ NOT NULL DEFAULT now(),

    CONSTRAINT chk_provider_fields CHECK (
        (provider_type = 'composio'  AND auth_config_id IS NOT NULL AND url IS NULL) OR
        (provider_type = 'mcp_server' AND url IS NOT NULL AND auth_config_id IS NULL)
        -- later migrations add arms for uploaded builds (url set once running) and
        -- provider_type = 'system' (url set, no per-user auth)
    )
);

CREATE UNIQUE INDEX uq_connectors_name_owner ON mcp_connectors(name, owner_id);
CREATE UNIQUE INDEX uq_connectors_name_platform ON mcp_connectors(name) WHERE owner_id IS NULL;
CREATE INDEX idx_connectors_owner ON mcp_connectors(owner_id);
```

**Constraint rationale:** the CHECK is two-directional on purpose — it does not just forbid the wrong provider's fields from being filled in, it *requires* the right provider's required fields to be present. An earlier version of this constraint only enforced the first half, which would have allowed an empty, unusable connector (no URL, no auth config) to be inserted silently.

**Tool-routing note:** every tool exposed by an MCP-server connector is namespaced as `{prefix}__{tool_name}` when merged into an agent's tool list. That prefix is derived from `id`, **never from `name`** — `name` is unique only *within one owner's scope*, so once sharing exists, two different owners' connectors visible to the same grantee could legitimately share a `name`. An id-derived prefix cannot collide regardless of who owns what; `name` exists purely for display.

#### `mcp_connector_grants` — owner-controlled sharing

Mirrors the platform's existing agent-sharing pattern (`agent_grants`) rather than inventing a new shape.

```sql
CREATE TABLE mcp_connector_grants (
    id            UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    connector_id  UUID NOT NULL REFERENCES mcp_connectors(id) ON DELETE CASCADE,
    grant_type    TEXT NOT NULL CHECK (grant_type IN ('user', 'public', 'agent')),
    grantee_id    TEXT NOT NULL,             -- a user or agent id as text, or '*' meaning everyone
    granted_by    UUID NOT NULL REFERENCES users(id),
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),

    UNIQUE (connector_id, grant_type, grantee_id),
    CONSTRAINT chk_public_sentinel CHECK (
        (grant_type = 'public' AND grantee_id = '*') OR
        (grant_type != 'public' AND grantee_id != '*')
    )
);

CREATE INDEX idx_grants_grantee ON mcp_connector_grants(grantee_id, grant_type);
CREATE INDEX idx_grants_connector ON mcp_connector_grants(connector_id);
```

**Revocation must clean up, not just block.** Deleting a grant row correctly stops future access, but on its own leaves the grantee's stored credential (in `mcp_user_connections`) untouched. If the same connector is ever re-granted to that same person later, a stale, silently-reactivated credential would be a real problem. **Revoking a grant must, in the same transaction, also remove that grantee's connection row for the connector.**

#### `mcp_connector_tools` — the synced tool catalog

Persisted so permission-configuration screens render instantly without a live backend call.

```sql
CREATE TABLE mcp_connector_tools (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    connector_id    UUID NOT NULL REFERENCES mcp_connectors(id) ON DELETE CASCADE,
    tool_name       TEXT NOT NULL,
    description     TEXT,
    default_stance  TEXT NOT NULL DEFAULT 'allow' CHECK (default_stance IN ('allow','ask','block')),
    last_synced_at  TIMESTAMPTZ,

    UNIQUE (connector_id, tool_name)
);
```

`last_synced_at` exists so staleness is visible rather than silent — this catalog is a cache of what the live backend reports, not the enforcement source of truth (see §9.2).

#### `mcp_user_connections` — per-user credential/connection state

One row per (user, connector) covering every auth shape uniformly.

```sql
CREATE TABLE mcp_user_connections (
    id                        UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id                    UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    connector_id               UUID NOT NULL REFERENCES mcp_connectors(id) ON DELETE CASCADE,
    status                     TEXT NOT NULL CHECK (status IN ('INITIATED','ACTIVE','EXPIRED')),

    -- Composio-flavored fields
    connected_account_id        TEXT,
    redirect_url                 TEXT,
    oauth_url                    TEXT,

    -- credential storage (format determined by joining to mcp_connectors.auth_type)
    encrypted_credential          TEXT,
    encrypted_refresh_token        TEXT,
    token_expires_at               TIMESTAMPTZ,
    scope                          TEXT,

    created_at                  TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at                  TIMESTAMPTZ NOT NULL DEFAULT now(),

    UNIQUE (user_id, connector_id)
);

CREATE INDEX idx_user_connections_user ON mcp_user_connections(user_id);
```

**No `credential_type` column, deliberately.** An earlier draft stored the auth format on this row too — but it is fully determined by joining to `mcp_connectors.auth_type` and could never legitimately disagree with it. Storing it twice was pure duplication; the credential-formatting code joins to the connector instead.

#### `mcp_composio_sessions` — Composio's durable session id

Composio's own "Tool Router" session concept has no equivalent on the custom-server side, so it is intentionally kept separate rather than forced into a shared shape.

```sql
CREATE TABLE mcp_composio_sessions (
    id                    UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id                UUID NOT NULL UNIQUE REFERENCES users(id) ON DELETE CASCADE,
    composio_session_id    TEXT NOT NULL,
    created_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at            TIMESTAMPTZ NOT NULL DEFAULT now()
);
```

Nothing about *which toolkits are currently connected* is cached here — that is derived live from `mcp_user_connections` on demand, so the two can never drift out of sync.

#### `mcp_agent_connector_access` — the permission override layer

```sql
CREATE TABLE mcp_agent_connector_access (
    id             UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id         UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,   -- the caller, not necessarily the agent's owner
    agent_id        UUID NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    connector_id    UUID NOT NULL REFERENCES mcp_connectors(id) ON DELETE CASCADE,
    enabled         BOOLEAN NOT NULL DEFAULT true,
    tool_rules      JSONB NOT NULL DEFAULT '[]',   -- [{ "pattern": "SEND_*", "stance": "block" }, ...]
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),

    UNIQUE (user_id, agent_id, connector_id)
);

CREATE INDEX idx_access_user_agent ON mcp_agent_connector_access(user_id, agent_id);
```

**The single most important rule in the entire schema:** the absence of a row for a (user, agent, connector) triple means fully allowed. A row only ever exists to *restrict* — disable the whole connector for that agent, or apply specific allow/ask/block rules. This is what makes "share once, every one of the grantee's agents gets it" true with zero rows written at share time.

**Known tradeoff:** collapsing what was previously two tables' worth of one-row-per-rule storage into a single `tool_rules` JSONB array loses a database-level uniqueness guarantee that used to prevent two conflicting rules for the same tool pattern. Application code is now responsible for validating and de-duplicating rules before writing them — the database will not catch a contradictory array on its own.

**Implementation-order rule (security-critical, not a schema detail):** this table must never be consulted on its own. Every access check evaluates ownership/grant status *first* (§12); only if that passes does this table's rules get applied. An `enabled = true` row here must never grant access by itself if the underlying grant was revoked.

---

## 9. Request Flows

### 9.1 `tools/list` — aggregation, filtering, caching

```mermaid
sequenceDiagram
    participant A as Agent
    participant M as MCP Route Handler
    participant P as Permission Engine (Redis-cached)
    participant S as Connector Resolver
    participant C as Manifest Cache (Redis)
    participant B as Backends (Composio + custom servers)

    A->>M: {method: "tools/list"} + resolved identity
    M->>P: Load permission context (user, agent) → hash
    M->>S: Resolve every connector this user can see AND is connected to
    M->>C: Lookup cached manifest (keyed on connector set + permission hash)
    alt cache hit
        C-->>M: Cached merged tool list
    else cache miss
        M->>B: Fan out tools/list concurrently to every resolved connector
        B-->>M: Per-connector tool lists
        M->>M: Namespace MCP-server tools by connector id, filter by permission stance
        M->>C: Store merged result (short TTL)
    end
    M-->>A: Merged, permission-filtered tool list
```

The manifest cache key is bound to **both** the caller's current connector set *and* their current permission hash. Either changing — a new connection, a revoked grant, an edited rule — changes the key, so a stale answer can never be served; there is no "wait a few minutes for it to catch up."

### 9.2 `tools/call` — routing and enforcement

```mermaid
sequenceDiagram
    participant A as Agent
    participant M as MCP Route Handler
    participant P as Permission Engine
    participant BK as Target Backend

    A->>M: {method: "tools/call", name, arguments}
    M->>M: route_tool(name) → resolve target connector + original tool name
    M->>P: Re-check: connector visible to caller? enabled for this agent? tool stance?
    alt blocked
        M-->>A: Error — tool blocked
    else ask
        M-->>A: Error — approval required
    else allowed
        M->>BK: Forward call with the caller's own injected credentials
        BK-->>M: Result
        M->>M: Record usage + telemetry
        M-->>A: Result
    end
```

The permission check is repeated in full at call time, not only at list time — this closes the window where a tool could be listed as available and then blocked a moment before it's actually invoked.

**Gateway meta-tools.** Three tool names are answered by the gateway itself rather than routed to a backend. `nasiko_search_tools` searches the tool index by a natural-language description and returns tool definitions; `nasiko_call_tool` executes a tool found that way, by its exact name and arguments, for MCP clients that can only invoke tools present in `tools/list`; `recover_compressed` returns the full content behind an elision marker. In the search modes (`MCP_TOOL_SEARCH_MODE=semantic`, the default, or `keyword`) `tools/list` carries only the query-matched tools plus these three; under `none` the full manifest is listed and none of them is advertised, though all stay callable. `nasiko_call_tool` re-enters the `tools/call` path above with the inner tool, so routing, the permission stance, an ask-stance approval record, usage and telemetry are all attributed to the inner tool, never to the wrapper — and it refuses to nest another meta-tool.

### 9.3 Connecting a connector (unified across auth types)

```mermaid
flowchart TD
    REQ[Connect request] --> T{Connector's auth type}
    T -->|Composio| CO["Initiate Composio OAuth
    → return authorization URL
    → record INITIATED connection"]
    T -->|bearer / basic / url_param| CR["Store per-user credential
    (encrypted) → connected immediately"]
    T -->|oauth2 custom server| OD["Discover authorization server + requested access
    (endpoints and client stored on first use)
    → PKCE + signed state
    → return authorization URL"]
    T -->|none| OK[Connected immediately]
    OD --> CB["OAuth callback:
    verify state → exchange code
    → store encrypted tokens"]
    CO --> CB2["Composio callback:
    verify ACTIVE status
    → record connected-account id"]
```

**OAuth discovery for custom servers** (`oauth.rs`):

1. A bare `initialize` must answer 401. Its `WWW-Authenticate` may name the resource
   metadata URL and a `scope`; otherwise RFC 9728's well-known URLs are tried.
2. The first `authorization_servers` issuer's metadata is looked up at every RFC 8414
   URL (path-inserted, then appended to the issuer) before any OpenID Connect Discovery
   URL (inserted, then appended). A server that publishes both is treated as RFC 8414;
   some identity providers publish only OpenID Connect discovery (Entra ID 404s every
   RFC 8414 URL). If no resource metadata document is usable (the pointer is unusable
   and there is no RFC 9728 document), the MCP server's own origin is tried as the
   authorization server, RFC 8414 URLs then OpenID Connect URLs. Confirmed live: Azure
   API Management publishes the authorization-server document at the API origin while
   its resource-metadata URL is itself behind the JWT policy.
3. **Scope**: the challenge's `scope`, else every scope in the resource's
   `scopes_supported`, else none, plus `offline_access` when the authorization server
   offers it, since some providers (Entra ID) issue a refresh token only on request.
   On the origin path (step 2) the authorization server's own `scopes_supported` is
   used when its `issuer` is a different origin (a proxy publishing a third-party
   IdP's metadata, e.g. Entra ID behind APIM), since such IdPs reject a scope-less
   request. When the `issuer` is the MCP server's own origin (the 2025-03-26 style
   self-hosted authorization server, e.g. Atlassian) only the challenge's `scope` is
   used, else none, because a self-hosted server's `scopes_supported` lists everything
   it can issue, not what this resource needs. `oauth_scopes` on the connector
   replaces this selection, but `offline_access` is still appended when the
   selection wanted it, so the grant stays refreshable.
4. **Resource** (RFC 8707): the connector URL, omitted when the authorization server
   is known only through OpenID Connect discovery: Entra ID rejects a `resource` that
   differs from the requested scope's own resource. It is also omitted on the origin
   path, where no resource identifier was published. `oauth_send_resource` forces it on
   (`true`, the connector URL) or off (`false`); `NULL` leaves it to discovery; on update, an omitted field is unchanged and an explicit
   `null` returns to automatic. Metadata
   alone cannot classify some providers behind proxies, such as Entra ID behind Azure
   API Management, which need a scope and reject `resource`.
5. **Client**: the user's own client id when supplied (required where the authorization
   server has no `registration_endpoint`), else RFC 7591 dynamic registration. A client
   secret is required only for confidential clients. Public clients (PKCE, with
   `token_endpoint_auth_methods_supported` containing `none`) need only the client id;
   Entra ID accepts public clients. A user-supplied secret is kept as long as
   authorization uses the client id it was registered with.

The probe response (`POST /api/mcp/connectors/probe`) reports `public_client`: `true`
when the authorization server accepts clients without a secret, `null` when unknown.

A discovery failure is a 502 (`authorization error`, or `could not reach MCP server`
when the server is down), with the cause in the gateway log; for a connector that is
already configured, authorization falls back to the request it used before scope
selection existed. Refresh sends the same request as before; only if the provider
rejects it with a 400 is it retried once with the granted scope (RFC 6749 §6), which
Entra ID needs when one app registration is both the client and the protected API.

### 9.4 Sharing a custom MCP server

```mermaid
sequenceDiagram
    participant O as Owner
    participant M as MCP Gateway
    participant G as Grantee

    O->>M: Register a custom MCP server
    M->>M: Insert connector, owner_id = O — private, visible only to O
    Note over O: All of the owner's own agents already have access — no extra row needed
    O->>M: Share by username
    M->>M: Resolve username → user id, insert one grant row
    Note over M: Done — no other table touched
    G->>M: "Connectors I can use" query
    M-->>G: Now includes the shared connector
    G->>M: Connect with own credentials
    M->>M: Insert mcp_user_connections row for (G, connector)
    Note over G: Every agent G owns already has access — same default-allow rule applies
```

### 9.4a Built-in servers

A table of well-known remote MCP servers is compiled into the product (`mcp-gateway/src/builtin_catalog.rs`: Linear, Notion, Sentry,
Atlassian, Stripe, Supabase, Neon, Tavily, Anakin, Zoma, GitHub, Firecrawl, DeepWiki, Context7, Exa). At boot the server registers each
one it has not seen, owned by the first superuser and shared publicly (`server/src/builtin_mcp.rs`), so every user sees it and connects with
their own sign-in or API key; none carries a credential. Each built-in's connector is recorded in `mcp_builtin_connectors` with the
workspace admin's on/off switch (Settings → MCP toolkits, `PUT /api/settings/mcp-catalog/{slug}`); only that row makes a connector a built-in,
so a connector a superuser made themselves under the same name is never shared, hidden or rewritten (switching the built-in on is then
`409 name_taken`). Boot keeps the switch: an "off" survives a restart, and an "on" built-in whose public grant is missing is shared again.
A switched-off built-in is out of reach of every user and agent, whatever grant they hold; users' connections and agents' permissions are
kept for when it is switched back on. Each entry's logo is a small `data:` image stored in the connector's `logo_url`, and a card shows the tool count the catalog remembers until a sync has found the real one. A connector a user registered at the same URL gets the
built-in's logo when it has none. `BUILTIN_MCP_CATALOG=false` turns the whole table off.

### 9.5 Revoking a share

```mermaid
flowchart LR
    REV[Owner revokes grant] --> DEL1[Delete grant row]
    DEL1 --> DEL2["Delete grantee's mcp_user_connections
    row for this connector — same transaction"]
    DEL2 --> INV["Invalidate any cached permission/manifest
    entries for that grantee"]
    INV --> RESULT["Grantee loses access immediately AND
    any re-grant later requires reconnecting from scratch"]
```

### 9.6 Permission change → immediate cache invalidation

```mermaid
sequenceDiagram
    participant UI
    participant M as Permissions Route
    participant R as Redis

    UI->>M: Update tool rules for (user, agent, connector)
    M->>M: Upsert mcp_agent_connector_access row
    M->>R: Invalidate permission cache for (user, agent)
    Note over M,R: Next tools/list recomputes the permission hash →<br/>manifest cache key changes → fresh filtered list, no delay
```

### 9.7 Composio token-expiry webhook

```mermaid
flowchart LR
    CW[Composio webhook: token expired] --> V[Verify HMAC signature]
    V --> E[Mark connection EXPIRED for that account]
    E --> INV[Invalidate cached session/connection state for that user]
```

### 9.8 Tool list changed upstream

A server that changes its tools tells its clients with `notifications/tools/list_changed`. The gateway's calls are stateless POSTs, so it hears of that two ways: inline, on the event-stream body of a call's reply (acted on at once, for the calling user), and on the server-to-client `GET` stream, which the gateway keeps open for a user and connector after that user's own call to it succeeded (acted on for every user of the connector).

```mermaid
flowchart LR
    N[tools/list_changed on a stream] --> D[Debounce per connector, 2 s]
    D --> S[Re-sync the connector's catalog]
    S --> E[Bump the connector's manifest epoch]
    S --> I[Rebuild the search index, announced to other replicas]
```

The epoch is part of the manifest cache key (§11), so the next `tools/list` misses the cache and shows the new tool set at once instead of after `MCP_MANIFEST_TTL_SECONDS`, for every user and replica. Listeners re-resolve the user's credentials on every reconnect, back off exponentially, close after 30 minutes without a call to the connector, and are capped per replica by `MCP_LIST_CHANGED_MAX_STREAMS`. A backend with no stream (`405`) is not asked again for an hour. The catalog sync adds and updates tools; it does not delete a tool the server stopped listing.

---

## 10. Auth Types & Credential Injection

The gateway supports every authentication shape a custom MCP server might require, resolved uniformly at request time from `mcp_user_connections` joined against `mcp_connectors.auth_type`:

| Auth type | Injection | Notes |
|---|---|---|
| `none` | Nothing | — |
| `bearer` | `Authorization: Bearer <token>` (or a custom header name) | Auto-prefixed with `Bearer` if the stored value omits it |
| `basic` | `Authorization: Basic <base64(user:pass)>` | Base64-encoded automatically on connect |
| `url_param` | `?<param>=<value>` appended to the request URL | Never exposed in headers |
| `oauth2` | `Authorization: Bearer <access_token>` | Automatically refreshed when close to expiry, using the stored refresh token |
| Composio | Resolved MCP session URL + headers from the active Composio session | Managed entirely by Composio's OAuth infrastructure |

Credentials are loaded in two batched queries per request (no N+1 pattern) — one for user connections, one for OAuth tokens — and a connector with no credential/token stored for the calling user is silently skipped rather than causing the whole request to fail.

**A tool call runs on the calling user's own connection, never the agent owner's.** The user is the flow's (`flows.user_id`), so when someone an agent is shared with chats with it, every credential above is *theirs*. A `bearer`/`basic` connector's static `headers` are sent only for the connector's owner (`credentials::static_headers_usable_by`): on those auth types they hold the owner's own key (a `basic` connector's registration-time username and password land there), so anyone else without a credential of their own gets the connector as `MissingCredential`. A key meant for everyone goes on an `auth_type = "none"` connector. `GET /api/mcp/agents/{agent_id}/my-connections` tells a caller who can use the agent which of its enabled connectors need their own connection (`ready`, `connected`, `needs_connection`, `not_shared`), and nothing about anyone else's.

---

## 11. Caching Strategy

All caching lives in Redis, shared across every server replica (this is a horizontally-scaled service — an in-process cache would be inconsistent across instances). Every key is namespaced:

| Cache | Key shape | Invalidated by |
|---|---|---|
| Permission context | keyed by (user, agent) | Any write to `mcp_agent_connector_access` for that pair |
| Connector/session resolution | keyed by user | Any connect / disconnect / grant / revoke / webhook event for that user |
| Merged tool manifest | keyed by (connector set fingerprint, permission hash, each connector's manifest epoch) | Automatically — any component changing changes the key itself; a `tools/list_changed` heard on a stream bumps the epoch (§9.8) |

The permission hash is the mechanism that ties cache correctness to actual state: it's a deterministic digest of every active rule and disabled-connector flag for a (user, agent) pair. Any meaningful change recomputes to a different hash, which is itself the manifest cache's key component — there is no separate "please also remember to invalidate the manifest cache" step to forget.

---

## 12. Permission Model — Deep Dive

Every access decision resolves through exactly two layers, checked strictly in this order:

```mermaid
flowchart TD
    START[Caller requests a tool] --> L1{"Layer 1:
    Can this caller reach this connector at all?"}
    L1 -->|Composio: always yes| L2
    L1 -->|Owner of the connector: yes| L2
    L1 -->|Live grant exists for them or '*': yes| L2
    L1 -->|None of the above| DENY1[Hidden entirely — not even visible]
    L2{"Layer 2:
    Enabled for this specific agent? Tool allowed?"}
    L2 -->|No row exists| ALLOW["Allowed
    (default-allow — no row means no restriction)"]
    L2 -->|Row exists, enabled=false| DENY2[Connector disabled for this agent]
    L2 -->|Row exists, tool stance = block| DENY3[Tool blocked]
    L2 -->|Row exists, tool stance = ask| ASKAPPROVAL[Requires approval]
    L2 -->|Row exists, tool stance = allow| ALLOW
```

**Why the ordering is security-critical, not just logical:** Layer 2 must never be evaluated independently of Layer 1. If an implementation ever asks "is there an `enabled=true` row?" without first re-confirming that Layer 1 currently passes, a revoked grant that left behind a stale permissive row would continue to let someone in — precisely the failure mode a revocation flow must never have. Layer 1 gates whether Layer 2 is even consulted, on every single check, with no shortcut path.


### Per-user tool entitlements

An agent's Layer 2 rules apply to everyone who uses that agent. A deployment can also restrict tools per
user, across all agents, through the `ToolEntitlements` trait (`entitlements.rs`) held on `McpState`.
For each request the gateway loads the calling user's entitlement (Redis cached, `mcp:ent:{user_id}`, for the
permission cache TTL; both `Unrestricted` and `Restricted` answers are cached, so an edition whose resolver reads
the database pays that read once per TTL, not per request; whatever changes an answer invalidates it through
`invalidate_user_entitlements`, which deletes keys in batched multi-key `DEL`s, and a change nothing hooks shows
up after at most the TTL) and
combines it with the agent's permissions in `EffectiveAccess`:

- **Unrestricted** (the default implementation): the agent's permissions alone decide, exactly as above.
- **Restricted**: a map from connector to either every tool or an explicit set of tool names. A tool the user
  is not entitled to is denied before the agent's stance is consulted, so an entitlement can only narrow
  access, never widen it, and an "approve for this session" grant cannot bypass it.

The combined decision is applied on every path that exposes or invokes a tool: `tools/list` (including the
manifest cache key), tool search and `nasiko_search_tools`, `initialize` instructions, direct calls, Composio
calls and each `MULTI_EXECUTE` slug. Under a restricted entitlement a Composio tool whose toolkit maps to no
connector, or an empty `MULTI_EXECUTE` slug, is denied. Composio's own meta-tools (toolkit `composio`) are an
explicit allowlist for a restricted user: `COMPOSIO_SEARCH_TOOLS`, `COMPOSIO_GET_TOOL_SCHEMAS`,
`COMPOSIO_MULTI_EXECUTE_TOOL` and `COMPOSIO_MANAGE_CONNECTIONS` (the last two still filtered per slug / toolkit).
Any other meta-tool, such as a remote workbench or shell that can reach every connected toolkit, is hidden from
listing and search and denied on call; names match exactly, so a differently-cased variant is denied too.
Unrestricted users see and call every meta-tool as before.

The per-agent management API (the agent's MCP tab) is filtered the same way for the person viewing it: a
restricted viewer sees only their entitled connectors and tools, a bulk rule update from them merges instead
of replacing so rules on tools they cannot see survive. For a connector where the viewer does not hold every
tool, a rule is editable only if its pattern has no wildcard (`*` or `?`) and names a tool they are entitled to,
since a wildcard would also govern tools they cannot see for every user of the agent. A reset, and the
enable/disable toggle of such a connector, are refused (403) for the same reason; a viewer entitled to every tool
of a connector keeps full control of it.

The calling user is whoever the gateway resolves for the request (§7.2): the flow's user, the root flow's
user for agent-to-agent calls, and the agent owner where no flow exists.

### Tool classes and session modes

A harness session runs in a mode (`plan < ask < auto_edit < auto`, TECH-2026-019), and its MCP calls
are held to it here (`mcp-gateway/src/tool_class.rs`). Each tool has a class, `read`, `write` or
`destructive`, from `nasiko_types::mcp_class::classify`:

| Input (first match wins) | Class |
|---|---|
| an administrator's override for the tool | the override |
| a server whose hints are not trusted (the default) | `destructive`, hints ignored |
| `readOnlyHint: true` | `read` |
| `readOnlyHint: false`, `destructiveHint: false` | `write` |
| `destructiveHint: true`, or no annotations | `destructive` |

`openWorldHint: true` or missing marks the tool `external` (a network badge). The hints are the tool's
`annotations` from `tools/list`, kept on its `mcp_connector_tools` row by every catalog sync (and by
the post-build sync of an uploaded server); a tool with no catalog row is `destructive`. Trust is
`mcp_connectors.hints_trusted`, separate from the SSRF exemption, set by a workspace admin with
`PUT /api/mcp/connectors/{id}/hints-trust {trusted}`; the override is
`mcp_connector_tools.class_override`, set by a workspace admin with
`PUT /api/mcp/connectors/{id}/tools/{tool}/class {class | null}` (migration `0129_mcp_tool_class.sql`).

A call made with a harness session's sandbox token (the ACP MCP header, the same on every turn of the
session) names its chat session; the server resolves the
session's enforced mode (`sessions::routes::enforced_mode`: the mode the session's current or last
turn runs in, as the turn recorded it in `chat_sessions.turn_mode`, so a pick made mid-turn holds MCP
calls from the next turn, like the agent's own tools; a session that picked none runs in `ask`;
an unreadable mode, a deleted harness agent, or a harness agent's token whose session was deleted,
fails the request closed with `403`) and passes it to `handle_request`, which loads the classes of the agent's enabled
connectors once. `EffectiveAccess::decide` then joins
`decide(mode, class)` to the agent's stance, and the stricter wins: in `plan` a `write` or
`destructive` tool is denied (`-32000` "plan mode does not allow the tool '…'") and hidden from
`tools/list`; below `auto` a `destructive` tool asks; `auto_edit` lets a `write` through. A mode never
widens the agent's own rules. The deploy-time `ngt_` token names no session, so those calls are held to
no mode.

A Composio call no connector answers for has no class, so under a mode below `auto` it counts as
destructive and, with no connector to put an approval against, is refused: the meta-tools that act
(a workbench, a shell) and a `COMPOSIO_MULTI_EXECUTE_TOOL` entry whose toolkit maps to no connector.
`COMPOSIO_SEARCH_TOOLS`, `COMPOSIO_GET_TOOL_SCHEMAS` and `COMPOSIO_MANAGE_CONNECTIONS` act on no data
and stay callable.

The mode is part of the tool-list cache key (`EffectiveAccess::hash`, with each known tool's verdict),
so a list filtered for one mode, class override or trust setting is never served for another.

When a server's response stream carries `notifications/tools/list_changed` (ahead of the response,
which is the first frame that is not a notification), the gateway re-reads that connector's catalog in
the background, which keeps each tool's annotations and so its class, and drops the user's cached tool
lists. A change announced outside a call is heard on the server's own event stream, which the gateway
keeps open for a user and connector after that user's own call to it succeeded (§9.8).

Not built yet: "Allow for this turn" for MCP approvals, and handing a call's class to the tool event's
`risk` (both wait on matching an ACP `other` call to its `(server, tool)`, open question 6 of
TECH-2026-019's epic).

---

## 13. Composio Integration

Composio exposes no native Rust SDK, so integration is a direct HTTP client against Composio's own versioned API, built entirely behind the `ToolProvider` trait so it can be mocked in tests and swapped for an alternative implementation if needed. The client covers:

- **Auth-config registration** — registering a toolkit's OAuth application with Composio.
- **Connection initiation** — starting a user's OAuth flow and returning the authorization URL.
- **Connection status sync** — resolving Composio's connected-account id and current status.
- **Revocation** — disconnecting a user's account from a toolkit.
- **Tool Router session lifecycle** — creating, reusing, and patching the per-user session that Composio's aggregated MCP endpoint is served through, and resolving the session URL and headers needed to reach it.

All requests authenticate with a single platform-level API key; response parsing is deliberately tolerant of minor shape variation across Composio's endpoints, since the exact envelope for some responses is not fully documented — this isolation is exactly why the trait boundary exists: a shape correction only ever touches the Composio client, nothing else in the system.

---

## 14. Observability & Usage Integration

Every tool call is recorded into the platform's existing observability and usage-tracking sinks — nothing about MCP tool calls requires a new dashboard or a new query surface:

- **Usage tracking** — every successful or failed tool call is recorded with its operation type, the acting agent, latency, and outcome, feeding into the platform's existing per-user/per-agent usage reporting and cost attribution.
- **Metrics** — tool-call counters and latency histograms carry the tool name and agent identity as attributes, consistent with the platform's broader generative-AI metrics.
- **Distributed tracing** — the same `traceparent` that authorizes the call also keeps it on the originating trace, so a tool call taken during a multi-agent conversation remains attributable end to end.

---

## 15. Extension Seams

Following the platform's established pattern of trait-based extension points rather than forked code paths:

| Trait / seam | Implementation |
|---|---|
| `ToolProvider` | Composio client, custom-MCP-server client |
| `ConnectorAuthorizer` | Owner ∪ user/public-grant reachability check (Layer 1) |
| Instrumentation injector | Injects the fixed gateway URL at deploy time |
| Management-route access gate | Owner / public-grant / platform-admin checks |

No new authentication scheme is introduced for management routes — they reuse the same access-control primitives the rest of the platform's resource-management routes already use. Extended behavior on these seams — including team- and department-scoped connector sharing — is available in the Nasiko enterprise edition.

---

## 16. Configuration Reference

All settings are environment variables read by the single `Config` struct (`config/src/lib.rs`).

| Env var | Purpose | Default when unset |
|---|---|---|
| `COMPOSIO_API_KEY` | Enables Composio integration. A key saved by a workspace admin through `PUT /api/settings/composio` overrides it (clearing that key falls back to this one) | Composio features cleanly disabled, custom MCP servers unaffected |
| `BUILTIN_MCP_CATALOG` | Register and share the built-in remote MCP servers at boot (section 9.4a) | `true` |
| `COMPOSIO_BASE_URL` | Composio API endpoint | `https://backend.composio.dev` |
| `COMPOSIO_WEBHOOK_SECRET` | HMAC verification for the expiry webhook | Webhook processing disabled |
| `MCP_GATEWAY_PUBLIC_URL` | Injected into every agent as `MCP_GATEWAY_URL` | No MCP env is injected at deploy; agents deployed without it cannot reach the gateway until redeployed |
| `MCP_SESSION_TTL_SECONDS` | How long a resolved connector/session set is cached | `300` |
| `MCP_PERM_CACHE_TTL_SECONDS` | How long a permission context is cached before re-checking (any write-path event invalidates it immediately regardless) | `30` |
| `MCP_MANIFEST_TTL_SECONDS` | How long a merged tool list is cached | `300` |
| `MCP_UPLOAD_MAX_BYTES` | Largest zip accepted by `POST /api/mcp/connectors/upload` | `52428800` (50 MiB) |
| `MCP_GATEWAY_MAX_BODY_BYTES` | Body limit on `POST /api/mcp` and `POST /api/mcp/s/{token}` | `8388608` (8 MiB) |
| `MCP_LIST_CHANGED_MAX_STREAMS` | Event streams one replica holds open to hear servers' `tools/list_changed`; `0` turns it off (a notice that rides a call's own response is still acted on) | `64` |
| `MCP_TOOL_SEARCH_MODE` | Query-aware `tools/list`: `semantic`, `keyword` (BM25), or `none` (no search) | `semantic` |
| `MCP_TOOL_SEARCH_TOOL_LIMIT` | Max tools a query-aware `tools/list` returns | `15` |
| `MCP_TOOL_SEARCH_META_LIMIT` | Max tools the `nasiko_search_tools` meta-tool returns | `10` |
| `MCP_IDENTITY_SIGNING_KEY` | HMAC key for the identity header the gateway forwards to `system` backends | Derived from `JWT_SECRET` (domain-separated) |
| `MCP_PRIVATE_NETWORKS` | Private ranges the gateway may reach, one port each: `CIDR:PORT` or `[CIDR]:PORT`, comma-separated (section 7.4a). An invalid entry, or one overlapping an always-denied range, fails startup | Public addresses only |
| `MCP_EXTRA_CA_BUNDLE` | Path to a PEM file of extra CA certificates trusted for private network connectors only. A file that cannot be read, or that holds no certificate, fails startup | The system's roots only |
| `MCP_ALLOW_PRIVATE_URLS` | Development only: turns the address checks off for every connector, logged at startup | Checks on |

The agent gateway token is not configured: it is minted per agent at deploy and injected as `MCP_GATEWAY_TOKEN` (rotating on every redeploy, with a 15-minute grace for the superseded one).

A CLI-bound coding-agent row, which is never deployed, gets the agent gateway token above minted
on demand instead — minted by its owner via `POST /api/agents/{id}/mcp-token`, revoked by the
owner or a superuser via `DELETE`.

---

## 17. API Surface

**Agent-facing (gateway token + flow-bound user identity):**

| Method | Endpoint | Purpose |
|---|---|---|
| POST | `/api/mcp` | The MCP JSON-RPC entry point — `initialize`, `ping`, `tools/list`, `tools/call`; credential as a `Bearer` header |
| POST | `/api/mcp/s/{token}` | Same entry point with the credential in the path (`MCP_GATEWAY_CONNECT_URL`), for clients that accept only a URL; identical checks |

**Management surface (session-JWT identity, access-controlled):**

Workspace admins only: `GET /api/settings/mcp-catalog` lists the built-in servers with whether each is on, its tool count and the agents using it; `PUT /api/settings/mcp-catalog/{slug}` with `{"enabled": bool}` switches one on or off.

| Method | Endpoint | Purpose |
|---|---|---|
| GET | `/api/mcp/catalog` | Browse connectable services (credential-free) |
| GET / POST | `/api/mcp/auth-configs` | List / register platform Composio auth configs (admin) |
| PATCH / DELETE | `/api/mcp/auth-configs/{connector_id}` | Update / remove a platform Composio auth config (admin) |
| POST | `/api/mcp/connect` | Unified connect — handles every auth type transparently |
| GET | `/api/mcp/connections` | List the caller's own connections |
| DELETE | `/api/mcp/connections/{connector_id}` | Disconnect / revoke |
| GET | `/api/mcp/composio/toolkits` | The platform's registered Composio toolkits |
| GET / POST | `/api/mcp/connectors` | List connectors visible to the caller / register a custom MCP server (`400` for a URL on a private network unless the caller is a superuser or `admin`, section 7.4a) |
| POST | `/api/mcp/connectors/probe` | Detect a candidate server's required auth type before registering; for OAuth also `supports_dcr` and `public_client` (the authorization server accepts clients without a secret); `private_network` says whether the URL is on an opened private range (`400` as for registering) |
| POST | `/api/mcp/connectors/upload` | Upload your own MCP server's source as a zip; the platform builds and deploys it (deployer+) |
| POST | `/api/mcp/connectors/upload-github` | Same, from a GitHub repository (deployer+) |
| GET | `/api/mcp/connectors/{id}/build-status` | Build status of an uploaded server (owner or superuser) |
| GET | `/api/mcp/connectors/{id}/build-logs` | Build logs of an uploaded server (`?tail=`, default 200 lines; owner or superuser) |
| POST | `/api/mcp/connectors/{id}/stop` | Stop an uploaded server: its workload is scaled to zero and the connector is kept but inactive, so no tool listing offers it (deployer+, and owner or superuser; `400` for a connector the platform does not run, `409` while a build of it is queued or running) |
| GET | `/api/mcp/connectors/my-uploads` | The caller's uploaded MCP servers |
| GET | `/api/mcp/connectors/uploads/{upload_id}` | One upload's durable status (survives the connector's deletion on a failed build) |
| GET / PATCH / DELETE | `/api/mcp/connectors/{id}` | Read / update / delete an owned connector |
| GET | `/api/mcp/connectors/{id}/grants` | List an owned connector's grants |
| POST / DELETE | `/api/mcp/connectors/{id}/grants/public` | Share with everyone (a superuser, or a workspace admin on a connector they own: `403` for anyone else) / unshare (owner or superuser) |
| POST / DELETE | `/api/mcp/connectors/{id}/grants/users/{user_id}` | Share with / unshare from one user |
| POST / DELETE | `/api/mcp/connectors/{id}/grants/agents/{agent_id}` | Share with / unshare from one agent |
| GET | `/api/mcp/share-targets` | Search users to share a connector with (`?q=`) |
| GET | `/api/mcp/share-targets/resolve` | Resolve an exact username to a user id (`?username=`) |
| GET | `/api/mcp/connectors/{id}/consumers` | Agents that have this connector configured (owner only) |
| POST / DELETE | `/api/mcp/connectors/{id}/pin` | Pin / unpin a connector for quick access |
| GET | `/api/mcp/connectors/pinned` | The caller's pinned connectors |
| GET | `/api/mcp/connectors/recent` | The caller's recently used connectors |
| POST / DELETE | `/api/mcp/connectors/{id}/credential` | Store / remove a credential (write-only) |
| GET | `/api/mcp/connectors/{id}/credential/status` | Check whether a credential is stored (never returns its value) |
| POST | `/api/mcp/connectors/{id}/oauth/authorize` | Begin an OAuth 2.1 flow for a custom server |
| GET | `/api/mcp/connectors/{id}/oauth/status` | OAuth connection status for the caller |
| DELETE | `/api/mcp/connectors/{id}/oauth/token` | Revoke the caller's stored OAuth token |
| GET | `/api/mcp/oauth/callback` | Public OAuth callback (state-verified, not JWT-gated) |
| GET | `/api/mcp/agents/{agent_id}/connectors` | View per-agent connector access |
| GET | `/api/mcp/agents/{agent_id}/my-connections` | The agent's enabled connectors with the caller's own standing (anyone who can use the agent) |
| PUT | `/api/mcp/agents/{agent_id}/connectors/{connector_id}` | Configure one connector's access for that agent |
| GET | `/api/mcp/agents/{agent_id}/connectors/{connector_id}/tools` | List that connector's tools with effective stances |
| GET / PUT | `/api/mcp/agents/{agent_id}/tools` | View / bulk-update per-tool allow/ask/block rules |
| DELETE | `/api/mcp/agents/{agent_id}/permissions` | Reset an agent's overrides back to full default-allow |
| POST | `/api/mcp/webhooks/composio` | Public, HMAC-verified — Composio token-expiry events |
| GET | `/oauth/callback` | Public browser redirect target for Composio OAuth completion (root path, not under `/api`) |
| GET / PUT | `/api/settings/composio` | The Composio API key (write-only; overrides `COMPOSIO_API_KEY`) and which toolkits are offered (workspace admin) |

Public paths (both OAuth callbacks and the Composio webhook) authenticate via signed state or HMAC rather than a session JWT.

---

## 18. Security Hardening Summary

The schema and access model described above reflect a completed adversarial review, not the first draft. Five concrete issues were found and fixed before this became the decided design:

| # | Issue | Fix |
|---|---|---|
| 1 | Tool-name prefixing based on `name`, which is only unique per owner — two different owners' connectors visible to the same grantee could collide once sharing exists | Prefix derived from `id` instead, which can never collide |
| 2 | Revoking a share blocked future access but left the grantee's stored credential untouched, risking silent reactivation on a later re-grant | Revocation now deletes the grantee's connection row in the same transaction |
| 3 | The provider-type constraint only forbade the wrong provider's fields, never required the right provider's fields — an empty, unusable connector could be inserted | Constraint tightened to require the correct fields, not just forbid the incorrect ones |
| 4 | `credential_type` was stored on every connection row despite being fully derivable from the connector's own `auth_type` | Column removed; credential formatting joins to the connector instead |
| 5 | Deleting a connector owner cascaded to silently destroy the connector — and everyone else's shared access to it | Changed to a blocking delete — ownership must be transferred or the connector explicitly deleted first |

Two accepted, documented tradeoffs remain: application code, not the database, is responsible for de-duplicating conflicting tool rules within the `tool_rules` array, and the two-layer permission check (§12) must always be evaluated in order — this is called out explicitly here so it is never lost in an unrelated ticket description.

