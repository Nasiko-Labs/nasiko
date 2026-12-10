//! Diffs: from two texts, from a unified or git patch, and from the `*** Begin Patch` format
//! Codex and OpenCode use.

use super::{
    AcpDiff, DeclaredChange, ExactReason, FileDiff, FileOp, Hunk, HunkLine, LineKind, Location,
    Snippet, TEXT_CAP,
};

/// Unchanged lines kept around each change.
const CONTEXT: usize = 3;
/// Largest middle section (old lines × new lines) diffed line by line; past it the section
/// shows as removed then added.
const MAX_CELLS: usize = 4_000_000;

impl FileDiff {
    /// An exact change with no hunks yet.
    pub(super) fn new(op: FileOp, path: impl Into<String>) -> Self {
        Self {
            op,
            path: path.into(),
            old_path: None,
            added: 0,
            removed: 0,
            exact: true,
            exact_reason: None,
            exact_upgraded_from: None,
            base_hash: None,
            hunks: Vec::new(),
            replace_all: false,
            old_text: None,
            new_text: None,
            truncated: None,
            full_url: None,
            snippets: Vec::new(),
        }
    }

    pub(super) fn inexact(mut self, reason: ExactReason) -> Self {
        self.exact = false;
        self.exact_reason = Some(reason);
        self
    }

    /// The search-and-replace edits the hunks were made from, as the agent sent them.
    pub(super) fn with_snippets(mut self, snippets: Vec<Snippet>) -> Self {
        self.snippets = snippets;
        self
    }

    /// The edits to place in the file: the agent's own texts when they were kept, else the old and
    /// new side of each hunk.
    pub(super) fn edits(&self) -> Vec<Snippet> {
        if !self.snippets.is_empty() {
            return self.snippets.clone();
        }
        self.hunks
            .iter()
            .map(|hunk| Snippet {
                old: side(hunk, LineKind::Add),
                new: side(hunk, LineKind::Del),
            })
            .collect()
    }

    pub(super) fn with_hunks(mut self, hunks: Vec<Hunk>) -> Self {
        self.hunks = hunks;
        self.count();
        self
    }

    fn count(&mut self) {
        let lines = self.hunks.iter().flat_map(|h| &h.lines);
        let (added, removed) = lines.fold((0, 0), |(a, r), l| match l.t {
            LineKind::Add => (a + 1, r),
            LineKind::Del => (a, r + 1),
            LineKind::Ctx => (a, r),
        });
        self.added = added;
        self.removed = removed;
    }
}

/// Codex's old text for a file it deletes through `apply_patch`: a marker, not a line of the file.
const DELETED_MARKER: &str = "[file deleted]";

/// The files an agent's ACP diffs describe, none of them taken for a whole file. Adapters send
/// what they have: Claude Code an `Edit`'s `old_string` and `new_string` and a `Write` as a new
/// file (`oldText: null`) whether or not it exists, Codex one diff per hunk of an update, OpenCode
/// an `edit`'s `oldString` and `newString`. So a diff with old text is a snippet, and one without a
/// write whose base is unread: the line numbers, and whether the file existed, are what reading the
/// file settles (`exact`), which is also where a hash of the file comes from. A diff that is in
/// fact the whole file reads back as the same change.
///
/// Diffs of one path are one file with a hunk each (Codex's per-hunk updates). One that removes
/// everything is a delete when the agent says so: by Codex's marker, by the call's `kind`, or by
/// what it declares of the diff ([`DeclaredChange`]).
pub(super) fn from_acp_diffs(diffs: &[AcpDiff], call_kind: &str) -> Vec<FileDiff> {
    from_declared_diffs(diffs, call_kind, &[], &[])
}

