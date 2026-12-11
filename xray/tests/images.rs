//! Agents that arrive as an image: the agent's own folder is read out of the
//! layers and checked like an upload, and the platform rule is added.

use nasiko_xray::image::Platform;
use nasiko_xray::schema::{Language, Outcome, Verdict};
use nasiko_xray::{AnalysisContext, ImageInput, analyze_image, rules::id};
use tempfile::tempdir;

fn layer(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (path, body) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_path(path).unwrap();
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, body.as_bytes()).unwrap();
    }
    builder.into_inner().unwrap()
}

fn config(architecture: &str, working_dir: &str, cmd: &[&str]) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "os": "linux",
        "architecture": architecture,
        "config": {
            "WorkingDir": working_dir,
            "Cmd": cmd,
            "Env": ["PORT=8000", "OPENAI_API_KEY=sk-baked-in"],
            "ExposedPorts": {"8000/tcp": {}}
        }
    }))
    .unwrap()
}

const CARD: &str = r#"{"protocolVersion": "0.3.0", "preferredTransport": "JSONRPC", "skills": [{"id": "e", "description": "Echoes"}]}"#;

/// A Python agent pushed as an arm64 image: its code is read out of the image
/// (the hardcoded port is found), and the platform stops it.
#[test]
fn a_python_image_is_read_like_an_upload() {
    let dest = tempdir().unwrap();
    let input = ImageInput {
        config: config("arm64", "/app", &["python", "main.py"]),
        layers: vec![
            layer(&[("usr/lib/python3.12/http/server.py", "port = 5000\n")]),
            layer(&[
                (
                    "app/main.py",
                    "uvicorn.run(app, host=\"0.0.0.0\", port=5000)\n",
                ),
                ("app/AgentCard.json", CARD),
            ]),
        ],
        platforms: vec![],
    };

    let report = analyze_image(&input, dest.path(), &AnalysisContext::local()).unwrap();

    assert_eq!(report.language, Language::Python);
    assert_eq!(report.verdict, Verdict::CannotRun);
    let arch = report
        .findings
        .iter()
        .find(|f| f.rule_id == id::IMAGE_WRONG_ARCH)
        .expect("the platform finding");
    assert_eq!(arch.outcome, Outcome::Gap);
    let port = report
        .findings
        .iter()
        .find(|f| f.rule_id == id::PORT_MISMATCH)
        .expect("the port read from the image's code");
    assert_eq!(
        port.location.as_ref().map(|l| l.file.as_str()),
        Some("main.py"),
        "found in the agent's folder, not the base image"
    );
    let json = serde_json::to_string(&report).unwrap();
    assert!(!json.contains("sk-baked-in"), "{json}");
}

/// A compiled binary holds no source: the code rules are skipped, not passed.
#[test]
fn a_compiled_image_is_partly_checked() {
    let dest = tempdir().unwrap();
    let input = ImageInput {
        config: config("amd64", "/", &["/server"]),
        layers: vec![layer(&[("server", "\u{7f}ELF")])],
        platforms: vec![
            Platform::new("linux", "amd64"),
            Platform::new("linux", "arm64"),
        ],
    };

    let report = analyze_image(&input, dest.path(), &AnalysisContext::local()).unwrap();

    assert_eq!(report.language, Language::Unknown);
    assert!(
        report
            .findings
            .iter()
            .all(|f| f.rule_id != id::IMAGE_WRONG_ARCH),
        "linux/amd64 is in the index"
    );
    let skipped = report
        .findings
        .iter()
        .find(|f| f.rule_id == id::UNSUPPORTED_LANGUAGE)
        .expect("code rules skipped");
    assert!(skipped.detail.contains("compiled binary"));
    assert_ne!(report.verdict, Verdict::CanRunUnconfirmed);
}

#[test]
fn a_broken_config_is_an_error_not_a_report() {
    let dest = tempdir().unwrap();
    let input = ImageInput {
        config: b"{".to_vec(),
        layers: vec![],
        platforms: vec![],
    };
    assert!(analyze_image(&input, dest.path(), &AnalysisContext::local()).is_err());
}
