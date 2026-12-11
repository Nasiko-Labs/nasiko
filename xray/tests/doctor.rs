//! Doctor end to end: proposals for broken agents, the fixes proved and
//! applied, and the fixed agents passing X-ray.

use std::fs;
use std::path::Path;

use nasiko_xray::doctor::{self, Proposal};
use nasiko_xray::rules::{DoctorHelp, id};
use nasiko_xray::schema::Outcome;
use nasiko_xray::{AnalysisContext, analyze};
use tempfile::TempDir;

fn agent(files: &[(&str, &str)]) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, text) in files {
        let path = dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    dir
}

fn proposals(dir: &Path) -> Vec<Proposal> {
    let context = AnalysisContext::local();
    doctor::propose(dir, &analyze(dir, &context), &context)
}

fn kind_of(proposals: &[Proposal], rule: &str) -> Option<DoctorHelp> {
    proposals.iter().find(|p| p.rule_id == rule).map(|p| p.kind)
}

fn gaps(dir: &Path) -> Vec<String> {
    analyze(dir, &AnalysisContext::local())
        .findings
        .into_iter()
        .filter(|f| f.outcome == Outcome::Gap)
        .map(|f| f.rule_id)
        .collect()
}

fn read(dir: &Path, file: &str) -> String {
    fs::read_to_string(dir.join(file)).unwrap()
}

const BROKEN_PYTHON: &[(&str, &str)] = &[
    (
        "main.py",
        "import logging\nimport uvicorn\nfrom openai import OpenAI\n\
         client = OpenAI(base_url=\"https://api.openai.com/v1\")\n\
         uvicorn.run(app, host=\"127.0.0.1\", port=5000)\n",
    ),
    (
        "Dockerfile",
        "FROM python:3.12\nCOPY . .\nRUN pip install -r requirements.txt\n",
    ),
    ("requirements.txt", "uvicorn\nopenai\n"),
];

#[test]
fn a_broken_python_agent_gets_a_proposal_of_the_right_kind_per_finding() {
    let dir = agent(BROKEN_PYTHON);
    let found = proposals(dir.path());
    assert_eq!(
        kind_of(&found, id::BINDS_LOCALHOST_ONLY),
        Some(DoctorHelp::Fix)
    );
    assert_eq!(kind_of(&found, id::PORT_MISMATCH), Some(DoctorHelp::Fix));
    assert_eq!(kind_of(&found, id::NO_START_COMMAND), Some(DoctorHelp::Fix));
    assert_eq!(
        kind_of(&found, id::LLM_BYPASSES_GATEWAY),
        Some(DoctorHelp::Fix)
    );
    assert_eq!(kind_of(&found, id::NO_AGENT_CARD), Some(DoctorHelp::Draft));
    // With no start command yet, the launcher has nothing to wrap: steps only,
    // until the start command is fixed.
    assert_eq!(kind_of(&found, id::NO_TRACEPARENT), Some(DoctorHelp::Guide));
    for proposal in &found {
        assert!(!proposal.steps.is_empty(), "{}", proposal.rule_id);
        assert_eq!(
            proposal.diff.is_some(),
            !proposal.edits.is_empty(),
            "{}",
            proposal.rule_id
        );
    }
    // Proposing never touches the developer's files.
    assert_eq!(read(dir.path(), "main.py"), BROKEN_PYTHON[0].1);
}

