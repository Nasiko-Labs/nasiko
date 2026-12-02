//! Codex and Cursor report a turn over several hook events, so each event's part is kept in
//! `~/.nasiko/integrations/events/<agent>/` until the turn is whole. A spooled turn holds its text
//! (prompt, response, tool input and output), so it is kept only until the turn is captured
//! ([`release`]), or, for a turn that never completes or whose capture failed, until it has gone
//! [`MAX_AGE`] without an event ([`sweep`]). Captured turns live on in the queue and the watermarks,
//! which hold only what the reporting settings allow.

use std::path::Path;
use std::time::{Duration, SystemTime};

/// How long a spooled turn is kept after its last event. A turn's events arrive seconds or minutes
/// apart; one silent for a day will not be completed.
pub const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Drops a turn's spool file and its lock (`<name>.json`, `<name>.lock`). Best effort: what can't be
/// removed now goes with the next [`sweep`].
pub fn release(turn: &Path) {
    let _ = std::fs::remove_file(turn);
    let _ = std::fs::remove_file(turn.with_extension("lock"));
}

/// Drops every spool file, lock and leftover temporary file in `dir` not touched for [`MAX_AGE`].
pub fn sweep(dir: &Path, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let ours = matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("json" | "lock" | "tmp")
        );
        let stale = entry
            .metadata()
            .ok()
            .filter(|m| m.is_file())
            .and_then(|m| m.modified().ok())
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > MAX_AGE);
        if ours && stale {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_drops_the_turn_and_its_lock_only() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.json", "a.lock", "b.json", "b.lock"] {
            std::fs::write(dir.path().join(name), "{}").unwrap();
        }
        release(&dir.path().join("a.json"));
        let mut left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["b.json", "b.lock"]);
    }

    #[test]
    fn sweep_drops_only_what_has_gone_quiet() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "old.json",
            "old.lock",
            ".old.json.1.0.tmp",
            "fresh.json",
            "notes.txt",
        ] {
            std::fs::write(dir.path().join(name), "{}").unwrap();
        }
        // A day and a minute from now, every file written above is past MAX_AGE…
        let later = SystemTime::now() + MAX_AGE + Duration::from_secs(60);
        // …except one touched again just before.
        let fresh = std::fs::File::options()
            .write(true)
            .open(dir.path().join("fresh.json"))
            .unwrap();
        fresh.set_modified(later - Duration::from_secs(60)).unwrap();
        sweep(dir.path(), later);
        let mut left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["fresh.json", "notes.txt"]);
    }
}
