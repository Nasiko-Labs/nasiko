# MCP routing metadata through agent proxies

The shared forwarding allowlist preserves `MCP-Protocol-Version`, `Mcp-Method`
and `Mcp-Name`. MCP 2026-07-28 Streamable HTTP uses these standard headers to
mirror protocol and request metadata. Dropping them prevents the destination
from receiving the client's complete standard routing metadata.

These values remain untrusted protocol hints. The destination MCP server
validates their agreement with the request body; forwarding them grants no
authority. The caller-safe allowlist still excludes Authorization, proxy
credentials, cookies, legacy MCP session IDs and caller-supplied identity.
The existing server-computed identity header path is unchanged.

This change covers the three named standard metadata headers. It does not
forward arbitrary `Mcp-*` or schema-defined `Mcp-Param-*` headers, or add legacy
stateful session support.

Run `cargo test --locked -p nasiko-agent-proxy --lib` to check the shared
forwarding and credential boundary. A crate-level test does not qualify a live
MCP service or a private edition's deployed forwarding hop.

Protocol contract: [MCP Streamable HTTP request metadata](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http#request-metadata).
