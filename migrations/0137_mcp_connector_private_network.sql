-- Whether a connector's URL is on a private network the operator opened (MCP_PRIVATE_NETWORKS).
--
-- Set when the connector is registered or its URL changes, from the addresses the URL resolves
-- to: true when one of them is a private address inside an opened range, on that range's port.
-- Only an admin can make such a connector. The gateway reaches a private connector through a
-- client that accepts the opened ranges; every other connector keeps the public-only client.
--
-- Existing rows are public: before this column, no connector could have a private address
-- (outside the MCP_ALLOW_PRIVATE_URLS development bypass).
ALTER TABLE mcp_connectors ADD COLUMN private_network BOOLEAN NOT NULL DEFAULT false;