#[test]
fn choosing_doctor_leaves_a_python_agent_with_no_blocking_problem() {
    let dir = agent(BROKEN_PYTHON);
    let run = doctor::fix_all(dir.path(), &AnalysisContext::local()).unwrap();

    let left = gaps(dir.path());
    for fixed in [
        id::BINDS_LOCALHOST_ONLY,
        id::PORT_MISMATCH,
        id::NO_START_COMMAND,
        id::NO_TRACEPARENT,
        id::NO_SPAN_EXPORT,
        id::LLM_BYPASSES_GATEWAY,
    ] {
        assert!(
            !left.contains(&fixed.to_string()),
            "{fixed} still fires: {left:?}"
        );
    }
    // The card is a draft for the developer: still missing.
    assert!(left.contains(&id::NO_AGENT_CARD.to_string()));

    assert_eq!(run.changed_files, ["Dockerfile", "main.py"]);
    let main = read(dir.path(), "main.py");
    assert!(main.contains("host=\"0.0.0.0\", port=8000"), "{main}");
    assert!(
        main.contains("os.environ.get(\"OPENAI_BASE_URL\", \"https://api.openai.com/v1\")"),
        "{main}"
    );
    assert!(main.starts_with("import os\nimport logging\n"), "{main}");
    let dockerfile = read(dir.path(), "Dockerfile");
    assert!(
        dockerfile.contains("CMD [\"opentelemetry-instrument\", \"python\", \"main.py\"]"),
        "{dockerfile}"
    );
    assert!(
        dockerfile.contains("opentelemetry-bootstrap -a install"),
        "{dockerfile}"
    );
    // Only the files a fix may touch changed.
    assert_eq!(read(dir.path(), "requirements.txt"), "uvicorn\nopenai\n");
    assert!(
        run.diff.contains("--- a/main.py\n+++ b/main.py\n"),
        "{}",
        run.diff
    );
}

#[test]
fn choosing_doctor_twice_changes_nothing_the_second_time() {
    let dir = agent(BROKEN_PYTHON);
    doctor::fix_all(dir.path(), &AnalysisContext::local()).unwrap();
    let main = read(dir.path(), "main.py");
    let dockerfile = read(dir.path(), "Dockerfile");

    let again = doctor::fix_all(dir.path(), &AnalysisContext::local()).unwrap();
    assert!(again.fixed.is_empty() && again.diff.is_empty(), "{again:?}");
    assert_eq!(read(dir.path(), "main.py"), main);
    assert_eq!(read(dir.path(), "Dockerfile"), dockerfile);
}

#[test]
fn applying_a_proposal_twice_changes_nothing() {
    let dir = agent(BROKEN_PYTHON);
    let bind = proposals(dir.path())
        .into_iter()
        .find(|p| p.rule_id == id::BINDS_LOCALHOST_ONLY)
        .unwrap();
    assert_eq!(doctor::apply(dir.path(), &bind.edits).unwrap(), ["main.py"]);
    assert!(doctor::apply(dir.path(), &bind.edits).unwrap().is_empty());
}

#[test]
fn the_bind_and_port_fixes_make_the_expected_diff() {
    let dir = agent(&[
        (
            "main.py",
            "import uvicorn\n\nuvicorn.run(app, host=\"127.0.0.1\", port=5000)\n",
        ),
        (
            "Dockerfile",
            "FROM python:3.12\nCOPY . .\nEXPOSE 8000\nCMD [\"python\", \"main.py\"]\n",
        ),
    ]);
    let found = proposals(dir.path());
    let diff_of = |rule| {
        found
            .iter()
            .find(|p| p.rule_id == rule)
            .and_then(|p| p.diff.clone())
    };
    assert_eq!(
        diff_of(id::BINDS_LOCALHOST_ONLY).unwrap(),
        "--- a/main.py\n+++ b/main.py\n@@ -1,3 +1,3 @@\n import uvicorn\n\n\
         -uvicorn.run(app, host=\"127.0.0.1\", port=5000)\n\
         +uvicorn.run(app, host=\"0.0.0.0\", port=5000)\n"
    );
    assert_eq!(
        diff_of(id::PORT_MISMATCH).unwrap(),
        "--- a/main.py\n+++ b/main.py\n@@ -1,3 +1,3 @@\n import uvicorn\n\n\
         -uvicorn.run(app, host=\"127.0.0.1\", port=5000)\n\
         +uvicorn.run(app, host=\"127.0.0.1\", port=8000)\n"
    );
}

#[test]
fn the_port_written_comes_from_the_deploy() {
    let dir = agent(&[
        (
            "main.py",
            "import uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=5000)\n",
        ),
        (
            "Dockerfile",
            "FROM python:3.12\nCOPY . .\nCMD [\"python\", \"main.py\"]\n",
        ),
    ]);
    let context = AnalysisContext::for_deploy(Default::default(), vec![9100]);
    doctor::fix_all(dir.path(), &context).unwrap();
    assert!(read(dir.path(), "main.py").contains("port=9100"));
    assert!(read(dir.path(), "Dockerfile").contains("EXPOSE 9100\nCMD"));
}

