-- The user whose message send through the agent proxy started each A2A task a framework agent
-- returned. The A2A task methods name a task by id alone, so on an agent several people may call
-- the proxy answers them only for the task's starter, the agent's owner and a superuser
-- (oss/server/src/agents/task_owners.rs). Rows are pruned after HITL_REQUEST_TTL_DAYS.
CREATE TABLE IF NOT EXISTS agent_task_owners (
    agent_id   UUID        NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    task_id    TEXT        NOT NULL,
    user_id    UUID        NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (agent_id, task_id)
);
CREATE INDEX IF NOT EXISTS idx_agent_task_owners_created ON agent_task_owners (created_at);
