-- Session modes: plan / ask / auto_edit / auto (TECH-2026-019).
--
-- Everything here is additive, and nothing is backfilled: a session that never picked a mode
-- (`desired_mode IS NULL`) runs in `ask`, and an agent with no `max_session_mode` is capped at
-- `auto_edit` (`sessions/modes.rs`), so `auto` stays off until a superuser allows it.

-- 1. Per session.
ALTER TABLE chat_sessions
    -- What the user picked: a canonical mode ('plan', 'ask', 'auto_edit', 'auto') or one of the
    -- agent's own modes ('agent:<id>'). NULL = never picked, which runs in `ask`.
    ADD COLUMN IF NOT EXISTS desired_mode TEXT,
    -- The mode the agent last reported being in, and the modes it advertised in its
    -- `session/new` or `session/load` response, so the API can show them between turns.
    ADD COLUMN IF NOT EXISTS current_agent_mode_id TEXT,
    ADD COLUMN IF NOT EXISTS available_modes JSONB,
    -- Whether the session's sandbox was set up with the agent forced to ask before it acts.
    -- Nasiko can only gate what an agent asks about, so a turn that needs the posture on a sandbox
    -- not known to carry it applies it first (a handshake shim restarts the harness, another
    -- sandbox is recreated with its files kept). `false` only means "not known to carry it": an
    -- existing sandbox gets the posture applied on its next turn that needs it.
    ADD COLUMN IF NOT EXISTS ask_posture BOOLEAN NOT NULL DEFAULT false,
    -- The mode the session's current (or last) turn runs in, recorded once the turn has taken its
    -- lease and before the agent connects. The MCP gateway holds the agent's MCP calls to it, so
    -- the agent's own tools and its MCP tools follow the same mode, and a pick made while a turn
    -- runs reaches both at the next turn. NULL = no turn has run yet; the gateway then works the
    -- mode out from the pick.
    ADD COLUMN IF NOT EXISTS turn_mode TEXT;

-- NOT VALID: new and updated rows are checked, existing ones (all NULL) are not scanned, so these
-- never hold the large, shared `chat_sessions` table.
ALTER TABLE chat_sessions DROP CONSTRAINT IF EXISTS chat_sessions_desired_mode_check;
ALTER TABLE chat_sessions ADD CONSTRAINT chat_sessions_desired_mode_check
    CHECK (desired_mode IS NULL
           OR desired_mode IN ('plan', 'ask', 'auto_edit', 'auto')
           OR (desired_mode LIKE 'agent:_%' AND char_length(desired_mode) <= 200))
    NOT VALID;

ALTER TABLE chat_sessions DROP CONSTRAINT IF EXISTS chat_sessions_turn_mode_check;
ALTER TABLE chat_sessions ADD CONSTRAINT chat_sessions_turn_mode_check
    CHECK (turn_mode IS NULL OR turn_mode IN ('plan', 'ask', 'auto_edit', 'auto'))
    NOT VALID;

-- 2. Per harness: which of the agent's own modes stands for each Nasiko mode.
--
-- `{"<nasiko mode>": "<agent mode id>" | null}`. A string switches the agent to that mode; an
-- explicit null means "no switch": the agent's ask-everything posture plus Nasiko's own gate
-- already implement the mode, and a native switch would only loosen it. An absent key is
-- unmapped and falls back to a stricter mode. Data, not code, so an adapter upgrade or a
-- correction needs no release.
ALTER TABLE harness_catalog
    ADD COLUMN IF NOT EXISTS mode_map JSONB NOT NULL DEFAULT '{}'::jsonb;

-- Seeds. Claude Code (claude-code-acp) has only the legacy `session/set_mode`; its images run as a
-- non-root user, so `bypassPermissions` is advertised. `auto_edit` is `acceptEdits` (TECH-2026-019
-- §4): it edits without asking, Nasiko's client methods still hold the workspace boundary, and a
-- write outside it, which `acceptEdits` does not ask about either, is refused. OpenCode's modes
-- are its agents: `plan` denies edits natively, `build` carries `ask` and `auto` with the ask
-- rules the posture supplies, and `auto_edit` is `auto-edit` (TECH-2026-019 §4: `build` with edits
-- allowed), an agent the posture adds that edits without asking while commands and any path
-- outside the workspace still ask. Codex's presets each bundle an approval policy that would
-- loosen the posture, so none is switched to.
UPDATE harness_catalog
   SET mode_map = '{"plan": "plan", "ask": "default", "auto_edit": "acceptEdits", "auto": "bypassPermissions"}'::jsonb
 WHERE id = 'claude-code' AND mode_map = '{}'::jsonb;

UPDATE harness_catalog
   SET mode_map = '{"plan": "plan", "ask": "build", "auto_edit": "auto-edit", "auto": "build"}'::jsonb
 WHERE id = 'opencode' AND mode_map = '{}'::jsonb;

UPDATE harness_catalog
   SET mode_map = '{"plan": null, "ask": null, "auto_edit": null, "auto": null}'::jsonb
 WHERE id = 'codex' AND mode_map = '{}'::jsonb;

-- 3. Per agent: the highest mode a session on it may use. NULL = the default cap, `auto_edit`.
-- Written by superusers only (see `catalog::routes::update`); a cap an agent's owner could lift
-- would not be one.
ALTER TABLE agents
    ADD COLUMN IF NOT EXISTS max_session_mode TEXT
        CHECK (max_session_mode IN ('plan', 'ask', 'auto_edit', 'auto'));
