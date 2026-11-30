//! Bounding a diff to what an event can carry (TECH-2026-019 §7: a diff block is capped at 64 KB,
//! a larger one is marked `truncated` and its whole diff can be fetched).
//!
//! The stream keeps every diff whole: it rebuilds hunks from the real file, hashes it, and judges
//! its risk from all of it. Only the copy that leaves the server is cut, here, so `added`,
//! `removed`, `exact`, `exact_reason` and `base_hash` keep saying what the whole change is.

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use super::{FileDiff, Hunk, HunkLine, cut, mask_text};

/// Most hunk text one file carries, in bytes (every line counts its text and its newline).
const HUNK_CAP: usize = 64 * 1024;
/// Most one event carries across its files: their hunk text and whole old and new texts.
const EVENT_CAP: usize = 512 * 1024;
/// Most files one event names; the last one shown says there are more.
const MAX_FILES: usize = 200;

/// A path segment keeps only the characters that need no escaping; a query value also keeps `/`.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
const QUERY: &AsciiSet = &SEGMENT.remove(b'/');

/// Where the whole of a cut diff can be fetched: the session route for one call.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DiffLink<'a> {
    pub session_id: &'a str,
    pub tool_id: &'a str,
}

impl DiffLink<'_> {
    /// `GET /api/sessions/{id}/tools/{tool_id}/diff` for one file (and the path it moved from).
    fn url(&self, file: &FileDiff) -> String {
        let segment = |s: &str| utf8_percent_encode(s, SEGMENT).to_string();
        let query = |s: &str| utf8_percent_encode(s, QUERY).to_string();
        let mut url = format!(
            "/api/sessions/{}/tools/{}/diff?path={}",
            segment(self.session_id),
            segment(self.tool_id),
            query(&file.path),
        );
        if let Some(old) = &file.old_path {
            url.push_str("&old_path=");
            url.push_str(&query(old));
        }
        url
    }
}

/// `files` as one event may carry them: at most [`MAX_FILES`], each with at most [`HUNK_CAP`]
/// of hunk text, all of them together within [`EVENT_CAP`]. A file within every cap comes back
/// as it is. A file that lost lines (or that git itself cut) is marked `truncated` and, given a
/// `link`, says where its whole diff is; its counts, `exact`, `base_hash` and line numbers are
/// still those of the whole change.
pub(crate) fn bounded(files: &[FileDiff], link: Option<DiffLink<'_>>) -> Vec<FileDiff> {
    let mut budget = EVENT_CAP;
    let mut shown: Vec<FileDiff> = files
        .iter()
        .take(MAX_FILES)
        .map(|file| bounded_file(file, &mut budget, link))
        .collect();
    if files.len() > MAX_FILES
        && let Some(last) = shown.last_mut()
    {
        mark_cut(last, link);
    }
    shown
}

fn bounded_file(file: &FileDiff, budget: &mut usize, link: Option<DiffLink<'_>>) -> FileDiff {
    let texts =
        file.old_text.as_deref().map_or(0, str::len) + file.new_text.as_deref().map_or(0, str::len);
    let keeps_texts = texts <= *budget;
    if keeps_texts {
        *budget -= texts;
    }
    let (hunks, used, cut) = leading_hunks(&file.hunks, HUNK_CAP.min(*budget));
    *budget -= used;
    let mut out = shell(file, hunks, keeps_texts);
    if cut || file.truncated == Some(true) {
        mark_cut(&mut out, link);
    }
    out
}

fn mark_cut(file: &mut FileDiff, link: Option<DiffLink<'_>>) {
    file.truncated = Some(true);
    file.full_url = link.map(|link| link.url(file));
}

/// `file` with `hunks` in place of its own, and without its whole texts unless they `keep` room.
/// Every field is named, so a field added to [`FileDiff`] is decided here.
fn shell(file: &FileDiff, hunks: Vec<Hunk>, keep_texts: bool) -> FileDiff {
    FileDiff {
        op: file.op,
        path: file.path.clone(),
        old_path: file.old_path.clone(),
        added: file.added,
        removed: file.removed,
        exact: file.exact,
        exact_reason: file.exact_reason,
        exact_upgraded_from: file.exact_upgraded_from.clone(),
        base_hash: file.base_hash.clone(),
        hunks,
        replace_all: file.replace_all,
        old_text: file.old_text.clone().filter(|_| keep_texts),
        new_text: file.new_text.clone().filter(|_| keep_texts),
        truncated: file.truncated,
        full_url: file.full_url.clone(),
        // Server-side only: what a client is sent never carries the agent's raw edit texts.
        snippets: Vec::new(),
    }
}

