-- =============================================================================
-- Mobile HITL, slice B4: which requests need a biometric (signed) decision.
--
-- A rule names an agent, an MCP tool ("<connector_id>:<tool_name>") or a
-- coding-agent action type ("command", "diff", "edit", "raw"). A pending
-- request that matches any rule is `biometric_required`: it can only be
-- resolved with a decision signed by a paired device's key
-- (`oss/hitl/src/rules.rs`, `oss/server/src/router/hitl.rs`).
--
-- Rollback: DROP TABLE hitl_biometric_rules;
-- =============================================================================
CREATE TABLE hitl_biometric_rules (
    id           UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    target_kind  TEXT NOT NULL CHECK (target_kind IN ('agent', 'tool', 'action')),
    target_key   TEXT NOT NULL,
    created_by   UUID NOT NULL REFERENCES users(id),
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (target_kind, target_key)
);
