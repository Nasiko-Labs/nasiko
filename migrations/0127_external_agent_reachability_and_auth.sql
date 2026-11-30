-- External agents (0126), part two: whether Nasiko can reach one, and the credential it sends.

-- 1. `unreachable`: an external agent whose endpoint did not answer when it was registered or
-- synced, or whose card was renamed (a renamed card is a new agent; the old row stays, marked).
-- Like every status but `running` and `parked`, it is not routable. `POST /api/agents/{id}/sync`
-- reads the card again and sets `running` when the agent answers.
ALTER TABLE agents DROP CONSTRAINT IF EXISTS agents_status_check;
ALTER TABLE agents ADD CONSTRAINT agents_status_check
    CHECK (status IN ('registered', 'deploying', 'running', 'stopped', 'failed', 'crashed', 'parked',
                      'unreachable'));

-- 2. The credential an external agent's card asks callers for (an API key or a bearer token,
-- `securitySchemes`), encrypted with the agent's derived key (`SecretsCrypto::for_agent`). The
-- header it goes in is in `metadata->'auth'`; the value is never returned by the API.
ALTER TABLE agents ADD COLUMN IF NOT EXISTS external_credential TEXT;
