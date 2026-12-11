//! Adversarial probe: builds whole agent source trees that a real developer
//! could plausibly upload, runs the real `analyze`, and compares each verdict
//! against what is actually true of that agent on the platform.
//!
//! Exploratory harness — it prints a table and never asserts, so one bad case
//! doesn't hide the rest. Confirmed defects get promoted into unit-level
//! regression tests next to the collector they belong to.

use std::fs;
use std::path::Path;
use std::time::Instant;

use nasiko_xray::schema::{Outcome, XrayReport};

const DOCKERFILE: &str =
    "FROM python:3.12-slim\nENV PORT=8000\nEXPOSE 8000\nCMD [\"python\", \"main.py\"]\n";
const CARD: &str = r#"{"protocolVersion":"0.2.9","preferredTransport":"JSONRPC","skills":[{"id":"echo","description":"Echoes"}]}"#;

/// A source tree under construction.
struct Tree(tempfile::TempDir);

impl Tree {
    /// Everything except the Python source already correct, so each case
    /// isolates one variable.
    fn good() -> Self {
        let t = Tree(tempfile::tempdir().unwrap());
        t.file("Dockerfile", DOCKERFILE);
        t.file("AgentCard.json", CARD);
        t
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn file(&self, rel: &str, body: &str) -> &Self {
        self.bytes(rel, body.as_bytes())
    }

    fn bytes(&self, rel: &str, body: &[u8]) -> &Self {
        let p = self.path().join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, body).unwrap();
        self
    }
}

/// The worst outcome among the findings of one rule group (`packaging`,
/// `invocation`, ...), or `Pass` when the group has none.
fn outcome_of(report: &XrayReport, group: &str) -> Option<Outcome> {
    let prefix = format!("{group}.");
    let outcomes: Vec<Outcome> = report
        .findings
        .iter()
        .filter(|f| f.rule_id.starts_with(&prefix))
        .map(|f| f.outcome)
        .collect();
    Some(if outcomes.contains(&Outcome::Gap) {
        Outcome::Gap
    } else if outcomes.contains(&Outcome::Unknown) {
        Outcome::Unknown
    } else {
        Outcome::Pass
    })
}

fn gap_ids(report: &XrayReport) -> String {
    let ids: Vec<&str> = report.findings.iter().map(|f| f.rule_id.as_str()).collect();
    ids.join(" ")
}

/// What a mismatch would mean for a user.
#[derive(PartialEq)]
enum Harm {
    /// X-ray said fine; the agent is actually broken. The 9.9 violation.
    FalsePass,
    /// X-ray blamed a working agent. Destroys trust just as fast.
    FalseGap,
}

struct Case {
    name: &'static str,
    /// The rule group the case is about.
    group: &'static str,
    /// What a correct analysis would say, given what is really true of the tree.
    expect: Outcome,
    /// The harm if `expect` isn't met.
    harm: Harm,
    truth: &'static str,
    build: fn(&Tree),
}

