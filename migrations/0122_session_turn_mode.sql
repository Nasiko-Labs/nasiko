-- The mode a harness session's turn runs in (TECH-2026-019 §10: a pick applies at the next turn).
--
-- A turn resolves the session's mode once, after taking its lease, and holds the agent's own tools
-- to it until the turn ends. It records that mode here so the MCP gateway holds the agent's MCP
-- calls to the same one, instead of re-reading the pick at every call: a mode picked while a turn
-- runs then reaches both at the next turn.
ALTER TABLE chat_sessions
    -- When a turn (or the start of the session's sandbox) last resolved the mode. NULL = never
    -- since this column was added; the gateway then works the mode out from the pick.
    ADD COLUMN IF NOT EXISTS turn_mode_at TIMESTAMPTZ,
    -- The mode it resolved to. NULL while `turn_mode_at` is set = the session is held to no mode.
    ADD COLUMN IF NOT EXISTS turn_mode TEXT;

-- NOT VALID: new and updated rows are checked, existing ones (all NULL) are not scanned, so this
-- never holds the large, shared `chat_sessions` table.
ALTER TABLE chat_sessions DROP CONSTRAINT IF EXISTS chat_sessions_turn_mode_check;
ALTER TABLE chat_sessions ADD CONSTRAINT chat_sessions_turn_mode_check
    CHECK (turn_mode IS NULL OR turn_mode IN ('plan', 'ask', 'auto_edit', 'auto'))
    NOT VALID;
