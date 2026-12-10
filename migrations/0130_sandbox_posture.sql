-- Which posture a harness session's sandbox was started with (TECH-2026-019 §4).
--
-- `ask_posture` says only whether the agent was forced to ask. Codex has no native modes, so each
-- session mode reaches it as its own approval policy and sandbox, fixed when the harness starts:
-- `plan` and `ask` a read-only sandbox, `auto_edit` a workspace-write one, `auto` one that never
-- asks. A turn whose mode needs another posture than the sandbox records restarts the harness on
-- it (a handshake shim restarts only the harness; another sandbox is recreated, its files kept).
--
-- `'ask'` = the ask posture of a harness other than Codex; `'codex:<sandbox>:<approval>'` = that
-- Codex posture; NULL = none known. `ask_posture` stays and is still written, so a replica of the
-- previous release reads the same flag during a rollout.
ALTER TABLE chat_sessions
    ADD COLUMN IF NOT EXISTS sandbox_posture TEXT;

-- A sandbox known to carry the ask posture keeps that record. A Codex one carried the posture of
-- the previous release (`untrusted`), which no mode maps to now, so its next turn restarts Codex.
UPDATE chat_sessions
   SET sandbox_posture = 'ask'
 WHERE ask_posture AND sandbox_posture IS NULL;
