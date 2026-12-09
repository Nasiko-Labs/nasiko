-- Which connector is the platform's copy of each built-in MCP server, and whether an admin has it on.
--
-- A built-in was recognised by its owner, name and URL, which an admin's own connector can share: an
-- admin's private `linear` was then taken for the built-in (shared with everyone when switched on, and
-- hidden from its owner while "off"). The row here is the only thing that makes a connector a built-in.
--
-- `enabled` is the admin's switch, stored apart from the public grant: a share that failed at boot is then
-- retried at the next boot instead of reading as "off". A switched-off built-in is out of everyone's reach,
-- its owner's included. Deleting the connector deletes its row, and the next boot registers it again.
--
-- No backfill: boot adopts an existing connector of the built-in's name and URL only while it is shared
-- with everyone (a `SEED_CONNECTORS` entry, or a built-in seeded before this table existed).
CREATE TABLE mcp_builtin_connectors (
    slug TEXT PRIMARY KEY,
    connector_id UUID NOT NULL UNIQUE REFERENCES mcp_connectors(id) ON DELETE CASCADE,
    enabled BOOLEAN NOT NULL DEFAULT true,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
