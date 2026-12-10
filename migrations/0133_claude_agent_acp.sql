-- Claude Code's ACP adapter moved from `@zed-industries/claude-code-acp` (command `claude-code-acp`)
-- to `@agentclientprotocol/claude-agent-acp` (command `claude-agent-acp`), and the harness image now
-- installs only the new one. A session's sandbox runs the catalog row's `acp_command`
-- (`sessions::catalog`, `HARNESS_CMD`), so the row moves with the image.
--
-- The image's managed settings turn off Claude Code's `bypassPermissions` (and its own `auto`), so
-- Nasiko's `auto` maps to `acceptEdits`: it edits the workspace without asking, and Nasiko's gate
-- approves everything else Claude Code asks about. Mapped to `bypassPermissions`, which the adapter
-- no longer offers, every `auto` turn would fall back to the stricter mode with a warning.
--
-- Each row is changed only while it still holds the value the seeds gave it: an operator's own
-- command or map is kept.
UPDATE harness_catalog
   SET acp_command = '{claude-agent-acp}'
 WHERE id = 'claude-code' AND acp_command = '{claude-code-acp}';

UPDATE harness_catalog
   SET mode_map = '{"plan": "plan", "ask": "default", "auto_edit": "acceptEdits", "auto": "acceptEdits"}'::jsonb
 WHERE id = 'claude-code'
   AND mode_map = '{"plan": "plan", "ask": "default", "auto_edit": "acceptEdits", "auto": "bypassPermissions"}'::jsonb;
