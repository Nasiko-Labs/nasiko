-- The model and effort a chat's owner picked for it. Both are nullable and nothing is backfilled:
-- NULL means "no pick", and the chat runs on whatever its agent and the owner's grants give it.
-- A pick applies from the chat's next turn, never to one already running.
ALTER TABLE chat_sessions
    -- A model name as the grants list it for the chat's agent. Checked against that list when it
    -- is set, not here: what a person may pick changes without touching the row.
    ADD COLUMN IF NOT EXISTS desired_model TEXT,
    ADD COLUMN IF NOT EXISTS desired_effort TEXT CHECK (desired_effort IN ('low', 'medium', 'high'));
