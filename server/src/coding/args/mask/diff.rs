//! Masking secrets in a diff, keeping its structure.
//!
//! A diff is read by clients as a structure (hunks, line numbers, counts, whether it is exact)
//! and compared by the server with the real file, so only the *text* of a line is masked. Lines
//! are never added, dropped or merged; `added`, `removed`, the hunk headers, `exact`,
//! `exact_reason`, `base_hash` and every path stay as they were.

use super::text::{LineMasker, mask_text};
use crate::coding::args::FileDiff;

/// `files` with the secrets in their lines and whole texts masked.
pub(crate) fn mask_files(files: &[FileDiff]) -> Vec<FileDiff> {
    files.iter().map(mask_file).collect()
}

fn mask_file(file: &FileDiff) -> FileDiff {
    let mut out = file.clone();
    for hunk in &mut out.hunks {
        // A hunk is a run of consecutive lines, so a private key's body is seen after its marker.
        let mut masker = LineMasker::default();
        for line in &mut hunk.lines {
            line.s = masker.line(&line.s);
        }
    }
    out.old_text = out.old_text.as_deref().map(mask_text);
    out.new_text = out.new_text.as_deref().map(mask_text);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coding::args::{AcpDiff, base_hash, whole_file};

    const KEY: &str = "sk-proj-AbCdEfGhIjKlMnOpQrStUvWx";

    fn env_diff() -> FileDiff {
        whole_file(&AcpDiff {
            path: "/w/.env".to_owned(),
            old_text: Some("HOST=localhost\nPORT=8080\n".to_owned()),
            new_text: format!("HOST=localhost\nAPI_KEY={KEY}\nDB_PASSWORD=hunter2\nPORT=8080\n"),
        })
    }

    #[test]
    fn a_masked_diff_keeps_its_structure() {
        let file = env_diff();
        let masked = &mask_files(std::slice::from_ref(&file))[0];

        let strip = |f: &FileDiff| {
            let mut f = f.clone();
            f.hunks.clear();
            f.old_text = None;
            f.new_text = None;
            f
        };
        assert_eq!(
            strip(masked),
            strip(&file),
            "counts, paths, exactness and hash"
        );
        assert_eq!(masked.added, 2);
        assert_eq!(masked.removed, 0);
        assert_eq!(
            masked.base_hash,
            Some(base_hash("HOST=localhost\nPORT=8080\n"))
        );

        assert_eq!(masked.hunks.len(), file.hunks.len());
        for (m, f) in masked.hunks.iter().zip(&file.hunks) {
            assert_eq!((m.old_start, m.new_start), (f.old_start, f.new_start));
            let kinds =
                |h: &crate::coding::args::Hunk| h.lines.iter().map(|l| l.t).collect::<Vec<_>>();
            assert_eq!(kinds(m), kinds(f), "no line added, dropped or retyped");
        }
        let lines: Vec<&str> = masked.hunks[0].lines.iter().map(|l| l.s.as_str()).collect();
        assert_eq!(
            lines,
            [
                "HOST=localhost",
                "API_KEY=••••",
                "DB_PASSWORD=••••",
                "PORT=8080"
            ]
        );
        assert_eq!(
            masked.new_text.as_deref(),
            Some("HOST=localhost\nAPI_KEY=••••\nDB_PASSWORD=••••\nPORT=8080\n")
        );
        assert_eq!(
            masked.old_text, file.old_text,
            "nothing secret in the old text"
        );
        let serialized = serde_json::to_string(masked).unwrap();
        assert!(!serialized.contains("hunter2") && !serialized.contains("AbCdEfGh"));
    }

    #[test]
    fn the_input_diff_is_not_touched() {
        let file = env_diff();
        let before = file.clone();
        let _ = mask_files(std::slice::from_ref(&file));
        assert_eq!(file, before, "masking is a copy");
    }

    #[test]
    fn a_pem_in_a_diff_keeps_every_line() {
        // Assembled from pieces: no source file holds text the credential scan takes for a key.
        let (begin, end) = (
            format!("-----BEGIN {}", "PRIVATE KEY-----"),
            format!("-----END {}", "PRIVATE KEY-----"),
        );
        let old = format!("a\n{begin}\nOLDBODY1\nOLDBODY2\n{end}\nz\n");
        let new = format!("a\n{begin}\nNEWBODY1\nNEWBODY2\nNEWBODY3\n{end}\nz\n");
        let file = whole_file(&AcpDiff {
            path: "/w/key.pem".to_owned(),
            old_text: Some(old.clone()),
            new_text: new.clone(),
        });
        let masked = &mask_files(std::slice::from_ref(&file))[0];

        let count = |f: &FileDiff| f.hunks.iter().map(|h| h.lines.len()).sum::<usize>();
        assert_eq!(count(masked), count(&file));
        let text: String = masked
            .hunks
            .iter()
            .flat_map(|h| &h.lines)
            .map(|l| l.s.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains("BODY"), "{text}");
        assert!(text.contains(&begin) && text.contains(&end));
        assert_eq!((masked.added, masked.removed), (file.added, file.removed));
        assert_eq!(
            masked.new_text.as_deref().map(|t| t.matches('\n').count()),
            Some(new.matches('\n').count())
        );
        assert!(!masked.new_text.as_deref().unwrap().contains("BODY"));
    }
}
