//! The platform's own agents (`oss/agents`) run on the platform, so X-ray
//! must never say one cannot. Each was a source of false findings once: CORS
//! strings read as a localhost bind, a `-port` flag default that the
//! Dockerfile overrides, tracing turned on at build time by `otel go build`.

use std::fs;
use std::path::{Path, PathBuf};

use nasiko_xray::schema::{Language, Verdict};
use nasiko_xray::{AnalysisContext, analyze};

/// Every agent directory with a Dockerfile and an agent card.
fn platform_agents() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../agents");
    let mut agents: Vec<PathBuf> = fs::read_dir(&root)
        .expect("oss/agents exists")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|dir| dir.join("Dockerfile").is_file() && dir.join("AgentCard.json").is_file())
        .collect();
    agents.sort();
    agents
}

#[test]
fn no_platform_agent_is_reported_unable_to_run() {
    let agents = platform_agents();
    assert!(agents.len() >= 10, "found only {agents:?}");
    let blocked: Vec<String> = agents
        .iter()
        .filter_map(|dir| {
            let report = analyze(dir, &AnalysisContext::local());
            (report.verdict == Verdict::CannotRun).then(|| {
                let blocking: Vec<&str> = report
                    .findings
                    .iter()
                    .filter(|f| f.blocks_running())
                    .map(|f| f.detail.as_str())
                    .collect();
                format!("{}: {blocking:?}", dir.display())
            })
        })
        .collect();
    assert!(blocked.is_empty(), "{blocked:#?}");
}

/// The Go agents (`weather`, `books`, `github`, `hackernews`) and the Rust
/// agents (`finance-agent`, `coding`, ...) are read in their language, and
/// nothing about them is worse than "could not confirm" a variable a local
/// check cannot see.
#[test]
fn the_go_and_rust_agents_are_read_and_clean() {
    for (manifest, language, at_least) in [
        ("go.mod", Language::Go, 4),
        ("Cargo.toml", Language::Rust, 10),
    ] {
        let agents: Vec<PathBuf> = platform_agents()
            .into_iter()
            .filter(|dir| dir.join(manifest).is_file())
            .collect();
        assert!(agents.len() >= at_least, "found only {agents:?}");
        for dir in agents {
            let report = analyze(&dir, &AnalysisContext::local());
            assert_eq!(report.language, language, "{}", dir.display());
            assert_eq!(
                report.verdict,
                Verdict::CanRunUnconfirmed,
                "{}",
                dir.display()
            );
            assert!(
                report
                    .findings
                    .iter()
                    .all(|f| f.rule_id == nasiko_xray::rules::id::UNKNOWN_ENV_VAR),
                "{}: {:#?}",
                dir.display(),
                report.findings
            );
        }
    }
}
