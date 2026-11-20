-- The wakes of a parked agent still waiting for it to answer, one row each.
--
-- A wake (`agent_wake::parked`) holds the agent's advisory lock only while it scales the workload
-- up and while it marks the row running, not while it waits for the agent to answer, so wakes of
-- many agents do not each hold a pooled connection for the whole startup. While one waits, a wake
-- of the same agent on another server replica can start too. A wake that fails scales the workload
-- back to zero so nothing runs under a parked row; it must not do that while another wake still
-- waits on the same workload.
--
-- Each wake inserts its claim, with the instant it gives up, when it starts. A failed wake deletes
-- its own claim and scales the workload down only when no other unexpired claim is left; a wake
-- that marks the agent running deletes them all. A claim whose process died expires on its own.
CREATE TABLE IF NOT EXISTS agent_wake_claims (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    agent_id UUID NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    until TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_wake_claims_agent ON agent_wake_claims(agent_id);
