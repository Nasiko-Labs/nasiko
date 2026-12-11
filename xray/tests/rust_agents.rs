//! End-to-end check of a Rust agent through `analyze` that breaks every rule
//! Rust code can. The well-formed case is the platform's own Rust agents
//! (`platform_agents.rs`).

use std::collections::BTreeSet;
use std::fs;

use nasiko_xray::rules::id;
use nasiko_xray::schema::{Language, Verdict};
use nasiko_xray::{AnalysisContext, analyze};
use tempfile::tempdir;

const BAD_AGENT: &str = r#"use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

static CONVERSATIONS: LazyLock<Mutex<HashMap<String, Vec<String>>>> =
    LazyLock::new(Default::default);

async fn handle(user: String, msg: String) {
    CONVERSATIONS.lock().unwrap().entry(user).or_default().push(msg);
    let http = reqwest::Client::new();
    let _ = http.get("http://weather-agent:8000/.well-known/agent-card.json").send().await;
    std::fs::write("/data/state.json", "{}").unwrap();
}

#[tokio::main]
async fn main() {
    let file = tracing_appender::rolling::daily("/var/log", "agent.log");
    tracing_subscriber::fmt().with_writer(file).init();
    let key = std::env::var("CUSTOM_TOKEN").expect("CUSTOM_TOKEN");
    let base = "https://api.openai.com/v1";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:5000").await.unwrap();
}

#[cfg(test)]
mod tests {
    #[test]
    fn t() {
        let _ = std::net::TcpListener::bind("0.0.0.0:0");
    }
}
"#;

#[test]
fn a_broken_rust_agent_hits_every_code_rule() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"agent\"\n",
    )
    .unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/main.rs"), BAD_AGENT).unwrap();
    fs::write(
        dir.path().join("Dockerfile"),
        "FROM rust:1\nCMD [\"/agent\"]\n",
    )
    .unwrap();
    let names = ["OPENAI_API_KEY", "PORT"]
        .into_iter()
        .map(String::from)
        .collect();
    let report = analyze(dir.path(), &AnalysisContext::for_deploy(names, vec![8000]));
    assert_eq!(report.language, Language::Rust);
    assert_eq!(report.verdict, Verdict::CannotRun);

    let rules: BTreeSet<&str> = report.findings.iter().map(|f| f.rule_id.as_str()).collect();
    let expected: BTreeSet<&str> = [
        id::PORT_MISMATCH,
        // The test module's `0.0.0.0` must not clear the real `127.0.0.1`.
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
    assert_eq!(rules, expected, "{:#?}", report.findings);

    let line_of = |rule: &str| {
        report
            .findings
            .iter()
            .find(|f| f.rule_id == rule)
            .and_then(|f| f.location.as_ref())
            .map(|at| at.line)
    };
    assert_eq!(line_of(id::PORT_MISMATCH), Some(20));
    assert_eq!(line_of(id::STATE_MEMORY_ONLY), Some(8));
    assert_eq!(line_of(id::LOGGING_FILE_ONLY), Some(16));
    assert_eq!(line_of(id::UNKNOWN_ENV_VAR), Some(18));
}
