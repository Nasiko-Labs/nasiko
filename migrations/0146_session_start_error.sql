-- Why the last background start of a harness session's sandbox (opening the session, or waking it)
-- failed: the code a turn's stream error would carry (`session_limit`, `session_busy`,
-- `not_configured`, `start_failed`), so a client can say why the session stayed suspended. Cleared
-- when a later start or turn begins. NULL = nothing to report.
--
-- Additive and nullable, so nothing is backfilled and the shared `chat_sessions` table is not
-- rewritten.
ALTER TABLE chat_sessions ADD COLUMN IF NOT EXISTS last_start_error TEXT;