fn cases() -> Vec<Case> {
    vec![
        // ---------- control cases: these must already be right ----------
        Case {
            name: "control/env_driven_port_and_wildcard_bind",
            group: "packaging",
            expect: Outcome::Pass,
            harm: Harm::FalseGap,
            truth: "the shape every reference agent uses; genuinely correct",
            build: |t| {
                t.file(
                    "main.py",
                    "import os\nimport uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=int(os.environ[\"PORT\"]))\n",
                );
            },
        },
        Case {
            name: "control/hardcoded_5000_via_run_kwarg",
            group: "packaging",
            expect: Outcome::Gap,
            harm: Harm::FalsePass,
            truth: "binds 5000; platform calls 8000; unreachable",
            build: |t| {
                t.file(
                    "main.py",
                    "import uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=5000)\n",
                );
            },
        },
        // ---------- loader: what gets read at all ----------
        Case {
            name: "loader/source_file_is_not_utf8",
            group: "packaging",
            expect: Outcome::Gap,
            harm: Harm::FalsePass,
            truth: "latin-1 encoded (legal Python) and hardcodes 5000",
            build: |t| {
                let mut body: Vec<u8> = b"# -*- coding: latin-1 -*-\n# caf".to_vec();
                body.push(0xE9); // 'é' in latin-1: invalid UTF-8
                body.extend_from_slice(
                    b"\nimport uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=5000)\n",
                );
                t.bytes("main.py", &body);
            },
        },
        Case {
            name: "loader/vendored_venv_is_scanned_as_agent_code",
            group: "packaging",
            expect: Outcome::Pass,
            harm: Harm::FalseGap,
            truth: "agent code is correct; the loopback default lives in vendored uvicorn",
            build: |t| {
                t.file(
                    "main.py",
                    "import os\nimport uvicorn\nuvicorn.run(app, host=os.environ[\"HOST\"], port=int(os.environ[\"PORT\"]))\n",
                );
                t.file(
                    ".venv/lib/python3.12/site-packages/uvicorn/config.py",
                    "class Config:\n    def __init__(self, app, host=\"127.0.0.1\", port=8000):\n        self.host = host\n",
                );
            },
        },
        Case {
            name: "loader/agents_own_tests_dir_hardcodes_a_port",
            group: "packaging",
            expect: Outcome::Pass,
            harm: Harm::FalseGap,
            truth: "production code is env-driven; 9999 is a test fixture",
            build: |t| {
                t.file(
                    "main.py",
                    "import os\nimport uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=int(os.environ[\"PORT\"]))\n",
                );
                t.file(
                    "tests/test_server.py",
                    "import uvicorn\ndef test_boot():\n    uvicorn.run(app, host=\"127.0.0.1\", port=9999)\n",
                );
            },
        },
        Case {
            name: "loader/stale_build_artifact_copy",
            group: "packaging",
            expect: Outcome::Pass,
            harm: Harm::FalseGap,
            truth: "build/lib is a stale setuptools copy, never executed",
            build: |t| {
                t.file(
                    "main.py",
                    "import os\nimport uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=int(os.environ[\"PORT\"]))\n",
                );
                t.file(
                    "build/lib/main.py",
                    "import uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=5000)\n",
                );
            },
        },
        Case {
            name: "loader/syntax_error_elsewhere_still_earns_a_confident_pass",
            group: "packaging",
            expect: Outcome::Unknown,
            harm: Harm::FalsePass,
            truth: "handlers.py cannot compile, so the container dies on import; nothing can Pass",
            build: |t| {
                t.file(
                    "main.py",
                    "import os\nimport uvicorn\nimport handlers\nuvicorn.run(app, host=\"0.0.0.0\", port=int(os.environ[\"PORT\"]))\n",
                );
                t.file("handlers.py", "def handle(:\n    return 1\n");
            },
        },
        Case {
            name: "loader/source_file_has_a_utf8_bom",
            group: "packaging",
            expect: Outcome::Gap,
            harm: Harm::FalsePass,
            truth: "a BOM is legal in Python source; the file still hardcodes 5000",
            build: |t| {
                let mut body: Vec<u8> = vec![0xEF, 0xBB, 0xBF];
                body.extend_from_slice(
                    b"import uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=5000)\n",
                );
                t.bytes("main.py", &body);
            },
        },
        // ---------- packaging: bind address ----------
        Case {
            name: "packaging/binds_localhost_by_name",
            group: "packaging",
            expect: Outcome::Gap,
            harm: Harm::FalsePass,
            truth: "\"localhost\" resolves to loopback; unreachable from outside the container",
            build: |t| {
                t.file(
                    "main.py",
                    "import uvicorn\nuvicorn.run(app, host=\"localhost\", port=8000)\n",
                );
            },
        },
        Case {
            name: "packaging/binds_ipv6_loopback",
            group: "packaging",
            expect: Outcome::Gap,
            harm: Harm::FalsePass,
            truth: "::1 is loopback; same failure as 127.0.0.1",
            build: |t| {
                t.file(
                    "main.py",
                    "import uvicorn\nuvicorn.run(app, host=\"::1\", port=8000)\n",
                );
            },
        },
        Case {
            name: "packaging/loopback_string_is_an_outbound_client_url",
            group: "packaging",
            expect: Outcome::Pass,
            harm: Harm::FalseGap,
            truth: "127.0.0.1 is a gateway URL it calls, not an address it binds",
            build: |t| {
                t.file(
                    "main.py",
                    "import os\nimport uvicorn\nLLM_GATEWAY = \"http://127.0.0.1:4000/v1\"\nuvicorn.run(app, host=os.environ[\"HOST\"], port=int(os.environ[\"PORT\"]))\n",
                );
            },
        },
        // ---------- packaging: port, other spellings ----------
        Case {
            name: "packaging/port_constant_is_uppercase",
            group: "packaging",
            expect: Outcome::Gap,
            harm: Harm::FalsePass,
            truth: "PORT = 5000 is as hardcoded as port = 5000",
            build: |t| {
                t.file(
                    "main.py",
                    "import uvicorn\nPORT = 5000\nuvicorn.run(app, host=\"0.0.0.0\", port=PORT)\n",
                );
            },
        },
        Case {
            name: "packaging/port_is_int_of_a_literal_string",
            group: "packaging",
            expect: Outcome::Gap,
            harm: Harm::FalsePass,
            truth: "int(\"5000\") is a constant; the agent binds 5000",
            build: |t| {
                t.file(
                    "main.py",
                    "import uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=int(\"5000\"))\n",
                );
            },
        },
        Case {
            name: "packaging/port_lives_in_the_dockerfile_cmd",
            group: "packaging",
            expect: Outcome::Gap,
            harm: Harm::FalsePass,
            truth: "uvicorn is launched by CMD with --port 5000; no Python run call exists",
            build: |t| {
                t.file(
                    "Dockerfile",
                    "FROM python:3.12-slim\nEXPOSE 8000\nCMD [\"uvicorn\", \"main:app\", \"--host\", \"0.0.0.0\", \"--port\", \"5000\"]\n",
                );
                t.file("main.py", "from fastapi import FastAPI\napp = FastAPI()\n");
            },
        },
        Case {
            name: "packaging/gunicorn_bind_in_the_dockerfile_cmd",
            group: "packaging",
            expect: Outcome::Gap,
            harm: Harm::FalsePass,
            truth: "gunicorn -b 0.0.0.0:5000 binds 5000",
            build: |t| {
                t.file(
                    "Dockerfile",
                    "FROM python:3.12-slim\nEXPOSE 8000\nCMD [\"gunicorn\", \"-b\", \"0.0.0.0:5000\", \"main:app\"]\n",
                );
                t.file("main.py", "from fastapi import FastAPI\napp = FastAPI()\n");
            },
        },
        Case {
            name: "packaging/hypercorn_bind_as_host_colon_port",
            group: "packaging",
            expect: Outcome::Gap,
            harm: Harm::FalsePass,
            truth: "config.bind = [\"0.0.0.0:5000\"] binds 5000",
            build: |t| {
                t.file(
                    "main.py",
                    "import asyncio\nfrom hypercorn.config import Config\nfrom hypercorn.asyncio import serve\nconfig = Config()\nconfig.bind = [\"0.0.0.0:5000\"]\nasyncio.run(serve(app, config))\n",
                );
            },
        },
        Case {
            name: "packaging/flask_app_run_with_no_arguments",
            group: "packaging",
            expect: Outcome::Gap,
            harm: Harm::FalsePass,
            truth: "Flask's app.run() defaults to 127.0.0.1:5000 — wrong host AND wrong port",
            build: |t| {
                t.file(
                    "main.py",
                    "from flask import Flask\napp = Flask(__name__)\nif __name__ == \"__main__\":\n    app.run()\n",
                );
            },
        },
        Case {
            name: "packaging/port_flag_default_is_8000",
            group: "packaging",
            expect: Outcome::Pass,
            harm: Harm::FalseGap,
            truth: "the default matches the platform; nothing to report",
            build: |t| {
                t.file(
                    "main.py",
                    "import click\n@click.option(\"--port\", default=8000)\ndef main(port):\n    pass\n",
                );
            },
        },
        // ---------- observability ----------
        Case {
            name: "observability/zero_code_instrument_wrapper",
            group: "observability",
            expect: Outcome::Unknown,
            harm: Harm::FalseGap,
            truth: "opentelemetry-instrument injects the SDK; the agent IS traced",
            build: |t| {
                t.file(
                    "Dockerfile",
                    "FROM python:3.12-slim\nENV PORT=8000\nEXPOSE 8000\nCMD [\"opentelemetry-instrument\", \"python\", \"main.py\"]\n",
                );
                t.file(
                    "main.py",
                    "import os\nimport uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=int(os.environ[\"PORT\"]))\n",
                );
                t.file(
                    "requirements.txt",
                    "opentelemetry-distro\nopentelemetry-exporter-otlp\n",
                );
            },
        },
        Case {
            name: "observability/vendored_sdk_supplies_the_init_call",
            group: "observability",
            expect: Outcome::Gap,
            harm: Harm::FalsePass,
            truth: "agent code never touches OTel; the init lives in vendored SDK source",
            build: |t| {
                t.file(
                    "main.py",
                    "import uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=8000)\n",
                );
                t.file(
                    ".venv/lib/python3.12/site-packages/opentelemetry/sdk/trace/__init__.py",
                    "import opentelemetry\nclass _Impl:\n    def build(self):\n        return TracerProvider()\n",
                );
            },
        },
        Case {
            name: "observability/real_init_in_a_helper_module",
            group: "observability",
            expect: Outcome::Pass,
            harm: Harm::FalseGap,
            truth: "the platform's own reference layout: telemetry.py imported by main",
            build: |t| {
                t.file("main.py", "import telemetry\ntelemetry.setup()\n");
                t.file(
                    "telemetry.py",
                    "from opentelemetry import trace\nfrom opentelemetry.sdk.trace import TracerProvider\ndef setup():\n    trace.set_tracer_provider(TracerProvider())\n",
                );
            },
        },
        // ---------- invocation contract ----------
        Case {
            name: "invocation/card_built_via_model_validate",
            group: "invocation",
            expect: Outcome::Unknown,
            harm: Harm::FalseGap,
            truth: "the card is constructed at runtime, just not with a bare AgentCard(...) call",
            build: |t| {
                fs::remove_file(t.path().join("AgentCard.json")).unwrap();
                t.file(
                    "main.py",
                    "import json\nfrom a2a.types import AgentCard\ncard = AgentCard.model_validate(json.load(open(\"card.json\")))\n",
                );
            },
        },
        // A card in a subdirectory is deliberately NOT a case: the platform
        // itself reads `AgentCard.json` from the root only (`upload.rs:786`,
        // `catalog/import.rs:54`), so a `src/AgentCard.json` is no more use to
        // the platform than no card at all. Only the *wording* ("No
        // AgentCard.json found") is imprecise; the outcome is right.
        // ---------- config / env ----------
        Case {
            name: "config_env/writes_to_var_log",
            group: "config_env",
            expect: Outcome::Pass,
            harm: Harm::FalseGap,
            truth: "/var/log exists in every Linux image; writing there works",
            build: |t| {
                t.file(
                    "main.py",
                    "import logging\nlogging.basicConfig(filename=\"/var/log/agent.log\")\n",
                );
            },
        },
        Case {
            name: "config_env/data_dir_created_by_the_dockerfile",
            group: "config_env",
            expect: Outcome::Pass,
            harm: Harm::FalseGap,
            truth: "the image creates /data itself, so the path resolves at runtime",
            build: |t| {
                t.file(
                    "Dockerfile",
                    "FROM python:3.12-slim\nRUN mkdir -p /data\nENV PORT=8000\nEXPOSE 8000\nCMD [\"python\", \"main.py\"]\n",
                );
                t.file("main.py", "state = open(\"/data/state.json\", \"w\")\n");
            },
        },
        Case {
            name: "config_env/vendored_package_carries_a_home_path",
            group: "config_env",
            expect: Outcome::Pass,
            harm: Harm::FalseGap,
            truth: "the /home path is in a vendored dependency, not agent code",
            build: |t| {
                t.file("main.py", "print('hello')\n");
                t.file(
                    ".venv/lib/python3.12/site-packages/somelib/paths.py",
                    "DEFAULT_CACHE = \"/home/runner/.cache/somelib\"\n",
                );
            },
        },
    ]
}

