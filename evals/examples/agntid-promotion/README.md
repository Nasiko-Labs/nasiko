# Gate a synthetic model switch with AgntID

This example moves one SQLite pointer after a passing `nasiko eval gate`, a prepared AgntID task, and a protected MCP tool call. The result is a revisioned receipt for the selected model. Nasiko's Router configuration stays outside the example.

The operator prepares the action using an authenticated Nasiko CLI. The reviewer calls **Nasiko MCP gateway → AgntID runtime → private FastMCP tool**. Give only the operator and tool service access to the database. The reviewer receives a copy of the prepared order. Its action ID identifies the contents. Authority comes from the operator-controlled database, the pinned tool process and the protected runtime path.

## Local check

From this directory, install the pinned SDK and run the tests with Python 3.10 or newer.

```sh
python3 -m venv .venv
.venv/bin/python -m pip install -r requirements.txt
.venv/bin/python -m unittest -v
```

The tests exercise the real SDK parser, FastMCP client/server and SQLite transaction. They supply native gate output and simulate the Nasiko gateway and AgntID runtime. A live intent decision and human approval require the deployment below.

## Set up the protected path

1. Configure an AgntID runtime and protection profile for the reviewer and its user. Register the example's private tool at `http://127.0.0.1:8765/mcp` in that runtime. Only the runtime should be able to reach this listener. Run them in the same private network namespace, and give the gateway an authenticated, reachable AgntID endpoint. Generic Nasiko backends cache upstream MCP sessions by URL, so use a dedicated runtime URL for this reviewer.
2. Register that **AgntID endpoint** as the Nasiko custom connector. The following commands illustrate a bearer-authenticated deployment. Use the runtime's configured auth scheme, keep connector access limited to the reviewer and user, and use the connector UUID returned by registration as `CONNECTOR_ID`.

   ```sh
   nasiko mcp connector register eval-promotion "$AGNTID_URL" --auth-type bearer
   nasiko mcp connect --connector-id "$CONNECTOR_ID"
   nasiko mcp agent-tools enable "$REVIEWER" "$CONNECTOR_ID"
   nasiko mcp agent-tools set-rule "$REVIEWER" "$CONNECTOR_ID" propose_model_switch ask
   nasiko mcp agent-tools tools "$REVIEWER" "$CONNECTOR_ID"
   ```

3. On the operator host, set `STATE` to a private directory and write `$STATE/config.json` using the actual connector, finalized run and model configuration UUIDs. Use the recognized AgntID identities for this Nasiko reviewer and operator. The `intent` is the authorized request text the adapter must match. A new pointer starts at revision zero. Subsequent actions must name its current revision and reference model.

   ```json
   {
     "connector_id": "00000000-0000-0000-0000-000000000001",
     "run_id": "00000000-0000-0000-0000-000000000002",
     "candidate": "00000000-0000-0000-0000-000000000003",
     "reference": "00000000-0000-0000-0000-000000000004",
     "min_tasks": 10,
     "min_savings": 0.2,
     "max_quality_loss": 0.05,
     "expected_revision": 0,
     "agent_id": "reviewer",
     "user_id": "operator",
     "intent": "Apply the prepared model switch to the synthetic staging pointer."
   }
   ```

4. From this example directory, prepare the order and start the MCP listener pinned to that single action. `prepare` invokes `nasiko eval gate RUN --json` with both configuration IDs and all three thresholds. The decision JSON alone omits the run ID and thresholds. The stored binding covers this invocation, the native decision digest, connector, actor, intent and expected revision. The example checks the gate’s `interval_method` at preparation and before a new pointer change. After upgrading from the earlier bootstrap gate, rerun the decision and prepare a new order. A failed CLI call, nonpassing verdict or mismatched model pair stops preparation.

   ```sh
   .venv/bin/python promotion.py --db "$STATE/promotion.db" prepare "$STATE/config.json" > "$STATE/order.json"
   .venv/bin/python promotion.py --db "$STATE/promotion.db" serve "$(jq -er .action_id "$STATE/order.json")"
   ```

5. Give the reviewer access to `order.json` and install the same dependencies there. From its **authenticated request handler**, call `gateway.promote` or run the CLI below. Supply the deployed agent's `MCP_GATEWAY_URL` and `MCP_GATEWAY_TOKEN`, the actual incoming W3C `traceparent` as `NASIKO_TRACEPARENT`, and the trusted `CONNECTOR_ID`, `AGNTID_AGENT_ID`, `AGNTID_USER_ID` and current `REQUEST_INTENT`. Resolve identities from authenticated request state and trusted deployment configuration. Model output and browser-supplied labels cannot establish those identities.

   ```sh
   .venv/bin/python gateway.py order.json
   ```

   The adapter selects tools in the configured connector's namespace from the listing or native search. It opens a fresh task with the current intent and an SDK execution plan identifying the prepared action, run and models. It requires a prepared snapshot for that task with the switch shortlisted, and includes the task ID on the protected call. AgntID enforces the deployment's actual policy and strips the task ID before forwarding. Its shortlist only determines which tool the client will attempt. A deployment that cannot prepare or shortlist the task stops at that step. [AgntID task and forwarding protocol](https://github.com/AGNTID-AI/agntid-python/blob/69556717061960ca610051076f341288412ee50d/docs/architecture.md)

6. When Nasiko returns `awaiting_gateway_approval` (CLI exit 2), resolve the request in Nasiko and retry the same order in the verified conversation context. The adapter closes the initial task and prepares a fresh task for the retry. An absent `hitl_request_id` means the gateway requested approval without recording an ID for this call. Check flow participation and the request's propagated trace context. Nasiko's approval is scoped to the user, agent, connector, tool and context. The private server separately requires the exact pinned action and current revision. On tool errors, timeouts or an unconfirmed close, inspect the pointer from the operator host. A retry of a committed action returns its original receipt.

   ```sh
   .venv/bin/python promotion.py --db "$STATE/promotion.db" status "$CONNECTOR_ID"
   ```

The gateway's flow-bound authentication, filtering, approval and retry behavior are described in the [gateway design](../../../docs/MCP_GATEWAY_DESIGN.md) and implemented by the [native MCP protocol handler](../../../mcp-gateway/src/protocol.rs). The gate's verdicts and exit codes come from the [native switch evaluator](../../src/switch.rs).
