//! Isolates the recursion-depth limit of `ast::walk`. A stack overflow is a
//! process abort (SIGABRT), not a catchable panic, so each depth runs in its
//! own child process — otherwise the first overflow takes the whole test
//! binary down and the remaining depths never report.
//!
//! 2 MiB is the operative stack size: tokio's blocking pool (where the server
//! runs `nasiko_xray::analyze`) uses that by default.

use std::path::Path;

const DOCKERFILE: &str =
    "FROM python:3.12-slim\nENV PORT=8000\nEXPOSE 8000\nCMD [\"python\", \"main.py\"]\n";

fn analyze_source(src: &str) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Dockerfile"), DOCKERFILE).unwrap();
    std::fs::write(dir.path().join("main.py"), src).unwrap();
    let report = nasiko_xray::analyze(dir.path() as &Path, &nasiko_xray::AnalysisContext::local());
    println!("verdict {:?}", report.verdict);
}

/// Child-process mode: `NESTING_SHAPE` + `NESTING_DEPTH` describe one probe.
/// Runs on a 2 MiB thread and exits 0 only if it survives.
#[test]
fn child_probe() {
    let Ok(shape) = std::env::var("NESTING_SHAPE") else {
        println!("[child_probe] no NESTING_SHAPE set — parent mode drives this");
        return;
    };
    let depth: usize = std::env::var("NESTING_DEPTH").unwrap().parse().unwrap();
    let src = match shape.as_str() {
        // Nested parens: the simplest deep tree.
        "parens" => format!("x = {}1{}\n", "(".repeat(depth), ")".repeat(depth)),
        // A long `+` chain. Binary operators nest left-associatively, so this
        // is `((((a+b)+c)+d)...)` — a realistic shape in generated source.
        "binop" => {
            let mut s = String::from("x = \"a\"");
            for _ in 0..depth {
                s.push_str(" + \"a\"");
            }
            s.push('\n');
            s
        }
        // Nested calls, the shape a deeply-composed expression produces.
        "calls" => format!("x = {}1{}\n", "f(".repeat(depth), ")".repeat(depth)),
        other => panic!("unknown shape {other}"),
    };

    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || analyze_source(&src))
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn find_the_recursion_limit_per_shape() {
    let exe = std::env::current_exe().unwrap();
    for shape in ["parens", "binop", "calls"] {
        let mut last_ok = 0usize;
        let mut first_bad = None;
        for depth in [100usize, 500, 1_000, 2_000, 4_000, 8_000, 16_000] {
            let out = std::process::Command::new(&exe)
                .args(["child_probe", "--exact", "--nocapture"])
                .env("NESTING_SHAPE", shape)
                .env("NESTING_DEPTH", depth.to_string())
                .output()
                .unwrap();
            if out.status.success() {
                last_ok = depth;
            } else {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let why = if stderr.contains("overflowed its stack") {
                    "STACK OVERFLOW (SIGABRT)"
                } else {
                    "failed"
                };
                first_bad = Some((depth, why));
                break;
            }
        }
        match first_bad {
            Some((depth, why)) => {
                println!("[limit] shape={shape:<7} survives {last_ok}, dies at {depth}: {why}")
            }
            None => println!("[limit] shape={shape:<7} survived every depth up to 16000"),
        }
    }
}
