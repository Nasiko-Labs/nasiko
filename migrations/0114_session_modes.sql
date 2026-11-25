-- Session modes: plan / ask / auto_edit / auto (TECH-2026-019).
--
-- Everything here is additive and defaults existing rows to today's behaviour: a session that
-- never picked a mode (`desired_mode IS NULL`) runs exactly as it did, and an agent with no
-- `max_session_mode` has no cap.

-- 1. Per session.
ALTER TABLE chat_sessions
    -- What the user picked: a canonical mode ('plan', 'ask', 'auto_edit', 'auto') or one of the
    -- agent's own modes ('agent:<id>'). NULL = never picked, so the legacy behaviour applies
    -- (the agent's `hitl_enabled` flag).
    ADD COLUMN IF NOT EXISTS desired_mode TEXT,
    -- The mode the agent last reported being in, and the modes it advertised in its
    -- `session/new` or `session/load` response, so the API can show them between turns.
    ADD COLUMN IF NOT EXISTS current_agent_mode_id TEXT,
    ADD COLUMN IF NOT EXISTS available_modes JSONB,
    -- Whether the session's sandbox was created with the agent forced to ask before it acts.
    -- Nasiko can only gate what an agent asks about, and a sandbox's env is fixed when it is
    -- created on Docker, so a session that needs the posture on a sandbox without it gets a new
    -- sandbox first.
    ADD COLUMN IF NOT EXISTS ask_posture BOOLEAN NOT NULL DEFAULT false;

-- NOT VALID: new and updated rows are checked, existing ones (all NULL) are not scanned, so this
-- never holds the large, shared `chat_sessions` table.
ALTER TABLE chat_sessions DROP CONSTRAINT IF EXISTS chat_sessions_desired_mode_check;
ALTER TABLE chat_sessions ADD CONSTRAINT chat_sessions_desired_mode_check
    CHECK (desired_mode IS NULL
           OR desired_mode IN ('plan', 'ask', 'auto_edit', 'auto')
           OR (desired_mode LIKE 'agent:_%' AND char_length(desired_mode) <= 200))
    NOT VALID;

-- Sessions whose agent already forces the ask posture (HITL on) have sandboxes created with it.
-- Only sessions that have a sandbox can be stale, so only those are touched.
UPDATE chat_sessions s
   SET ask_posture = true
  FROM agents a
 WHERE a.id = s.agent_id
   AND a.workload_kind = 'harness'
   AND a.hitl_enabled
   AND s.sandbox_ref IS NOT NULL;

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
-- non-root user, so `bypassPermissions` is advertised. `auto_edit` stays on `default` so the agent
-- keeps asking and Nasiko enforces the workspace boundary itself, instead of `acceptEdits`, which
-- suppresses the ask. OpenCode's modes are its agents: `plan` denies edits natively and `build`
-- carries the rest, with the ask rules supplied by the posture. Codex's presets each bundle an
-- approval policy that would loosen the posture, so none is switched to.
UPDATE harness_catalog
   SET mode_map = '{"plan": "plan", "ask": "default", "auto_edit": "default", "auto": "bypassPermissions"}'::jsonb
 WHERE id = 'claude-code' AND mode_map = '{}'::jsonb;

UPDATE harness_catalog
   SET mode_map = '{"plan": "plan", "ask": "build", "auto_edit": "build", "auto": "build"}'::jsonb
 WHERE id = 'opencode' AND mode_map = '{}'::jsonb;

UPDATE harness_catalog
   SET mode_map = '{"plan": null, "ask": null, "auto_edit": null, "auto": null}'::jsonb
 WHERE id = 'codex' AND mode_map = '{}'::jsonb;

-- 3. Per agent: the highest mode a session on it may use. NULL = no cap, which is today's
-- behaviour (every session on a harness whose HITL is off already runs without approvals).
-- Written by superusers only (see `catalog::routes::update`); a cap an agent's owner could lift
-- would not be one.
ALTER TABLE agents
    ADD COLUMN IF NOT EXISTS max_session_mode TEXT
        CHECK (max_session_mode IN ('plan', 'ask', 'auto_edit', 'auto'));