/// The start of `hunks` that fits `allowance` bytes, how many bytes it takes, and whether lines
/// were left out. A line that does not fit whole is cut inside, after its secrets are masked:
/// the masking that follows could not see a key the cut had split.
fn leading_hunks(hunks: &[Hunk], allowance: usize) -> (Vec<Hunk>, usize, bool) {
    let mut kept = Vec::new();
    let mut used = 0;
    for hunk in hunks {
        let mut lines = Vec::new();
        let mut full = false;
        for line in &hunk.lines {
            let cost = line.s.len() + 1;
            if used + cost > allowance {
                lines.extend(cut_line(line, allowance - used));
                used = allowance;
                full = true;
                break;
            }
            used += cost;
            lines.push(line.clone());
        }
        if !lines.is_empty() {
            kept.push(Hunk {
                old_start: hunk.old_start,
                new_start: hunk.new_start,
                lines,
            });
        }
        if full {
            return (kept, used, true);
        }
    }
    (kept, used, false)
}

/// The part of `line` that fits `room` bytes, masked, ending in an ellipsis; `None` for no room.
fn cut_line(line: &HunkLine, room: usize) -> Option<HunkLine> {
    let room = room.checked_sub(1).filter(|room| *room > 0)?;
    Some(HunkLine {
        t: line.t,
        s: cut(&mask_text(&line.s), room),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coding::args::{AcpDiff, base_hash, parse_patch, whole_file};

    const LINK: DiffLink<'static> = DiffLink {
        session_id: "sess 1",
        tool_id: "toolu_01",
    };

    fn json_len(files: &[FileDiff]) -> usize {
        serde_json::to_string(files).unwrap().len()
    }

    /// `n` lines of `width` bytes each (newline included).
    fn lines(n: usize, width: usize) -> String {
        let line = format!("{}\n", "x".repeat(width - 1));
        line.repeat(n)
    }

    fn written(path: &str, text: &str) -> FileDiff {
        whole_file(&AcpDiff {
            path: path.to_owned(),
            old_text: None,
            new_text: text.to_owned(),
        })
    }

    #[test]
    fn a_diff_under_the_cap_goes_out_byte_for_byte_as_before() {
        let under = written("/w/a.rs", &lines(700, 90));
        assert!(under.new_text.is_some(), "63 KB: the whole text rides too");
        let out = bounded(std::slice::from_ref(&under), Some(LINK));
        assert_eq!(
            serde_json::to_string(&out).unwrap(),
            serde_json::to_string(&[under]).unwrap()
        );
    }

    #[test]
    fn a_very_large_write_is_cut_and_still_counts_every_line() {
        let big = lines(200_000, 100);
        let file = written("/w/big.txt", &big);
        assert_eq!(file.added, 200_000);
        let out = bounded(std::slice::from_ref(&file), Some(LINK));
        let cut = &out[0];
        assert!(json_len(&out) < 100 * 1024, "{} bytes", json_len(&out));
        assert_eq!(cut.truncated, Some(true));
        assert_eq!(cut.added, 200_000, "the counts are the whole change's");
        assert_eq!(cut.removed, 0);
        assert!(cut.exact, "the change is still exact");
        assert_eq!(cut.exact_reason, None);
        assert_eq!(
            cut.new_text, None,
            "past the text cap there is no whole text"
        );
        assert_eq!(
            cut.full_url.as_deref(),
            Some("/api/sessions/sess%201/tools/toolu_01/diff?path=/w/big.txt")
        );
        let kept: usize = cut.hunks.iter().map(|h| h.lines.len()).sum();
        assert!(
            kept > 0 && kept < 200_000,
            "a prefix of the change is kept: {kept}"
        );
    }

    #[test]
    fn a_cut_keeps_the_start_of_the_change_and_its_line_numbers() {
        let file = whole_file(&AcpDiff {
            path: "/w/a.txt".into(),
            old_text: Some(lines(5, 10)),
            new_text: lines(40_000, 10),
        });
        let cut = &bounded(std::slice::from_ref(&file), None)[0];
        assert_eq!(cut.hunks[0].old_start, file.hunks[0].old_start);
        assert_eq!(cut.hunks[0].new_start, file.hunks[0].new_start);
        assert_eq!(cut.hunks[0].lines[0], file.hunks[0].lines[0]);
        assert_eq!(cut.base_hash, Some(base_hash(&lines(5, 10))));
        assert_eq!(cut.full_url, None, "no link where none was given");
        assert_eq!(cut.truncated, Some(true));
    }

    #[test]
    fn a_patch_of_many_files_is_cut_file_by_file_and_by_event() {
        let mut patch = String::new();
        for i in 0..40 {
            patch.push_str(&format!(
                "diff --git a/f{i}.txt b/f{i}.txt\n--- a/f{i}.txt\n+++ b/f{i}.txt\n@@ -1,0 +1,800 @@\n"
            ));
            for _ in 0..800 {
                patch.push_str(&format!("+{}\n", "y".repeat(99)));
            }
        }
        let files = parse_patch(&patch);
        assert_eq!(files.len(), 40);
        let out = bounded(&files, Some(LINK));
        assert_eq!(out.len(), 40, "every file keeps its entry");
        assert!(json_len(&out) < 700 * 1024, "{} bytes", json_len(&out));
        assert!(out.iter().all(|f| f.added == 800), "counts stay true");
        let cut: Vec<_> = out.iter().filter(|f| f.truncated == Some(true)).collect();
        assert!(!cut.is_empty());
        assert!(cut.iter().all(|f| f.full_url.is_some()));
        assert!(
            out.last().unwrap().hunks.is_empty(),
            "once the event's budget is spent a file keeps only its facts"
        );
    }

    #[test]
    fn an_event_never_carries_more_than_the_most_files() {
        let files: Vec<FileDiff> = (0..1_000)
            .map(|i| written(&format!("/w/{i}.txt"), "a\n"))
            .collect();
        let out = bounded(&files, Some(LINK));
        assert!(out.len() < files.len());
        assert_eq!(
            out.last().unwrap().truncated,
            Some(true),
            "the last file shown says there is more"
        );
    }

    #[test]
    fn empty_lines_are_not_free() {
        let file = written("/w/blank.txt", &"\n".repeat(5_000_000));
        let out = bounded(std::slice::from_ref(&file), Some(LINK));
        assert!(json_len(&out) < 2 * 1024 * 1024, "{} bytes", json_len(&out));
        assert_eq!(out[0].added, 5_000_000);
    }

    #[test]
    fn one_enormous_line_is_cut_inside_the_line_and_a_secret_across_the_cut_is_hidden() {
        // A bare key (no `KEY=` name to find it by) that the cut runs through: the part left of the
        // cut is too short for the masking to recognize on its own.
        let secret = "sk-proj-AbCdEfGhIjKlMnOpQrStUvWx";
        let filler = "a".repeat(HUNK_CAP - 1 - 19 - 1);
        let text = format!("{filler} {secret} {}\n", "b".repeat(1_000_000));
        let file = written("/w/min.js", &text);
        let out = bounded(std::slice::from_ref(&file), Some(LINK));
        let shown = serde_json::to_string(&crate::coding::args::mask_files(&out)).unwrap();
        assert!(json_len(&out) < 100 * 1024);
        assert!(!shown.contains("AbCdEf"), "no part of the key is left");
        assert_eq!(out[0].truncated, Some(true));
    }

    #[test]
    fn a_move_links_both_paths() {
        let mut file = written("/w/new.txt", &lines(10_000, 100));
        file.old_path = Some("/w/old name.txt".to_owned());
        let url = bounded(std::slice::from_ref(&file), Some(LINK))[0]
            .full_url
            .clone()
            .unwrap();
        assert!(
            url.ends_with("?path=/w/new.txt&old_path=/w/old%20name.txt"),
            "{url}"
        );
    }

    #[test]
    fn a_file_git_already_cut_links_to_its_whole_diff() {
        let mut file = written("src/a.rs", "x\n");
        file.truncated = Some(true);
        let out = bounded(std::slice::from_ref(&file), Some(LINK));
        assert_eq!(out[0].truncated, Some(true));
        assert!(out[0].full_url.is_some());
    }
}
