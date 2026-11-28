import asyncio
import json
import sqlite3
import subprocess
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from pathlib import Path
from unittest.mock import patch
from uuid import UUID, uuid4

from fastmcp import Client
from mcp.shared.exceptions import McpError
from mcp.types import CallToolResult, ErrorData, Tool

import gateway
from promotion import INTERVAL_METHOD, TOOL, Refused, build_server, commit, digest, pointer, prepare


def config():
    return {
        "run_id": str(uuid4()), "reference": str(uuid4()), "candidate": str(uuid4()),
        "min_tasks": 10, "min_savings": 0.2, "max_quality_loss": 0.05, "expected_revision": 0,
        "connector_id": str(uuid4()), "user_id": "operator", "agent_id": "reviewer",
        "intent": "Apply the prepared model switch to the synthetic staging pointer.",
    }


def native_pass(config):
    return {"interval_method": INTERVAL_METHOD, "verdict": "pass", "reasons": [], "paired": 100,
            "models": [{"model": config["reference"]}, {"model": config["candidate"]}]}


def capture(db, config, decision, exit_code=0):
    completed = subprocess.CompletedProcess([], exit_code, json.dumps(decision), "")
    with patch("promotion.subprocess.run", return_value=completed) as process:
        order = prepare(db, config)
        return order, process.call_args.args[0]


def mcp_result(payload):
    return CallToolResult(content=[], structuredContent=payload)


class GatewayFixture:
    """Script lifecycle, discovery and approval; forward the switch to a real in-process MCP tool."""

    def __init__(self, target, config):
        self.target = target
        self.prefix = UUID(config["connector_id"]).hex[:16] + "__"
        self.calls = []
        self.snapshot = {}
        self.search = False
        self.ask = False

    async def list_tools(self):
        names = (["nasiko_search_tools", "nasiko_call_tool"] if self.search else
                 [self.prefix + name for name in (gateway.OPEN, TOOL, gateway.CLOSE)])
        return [Tool(name=name, inputSchema={}) for name in names]

    async def call_tool_mcp(self, name, args):
        self.calls.append((name, args))
        if name == "nasiko_search_tools":
            return mcp_result({"tools": [{"name": self.prefix + args["query"]}]})
        if name == self.prefix + gateway.OPEN:
            return mcp_result({"ok": True, "intent": {"prepared": True, "snapshot": {
                "task_id": args["task_id"], "relevant_tool_names": [TOOL], **self.snapshot}}})
        if name == self.prefix + gateway.CLOSE:
            return mcp_result({"ok": True})
        if name == self.prefix + TOOL:
            if self.ask:
                raise McpError(ErrorData(code=-32001, message="approval required",
                                         data={"hitl_request_id": "approval-1"}))
            # The AgntID runtime consumes agntid_task_id before it forwards the call.
            result = await self.target.call_tool_mcp(TOOL, {"action_id": args["action_id"]})
            if result.isError:
                return result
            return mcp_result({"result": {"__agntid_result": result.structuredContent}})
        raise AssertionError(name)


class PromotionTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.db = Path(directory.name) / "promotion.db"
        self.config = config()
        self.decision = native_pass(self.config)

    def current(self):
        with closing(sqlite3.connect(self.db)) as conn:
            return pointer(conn, self.config["connector_id"])

    def test_gate_invocation_and_nonpassing_or_mismatched_evidence(self):
        order, command = capture(self.db, self.config, self.decision)
        self.assertEqual(command, ["nasiko", "eval", "gate", self.config["run_id"], "--json",
                                   "--candidate", self.config["candidate"], "--reference",
                                   self.config["reference"], "--min-tasks", "10",
                                   "--min-savings", "0.2", "--max-quality-loss", "0.05"])
        self.assertEqual(order, capture(self.db, self.config, self.decision)[0])
        for field, value in (("verdict", "block"), ("verdict", "insufficient_evidence"),
                             ("paired", 9), ("paired", True), ("reasons", ["invalid_policy"]),
                             ("models", list(reversed(self.decision["models"])))):
            with self.subTest(field=field, value=value), self.assertRaises(Refused):
                capture(self.db, self.config, {**self.decision, field: value})
        for code in (1, 2, 127):
            with self.assertRaises(Refused):
                capture(self.db, self.config, self.decision, exit_code=code)
        self.assertEqual(self.current()["revision"], 0)

    def test_an_older_prepared_gate_cannot_commit_a_new_switch(self):
        old = {key: value for key, value in self.decision.items() if key != "interval_method"}
        with self.assertRaisesRegex(Refused, "recompute"):
            capture(self.db, self.config, old)
        capture(self.db, self.config, self.decision)
        binding = {"tool": TOOL, "config": self.config, "gate_digest": digest(old)}
        old_id = digest(binding)
        with closing(sqlite3.connect(self.db)) as conn, conn:
            conn.execute("INSERT INTO prepared VALUES (?, ?, ?)",
                         (old_id, json.dumps(binding), json.dumps(old)))
        with self.assertRaisesRegex(Refused, "recompute"):
            commit(self.db, old_id, old_id)
        self.assertEqual(self.current()["revision"], 0)

    def test_compare_and_set_pinned_action_reference_and_idempotency(self):
        first, _ = capture(self.db, self.config, self.decision)
        other = {**self.config, "candidate": str(uuid4())}
        second, _ = capture(self.db, other, native_pass(other))
        with self.assertRaises(Refused):
            commit(self.db, first["action_id"], second["action_id"])

        def apply(order):
            try:
                return commit(self.db, order["action_id"], order["action_id"])
            except Refused as error:
                return str(error)

        with ThreadPoolExecutor(2) as executor:
            outcomes = list(executor.map(apply, (first, second)))
        self.assertIn("revision conflict", outcomes)
        winner = next(order for order in (first, second) if order["action_id"] == self.current()["action_id"])
        self.assertEqual(apply(winner), self.current())
        wrong = {**self.config, "expected_revision": 1, "reference": str(uuid4())}
        order, _ = capture(self.db, wrong, native_pass(wrong))
        self.assertEqual(apply(order), "reference model changed")
        self.assertEqual(self.current()["revision"], 1)

    def test_real_mcp_target_through_fixture_approval_and_scoped_agntid_task(self):
        order, _ = capture(self.db, self.config, self.decision)
        scope = {k: self.config[k] for k in ("connector_id", "agent_id", "user_id", "intent")}

        async def exercise():
            async with Client(build_server(self.db, order["action_id"])) as target:
                self.assertEqual([tool.name for tool in await target.list_tools()], [TOOL])
                refused = await target.call_tool_mcp(TOOL, {"action_id": "foreign"})
                self.assertTrue(refused.isError)
                client = GatewayFixture(target, self.config)
                for field in scope:
                    with self.assertRaises(Refused):
                        await gateway.promote(client, order, **{**scope, field: "other"})
                changed = {**order, "config": {**order["config"], "min_savings": 0}}
                with self.assertRaises(Refused):
                    await gateway.promote(client, changed, **scope)
                self.assertFalse(client.calls)
                for snapshot in ({"task_id": "foreign"}, {"relevant_tool_names": []}):
                    client.snapshot = snapshot
                    with self.assertRaises(Refused):
                        await gateway.promote(client, order, **scope)
                    self.assertEqual(client.calls[-1][0], client.prefix + gateway.CLOSE)
                    self.assertFalse(any(name == client.prefix + TOOL for name, _ in client.calls))
                client.snapshot = {}
                client.search = True
                client.ask = True
                self.assertEqual(await gateway.promote(client, order, **scope),
                                 {"status": "awaiting_gateway_approval", "hitl_request_id": "approval-1"})
                self.assertEqual(self.current()["revision"], 0)
                client.ask = False
                receipt = await gateway.promote(client, order, **scope)
                self.assertEqual(receipt, {"status": "committed", **self.current()})
                self.assertEqual(self.current()["revision"], 1)
                (_, opened), (_, called), (_, closed) = client.calls[-3:]
                self.assertEqual(called, {"action_id": order["action_id"], "agntid_task_id": opened["task_id"]})
                self.assertEqual(closed, {"task_id": opened["task_id"]})
                self.assertEqual(opened["prompt"], scope["intent"])
                plan = opened["execution_context"]["execution_plan"]
                self.assertEqual(plan["plan_id"], order["action_id"])
                self.assertEqual(plan["actions"][0]["tool_name"], TOOL)
                client.prefix = UUID(int=1).hex[:16] + "__"
                with self.assertRaisesRegex(Refused, "unavailable"):
                    await gateway.promote(client, order, **scope)

        asyncio.run(exercise())


if __name__ == "__main__":
    unittest.main()
