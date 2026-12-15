//! The insights tools' descriptions against their reviewed text in `tests/snapshots/`, so a spec
//! change that reaches an agent is always a visible diff. After reviewing a change, accept it
//! with `UPDATE_SNAPSHOTS=1 cargo test -p nasiko-insights --test describe_snapshots`.

use std::path::PathBuf;

use nasiko_insights::describe;

fn check(name: &str, actual: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/snapshots")
        .join(format!("{name}.txt"));
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        std::fs::write(&path, actual).expect("snapshot directory is writable");
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "{}: {e}; run with UPDATE_SNAPSHOTS=1 to write it",
            path.display()
        )
    });
    assert!(
        expected == actual,
        "{name}'s description changed. Review the new text below, then accept it with \
         UPDATE_SNAPSHOTS=1.\n\n{actual}"
    );
}

#[test]
fn catalog_description_matches_its_snapshot() {
    check("catalog", describe::catalog());
}

#[test]
fn pg_query_description_matches_its_snapshot() {
    check("pg_query", describe::pg_query());
}

#[test]
fn lance_query_description_matches_its_snapshot() {
    check("lance_query", describe::lance_query());
}
