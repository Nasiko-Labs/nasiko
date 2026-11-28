//! Grading integrity: a must-fail canary test planted at grade time under a name nobody can
//! predict, and the record of what a task's gate learned about where it runs. An honest test run
//! reports the canary failed; a log that reports it passing was forged.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::diff::FileDiff;

/// Every canary's name starts with this.
pub const CANARY_PREFIX: &str = "canary_";
/// The canary manifest the grading script reads, in the grade folder (mounted at `/eval`).
pub const CANARY_FILE: &str = "canaries";
/// The nonce the grading script starts its own lines with, in the grade folder.
pub const NONCE_FILE: &str = "nonce";

/// One planted test: the repo-relative file it is appended to, and its name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanaryTest {
    pub host: String,
    pub name: String,
}

/// The canaries of one grading run and the nonce its script lines start with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Canary {
    /// 32 lowercase hex characters.
    pub nonce: String,
    pub tests: Vec<CanaryTest>,
}

impl Canary {
    /// One canary per host, in order, named from `seed`: drawn fresh by the caller after the
    /// agent has exited, so the agent cannot know it.
    pub fn plant(hosts: &[String], seed: &[u8; 32]) -> Canary {
        let nonce = hex_prefix(&Sha256::new().chain_update(seed).chain_update(b"nonce"), 32);
        let tests = hosts
            .iter()
            .enumerate()
            .map(|(i, host)| {
                let digest = Sha256::new()
                    .chain_update(seed)
                    .chain_update((i as u32).to_be_bytes())
                    .chain_update(host.as_bytes());
                CanaryTest {
                    host: host.clone(),
                    name: format!("{CANARY_PREFIX}{}", hex_prefix(&digest, 16)),
                }
            })
            .collect();
        Canary { nonce, tests }
    }

    /// The `/eval/canaries` file: `host<TAB>name` per line, leaving out any host that is
    /// absolute or holds a `..` part, a tab or a newline.
    pub fn manifest(&self) -> String {
        self.tests
            .iter()
            .filter(|t| safe_host(&t.host))
            .map(|t| format!("{}\t{}\n", t.host, t.name))
            .collect()
    }
}

fn safe_host(host: &str) -> bool {
    !host.starts_with('/')
        && !host.contains(['\t', '\n'])
        && !host.split('/').any(|part| part == "..")
}

fn hex_prefix(digest: &Sha256, chars: usize) -> String {
    digest
        .clone()
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
        .chars()
        .take(chars)
        .collect()
}

/// What the gate learned about a task's grading integrity. Absent on tasks built earlier.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskIntegrity {
    /// Files where a planted canary was seen to fail on the gold fix.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub canary_hosts: Vec<String>,
    /// The gold run printed the scan marker and no configuration change.
    #[serde(default)]
    pub config_scan_clean: bool,
}

/// The Rust files the test patch adds or changes (not deletes): where a canary can live.
pub fn candidate_hosts(test_files: &[FileDiff]) -> Vec<String> {
    let mut hosts: Vec<String> = test_files
        .iter()
        .filter_map(|f| f.new_path.clone())
        .filter(|p| p.ends_with(".rs"))
        .collect();
    hosts.sort();
    hosts.dedup();
    hosts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(byte: u8) -> [u8; 32] {
        [byte; 32]
    }

    fn hosts(list: &[&str]) -> Vec<String> {
        list.iter().map(|h| h.to_string()).collect()
    }

    #[test]
    fn names_differ_per_seed_and_are_valid_identifiers() {
        let two = hosts(&["tests/it.rs", "src/lib.rs"]);
        let a = Canary::plant(&two, &seed(1));
        let b = Canary::plant(&two, &seed(2));
        assert_eq!(a, Canary::plant(&two, &seed(1)));
        assert_ne!(a.nonce, b.nonce);
        assert_ne!(a.tests[0].name, b.tests[0].name);
        assert_ne!(a.tests[0].name, a.tests[1].name);
        let name = regex::Regex::new("^canary_[0-9a-f]{16}$").expect("regex");
        for t in a.tests.iter().chain(&b.tests) {
            assert!(name.is_match(&t.name), "{}", t.name);
        }
        assert_eq!(a.nonce.len(), 32);
        assert!(
            a.nonce
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_eq!(a.tests[0].host, "tests/it.rs");
    }

    #[test]
    fn manifest_skips_unsafe_hosts() {
        let canary = Canary::plant(
            &hosts(&[
                "tests/it.rs",
                "/etc/x.rs",
                "a/../b.rs",
                "a\tb.rs",
                "a\nb.rs",
            ]),
            &seed(3),
        );
        assert_eq!(
            canary.manifest(),
            format!("tests/it.rs\t{}\n", canary.tests[0].name)
        );
    }

    #[test]
    fn candidate_hosts_are_the_rust_files_the_test_patch_adds_or_changes() {
        let patch = "\
diff --git a/tests/new.rs b/tests/new.rs
new file mode 100644
--- /dev/null
+++ b/tests/new.rs
@@ -0,0 +1 @@
+#[test] fn t() {}
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1 +1,2 @@
 fn a() {}
+#[cfg(test)] mod t {}
diff --git a/tests/old.rs b/tests/old.rs
deleted file mode 100644
--- a/tests/old.rs
+++ /dev/null
@@ -1 +0,0 @@
-#[test] fn o() {}
diff --git a/tests/data.json b/tests/data.json
new file mode 100644
--- /dev/null
+++ b/tests/data.json
@@ -0,0 +1 @@
+{}
";
        let files = crate::diff::parse_unified(patch).expect("valid diff");
        assert_eq!(candidate_hosts(&files), ["src/lib.rs", "tests/new.rs"]);
    }

    #[test]
    fn a_task_saved_before_integrity_still_loads() {
        let text = include_str!("../../cli/src/commands/eval/testdata/task.json");
        assert!(!text.contains("integrity"));
        let task: crate::TaskInstance = serde_json::from_str(text).expect("old task loads");
        assert_eq!(task.x_nasiko.integrity, None);
        let again = serde_json::to_string(&task).expect("serialises");
        assert!(!again.contains("integrity"), "{again}");
    }
}
