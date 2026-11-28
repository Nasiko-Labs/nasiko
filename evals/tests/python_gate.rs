//! Follow the native harvest and scoring path with a small Python arithmetic repair.
use nasiko_evals::{gate, grade, harvest, spec, testlog};
use std::collections::BTreeMap;

#[test]
fn python_repair_keeps_stable_tests_and_refuses_runner_changes() {
    let names = ["pyproject.toml", "tests", "uv.lock"].map(String::from);
    let env = spec::propose("example/arithmetic", &names, &BTreeMap::new()).unwrap();
    let source = "diff --git a/src/sum.py b/src/sum.py\n--- a/src/sum.py\n+++ b/src/sum.py\n@@ -1 +1 @@\n-total = 1\n+total = 2\n";
    let tests = "diff --git a/tests/test_sum.py b/tests/test_sum.py\n--- a/tests/test_sum.py\n+++ b/tests/test_sum.py\n@@ -1 +1,2 @@\n from src.sum import total\n+def test_total(): assert total == 2\n";
    let split = harvest::split_with(&format!("{source}{tests}"), &env.test_rules()).unwrap();
    assert!(harvest::has_language_tests(&split, env.language));
    assert_eq!(env.protected_change(&split.gold), None);
    assert_eq!(
        spec::python_test_scope(&split.test).unwrap(),
        ["tests/test_sum.py"]
    );
    let run = |fixed, stable| {
        let log = format!(
            "PASSED tests/test_sum.py::test_old\n{fixed} tests/test_sum.py::test_total\n{stable} tests/test_sum.py::test_order\n"
        );
        gate::RunOutcome {
            built: true,
            results: testlog::parse_for_grading(env.log_parser, &log).unwrap(),
        }
    };
    let verdict = gate::judge(&gate::GateRuns {
        pristine: run("FAILED", "PASSED"),
        before: vec![run("FAILED", "PASSED"), run("FAILED", "FAILED")],
        after: vec![run("PASSED", "PASSED"); 2],
    });
    let gate::GateVerdict::Reproducible(lists) = verdict else {
        panic!("expected a reproducible task")
    };
    assert_eq!(lists.fail_to_pass, ["tests/test_sum.py::test_total"]);
    assert_eq!(lists.pass_to_pass, ["tests/test_sum.py::test_old"]);
    assert_eq!(lists.flaky, ["tests/test_sum.py::test_order"]);
    for path in ["tests/conftest.py", "sitecustomize.py", "pyproject.toml"] {
        let diff = format!("diff --git a/{path} b/{path}\n");
        let split = harvest::split_with(&diff, &env.test_rules()).unwrap();
        assert_eq!(
            env.protected_change(&split.gold)
                .or_else(|| env.protected_change(&split.test)),
            Some(path)
        );
    }
    let rejected = grade::rejected_patch(&lists.fail_to_pass, &lists.pass_to_pass);
    assert!(!rejected.resolved);
    assert_eq!(rejected.failure, Some(grade::FailureClass::PatchFailed));
}