/// The start command passes the wrong port, so changing the code's default
/// would not help: the fix is not offered.
#[test]
fn a_fix_that_does_not_remove_the_problem_is_offered_as_steps() {
    let dir = agent(&[
        (
            "main.py",
            "import argparse\nparser = argparse.ArgumentParser()\n\
             parser.add_argument(\"--port\", default=5001)\n\
             uvicorn.run(app, host=\"0.0.0.0\", port=args.port)\n",
        ),
        (
            "Dockerfile",
            "FROM python:3.12\nCOPY . .\nCMD [\"python\", \"main.py\", \"--port\", \"5001\"]\n",
        ),
    ]);
    let found = proposals(dir.path());
    let port = found
        .iter()
        .find(|p| p.rule_id == id::PORT_MISMATCH)
        .unwrap();
    assert_eq!(port.kind, DoctorHelp::Guide);
    assert!(port.edits.is_empty() && port.diff.is_none());
}

#[test]
fn a_broken_node_agent_is_fixed() {
    let dir = agent(&[
        (
            "index.js",
            "import express from \"express\";\nimport OpenAI from \"openai\";\n\
             const client = new OpenAI({ baseURL: \"https://api.openai.com/v1\" });\n\
             const app = express();\napp.listen(5000, \"127.0.0.1\");\n",
        ),
        (
            "package.json",
            "{\"name\":\"a\",\"scripts\":{\"start\":\"node index.js\"},\"dependencies\":{\"express\":\"4\",\"openai\":\"4\"}}\n",
        ),
        ("Dockerfile", "FROM node:20\nCOPY . .\nRUN npm ci\n"),
    ]);
    doctor::fix_all(dir.path(), &AnalysisContext::local()).unwrap();
    let left = gaps(dir.path());
    assert!(
        left.iter().all(|rule| rule == id::NO_AGENT_CARD),
        "{left:?}"
    );
    let index = read(dir.path(), "index.js");
    assert!(index.contains("app.listen(8000, \"0.0.0.0\")"), "{index}");
    assert!(
        index.contains("(process.env.OPENAI_BASE_URL ?? \"https://api.openai.com/v1\")"),
        "{index}"
    );
    let dockerfile = read(dir.path(), "Dockerfile");
    assert!(dockerfile.contains("ENV NODE_OPTIONS="), "{dockerfile}");
    assert!(
        dockerfile.ends_with("CMD [\"npm\", \"start\"]\n"),
        "{dockerfile}"
    );
}

#[test]
fn a_go_agents_listen_address_is_fixed() {
    let dir = agent(&[
        ("go.mod", "module x\n"),
        (
            "main.go",
            "package main\n\nimport \"net/http\"\n\nfunc main() {\n\
             \thttp.ListenAndServe(\"127.0.0.1:5000\", nil)\n}\n",
        ),
        (
            "Dockerfile",
            "FROM golang:1.22\nCOPY . .\nRUN go build -o /agent .\nCMD [\"/agent\"]\n",
        ),
    ]);
    let found = proposals(dir.path());
    assert_eq!(
        kind_of(&found, id::BINDS_LOCALHOST_ONLY),
        Some(DoctorHelp::Fix)
    );
    doctor::fix_all(dir.path(), &AnalysisContext::local()).unwrap();
    assert!(read(dir.path(), "main.go").contains("\"0.0.0.0:8000\""));
}

#[test]
fn a_missing_dockerfile_gets_a_draft_that_doctor_never_applies() {
    let dir = agent(&[("main.py", "print('hi')\n"), ("requirements.txt", "x\n")]);
    let found = proposals(dir.path());
    let draft = found
        .iter()
        .find(|p| p.rule_id == id::DOCKERFILE_MISSING)
        .unwrap();
    assert_eq!(draft.kind, DoctorHelp::Draft);
    let diff = draft.diff.as_deref().unwrap();
    assert!(
        diff.starts_with("--- /dev/null\n+++ b/Dockerfile\n"),
        "{diff}"
    );
    assert!(diff.contains("+CMD [\"python\", \"main.py\"]"), "{diff}");

    doctor::fix_all(dir.path(), &AnalysisContext::local()).unwrap();
    assert!(!dir.path().join("Dockerfile").exists());
}

