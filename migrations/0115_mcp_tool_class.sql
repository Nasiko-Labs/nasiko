-- MCP tool classes (TECH-2026-019 section 6): what a tool may do, as read, write or destructive,
-- decided by `nasiko_types::mcp_class::classify` from the server's `ToolAnnotations`, whether the
-- server is trusted, and an administrator's override.
--
-- `annotations` is the tool's `annotations` object as the server sent it on `tools/list`, kept by
-- every catalog sync (it used to be dropped). It is read only through `classify`, which ignores the
-- hints of an untrusted server.
ALTER TABLE mcp_connector_tools
    ADD COLUMN IF NOT EXISTS annotations JSONB,
    -- An administrator's class for this tool, which wins over anything the server says.
    ADD COLUMN IF NOT EXISTS class_override TEXT
        CHECK (class_override IN ('read', 'write', 'destructive'));

-- Whether a server's tool hints are believed. Hints are untrusted by the MCP spec, so a server is
-- untrusted until an administrator says otherwise, and every tool on it is classed destructive.
-- Distinct from the gateway's SSRF exemption (`MCPServerConfig.trusted`), which is not stored.
ALTER TABLE mcp_connectors
    ADD COLUMN IF NOT EXISTS hints_trusted BOOLEAN NOT NULL DEFAULT false;
