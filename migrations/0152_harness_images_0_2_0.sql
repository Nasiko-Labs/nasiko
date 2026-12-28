-- The harness images move to tag 0.2.0. The server that runs this migration needs what only those
-- images carry: Claude Code's `claude-agent-acp` (0149 points the catalog at it), Codex's patched
-- modes, and the shim's file, preview and port routes. A new tag, rather than 0.1.0 published
-- again, leaves a server that has not run this migration on the images it was built for.
--
-- Each row is changed only while it still holds the value the seeds gave it: an operator's own
-- image is kept. Nasiko's own harness was seeded qualified (0137, after 0094 made the others bare),
-- so it becomes bare here too and takes `HARNESS_IMAGE_PREFIX` like them.
UPDATE harness_catalog SET image = 'opencode:0.2.0' WHERE id = 'opencode' AND image = 'opencode:0.1.0';
UPDATE harness_catalog SET image = 'claude-code:0.2.0' WHERE id = 'claude-code' AND image = 'claude-code:0.1.0';
UPDATE harness_catalog SET image = 'codex:0.2.0' WHERE id = 'codex' AND image = 'codex:0.1.0';
UPDATE harness_catalog SET image = 'nasiko:0.2.0'
 WHERE id = 'nasiko' AND image = 'nasiko/harness-nasiko:0.1.0';