/// [`from_acp_diffs`], read with what the agent declares of each diff and the files the call
/// starts from (its `locations`). An agent that declares its diffs (Codex) names a moved file in
/// its diff only where it ends up: an update whose path no location names is the move of a file a
/// location names and no diff does, paired in the order both are given when they are as many.
/// Otherwise it stays a change to the file it names.
pub(super) fn from_declared_diffs(
    diffs: &[AcpDiff],
    call_kind: &str,
    declared: &[DeclaredChange],
    locations: &[Location],
) -> Vec<FileDiff> {
    let declares = |path: &str, op: FileOp| declared.iter().any(|d| d.path == path && d.op == op);
    let mut files: Vec<FileDiff> = Vec::new();
    for diff in diffs {
        match diff.old_text.as_deref() {
            None => files.push(written(&diff.path, &diff.new_text)),
            Some(old)
                if diff.new_text.is_empty()
                    && (old == DELETED_MARKER
                        || call_kind == "delete"
                        || declares(&diff.path, FileOp::Delete)) =>
            {
                files.push(deleted(&diff.path, old));
            }
            Some(old) => add_snippet(&mut files, &diff.path, old, &diff.new_text),
        }
    }
    pair_moves(&mut files, |path| declares(path, FileOp::Modify), locations);
    files
}

/// Turn each declared update that lands where no location names into the move of a file a location
/// names and no diff does, one to one in order; nothing when the two are not as many.
fn pair_moves(
    files: &mut [FileDiff],
    declared_update: impl Fn(&str) -> bool,
    locations: &[Location],
) {
    let mut sources: Vec<&str> = Vec::new();
    for location in locations {
        let path = location.path.as_str();
        if !files.iter().any(|f| f.path == path) && !sources.contains(&path) {
            sources.push(path);
        }
    }
    let ends: Vec<usize> = files
        .iter()
        .enumerate()
        .filter(|(_, f)| {
            f.op == FileOp::Modify
                && declared_update(&f.path)
                && !locations.iter().any(|l| l.path == f.path)
        })
        .map(|(i, _)| i)
        .collect();
    if sources.is_empty() || sources.len() != ends.len() {
        return;
    }
    for (source, end) in sources.into_iter().zip(ends) {
        files[end].op = FileOp::Move;
        files[end].old_path = Some(source.to_owned());
    }
}

