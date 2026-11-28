"""Submit one prepared action through the configured Nasiko and AgntID connector."""

import argparse
import asyncio
import json
import os
from pathlib import Path
from uuid import UUID, uuid4

from agntid import (
    ExecutionContext, ExecutionPlan, FrameworkInfo, PlannedAction,
    filter_tools_for_task, parse_task_open_details, task_open_arguments,
)
from agntid.mcp_wrapper import strip_platform_fields
from fastmcp import Client
from fastmcp.client.transports import StreamableHttpTransport
from mcp.shared.exceptions import McpError

from promotion import Refused, TOOL, digest


OPEN = "agntid_task_open"
CLOSE = "agntid_task_close"


async def discover(client, connector_id):
    prefix = UUID(connector_id).hex[:16] + "__"
    expected = {name: prefix + name for name in (OPEN, TOOL, CLOSE)}
    listed = {tool.name for tool in await client.list_tools()}
    if "nasiko_search_tools" in listed:
        for bare, name in expected.items():
            if name not in listed:
                found = await client.call_tool_mcp("nasiko_search_tools", {"query": bare})
                if not found.isError:
                    payload = found.structuredContent or {}
                    listed.update(tool["name"] for tool in payload.get("tools", []))
    if not set(expected.values()) <= listed:
        raise Refused("required tools unavailable on the selected connector")
    return expected


async def promote(client, order, *, connector_id, agent_id, user_id, intent):
    """The caller supplies the current authenticated Nasiko flow's scope and requested intent."""
    action_id = order["action_id"]
    binding = {key: value for key, value in order.items() if key != "action_id"}
    if digest(binding) != action_id or binding["tool"] != TOOL:
        raise Refused("prepared action changed")
    config = binding["config"]
    if (connector_id, agent_id, user_id, intent) != (
        config["connector_id"], config["agent_id"], config["user_id"], config["intent"]
    ):
        raise Refused("different connector, actor or intent")
    names = await discover(client, connector_id)
    task_id = str(uuid4())
    action = PlannedAction(
        action_id=action_id, title="Switch the SQLite model pointer", tool_name=TOOL,
        expected_agent_id=agent_id,
        description=(f"Run {config['run_id']}, reference {config['reference']}, "
                     f"candidate {config['candidate']}, revision {config['expected_revision']}."),
    )
    context = ExecutionContext(
        framework=FrameworkInfo("nasiko-eval-promotion", "1", ("execution_plan",)),
        turn_id=task_id, root_task_id=task_id, root_agent_id=agent_id,
        execution_plan=ExecutionPlan(plan_id=action_id, actions=(action,)),
    )
    arguments = task_open_arguments(task_id, agent_id, user_id, intent, execution_context=context)
    result = await client.call_tool_mcp(names[OPEN], arguments)
    opened = parse_task_open_details(result)
    if result.isError or not opened.ok:
        raise Refused("AgntID task open unconfirmed")
    try:
        if (not opened.intent_prepared or not opened.snapshot or opened.snapshot.task_id != task_id
                or not filter_tools_for_task([{"name": TOOL}], opened)):
            raise Refused("AgntID did not prepare this task and shortlist the switch")
        try:
            response = await client.call_tool_mcp(
                names[TOOL], {"action_id": action_id, "agntid_task_id": task_id})
        except McpError as error:
            if error.error.code != -32001:
                raise
            data = error.error.data or {}
            return {"status": "awaiting_gateway_approval", "hitl_request_id": data.get("hitl_request_id")}
        if response.isError:
            raise Refused("protected tool returned an error")
        clean = strip_platform_fields(response)
        receipt = clean.get("structuredContent", clean) if isinstance(clean, dict) else None
        expected = {"action_id": action_id, "candidate": config["candidate"],
                    "revision": config["expected_revision"] + 1}
        if not isinstance(receipt, dict) or type(receipt.get("revision")) is not int or receipt != expected:
            raise Refused("missing matching SQLite receipt")
        return {"status": "committed", **expected}
    finally:
        closed = await client.call_tool_mcp(names[CLOSE], {"task_id": task_id})
        if closed.isError or not parse_task_open_details(closed).ok:
            raise Refused("task close unconfirmed; inspect the pointer before retrying")


async def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("order", type=Path)
    args = cli.parse_args()
    # These values come from the agent's verified request handler and deployment configuration.
    headers = {"traceparent": os.environ["NASIKO_TRACEPARENT"]}
    transport = StreamableHttpTransport(os.environ["MCP_GATEWAY_URL"], headers=headers,
                                        auth=os.environ["MCP_GATEWAY_TOKEN"])
    async with Client(transport) as client:
        result = await promote(
            client, json.loads(args.order.read_text()), connector_id=os.environ["CONNECTOR_ID"],
            agent_id=os.environ["AGNTID_AGENT_ID"], user_id=os.environ["AGNTID_USER_ID"],
            intent=os.environ["REQUEST_INTENT"])
    print(json.dumps(result))
    return 0 if result["status"] == "committed" else 2


if __name__ == "__main__":
    try:
        raise SystemExit(asyncio.run(main()))
    except Refused as error:
        raise SystemExit(str(error)) from None
    except McpError as error:
        raise SystemExit(f"MCP error {error.error.code}; inspect the SQLite pointer") from None
