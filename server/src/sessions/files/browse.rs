//! The Files panel's calls on a session sandbox's shim (`oss/harness-shim`): list a directory
//! (`POST /control/list`), read a file with its version (`POST /control/file`), save an edit
//! against that version (`POST /control/write-file` with `if_version`) and fetch a file's bytes
//! (`POST /control/file-raw`).
//!
//! The paths reaching here are already ones the server lets a user name (`sessions::routes`'s
//! `workspace` module). The shim confines them to the workspace and refuses what would leave it,
//! but hides nothing.

use std::time::Duration;

use reqwest::StatusCode;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::ShimFiles;

/// How long a listing or a read may take.
const READ_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a save may take: the shim hashes the file and writes at most 8 MiB.
const SAVE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a download may take, its bytes included (a request's timeout runs until its body has
/// been read): long enough for the shim's 100 MiB cap to reach a slow browser.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
/// Characters of a shim's refusal kept for the log.
const REFUSAL_EXCERPT_CHARS: usize = 200;

/// One directory's entries, directories first, as the shim lists them.
#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Listing {
    pub(crate) entries: Vec<Entry>,
    /// More entries are in the directory than the listing holds.
    pub(crate) truncated: bool,
}

/// One entry of a [`Listing`]: `kind` is `file`, `dir`, `symlink` or `other`; `size` is a file's,
/// `target_inside` a symlink's (whether a read through it is followed), `modified` the time it
/// last changed, in milliseconds since the Unix epoch.
#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Entry {
    pub(crate) name: String,
    pub(crate) kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) modified: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) target_inside: Option<bool>,
}

/// One file as the Files panel shows it.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum FileContent {
    /// `version`: what a save of an edit to this text names.
    Text {
        content: String,
        version: String,
    },
    Binary {
        size: u64,
    },
    TooLarge {
        size: u64,
    },
}

/// An edit to save. `version` is the one the content was edited against; `""` for a new file,
/// which the save only creates.
pub(crate) struct FileEdit<'a> {
    pub(crate) path: &'a str,
    pub(crate) content: &'a str,
    pub(crate) version: &'a str,
}

/// Why the shim did not do what the Files panel asked.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BrowseError {
    /// The shim refused the path: it leaves the workspace.
    BadPath,
    NotFound,
    /// A listing of something that is not a directory.
    NotADirectory,
    /// A download of something that is not a file.
    NotAFile,
    /// A save against a version the file is no longer at, which was left as it was.
    /// `current_version` is the one it is at (`""`: there is no file), `None` when what is there
    /// has none (a directory).
    Changed {
        current_version: Option<String>,
    },
    TooLarge,
    /// The sandbox runs a shim from before these endpoints (a sandbox resumed from an older image
    /// keeps it until it is created again).
    ShimOutdated,
    /// The sandbox could not be reached or answered something else: logged, never shown.
    Failed(String),
}

impl ShimFiles {
    /// The entries of the directory `path` (`""`: the workspace).
    pub(crate) async fn list(&self, path: &str) -> Result<Listing, BrowseError> {
        let resp = self
            .send("list", json!({ "path": path }), READ_TIMEOUT)
            .await?;
        parse(succeeded(resp, |_| BrowseError::NotADirectory).await?).await
    }

    /// The file `path`: its text and version, or why it has no text to show.
    pub(crate) async fn content(&self, path: &str) -> Result<FileContent, BrowseError> {
        let resp = self
            .send("file", json!({ "path": path }), READ_TIMEOUT)
            .await?;
        let read: ShimRead = parse(succeeded(resp, unexpected_conflict).await?).await?;
        read.into_content()
    }

    /// Write `edit` if the file is still at the version it names: the file's new version.
    pub(crate) async fn save(&self, edit: &FileEdit<'_>) -> Result<String, BrowseError> {
        let body =
            json!({ "path": edit.path, "content": edit.content, "if_version": edit.version });
        let resp = self.send("write-file", body, SAVE_TIMEOUT).await?;
        let saved: Saved = parse(succeeded(resp, changed).await?).await?;
        Ok(saved.version)
    }

    /// The shim's answer carrying the bytes of the file `path`, for the caller to stream on.
    pub(crate) async fn download(&self, path: &str) -> Result<reqwest::Response, BrowseError> {
        let resp = self
            .send("file-raw", json!({ "path": path }), DOWNLOAD_TIMEOUT)
            .await?;
        succeeded(resp, |_| BrowseError::NotAFile).await
    }

    async fn send(
        &self,
        path: &str,
        body: Value,
        timeout: Duration,
    ) -> Result<reqwest::Response, BrowseError> {
        self.request(path, timeout)
            .ok_or_else(|| BrowseError::Failed("the sandbox has no control address".into()))?
            .json(&body)
            .send()
            .await
            .map_err(|e| BrowseError::Failed(format!("the sandbox could not be reached: {e}")))
    }
}

/// `/control/file`'s answer.
#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum ShimRead {
    Text { text: String, version: String },
    Missing,
    Binary { size: u64 },
    TooLarge { size: u64 },
}

