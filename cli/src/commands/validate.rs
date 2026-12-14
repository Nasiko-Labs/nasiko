//! `nasiko validate`: Agent X-ray on a local folder (PRD 009, Phase 3). It runs the same crate and
//! rules as the server and prints the report in the server's own words (`render::render_report`),
//! so a developer sees before uploading what the build page will say. It only reads: fixing stays
//! with `nasiko upload` and `nasiko deploy`, which ask first.
//!
//! Connected to a server, it asks which env vars every deploy sets (`GET /api/xray/context`), so a
//! variable Nasiko provides is not reported. Offline (no server, not signed in, an older server),
//! the deploy env is unknown and a variable the code reads is only "could not confirm". The
//! command fails only when the agent cannot run, so CI can gate on it.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use nasiko_utils::term;
use nasiko_xray::doctor;
use nasiko_xray::rules::DoctorHelp;
use nasiko_xray::schema::{Verdict, XrayReport};
use nasiko_xray::{AnalysisContext, analyze, render};
use serde::Deserialize;

/// The workload kind of an ACP coding agent, as AgentCard.json declares it.
const CODING_AGENT_KIND: &str = "acp_coding_agent";

/// How long `validate` waits for the server's answer before checking offline.
const SERVER_TIMEOUT: Duration = Duration::from_secs(5);

pub fn validate(directory: &str, port: u16) -> Result<()> {
    let root = Path::new(directory)
        .canonicalize()
        .unwrap_or_else(|_| Path::new(directory).to_path_buf());
    println!("\nAgent X-ray: {}\n", root.display());

    if is_coding_agent(&root) {
        term::print_note("This is a coding agent: it serves no port, so X-ray does not check it.");
        return Ok(());
    }

    let context = match server_env_names() {
        Ok(names) => AnalysisContext::for_deploy(names, vec![port]),
        Err(_) => {
            term::print_note(
                "Checked offline: no server answered, so environment variables are not compared \
                 with what Nasiko sets.",
            );
            println!();
            AnalysisContext::local_on(vec![port])
        }
    };
    check(&root, &context)
}

/// Runs X-ray on `root` against `context`, prints the report, and fails when the agent cannot run.
fn check(root: &Path, context: &AnalysisContext) -> Result<()> {
    let report = analyze(root, context);
    println!("{}", render::render_report(&report));

    let fixes = doctor::propose(root, &report, context)
        .iter()
        .filter(|p| p.kind == DoctorHelp::Fix)
        .count();
    if fixes > 0 {
        println!(
            "\nDoctor can fix {}. `nasiko upload` asks before changing anything; \
             `nasiko upload --fix` fixes without asking.",
            if fixes == 1 {
                "one of these".to_string()
            } else {
                format!("{fixes} of these")
            }
        );
    }
    outcome(&report)
}

/// `GET /api/xray/context` on the active cluster: the env var names every deploy sets.
fn server_env_names() -> Result<BTreeSet<String>> {
    #[derive(Deserialize)]
    struct Envelope {
        data: CheckContext,
    }
    #[derive(Deserialize)]
    struct CheckContext {
        env_names: BTreeSet<String>,
    }
    let (_, cluster) = crate::config::active_cluster()?;
    let client =
        crate::api::Client::from_cluster_entry_with_timeout(&cluster, Some(SERVER_TIMEOUT));
    let answer: Envelope = client.get_json("/xray/context")?;
    Ok(answer.data.env_names)
}

/// Fails only when X-ray says the agent cannot run on Nasiko.
fn outcome(report: &XrayReport) -> Result<()> {
    if report.verdict == Verdict::CannotRun {
        anyhow::bail!("this agent will not work on Nasiko yet");
    }
    println!();
    Ok(())
}

