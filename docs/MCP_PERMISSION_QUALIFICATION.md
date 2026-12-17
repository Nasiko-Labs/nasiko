# MCP permission round-trip qualification

`server/tests/mcp_e2e_agent_flow.rs` drives a registered HTTP backend through the
real gateway with an agent credential and a live flow. It checks that an allowed
tool reaches the backend exactly once and a blocked tool never reaches it.

The fixture explicitly selects the eager manifest (`mcp_tool_search_mode=none`),
because it asserts that `tools/list` contains the allowed tool itself. The
production default uses search/discovery tools instead. The separate
`mcp_system_connector` test
`nasiko_call_tool_runs_a_found_system_tool_identically_to_the_direct_call`
checks that default search/call path.

Registering a connector or assigning tool rules does not enable it for an
agent. The round trip performs the owner's connector-enable HTTP operation
before applying its per-tool block. The access-default tests separately require
registration and tool rules to leave an agent's connector disabled.

The loopback backend requires the test-only `MCP_ALLOW_PRIVATE_URLS` setting for
registration, listing and dispatch. A scoped guard restores the prior value
after the serialized test, including on panic. Runtime private-network policy,
default search mode and permission decisions are unchanged.

With isolated Postgres, Redis and S3 test endpoints configured:

```sh
cargo test --locked -p nasiko-server --test mcp_e2e_agent_flow --test mcp_agent_access_defaults --test mcp_gateway_auth -- --test-threads=1
cargo test --locked -p nasiko-server --test mcp_system_connector nasiko_call_tool_runs_a_found_system_tool_identically_to_the_direct_call -- --test-threads=1
```

These tests use a controlled HTTP backend and the existing test workload runtime.
They qualify gateway wiring and permission behavior; they do not establish
deployment, paid-provider, or complete MCP SDK interoperability guarantees.
