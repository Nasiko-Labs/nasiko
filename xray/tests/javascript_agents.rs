//! End-to-end checks of JavaScript and TypeScript agents through `analyze`:
//! one built the way the platform's docs and the a2a-js SDK say to, which
//! must come out clean, and one that breaks every rule a Node agent can.

use std::collections::BTreeSet;
use std::fs;

use nasiko_xray::rules::id;
use nasiko_xray::schema::{Language, Outcome, Verdict};
use nasiko_xray::{AnalysisContext, analyze};
use tempfile::{TempDir, tempdir};

fn tree(files: &[(&str, &str)]) -> TempDir {
    let dir = tempdir().unwrap();
    for (name, body) in files {
        let path = dir.path().join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }
    dir
}

/// What the platform sets for an agent: the gateway vars and `PORT`.
fn deploy() -> AnalysisContext {
    let names = [
        "OPENAI_BASE_URL",
        "OPENAI_API_KEY",
        "PORT",
        "NASIKO_STATE_URL",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    AnalysisContext::for_deploy(names, vec![8000])
}

const CARD_JSON: &str = r#"{"name": "Echo", "protocolVersion": "0.3.0", "preferredTransport": "JSONRPC", "skills": [{"id": "echo", "description": "Echoes the message"}]}"#;

/// The a2a-js SDK's Express server, the `nasiko-state` task store, the
/// injected model gateway, and tracing by the launcher
/// `oss/docs/AGENT_LIFECYCLE.md` gives Node agents.
const GOOD_AGENT: &str = r#"import express from "express";
import type { AgentCard } from "@a2a-js/sdk";
import { DefaultRequestHandler } from "@a2a-js/sdk/server";
import { A2AExpressApp } from "@a2a-js/sdk/server/express";
import { taskStoreFromEnv, installShutdownHooks } from "nasiko-state";
import OpenAI from "openai";
import { EchoExecutor } from "./executor.js";

const agentCard: AgentCard = {
  name: "Echo",
  description: "Echoes the message",
  protocolVersion: "0.3.0",
  version: "1.0.0",
  url: process.env.AGENT_URL ?? "http://localhost:8000/",
  capabilities: { streaming: true },
  defaultInputModes: ["text"],
  defaultOutputModes: ["text"],
  skills: [{ id: "echo", name: "Echo", description: "Echoes the message", tags: [] }],
};

const openai = new OpenAI({
  baseURL: process.env.OPENAI_BASE_URL,
  apiKey: process.env.OPENAI_API_KEY,
});

const handler = new DefaultRequestHandler(agentCard, taskStoreFromEnv(), new EchoExecutor(openai));
installShutdownHooks();
const app = new A2AExpressApp(handler).setupRoutes(express());
const PORT = Number(process.env.PORT ?? 8000);
app.listen(PORT, "0.0.0.0", () => console.log(`listening on ${PORT}`));
"#;

const GOOD_DOCKERFILE: &str = "FROM node:20-slim\n\
WORKDIR /app\n\
COPY . .\n\
RUN npm ci && npm run build\n\
ENV NODE_OPTIONS=\"--require @opentelemetry/auto-instrumentations-node/register\"\n\
EXPOSE 8000\n\
CMD [\"node\", \"dist/index.js\"]\n";

#[test]
fn a_well_formed_typescript_agent_has_no_findings() {
    let dir = tree(&[
        (
            "package.json",
            r#"{"type": "module", "scripts": {"build": "tsc"}}"#,
        ),
        ("src/index.ts", GOOD_AGENT),
        (
            "src/executor.ts",
            "export class EchoExecutor { constructor(private openai: unknown) {} }\n",
        ),
        // Installed dependencies and build output are never read.
        (
            "node_modules/openai/index.js",
            "app.listen(1234, \"127.0.0.1\");\n",
        ),
        ("dist/index.js", "app.listen(1234, \"127.0.0.1\");\n"),
        ("Dockerfile", GOOD_DOCKERFILE),
        ("AgentCard.json", CARD_JSON),
    ]);
    let report = analyze(dir.path(), &deploy());
    assert_eq!(report.language, Language::JavaScript);
    assert!(report.findings.is_empty(), "{:#?}", report.findings);
    assert_eq!(report.verdict, Verdict::CanRunUnconfirmed);
}

/// Everything a Node agent can get wrong, in one file.
const BAD_AGENT: &str = r#"import Fastify from "fastify";
import OpenAI from "openai";
import winston from "winston";
import fs from "node:fs";

const logger = winston.createLogger({
  transports: [new winston.transports.File({ filename: "/var/log/agent.log" })],
});
const client = new OpenAI({
  apiKey: "sk-proj-abcdefghijklmnopqrstuvwxyz0123",
  baseURL: "https://api.openai.com/v1",
});
const conversations = new Map();
const token = process.env.CUSTOM_TOKEN;

const app = Fastify();
app.post("/", async (req) => {
  conversations.set(req.body.user, req.body);
  const peer = await A2AClient.fromCardUrl("http://weather-agent:8000/.well-known/agent-card.json");
  fs.writeFileSync("/data/state.json", "{}");
  return client.chat.completions.create({ model: "gpt-4o", messages: [] });
});
app.listen({ port: 3000 });
"#;

#[test]
fn a_broken_javascript_agent_hits_every_code_rule() {
    let dir = tree(&[
        ("package.json", "{}"),
        ("index.js", BAD_AGENT),
        ("Dockerfile", "FROM node:20\nCMD [\"node\", \"index.js\"]\n"),
    ]);
    let report = analyze(dir.path(), &deploy());
    assert_eq!(report.language, Language::JavaScript);
    assert_eq!(report.verdict, Verdict::CannotRun);

    let rules: BTreeSet<&str> = report.findings.iter().map(|f| f.rule_id.as_str()).collect();
    let expected: BTreeSet<&str> = [
        id::PORT_MISMATCH,
        id::BINDS_LOCALHOST_ONLY,
        id::NO_AGENT_CARD,
        id::NO_TRACEPARENT,
        id::DIRECT_PEER_URL,
        id::LLM_BYPASSES_GATEWAY,
        id::STATE_MEMORY_ONLY,
        id::HARDCODED_FILESYSTEM_PATH,
        id::LOGGING_FILE_ONLY,
        id::NO_SPAN_EXPORT,
        id::UNKNOWN_ENV_VAR,
    ]
    .into_iter()
    .collect();
    assert_eq!(rules, expected);

    // Each finding points at the line a developer would fix.
    let line_of = |rule: &str| {
        report
            .findings
            .iter()
            .find(|f| f.rule_id == rule)
            .and_then(|f| f.location.as_ref())
            .map(|at| (at.file.as_str(), at.line))
    };
    assert_eq!(line_of(id::PORT_MISMATCH), Some(("index.js", 23)));
    assert_eq!(line_of(id::BINDS_LOCALHOST_ONLY), Some(("index.js", 23)));
    assert_eq!(line_of(id::STATE_MEMORY_ONLY), Some(("index.js", 18)));
    assert_eq!(line_of(id::UNKNOWN_ENV_VAR), Some(("index.js", 14)));
    let traceparent = report
        .findings
        .iter()
        .find(|f| f.rule_id == id::NO_TRACEPARENT)
        .unwrap();
    assert_eq!(traceparent.outcome, Outcome::Gap);
}

/// An agent whose server listens on `WEBHOOK_PORT || 42424`: the fallback is
/// its port unless the deploy sets the variable.
#[test]
fn an_env_port_fallback_is_judged_by_what_the_deploy_sets() {
    let dir = tree(&[
        ("package.json", "{}"),
        (
            "index.js",
            "const PORT = Number(process.env.WEBHOOK_PORT || 42424);\napp.listen(PORT, \"0.0.0.0\");\n",
        ),
        (
            "Dockerfile",
            "FROM node:20\nEXPOSE 8000\nCMD [\"node\", \"index.js\"]\n",
        ),
        ("AgentCard.json", CARD_JSON),
    ]);
    let port_finding = |names: &[&str]| {
        let context =
            AnalysisContext::for_deploy(names.iter().map(|n| n.to_string()).collect(), vec![8000]);
        analyze(dir.path(), &context)
            .findings
            .into_iter()
            .find(|f| f.rule_id == id::PORT_MISMATCH)
    };
    let unset = port_finding(&["PORT"]).expect("the fallback is the port");
    assert_eq!(unset.outcome, Outcome::Gap);
    assert!(unset.detail.contains("42424"), "{}", unset.detail);
    assert_eq!(unset.location.map(|at| at.line), Some(1));

    let set = port_finding(&["PORT", "WEBHOOK_PORT"]).expect("the value cannot be seen");
    assert_eq!(set.outcome, Outcome::Unknown);

    let local = analyze(dir.path(), &AnalysisContext::local());
    let local = local
        .findings
        .iter()
        .find(|f| f.rule_id == id::PORT_MISMATCH)
        .unwrap();
    assert_eq!(local.outcome, Outcome::Unknown);
}