/// One side of a snippet hunk: its lines without those of kind `skip`, so `Add` gives the old text
/// and `Del` the new.
fn side(hunk: &Hunk, skip: LineKind) -> String {
    hunk.lines
        .iter()
        .filter(|l| l.t != skip)
        .map(|l| l.s.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A file the agent removes, with the lines it says it removes (none, for Codex's marker).
fn deleted(path: &str, old: &str) -> FileDiff {
    let removed = if old == DELETED_MARKER {
        Vec::new()
    } else {
        line_hunks(old, "", false)
    };
    FileDiff::new(FileOp::Delete, path)
        .with_hunks(removed)
        .inexact(ExactReason::BaseUnread)
}

/// The replacement of `old` by `new` as a change to `path` of an unknown place: a new entry, or one
/// more hunk of the snippet edit of that path already in `files`.
fn add_snippet(files: &mut Vec<FileDiff>, path: &str, old: &str, new: &str) {
    let hunks = line_hunks(old, new, false);
    let snippet = Snippet {
        old: old.to_owned(),
        new: new.to_owned(),
    };
    let same_path = files.iter_mut().find(|f| {
        f.path == path && f.op == FileOp::Modify && f.exact_reason == Some(ExactReason::SnippetOnly)
    });
    match same_path {
        Some(file) => {
            file.hunks.extend(hunks);
            file.snippets.push(snippet);
            file.count();
        }
        None => files.push(
            FileDiff::new(FileOp::Modify, path)
                .with_hunks(hunks)
                .with_snippets(vec![snippet])
                .inexact(ExactReason::SnippetOnly),
        ),
    }
}

/// An ACP diff taken for what the ACP schema says it is: the whole file before and after, exact,
/// with line numbers and the hash of the old text. No adapter Nasiko runs sends that; this is the
/// shape the tests of what is built on a whole file (the caps, the masking) start from.
#[cfg(test)]
pub(super) fn whole_file(d: &AcpDiff) -> FileDiff {
    let old = d.old_text.as_deref();
    let op = if old.is_some() {
        FileOp::Modify
    } else {
        FileOp::Add
    };
    let mut file = FileDiff::new(op, d.path.clone()).with_hunks(line_hunks(
        old.unwrap_or(""),
        &d.new_text,
        true,
    ));
    file.base_hash = old.map(super::base_hash);
    if old.map_or(0, str::len) <= TEXT_CAP && d.new_text.len() <= TEXT_CAP {
        file.old_text = old.map(str::to_owned);
        file.new_text = Some(d.new_text.clone());
    }
    file
}

/// A file written whole: every line added. Whether it replaced something is unknown until the
/// file is read.
pub(super) fn written(path: &str, content: &str) -> FileDiff {
    let mut file = FileDiff::new(FileOp::Add, path)
        .with_hunks(line_hunks("", content, true))
        .inexact(ExactReason::BaseUnread);
    if content.len() <= TEXT_CAP {
        file.new_text = Some(content.to_owned());
    }
    file
}

/// The hunks that turn `old` into `new`. With `numbered` false the texts are snippets of an
/// unknown file, so the hunks carry no line numbers.
pub(super) fn line_hunks(old: &str, new: &str, numbered: bool) -> Vec<Hunk> {
    let old: Vec<&str> = old.lines().collect();
    let new: Vec<&str> = new.lines().collect();
    let mut hunks = group(&line_ops(&old, &new));
    for h in &mut hunks {
        if !numbered {
            h.old_start = None;
            h.new_start = None;
        } else {
            // A side with no lines has no line numbers: a new file, or a whole file removed.
            if old.is_empty() {
                h.old_start = None;
            }
            if new.is_empty() {
                h.new_start = None;
            }
        }
    }
    hunks
}

/// Every line of `a` and `b` in order, each kept, removed or added.
fn line_ops<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<(LineKind, &'a str)> {
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let room = a.len().min(b.len()) - prefix;
    let suffix = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take(room)
        .take_while(|(x, y)| x == y)
        .count();
    let mut ops = Vec::with_capacity(a.len() + b.len());
    ops.extend(a[..prefix].iter().map(|l| (LineKind::Ctx, *l)));
    middle_ops(
        &a[prefix..a.len() - suffix],
        &b[prefix..b.len() - suffix],
        &mut ops,
    );
    ops.extend(a[a.len() - suffix..].iter().map(|l| (LineKind::Ctx, *l)));
    ops
}

/// A longest-common-subsequence line diff of the part that changed.
fn middle_ops<'a>(a: &[&'a str], b: &[&'a str], ops: &mut Vec<(LineKind, &'a str)>) {
    let (n, m) = (a.len(), b.len());
    if n == 0 || m == 0 || n.saturating_mul(m) > MAX_CELLS {
        ops.extend(a.iter().map(|l| (LineKind::Del, *l)));
        ops.extend(b.iter().map(|l| (LineKind::Add, *l)));
        return;
    }
    let w = m + 1;
    let mut lcs = vec![0u32; (n + 1) * w];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i * w + j] = if a[i] == b[j] {
                lcs[(i + 1) * w + j + 1] + 1
            } else {
                lcs[(i + 1) * w + j].max(lcs[i * w + j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if a[i] == b[j] {
            ops.push((LineKind::Ctx, a[i]));
            i += 1;
            j += 1;
        } else if lcs[(i + 1) * w + j] >= lcs[i * w + j + 1] {
            ops.push((LineKind::Del, a[i]));
            i += 1;
        } else {
            ops.push((LineKind::Add, b[j]));
            j += 1;
        }
    }
    ops.extend(a[i..].iter().map(|l| (LineKind::Del, *l)));
    ops.extend(b[j..].iter().map(|l| (LineKind::Add, *l)));
}

/// Changes with [`CONTEXT`] lines around them, close ones merged into one hunk.
fn group(ops: &[(LineKind, &str)]) -> Vec<Hunk> {
    let changes: Vec<usize> = (0..ops.len())
        .filter(|&i| ops[i].0 != LineKind::Ctx)
        .collect();
    let mut hunks = Vec::new();
    let mut k = 0;
    while k < changes.len() {
        let start = changes[k].saturating_sub(CONTEXT);
        let mut end = changes[k];
        while k + 1 < changes.len() && changes[k + 1] - end <= 2 * CONTEXT + 1 {
            k += 1;
            end = changes[k];
        }
        let stop = (end + CONTEXT + 1).min(ops.len());
        let before = &ops[..start];
        hunks.push(Hunk {
            old_start: Some(before.iter().filter(|o| o.0 != LineKind::Add).count() + 1),
            new_start: Some(before.iter().filter(|o| o.0 != LineKind::Del).count() + 1),
            lines: ops[start..stop]
                .iter()
                .map(|(t, s)| HunkLine {
                    t: *t,
                    s: (*s).to_owned(),
                })
                .collect(),
        });
        k += 1;
    }
    hunks
}

/// Whether `text` reads as a unified or git patch.
pub(super) fn looks_unified(text: &str) -> bool {
    let has_header = text
        .lines()
        .any(|l| l.starts_with("+++ ") || l.starts_with("diff --git "));
    has_header && text.lines().any(|l| l.starts_with("@@ "))
}

/// The files in a unified or git patch. Hunks with no file header belong to `default_path`
/// (Codex's per-file `unified_diff`); without one they are skipped.
pub(super) fn parse_unified(text: &str, default_path: Option<&str>) -> Vec<FileDiff> {
    let mut files = Vec::new();
    let mut cur: Option<FileDiff> = None;
    let mut old_header: Option<String> = None;
    let (mut old_left, mut new_left) = (0usize, 0usize);

    for line in text.lines() {
        if old_left > 0 || new_left > 0 {
            let kind = match line.chars().next() {
                Some(' ') | None => Some(LineKind::Ctx),
                Some('-') => Some(LineKind::Del),
                Some('+') => Some(LineKind::Add),
                _ => None,
            };
            if let Some(kind) = kind {
                match kind {
                    LineKind::Ctx => {
                        old_left = old_left.saturating_sub(1);
                        new_left = new_left.saturating_sub(1);
                    }
                    LineKind::Del => old_left = old_left.saturating_sub(1),
                    LineKind::Add => new_left = new_left.saturating_sub(1),
                }
                if let Some(hunk) = cur.as_mut().and_then(|f| f.hunks.last_mut()) {
                    hunk.lines.push(HunkLine {
                        t: kind,
                        s: line.get(1..).unwrap_or_default().to_owned(),
                    });
                }
                continue;
            }
            if line.starts_with('\\') {
                continue;
            }
            (old_left, new_left) = (0, 0);
        }
        if let Some(rest) = line.strip_prefix("diff --git ") {
            flush(&mut files, cur.take());
            let (old, new) = git_paths(rest);
            old_header = Some(old);
            cur = Some(FileDiff::new(FileOp::Modify, new));
        } else if line.starts_with("new file mode") {
            set_op(&mut cur, FileOp::Add);
        } else if line.starts_with("deleted file mode") {
            set_op(&mut cur, FileOp::Delete);
        } else if let Some(p) = line.strip_prefix("rename from ") {
            if let Some(f) = cur.as_mut() {
                f.op = FileOp::Move;
                f.old_path = Some(p.to_owned());
            }
        } else if let Some(p) = line.strip_prefix("rename to ") {
            if let Some(f) = cur.as_mut() {
                f.path = p.to_owned();
            }
        } else if let Some(p) = line.strip_prefix("--- ") {
            if cur.as_ref().is_none_or(|f| !f.hunks.is_empty()) {
                flush(&mut files, cur.take());
                cur = Some(FileDiff::new(FileOp::Modify, String::new()));
            }
            let old = header_path(p);
            if old == "/dev/null" {
                set_op(&mut cur, FileOp::Add);
            }
            old_header = Some(old);
        } else if let Some(p) = line.strip_prefix("+++ ") {
            let new = header_path(p);
            if let Some(f) = cur.as_mut() {
                if new == "/dev/null" {
                    f.op = FileOp::Delete;
                    f.path = old_header.clone().unwrap_or_default();
                } else {
                    f.path = new;
                }
            }
        } else if let Some((old_start, old_len, new_start, new_len)) = hunk_header(line) {
            if cur.is_none()
                && let Some(path) = default_path
            {
                cur = Some(FileDiff::new(FileOp::Modify, path));
            }
            if let Some(f) = cur.as_mut() {
                f.hunks.push(Hunk {
                    old_start: (old_start > 0).then_some(old_start),
                    new_start: (new_start > 0).then_some(new_start),
                    lines: Vec::new(),
                });
            }
            (old_left, new_left) = (old_len, new_len);
        }
    }
    // A move is only what git calls one (`rename from`/`rename to`): plain `--- x.orig` /
    // `+++ x` headers name a backup, not a rename.
    flush(&mut files, cur);
    files
}

fn set_op(cur: &mut Option<FileDiff>, op: FileOp) {
    if let Some(f) = cur.as_mut() {
        f.op = op;
    }
}

fn flush(files: &mut Vec<FileDiff>, file: Option<FileDiff>) {
    if let Some(mut f) = file.filter(|f| !f.path.is_empty()) {
        f.count();
        files.push(f);
    }
}

/// `a/x b/y` from a `diff --git` line.
fn git_paths(rest: &str) -> (String, String) {
    match rest.split_once(" b/") {
        Some((a, b)) => (strip_side(a).to_owned(), b.to_owned()),
        None => (rest.to_owned(), rest.to_owned()),
    }
}

/// The path in a `---`/`+++` header: no `a/`/`b/` side, no trailing timestamp.
fn header_path(p: &str) -> String {
    let p = p.split('\t').next().unwrap_or(p).trim_end();
    strip_side(p).to_owned()
}

fn strip_side(p: &str) -> &str {
    p.strip_prefix("a/")
        .or_else(|| p.strip_prefix("b/"))
        .unwrap_or(p)
}

/// `@@ -a,b +c,d @@`; a missing length is 1.
fn hunk_header(line: &str) -> Option<(usize, usize, usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let (ranges, _) = rest.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let range = |r: &str| -> Option<(usize, usize)> {
        match r.split_once(',') {
            Some((s, l)) => Some((s.parse().ok()?, l.parse().ok()?)),
            None => Some((r.parse().ok()?, 1)),
        }
    };
    let (os, ol) = range(old)?;
    let (ns, nl) = range(new)?;
    Some((os, ol, ns, nl))
}

/// Whether `text` is in the `*** Begin Patch` format.
pub(super) fn looks_apply_patch(text: &str) -> bool {
    text.trim_start().starts_with("*** Begin Patch")
}

/// The files in a `*** Begin Patch` patch. Its hunks name no line numbers, so an update is a
/// snippet until the file is read.
pub(super) fn parse_apply_patch(text: &str) -> Vec<FileDiff> {
    let mut files = Vec::new();
    let mut cur: Option<FileDiff> = None;
    for line in text.lines() {
        if let Some(p) = line.strip_prefix("*** Add File: ") {
            finish_patch_file(&mut files, cur.take());
            let mut f = FileDiff::new(FileOp::Add, p.trim());
            f.hunks.push(Hunk {
                old_start: None,
                new_start: Some(1),
                lines: Vec::new(),
            });
            cur = Some(f);
        } else if let Some(p) = line.strip_prefix("*** Delete File: ") {
            finish_patch_file(&mut files, cur.take());
            cur = Some(FileDiff::new(FileOp::Delete, p.trim()).inexact(ExactReason::BaseUnread));
        } else if let Some(p) = line.strip_prefix("*** Update File: ") {
            finish_patch_file(&mut files, cur.take());
            cur = Some(FileDiff::new(FileOp::Modify, p.trim()));
        } else if let Some(p) = line.strip_prefix("*** Move to: ") {
            if let Some(f) = cur.as_mut() {
                f.old_path = Some(std::mem::replace(&mut f.path, p.trim().to_owned()));
                f.op = FileOp::Move;
            }
        } else if line.starts_with("***") {
            // Begin Patch, End Patch, End of File.
        } else if line.starts_with("@@") {
            if let Some(f) = cur.as_mut() {
                f.hunks.push(Hunk {
                    old_start: None,
                    new_start: None,
                    lines: Vec::new(),
                });
            }
        } else if let Some(f) = cur.as_mut() {
            let kind = match line.chars().next() {
                Some('+') => LineKind::Add,
                Some('-') => LineKind::Del,
                _ => LineKind::Ctx,
            };
            if f.hunks.is_empty() {
                f.hunks.push(Hunk {
                    old_start: None,
                    new_start: None,
                    lines: Vec::new(),
                });
            }
            if let Some(h) = f.hunks.last_mut() {
                h.lines.push(HunkLine {
                    t: kind,
                    s: line.get(1..).unwrap_or_default().to_owned(),
                });
            }
        }
    }
    finish_patch_file(&mut files, cur);
    files
}

fn finish_patch_file(files: &mut Vec<FileDiff>, file: Option<FileDiff>) {
    let Some(mut f) = file else { return };
    f.hunks.retain(|h| !h.lines.is_empty());
    f.count();
    let edits = matches!(f.op, FileOp::Modify | FileOp::Move) && !f.hunks.is_empty();
    if edits {
        f = f.inexact(ExactReason::SnippetOnly);
    }
    files.push(f);
}