impl ShimRead {
    fn into_content(self) -> Result<FileContent, BrowseError> {
        match self {
            Self::Text { text, version } => Ok(FileContent::Text {
                content: text,
                version,
            }),
            Self::Missing => Err(BrowseError::NotFound),
            Self::Binary { size } => Ok(FileContent::Binary { size }),
            Self::TooLarge { size } => Ok(FileContent::TooLarge { size }),
        }
    }
}

/// `/control/write-file`'s answer to an edit it wrote.
#[derive(Deserialize)]
struct Saved {
    version: String,
}

/// `resp` when the shim did what was asked, else why not. What its `409` means depends on the
/// call, so `on_conflict` reads that one from the shim's body.
async fn succeeded(
    resp: reqwest::Response,
    on_conflict: impl FnOnce(&str) -> BrowseError,
) -> Result<reqwest::Response, BrowseError> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = resp.text().await.unwrap_or_default();
    Err(refusal(status, &body, on_conflict))
}

/// Why the shim answered `status` with `body`.
fn refusal(
    status: StatusCode,
    body: &str,
    on_conflict: impl FnOnce(&str) -> BrowseError,
) -> BrowseError {
    match status {
        StatusCode::BAD_REQUEST => BrowseError::BadPath,
        // A shim from before an endpoint answers its route with an empty 404; the shim's own
        // "nothing there" always says so.
        StatusCode::NOT_FOUND if body.trim().is_empty() => BrowseError::ShimOutdated,
        StatusCode::NOT_FOUND => BrowseError::NotFound,
        StatusCode::CONFLICT => on_conflict(body),
        StatusCode::PAYLOAD_TOO_LARGE => BrowseError::TooLarge,
        _ => failed(status, body),
    }
}

fn failed(status: StatusCode, body: &str) -> BrowseError {
    let excerpt: String = body.chars().take(REFUSAL_EXCERPT_CHARS).collect();
    BrowseError::Failed(format!("the sandbox answered {status}: {excerpt}"))
}

/// A save's `409`: the version the file is at now.
fn changed(body: &str) -> BrowseError {
    let current_version = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|answer| answer["current_version"].as_str().map(str::to_owned));
    BrowseError::Changed { current_version }
}

/// A `409` from a call that answers none.
fn unexpected_conflict(body: &str) -> BrowseError {
    failed(StatusCode::CONFLICT, body)
}

async fn parse<T: DeserializeOwned>(resp: reqwest::Response) -> Result<T, BrowseError> {
    resp.json()
        .await
        .map_err(|e| BrowseError::Failed(format!("the sandbox answered badly: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(status: StatusCode, body: &str) -> BrowseError {
        refusal(status, body, changed)
    }

    #[test]
    fn the_shims_refusals_say_why() {
        assert_eq!(
            refused(StatusCode::BAD_REQUEST, "path is outside the workspace"),
            BrowseError::BadPath
        );
        assert_eq!(
            refused(StatusCode::NOT_FOUND, "no such directory"),
            BrowseError::NotFound
        );
        assert_eq!(
            refused(StatusCode::PAYLOAD_TOO_LARGE, "file is too large"),
            BrowseError::TooLarge
        );
        assert!(matches!(
            refused(StatusCode::UNAUTHORIZED, ""),
            BrowseError::Failed(_)
        ));
    }

    #[test]
    fn an_empty_404_is_a_shim_without_the_endpoint_not_a_missing_file() {
        assert_eq!(
            refused(StatusCode::NOT_FOUND, ""),
            BrowseError::ShimOutdated
        );
    }

    #[test]
    fn a_saves_conflict_carries_the_version_the_file_is_at() {
        assert_eq!(
            refused(
                StatusCode::CONFLICT,
                r#"{"error":"version_mismatch","current_version":"abc"}"#
            ),
            BrowseError::Changed {
                current_version: Some("abc".into())
            }
        );
        assert_eq!(
            refused(
                StatusCode::CONFLICT,
                r#"{"error":"version_mismatch","current_version":null}"#
            ),
            BrowseError::Changed {
                current_version: None
            },
            "a directory is in the way"
        );
    }

    #[test]
    fn a_reads_answer_becomes_what_the_panel_shows() {
        let read = |answer: Value| {
            serde_json::from_value::<ShimRead>(answer)
                .unwrap()
                .into_content()
        };
        assert_eq!(
            read(json!({"state": "text", "text": "x", "version": "v1"})),
            Ok(FileContent::Text {
                content: "x".into(),
                version: "v1".into()
            })
        );
        assert_eq!(
            read(json!({"state": "missing"})),
            Err(BrowseError::NotFound)
        );
        assert_eq!(
            read(json!({"state": "too_large", "size": 9})),
            Ok(FileContent::TooLarge { size: 9 })
        );
        assert_eq!(
            serde_json::to_value(FileContent::Binary { size: 3 }).unwrap(),
            json!({"kind": "binary", "size": 3})
        );
    }
}
