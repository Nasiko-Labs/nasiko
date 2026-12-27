//! One directory's entries, for the Files panel: `POST /control/list`.
//!
//! The path is confined as `/control/file` confines it ([`confine_any`]): empty or relative is the
//! workspace's, an absolute one may also lie under the session's scratch folder, `..` is refused,
//! and a symlink that leads out of its root is refused. `home/...` is the harness's `HOME`, wherever
//! that is ([`read_scope`](crate::handshake::Handshake::read_scope)). Nothing is hidden here: what a user may
//! browse is the server's call.

use std::ffi::{OsStr, OsString};
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde::{Deserialize, Serialize};

use crate::inspect::confine_any;
use crate::server::{Relay, authorized};

/// Most entries one listing answers; past it the listing says `truncated`.
const MAX_ENTRIES: usize = 2000;
/// Most entries read from one directory before they are sorted, so a huge folder (an unignored
/// `node_modules`) costs bounded work; past [`MAX_ENTRIES`] the listing is truncated anyway.
const MAX_SCANNED: usize = 10 * MAX_ENTRIES;

pub(crate) fn routes() -> Router<Arc<Relay>> {
    Router::new().route("/control/list", post(list))
}

#[derive(Deserialize)]
struct ListRequest {
    /// Absent or empty: the workspace itself.
    #[serde(default)]
    path: String,
}

