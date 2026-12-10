-- =============================================================================
-- Mobile HITL, slice 1 (B1–B3): paired devices, device pairings, and the
-- per-agent approval chain.
--
-- Rollback (manual; migrations here are forward-only):
--   DROP TABLE hitl_decisions;
--   DROP TABLE hitl_chain_heads;
--   DROP TABLE device_pairings;
--   DROP TABLE user_devices;
-- Dropping the chain tables discards the signed approval history; export it
-- first (`GET /api/agents/{id}/approvals`) if it must be kept.
-- =============================================================================

-- A phone paired to a user. Its P-256 public key is what signed decisions
-- are verified against; the private half never leaves the phone's secure
-- hardware. `revoked_at` makes every device-bound token refuse at once
-- (`oss/server/src/auth/middleware.rs`).
CREATE TABLE user_devices (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id             UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name                TEXT NOT NULL,
    platform            TEXT NOT NULL CHECK (platform IN ('ios', 'android')),
    -- SubjectPublicKeyInfo, DER.
    pubkey_spki         BYTEA NOT NULL,
    -- base64url(sha256(pubkey_spki)); one key pairs once.
    pubkey_fpr          TEXT NOT NULL UNIQUE,
    -- App Attest / Play Integrity material as submitted; recorded, not yet enforced.
    attestation         JSONB,
    biometrics_enrolled BOOLEAN NOT NULL DEFAULT false,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_seen_at        TIMESTAMPTZ,
    revoked_at          TIMESTAMPTZ,
    revoked_by          UUID REFERENCES users(id)
);
CREATE INDEX idx_user_devices_active ON user_devices (user_id) WHERE revoked_at IS NULL;

-- An in-progress pairing: the phone started it and holds `id` (its poll
-- handle); a signed-in session confirms it by code. Rows are short-lived and
-- deleted once consumed or expired.
CREATE TABLE device_pairings (
    id              UUID PRIMARY KEY,
    -- sha256 hex of the short code shown on the phone.
    code_hash       TEXT NOT NULL UNIQUE,
    -- name, platform, pubkey_spki (base64), attestation — becomes the user_devices row.
    device_draft    JSONB NOT NULL,
    confirmed_user  UUID REFERENCES users(id) ON DELETE CASCADE,
    device_id       UUID REFERENCES user_devices(id) ON DELETE CASCADE,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at      TIMESTAMPTZ NOT NULL
);

-- The last link of each agent's chain. Appenders lock this row, so one
-- agent's decisions are numbered contiguously and linked in commit order.
CREATE TABLE hitl_chain_heads (
    agent_id    UUID PRIMARY KEY,
    seq         BIGINT NOT NULL,
    row_hash    TEXT NOT NULL
);

-- The approval chain: one row per decided request, written in the same
-- transaction as the request's terminal status (`oss/hitl/src/chain.rs`).
-- Append-only: the rules below make UPDATE and DELETE no-ops. Deliberately no
-- foreign keys to agents/users/requests, so hard-deleting any of those can
-- neither cascade into the chain nor be blocked by it.
CREATE TABLE hitl_decisions (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    agent_id        UUID NOT NULL,
    seq             BIGINT NOT NULL,
    request_id      UUID NOT NULL UNIQUE,
    user_id         UUID NOT NULL,
    device_id       UUID,
    surface         TEXT NOT NULL CHECK (surface IN ('web', 'mobile', 'system')),
    decision        TEXT NOT NULL CHECK (decision IN
                        ('approve', 'reject', 'answer', 'auth', 'cancel', 'expire')),
    scope           TEXT CHECK (scope IN ('once', 'session')),
    -- What the person saw (`nasiko_hitl::attest::request_hash`).
    request_hash    TEXT NOT NULL,
    -- The exact payload a phone signed, its DER signature (base64) and the
    -- signing key's fingerprint; NULL for unsigned decisions.
    signed_payload  JSONB,
    signature       TEXT,
    pubkey_fpr      TEXT,
    prev_hash       TEXT,
    row_hash        TEXT NOT NULL,
    decided_at      TIMESTAMPTZ NOT NULL,
    UNIQUE (agent_id, seq)
);
CREATE RULE hitl_decisions_append_only_update AS ON UPDATE TO hitl_decisions DO INSTEAD NOTHING;
CREATE RULE hitl_decisions_append_only_delete AS ON DELETE TO hitl_decisions DO INSTEAD NOTHING;