#[test]
fn no_platform_agent_is_offered_a_blocking_fix() {
    let agents = Path::new(env!("CARGO_MANIFEST_DIR")).join("../agents");
    for entry in fs::read_dir(&agents).unwrap().flatten() {
        let dir = entry.path();
        if !dir.join("Dockerfile").is_file() {
            continue;
        }
        let found = proposals(&dir);
        let fixes: Vec<&str> = found
            .iter()
            .filter(|p| p.kind == DoctorHelp::Fix && p.rule_id != id::NO_SPAN_EXPORT)
            .map(|p| p.rule_id.as_str())
            .collect();
        // Only warnings: no platform agent has a blocking problem to fix.
        for rule in &fixes {
            let blocks = nasiko_xray::rules::rule(rule).unwrap().effect
                == nasiko_xray::rules::Effect::Blocks;
            assert!(!blocks, "{}: {rule}", dir.display());
        }
    }
}

/// Applied alone, these would break a working agent: Doctor writes them and
/// the developer applies them once the server is a connector, or the agent
/// is deployed with `--writable`.
#[test]
fn an_mcp_address_and_a_fixed_path_are_drafts_doctor_never_applies() {
    let main = "import os\nfrom mcp.client.streamable_http import streamablehttp_client\n\
                streamablehttp_client(\"http://tools.internal:9000/mcp\")\n\
                open(\"/data/notes.txt\", \"w\")\n";
    let dir = agent(&[
        ("main.py", main),
        (
            "Dockerfile",
            "FROM python:3.12\nCOPY . .\nCMD [\"python\", \"main.py\"]\n",
        ),
    ]);
    let found = proposals(dir.path());
    let diff_of = |rule| {
        let proposal = found.iter().find(|p| p.rule_id == rule).unwrap();
        assert_eq!(proposal.kind, DoctorHelp::Draft, "{rule}");
        proposal.diff.clone().unwrap()
    };
    let mcp = diff_of(id::MCP_BYPASSES_GATEWAY);
    assert!(
        mcp.contains("+streamablehttp_client(os.environ.get(\"MCP_GATEWAY_CONNECT_URL\", \"http://tools.internal:9000/mcp\"))"),
        "{mcp}"
    );
    let path = diff_of(id::HARDCODED_FILESYSTEM_PATH);
    assert!(
        path.contains("+open(\"/workspace/data/notes.txt\", \"w\")"),
        "{path}"
    );

    // Each draft, once the developer applies it, clears its finding. A draft
    // is made against the files as they are, so the second is made again.
    for rule in [id::MCP_BYPASSES_GATEWAY, id::HARDCODED_FILESYSTEM_PATH] {
        let draft = proposals(dir.path())
            .into_iter()
            .find(|p| p.rule_id == rule)
            .unwrap();
        doctor::apply(dir.path(), &draft.edits).unwrap();
        assert!(!gaps(dir.path()).contains(&rule.to_string()), "{rule}");
    }

    let untouched = agent(&[
        ("main.py", main),
        (
            "Dockerfile",
            "FROM python:3.12\nCOPY . .\nCMD [\"python\", \"main.py\"]\n",
        ),
    ]);
    doctor::fix_all(untouched.path(), &AnalysisContext::local()).unwrap();
    assert_eq!(read(untouched.path(), "main.py"), main);
}

/// An image cannot be changed: every problem gets steps, and nothing to apply.
#[test]
fn guides_give_steps_only() {
    let dir = agent(BROKEN_PYTHON);
    let context = AnalysisContext::local();
    let report = analyze(dir.path(), &context);
    let guides = doctor::guides(&report, &context);
    assert!(!guides.is_empty());
    for guide in &guides {
        assert_eq!(guide.kind, DoctorHelp::Guide, "{}", guide.rule_id);
        assert!(guide.edits.is_empty() && guide.diff.is_none());
        assert!(!guide.steps.is_empty(), "{}", guide.rule_id);
    }
    assert!(guides.iter().any(|g| g.rule_id == id::BINDS_LOCALHOST_ONLY));
}