/// What `/control/list` answers: the entries, directories first, then by name (byte order).
#[derive(Debug, PartialEq, Eq, Serialize)]
struct Listing {
    entries: Vec<Entry>,
    /// More entries are in the directory than the listing holds.
    truncated: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct Entry {
    /// The entry's name; one that is not UTF-8 is shown with its bad bytes replaced.
    name: String,
    #[serde(flatten)]
    kind: Kind,
    /// When it last changed, in milliseconds since the Unix epoch; a symlink's own time, not its
    /// target's. Absent where the filesystem keeps none.
    #[serde(skip_serializing_if = "Option::is_none")]
    modified: Option<u64>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Kind {
    File {
        size: u64,
    },
    Dir,
    /// `target_inside`: whether the shim follows it, which it does only to an existing target in
    /// the same root (a read of the link is answered then, a dangling link or one out is refused).
    Symlink {
        target_inside: bool,
    },
    /// A socket, a FIFO, a device.
    Other,
}

/// Why a directory could not be listed.
#[derive(Debug)]
enum ListError {
    Outside,
    Missing,
    NotADirectory,
    Io(std::io::Error),
}

impl IntoResponse for ListError {
    fn into_response(self) -> Response {
        let (status, reason) = match self {
            Self::Outside => (
                StatusCode::BAD_REQUEST,
                "path is outside the workspace".into(),
            ),
            Self::Missing => (StatusCode::NOT_FOUND, "no such directory".into()),
            Self::NotADirectory => (StatusCode::CONFLICT, "not a directory".into()),
            Self::Io(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        };
        (status, reason).into_response()
    }
}

/// `POST /control/list {path}`: the directory's entries, at most [`MAX_ENTRIES`]. `400` for a path
/// outside the workspace, `404` when nothing is there, `409` when it is not a directory.
async fn list(
    State(relay): State<Arc<Relay>>,
    headers: HeaderMap,
    Json(req): Json<ListRequest>,
) -> Response {
    if !authorized(&relay, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let listed = tokio::task::spawn_blocking(move || {
        let (roots, path) = relay.handshake().read_scope(&req.path);
        list_dir(&roots, path)
    });
    match listed.await {
        Ok(Ok(listing)) => Json(listing).into_response(),
        Ok(Err(e)) => e.into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// The listing of `path`, confined to `roots` as [`confine_any`] confines it.
fn list_dir(roots: &[PathBuf], path: &str) -> Result<Listing, ListError> {
    let real = confine_any(roots, path).ok_or(ListError::Outside)?;
    let names = sorted_names(&real)?;
    let listed = Listed {
        roots,
        requested: Path::new(path),
        real,
    };
    let entries = names
        .iter()
        .take(MAX_ENTRIES)
        .filter_map(|name| listed.entry(&name.name))
        .collect();
    Ok(Listing {
        entries,
        truncated: names.len() > MAX_ENTRIES,
    })
}

/// A name in a directory, and whether `read_dir` saw a directory there (no `stat` needed).
struct Name {
    is_dir: bool,
    name: OsString,
}

/// The names in `dir`, directories first, then by name; at most [`MAX_SCANNED`] of them.
fn sorted_names(dir: &Path) -> Result<Vec<Name>, ListError> {
    match std::fs::metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(ListError::NotADirectory),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(ListError::Missing),
        Err(e) => return Err(ListError::Io(e)),
    }
    let mut names: Vec<Name> = std::fs::read_dir(dir)
        .map_err(ListError::Io)?
        .filter_map(Result::ok)
        .take(MAX_SCANNED)
        .map(|entry| Name {
            is_dir: entry.file_type().is_ok_and(|t| t.is_dir()),
            name: entry.file_name(),
        })
        .collect();
    names.sort_unstable_by(|a, b| (!a.is_dir, &a.name).cmp(&(!b.is_dir, &b.name)));
    Ok(names)
}

/// The directory being listed: where it really is, and how the request named it.
struct Listed<'a> {
    roots: &'a [PathBuf],
    requested: &'a Path,
    real: PathBuf,
}

impl Listed<'_> {
    /// The entry `name`; `None` when it is gone since the directory was read.
    fn entry(&self, name: &OsStr) -> Option<Entry> {
        let meta = std::fs::symlink_metadata(self.real.join(name)).ok()?;
        Some(Entry {
            name: name.to_string_lossy().into_owned(),
            kind: self.kind(name, &meta),
            modified: modified_millis(&meta),
        })
    }

    fn kind(&self, name: &OsStr, meta: &Metadata) -> Kind {
        let file_type = meta.file_type();
        if file_type.is_file() {
            Kind::File { size: meta.len() }
        } else if file_type.is_dir() {
            Kind::Dir
        } else if file_type.is_symlink() {
            Kind::Symlink {
                target_inside: self.follows(name),
            }
        } else {
            Kind::Other
        }
    }

    /// Whether a read of the link `name`, named as the request named its directory, would be
    /// followed: the same check `/control/file` makes.
    fn follows(&self, name: &OsStr) -> bool {
        self.requested
            .join(name)
            .to_str()
            .is_some_and(|path| confine_any(self.roots, path).is_some())
    }
}

fn modified_millis(meta: &Metadata) -> Option<u64> {
    let since_epoch = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(since_epoch.as_millis()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A canonical temporary workspace (macOS's temp folder is behind a symlink).
    fn workspace() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().canonicalize().unwrap();
        (dir, mount)
    }

    fn names(listing: &Listing) -> Vec<&str> {
        listing.entries.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn directories_come_first_then_names_in_order() {
        let (_dir, mount) = workspace();
        std::fs::write(mount.join("b.rs"), "b").unwrap();
        std::fs::write(mount.join("A.md"), "a").unwrap();
        std::fs::create_dir(mount.join("src")).unwrap();
        std::fs::create_dir(mount.join(".git")).unwrap();
        let listing = list_dir(std::slice::from_ref(&mount), "").unwrap();
        assert_eq!(names(&listing), [".git", "src", "A.md", "b.rs"]);
        assert!(!listing.truncated);
    }

    #[test]
    fn entries_carry_their_kind_size_and_time() {
        let (_dir, mount) = workspace();
        std::fs::create_dir(mount.join("src")).unwrap();
        std::fs::write(mount.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::create_dir(mount.join("src/bin")).unwrap();
        let listing = list_dir(std::slice::from_ref(&mount), "src").unwrap();
        let [bin, main] = listing.entries.as_slice() else {
            panic!("two entries: {listing:?}");
        };
        assert_eq!((bin.name.as_str(), &bin.kind), ("bin", &Kind::Dir));
        assert_eq!(main.kind, Kind::File { size: 13 });
        assert!(main.modified.is_some_and(|ms| ms > 1_600_000_000_000));
    }

    #[test]
    fn an_entry_is_json_with_its_kind_beside_its_name() {
        let entry = Entry {
            name: "a.rs".into(),
            kind: Kind::File { size: 3 },
            modified: Some(1),
        };
        assert_eq!(
            serde_json::to_value(&entry).unwrap(),
            serde_json::json!({"name": "a.rs", "kind": "file", "size": 3, "modified": 1})
        );
        let link = Entry {
            name: "l".into(),
            kind: Kind::Symlink {
                target_inside: false,
            },
            modified: None,
        };
        assert_eq!(
            serde_json::to_value(&link).unwrap(),
            serde_json::json!({"name": "l", "kind": "symlink", "target_inside": false})
        );
        let dir = Entry {
            name: "d".into(),
            kind: Kind::Dir,
            modified: None,
        };
        assert_eq!(
            serde_json::to_value(&dir).unwrap(),
            serde_json::json!({"name": "d", "kind": "dir"})
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_says_whether_it_leads_inside_the_workspace() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "s").unwrap();
        let (_dir, mount) = workspace();
        std::fs::create_dir(mount.join("src")).unwrap();
        std::fs::write(mount.join("src/a.rs"), "a").unwrap();
        let link = |target: &Path, name: &str| {
            std::os::unix::fs::symlink(target, mount.join("src").join(name)).unwrap();
        };
        link(&mount.join("src/a.rs"), "inside");
        link(&outside.path().join("secret"), "outside");
        link(&mount.join("src/none"), "dangling");
        link(&mount, "root");

        for requested in ["src".to_owned(), mount.join("src").display().to_string()] {
            let listing = list_dir(std::slice::from_ref(&mount), &requested).unwrap();
            let leads = |name: &str| {
                let entry = listing.entries.iter().find(|e| e.name == name).unwrap();
                match entry.kind {
                    Kind::Symlink { target_inside } => target_inside,
                    ref other => panic!("{name} is a symlink, not {other:?}"),
                }
            };
            assert!(leads("inside"), "{requested}");
            assert!(leads("root"), "{requested}");
            assert!(!leads("outside"), "{requested}");
            assert!(!leads("dangling"), "{requested}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_reached_through_a_symlink_out_of_the_workspace_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        let (_dir, mount) = workspace();
        std::os::unix::fs::symlink(outside.path(), mount.join("out")).unwrap();
        let refused = list_dir(std::slice::from_ref(&mount), "out");
        assert!(matches!(refused, Err(ListError::Outside)), "{refused:?}");
    }

    #[test]
    fn a_path_that_climbs_out_or_lies_elsewhere_is_refused() {
        let (_dir, mount) = workspace();
        std::fs::create_dir(mount.join("src")).unwrap();
        let roots = std::slice::from_ref(&mount);
        for path in ["..", "src/../..", "src/..", "/etc"] {
            let refused = list_dir(roots, path);
            assert!(matches!(refused, Err(ListError::Outside)), "{path}");
        }
    }

    #[test]
    fn a_missing_path_or_a_file_is_not_listed() {
        let (_dir, mount) = workspace();
        std::fs::write(mount.join("a.rs"), "a").unwrap();
        let roots = std::slice::from_ref(&mount);
        assert!(matches!(list_dir(roots, "none"), Err(ListError::Missing)));
        assert!(matches!(
            list_dir(roots, "a.rs"),
            Err(ListError::NotADirectory)
        ));
    }

    #[test]
    fn a_directory_past_the_cap_is_truncated_and_keeps_its_directories() {
        let (_dir, mount) = workspace();
        for i in 0..=MAX_ENTRIES {
            std::fs::write(mount.join(format!("f{i:05}")), "").unwrap();
        }
        std::fs::create_dir(mount.join("zz-dir")).unwrap();
        let listing = list_dir(std::slice::from_ref(&mount), "").unwrap();
        assert!(listing.truncated);
        assert_eq!(listing.entries.len(), MAX_ENTRIES);
        assert_eq!(listing.entries[0].name, "zz-dir", "directories first");
        assert_eq!(listing.entries[1].name, "f00000");
    }
}