/// The folder's AgentCard.json declares a coding agent.
fn is_coding_agent(root: &Path) -> bool {
    fs::read_to_string(root.join("AgentCard.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .is_some_and(|card| card["workloadKind"] == CODING_AGENT_KIND)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            fs::write(dir.path().join(name), text).unwrap();
        }
        dir
    }

    const DOCKERFILE: &str =
        "FROM python:3.12\nCOPY . .\nEXPOSE 8000\nCMD [\"python\", \"main.py\"]\n";
    const CARD: &str = r#"{"name":"a","protocolVersion":"0.3.0","preferredTransport":"JSONRPC","skills":[{"id":"s"}]}"#;

    /// Offline, so a test never reaches the developer's own cluster.
    fn run_on(dir: &tempfile::TempDir, port: u16) -> Result<()> {
        check(dir.path(), &AnalysisContext::local_on(vec![port]))
    }

    fn run(dir: &tempfile::TempDir) -> Result<()> {
        run_on(dir, 8000)
    }

    #[test]
    fn an_agent_that_can_run_passes() {
        let dir = agent(&[
            (
                "main.py",
                "import uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=8000)\n",
            ),
            ("Dockerfile", DOCKERFILE),
            ("AgentCard.json", CARD),
        ]);
        assert!(run(&dir).is_ok());
    }

    #[test]
    fn an_agent_that_cannot_run_fails_and_its_files_are_untouched() {
        let main = "import uvicorn\nuvicorn.run(app, host=\"127.0.0.1\", port=5000)\n";
        let dir = agent(&[
            ("main.py", main),
            ("Dockerfile", DOCKERFILE),
            ("AgentCard.json", CARD),
        ]);
        let err = run(&dir).unwrap_err();
        assert!(err.to_string().contains("will not work on Nasiko"), "{err}");
        assert_eq!(
            fs::read_to_string(dir.path().join("main.py")).unwrap(),
            main
        );
    }

    #[test]
    fn a_folder_without_a_dockerfile_cannot_run() {
        let dir = agent(&[("main.py", "print('hi')\n"), ("AgentCard.json", CARD)]);
        assert!(run(&dir).is_err());
    }

    /// The deploy port decides what a hardcoded port must be, as on upload.
    #[test]
    fn the_port_is_the_one_the_agent_is_deployed_on() {
        let dir = agent(&[
            (
                "main.py",
                "import uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=9000)\n",
            ),
            ("Dockerfile", DOCKERFILE.replace("8000", "9000").as_str()),
            ("AgentCard.json", CARD),
        ]);
        assert!(run_on(&dir, 9000).is_ok());
        assert!(run(&dir).is_err());
    }

    #[test]
    fn a_coding_agent_is_told_apart_by_its_card() {
        let coding = agent(&[(
            "AgentCard.json",
            r#"{"name":"c","workloadKind":"acp_coding_agent"}"#,
        )]);
        assert!(is_coding_agent(coding.path()));
        let plain = agent(&[("AgentCard.json", CARD)]);
        assert!(!is_coding_agent(plain.path()));
    }

    /// With the server's names, a variable Nasiko sets is not reported; offline it is only
    /// "could not confirm". Neither makes the agent unable to run.
    #[test]
    fn a_variable_the_platform_sets_is_not_reported_when_the_server_says_so() {
        let dir = agent(&[
            (
                "main.py",
                "import os, uvicorn\nkey = os.environ[\"OPENAI_API_KEY\"]\n\
                 uvicorn.run(app, host=\"0.0.0.0\", port=8000)\n",
            ),
            ("Dockerfile", DOCKERFILE),
            ("AgentCard.json", CARD),
        ]);
        let reads_key = |context: &AnalysisContext| {
            analyze(dir.path(), context)
                .findings
                .iter()
                .any(|f| f.detail.contains("OPENAI_API_KEY"))
        };
        assert!(reads_key(&AnalysisContext::local_on(vec![8000])));
        let names = BTreeSet::from(["OPENAI_API_KEY".to_string()]);
        assert!(!reads_key(&AnalysisContext::for_deploy(names, vec![8000])));
    }
}
