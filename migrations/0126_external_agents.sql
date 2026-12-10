-- External agents: A2A agents that run somewhere else and were registered by URL
-- (`POST /api/agents/external`). Nasiko never deploys them; it calls them at the endpoint their
-- card names, so they are routing candidates like any running agent.
--
-- Numbered 0126: development and open branches already use every number up to 0125.

ALTER TABLE agents DROP CONSTRAINT IF EXISTS agents_workload_kind_check;
ALTER TABLE agents ADD CONSTRAINT agents_workload_kind_check
    CHECK (workload_kind IN ('agent', 'mcp_connector', 'acp_coding_agent', 'harness', 'external'));

-- One row per owner, endpoint and card name. `endpoint_key` is a hash of the card's canonical
-- endpoint URL (`catalog/external.rs`), so registering the same agent again finds its row and
-- keeps its id, tokens and history; a different card name at the same endpoint is a new agent.
CREATE UNIQUE INDEX agents_external_identity_uniq
    ON agents (owner_id, (metadata->>'endpoint_key'), (metadata->>'card_name'))
    WHERE workload_kind = 'external' AND deleted_at IS NULL;