#[test]
fn adversarial_table() {
    let all = cases();
    let mut false_pass = Vec::new();
    let mut false_gap = Vec::new();

    println!("\n{:-<118}", "");
    println!(
        "{:<52} {:<12} {:<9} {:<9} RESULT",
        "CASE", "RULE GROUP", "EXPECT", "ACTUAL"
    );
    println!("{:-<118}", "");

    for case in &all {
        let tree = Tree::good();
        (case.build)(&tree);
        let report = nasiko_xray::analyze(tree.path(), &nasiko_xray::AnalysisContext::local());
        let actual = outcome_of(&report, case.group);

        let ok = actual == Some(case.expect);
        let mark = if ok {
            "ok"
        } else {
            match case.harm {
                Harm::FalsePass => "*** FALSE PASS",
                Harm::FalseGap => "*** FALSE GAP",
            }
        };
        if !ok {
            let entry = format!(
                "{}\n      truth:  {}\n      expect: {:?}, actual: {:?}, verdict: {:?}, ids: [{}]",
                case.name,
                case.truth,
                case.expect,
                actual,
                report.verdict,
                gap_ids(&report),
            );
            if case.harm == Harm::FalsePass {
                false_pass.push(entry);
            } else {
                false_gap.push(entry);
            }
        }

        println!(
            "{:<52} {:<12} {:<9} {:<9} {}",
            case.name,
            case.group,
            format!("{:?}", case.expect),
            actual.map(|o| format!("{o:?}")).unwrap_or("-".into()),
            mark
        );
    }

    println!("{:-<118}", "");
    println!(
        "{} cases | {} correct | {} false pass | {} false gap",
        all.len(),
        all.len() - false_pass.len() - false_gap.len(),
        false_pass.len(),
        false_gap.len()
    );

    if !false_pass.is_empty() {
        println!("\n=== FALSE PASSES (PRD 9.9 violations) ===");
        for e in &false_pass {
            println!("  - {e}");
        }
    }
    if !false_gap.is_empty() {
        println!("\n=== FALSE GAPS (blames a working agent) ===");
        for e in &false_gap {
            println!("  - {e}");
        }
    }
    println!();
}

