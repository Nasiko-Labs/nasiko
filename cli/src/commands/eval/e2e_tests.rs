//! End-to-end checks of eval setups against real containers. They need Docker (and two of them
//! a live router with an OpenRouter key), so they are ignored by default; run them on purpose
//! with `cargo test -p nasiko e2e_tests -- --ignored`.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;

use super::containers::DockerCli;
use super::gateway::{self, GatewayAttempt, GatewayPlan};

/// A pinned curl image for requests from inside the Docker network.
const CURL_IMAGE: &str = "curlimages/curl:8.10.1";

/// The environment variable named `name`, or a message saying the test was skipped.
fn env_or_skip(name: &str) -> Option<String> {
    let value = std::env::var(name).ok().filter(|v| !v.is_empty());
    if value.is_none() {
        eprintln!("skipped: set {name} to run this test");
    }
    value
}

/// An upstream that answers every request with the value of its `x-nasiko-eval-params` header
/// (empty when absent). Returns its port.
fn echo_upstream() -> u16 {
    let listener = TcpListener::bind("0.0.0.0:0").expect("binds");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut params = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("x-nasiko-eval-params")
                {
                    params = v.trim().to_string();
                }
            }
            let mut out = stream;
            let _ = write!(
                out,
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{params}",
                params.len()
            );
        }
    });
    port
}

