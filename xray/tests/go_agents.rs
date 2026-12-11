//! End-to-end check of a Go agent through `analyze` that breaks every rule
//! Go code can. The well-formed case is the platform's own Go agents
//! (`platform_agents.rs`).

use std::collections::BTreeSet;
use std::fs;

use nasiko_xray::rules::id;
use nasiko_xray::schema::{Language, Verdict};
use nasiko_xray::{AnalysisContext, analyze};
use tempfile::tempdir;

const BAD_AGENT: &str = r#"package main

import (
	"log"
	"net/http"
	"os"

	openai "github.com/sashabaranov/go-openai"
)

var conversations = map[string][]string{}

func handle(w http.ResponseWriter, r *http.Request) {
	user := r.URL.Query().Get("user")
	conversations[user] = append(conversations[user], "hi")
	http.Get("http://weather-agent:8000/.well-known/agent-card.json")
	os.WriteFile("/data/state.json", []byte("{}"), 0o644)
}

func main() {
	f, _ := os.OpenFile("/var/log/agent.log", os.O_CREATE|os.O_WRONLY, 0o644)
	log.SetOutput(f)
	client := openai.NewClient("sk-proj-abcdefghijklmnopqrstuvwxyz0123")
	_ = client
	token := os.Getenv("CUSTOM_TOKEN")
	_ = token
	http.HandleFunc("/", handle)
	log.Fatal(http.ListenAndServe("127.0.0.1:5000", nil))
}
"#;

#[test]
fn a_broken_go_agent_hits_every_code_rule() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("go.mod"), "module agent\n").unwrap();
    fs::write(dir.path().join("main.go"), BAD_AGENT).unwrap();
    fs::write(
        dir.path().join("Dockerfile"),
        "FROM golang:1.25\nCMD [\"/agent\"]\n",
    )
    .unwrap();
    let names = ["OPENAI_API_KEY", "PORT"]
        .into_iter()
        .map(String::from)
        .collect();
    let report = analyze(dir.path(), &AnalysisContext::for_deploy(names, vec![8000]));
    assert_eq!(report.language, Language::Go);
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
    assert_eq!(rules, expected, "{:#?}", report.findings);

    let line_of = |rule: &str| {
        report
            .findings
            .iter()
            .find(|f| f.rule_id == rule)
            .and_then(|f| f.location.as_ref())
            .map(|at| at.line)
    };
    assert_eq!(line_of(id::PORT_MISMATCH), Some(28));
    assert_eq!(line_of(id::STATE_MEMORY_ONLY), Some(15));
    assert_eq!(line_of(id::LOGGING_FILE_ONLY), Some(22));
}