/// Is the verdict stable when two files disagree about the port? `inspect_port`
/// returns on first match while iterating files in directory-listing order.
#[test]
fn port_verdict_stability_when_two_files_disagree() {
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..12 {
        let tree = Tree::good();
        tree.file(
            "main.py",
            "import uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=8000)\n",
        );
        tree.file(
            "cli.py",
            "import argparse\nparser = argparse.ArgumentParser()\nparser.add_argument(\"--port\", type=int, default=5000)\n",
        );
        let report = nasiko_xray::analyze(tree.path(), &nasiko_xray::AnalysisContext::local());
        seen.insert(format!(
            "{:?}/{}",
            outcome_of(&report, "packaging"),
            gap_ids(&report)
        ));
    }
    println!("\n[stability] distinct packaging results over 12 runs: {seen:#?}");
}

/// Cost on a realistically large tree — a GitHub import with a committed
/// virtualenv is not hypothetical.
#[test]
fn cost_on_a_large_tree() {
    let tree = Tree::good();
    tree.file(
        "main.py",
        "import os\nimport uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=int(os.environ[\"PORT\"]))\n",
    );
    for i in 0..2000 {
        tree.file(
            &format!(".venv/lib/python3.12/site-packages/pkg{}/mod.py", i),
            "import os\nVALUE = os.getenv(\"SOME_KEY\")\ndef f(host=\"127.0.0.1\", port=8000):\n    return host, port\n",
        );
    }
    let start = Instant::now();
    let report = nasiko_xray::analyze(tree.path(), &nasiko_xray::AnalysisContext::local());
    println!(
        "\n[cost] 2001 files analyzed in {:?} -> verdict {:?}, ids [{}]",
        start.elapsed(),
        report.verdict,
        gap_ids(&report)
    );
}

/// Deeply nested source: `walk` recurses per named child, so nesting depth is
/// stack depth. Run on a thread with a known stack so the limit is measured
/// rather than guessed.
#[test]
fn deeply_nested_source_does_not_blow_the_stack() {
    for depth in [500usize, 2_000, 10_000] {
        let src = format!("x = {}1{}\n", "(".repeat(depth), ")".repeat(depth));
        let handle = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                let tree = Tree::good();
                tree.file("main.py", &src);
                let report =
                    nasiko_xray::analyze(tree.path(), &nasiko_xray::AnalysisContext::local());
                format!("{:?}", report.verdict)
            })
            .unwrap();
        match handle.join() {
            Ok(v) => println!("[nesting] depth {depth}: ok, verdict {v}"),
            Err(_) => println!("[nesting] depth {depth}: PANICKED"),
        }
    }
}