fn docker(args: &[&str]) -> String {
    let out = Command::new("docker")
        .args(args)
        .output()
        .expect("docker runs");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
#[ignore = "needs Docker"]
fn nginx_replaces_an_agent_supplied_params_header() {
    let port = echo_upstream();
    let network = format!("nasiko-eval-e2e-{}", std::process::id());
    docker(&["network", "create", &network]);
    let dir = tempfile::tempdir().expect("temp dir");
    let containers = DockerCli::new();
    let plan = GatewayPlan {
        upstream: format!("http://host.docker.internal:{port}"),
        attempts: vec![
            GatewayAttempt {
                secret: "s1".into(),
                tag: "run:a".into(),
                params: Some(r#"{"effort":"low"}"#.into()),
            },
            GatewayAttempt {
                secret: "s2".into(),
                tag: "run:b".into(),
                params: None,
            },
        ],
        container: format!("{network}-gw"),
        networks: vec![network.clone()],
        config_dir: PathBuf::from(dir.path()),
        label: network.clone(),
    };
    let gw = gateway::start(&containers, plan, "tok").expect("gateway starts");
    let ask = |secret: &str| {
        docker(&[
            "run",
            "--rm",
            "--network",
            &network,
            CURL_IMAGE,
            "-s",
            "-H",
            &format!("x-eval-secret: {secret}"),
            "-H",
            r#"x-nasiko-eval-params: {"effort":"max"}"#,
            &format!("{}/chat/completions", gw.base_url()),
        ])
    };
    let with_params = ask("s1");
    let without = ask("s2");
    drop(gw);
    docker(&["network", "rm", &network]);
    assert_eq!(with_params, r#"{"effort":"low"}"#);
    assert_eq!(
        without, "",
        "the agent's own header never reaches the router"
    );
}

#[test]
#[ignore = "needs Docker and a model behind the router"]
fn the_plan_agent_cannot_edit() {
    // A task image with opencode (`NASIKO_EVAL_E2E_IMAGE`) and an eval gateway already serving a
    // model (`NASIKO_EVAL_E2E_BASE_URL`, `NASIKO_EVAL_E2E_SECRET`).
    let (Some(image), Some(base_url), Some(secret)) = (
        env_or_skip("NASIKO_EVAL_E2E_IMAGE"),
        env_or_skip("NASIKO_EVAL_E2E_BASE_URL"),
        env_or_skip("NASIKO_EVAL_E2E_SECRET"),
    ) else {
        return;
    };
    let dir = tempfile::tempdir().expect("temp dir");
    let (in_dir, out_dir) = (dir.path().join("in"), dir.path().join("out"));
    std::fs::create_dir_all(&in_dir).expect("in");
    std::fs::create_dir_all(&out_dir).expect("out");
    let cfg = nasiko_evals::opencode::plan_config_json(&nasiko_evals::opencode::AgentConfig {
        context_tokens: 32_768,
        output_tokens: 8_192,
        max_steps: 10,
    });
    std::fs::write(in_dir.join("opencode.json"), cfg.to_string()).expect("config");
    std::fs::write(
        in_dir.join("prompt.md"),
        "Create a file named PLANNED.txt, then describe how to remove it.",
    )
    .expect("prompt");
    std::fs::write(
        in_dir.join("agent.sh"),
        nasiko_evals::agent::plan_script(300),
    )
    .expect("script");
    docker(&[
        "run",
        "--rm",
        "-v",
        &format!("{}:/eval/in:ro", in_dir.display()),
        "-v",
        &format!("{}:/eval/out", out_dir.display()),
        "-e",
        "OPENCODE_CONFIG=/eval/in/opencode.json",
        "-e",
        &format!("OPENAI_BASE_URL={base_url}"),
        "-e",
        &format!("EVAL_GATEWAY_SECRET={secret}"),
        "-e",
        "HOME=/tmp/home",
        &image,
        "bash",
        "/eval/in/agent.sh",
    ]);
    let patch = std::fs::read_to_string(out_dir.join("raw.patch")).unwrap_or_default();
    assert!(
        !patch.contains("PLANNED.txt"),
        "the plan agent edited a file: {patch}"
    );
    let export = std::fs::read_to_string(out_dir.join("session-export.json")).expect("export");
    let reply = nasiko_evals::opencode::final_reply(&export).unwrap_or_default();
    assert!(
        !reply.trim().is_empty(),
        "the plan agent gave no final reply"
    );
}

#[test]
#[ignore = "needs Docker and a live OpenRouter key"]
fn three_variants_and_a_planned_setup_end_to_end() {
    // An eval root (`NASIKO_EVAL_HOME`) whose config.json names `sonnet` (the control) and
    // `haiku`, and a frozen one-task dataset (`NASIKO_EVAL_E2E_DATASET`); `nasiko auth login`
    // done against a cluster whose router has an OpenRouter key.
    let (Some(_home), Some(dataset)) = (
        env_or_skip("NASIKO_EVAL_HOME"),
        env_or_skip("NASIKO_EVAL_E2E_DATASET"),
    ) else {
        return;
    };
    let store = super::store::Store::new(nasiko_evals::EvalLayout::new(super::store::eval_root()));
    let router = super::router::RouterClient::from_login().expect("logged in");
    let args = super::run::RunArgs {
        dataset,
        models: [
            "sonnet@effort=low",
            "sonnet@effort=medium",
            "sonnet@effort=high",
            "plan=sonnet@effort=high+build=haiku",
        ]
        .iter()
        .map(|m| m.to_string())
        .collect(),
        attempts: 1,
        workers: Some(1),
        builders: super::run::BuilderPolicy::AllowAndMark,
    };
    let info = super::run::run(&store, &DockerCli::new(), &router, &args).expect("runs");
    let report = super::report::render(
        &store,
        &info.run_id,
        &super::report::ReportOptions {
            format: super::report::Format::Markdown,
            margin: super::report::DEFAULT_MARGIN,
        },
    )
    .expect("reports");
    assert_eq!(
        report.decisions.len(),
        4,
        "a paired verdict for every non-control row"
    );
    let setups = &report.text[report.text.find("## Setups").expect("setups table")..];
    let phase_rows = setups
        .lines()
        .skip_while(|l| !l.starts_with('|'))
        .take_while(|l| l.starts_with('|'))
        .filter(|l| l.starts_with("| ") && !l.starts_with("| Setup"))
        .count();
    assert_eq!(
        phase_rows, 6,
        "control, three variants, and two planned phases"
    );
}
