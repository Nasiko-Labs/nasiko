"""Operator preparation and private MCP target for a synthetic model switch."""

import argparse
import hashlib
import json
import sqlite3
import subprocess
from contextlib import closing
from pathlib import Path
from uuid import UUID


TOOL = "propose_model_switch"
INTERVAL_METHOD = "paired_chernoff_bonferroni_v1"


class Refused(ValueError):
    pass


def digest(value):
    canonical = json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False)
    return hashlib.sha256(canonical.encode()).hexdigest()


def require_current_gate(decision):
    if not isinstance(decision, dict) or decision.get("interval_method") != INTERVAL_METHOD:
        raise Refused("recompute and prepare the action with the current Nasiko gate")


def validate(config):
    required = {
        "connector_id", "agent_id", "user_id", "intent", "run_id", "candidate", "reference",
        "min_tasks", "min_savings", "max_quality_loss", "expected_revision",
    }
    if not isinstance(config, dict) or set(config) != required:
        raise Refused("invalid configuration fields")
    for key in ("connector_id", "run_id", "candidate", "reference"):
        if not isinstance(config[key], str) or str(UUID(config[key])) != config[key]:
            raise Refused(f"use a canonical UUID for {key}")
    for key in ("user_id", "agent_id", "intent"):
        value = config[key]
        if not isinstance(value, str) or not value or value != value.strip():
            raise Refused(f"expected nonempty, trimmed {key}")
    for key in ("min_savings", "max_quality_loss"):
        if type(config[key]) not in (int, float) or not 0 <= config[key] <= 1:
            raise Refused(f"invalid {key}")
    if type(config["min_tasks"]) is not int or config["min_tasks"] <= 0:
        raise Refused("invalid minimum task count")
    if type(config["expected_revision"]) is not int or config["expected_revision"] < 0:
        raise Refused("invalid expected revision")
    if config["candidate"] == config["reference"]:
        raise Refused("candidate and reference must differ")


def prepare(db, config):
    """Capture the native decision with its actual invocation. Only the operator runs this."""
    validate(config)
    command = ["nasiko", "eval", "gate", config["run_id"], "--json"]
    for key in ("candidate", "reference", "min_tasks", "min_savings", "max_quality_loss"):
        command.extend(["--" + key.replace("_", "-"), str(config[key])])
    result = subprocess.run(command, capture_output=True, text=True, timeout=120)
    if result.returncode:
        raise Refused(f"native gate did not pass (exit {result.returncode})")
    decision = json.loads(result.stdout)
    require_current_gate(decision)
    if decision.get("verdict") != "pass" or decision.get("reasons") != []:
        raise Refused("native decision did not pass")
    if type(decision.get("paired")) is not int or decision["paired"] < config["min_tasks"]:
        raise Refused("native decision has too few paired tasks")
    models = decision.get("models")
    if not isinstance(models, list) or len(models) != 2 or not all(isinstance(m, dict) for m in models):
        raise Refused("native decision is missing the model pair")
    if [model.get("model") for model in models] != [config["reference"], config["candidate"]]:
        raise Refused("native decision names a different model pair")
    binding = {"tool": TOOL, "config": config, "gate_digest": digest(decision)}
    action_id = digest(binding)
    with closing(sqlite3.connect(db)) as conn, conn:
        conn.executescript("""
            CREATE TABLE IF NOT EXISTS prepared (
                action_id TEXT PRIMARY KEY, binding TEXT NOT NULL, decision TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS promotion (
                connector_id TEXT NOT NULL, revision INTEGER NOT NULL, action_id TEXT UNIQUE NOT NULL,
                PRIMARY KEY (connector_id, revision));
        """)
        conn.execute("INSERT OR IGNORE INTO prepared VALUES (?, ?, ?)",
                     (action_id, json.dumps(binding), json.dumps(decision)))
    return {"action_id": action_id, **binding}


def pointer(conn, connector_id):
    row = conn.execute("""
        SELECT revision, p.action_id, binding FROM promotion p JOIN prepared USING (action_id)
        WHERE connector_id = ? ORDER BY revision DESC LIMIT 1
    """, (connector_id,)).fetchone()
    if row is None:
        return {"revision": 0, "candidate": None, "action_id": None}
    return {"revision": row[0], "candidate": json.loads(row[2])["config"]["candidate"],
            "action_id": row[1]}


def commit(db, pinned_action, action_id):
    """Compare and append in one transaction across processes and retries."""
    if action_id != pinned_action:
        raise Refused("different prepared action")
    with closing(sqlite3.connect(db, timeout=10)) as conn, conn:
        conn.execute("BEGIN IMMEDIATE")
        row = conn.execute("SELECT binding, decision FROM prepared WHERE action_id=?", (action_id,)).fetchone()
        if row is None:
            raise Refused("unknown action")
        binding = json.loads(row[0])
        decision = json.loads(row[1])
        if digest(binding) != action_id or digest(decision) != binding["gate_digest"]:
            raise Refused("stored action or evidence changed")
        config = binding["config"]
        revision = config["expected_revision"] + 1
        receipt = {"action_id": action_id, "candidate": config["candidate"], "revision": revision}
        if conn.execute("SELECT 1 FROM promotion WHERE action_id=?", (action_id,)).fetchone():
            return receipt
        require_current_gate(decision)
        current = pointer(conn, config["connector_id"])
        if current["revision"] != config["expected_revision"]:
            raise Refused("revision conflict")
        if current["revision"] and current["candidate"] != config["reference"]:
            raise Refused("reference model changed")
        conn.execute("INSERT INTO promotion VALUES (?, ?, ?)",
                     (config["connector_id"], revision, action_id))
        return receipt


def build_server(db, pinned_action):
    from fastmcp import FastMCP

    server = FastMCP("eval-promotion")

    @server.tool
    def propose_model_switch(action_id: str) -> dict:
        """Apply the operator-prepared switch to the example's SQLite default-model pointer."""
        return commit(db, pinned_action, action_id)

    return server


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--db", required=True, type=Path)
    commands = cli.add_subparsers(dest="command", required=True)
    commands.add_parser("prepare").add_argument("config", type=Path)
    serve = commands.add_parser("serve")
    serve.add_argument("action_id")
    serve.add_argument("--port", type=int, default=8765)
    commands.add_parser("status").add_argument("connector_id")
    args = cli.parse_args()
    if args.command == "prepare":
        print(json.dumps(prepare(args.db, json.loads(args.config.read_text())), indent=2))
    elif args.command == "serve":
        build_server(args.db, args.action_id).run(
            transport="streamable-http", host="127.0.0.1", port=args.port)
    else:
        with closing(sqlite3.connect(args.db)) as conn:
            print(json.dumps(pointer(conn, args.connector_id)))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, sqlite3.Error, subprocess.TimeoutExpired) as error:
        raise SystemExit(str(error)) from None
