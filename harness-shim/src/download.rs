//! One file's bytes as they are, for the Files panel's download: `POST /control/file-raw {path}`.
//!
//! The path is confined as `/control/file` confines it ([`confine_any`]): relative is the
//! workspace's, `..` is refused, and so is a symlink that leads out. `home/...` is the harness's
//! `HOME`, wherever that is ([`read_scope`](crate::handshake::Handshake::read_scope)). The bytes are streamed, never
//! held whole, up to [`RAW_CAP`]. The size is read from the opened file and the answer stops there,
//! so a file that grows while it is sent is cut at the length the answer announced.

use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use futures::Stream;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::inspect::confine_any;
use crate::server::{Relay, authorized};

/// Largest file `/control/file-raw` sends, in bytes.
const RAW_CAP: u64 = 100 * 1024 * 1024;
/// Bytes read from the file for each chunk of the answer.
const CHUNK_BYTES: usize = 64 * 1024;

pub(crate) fn routes() -> Router<Arc<Relay>> {
    Router::new().route("/control/file-raw", post(read_raw))
}

#[derive(Deserialize)]
struct RawRequest {
    path: String,
}

/// What is at a path, opened to be sent when it is a file the cap allows.
enum Opened {
    File { file: tokio::fs::File, size: u64 },
    Missing,
    NotAFile,
    TooLarge { size: u64 },
}

/// `POST /control/file-raw {path}`: the file's bytes, `application/octet-stream` with its length.
/// `400` for a path outside the workspace, `404` when nothing is there, `409` when it is not a
/// file, `413` past [`RAW_CAP`].
async fn read_raw(
    State(relay): State<Arc<Relay>>,
    headers: HeaderMap,
    Json(req): Json<RawRequest>,
) -> Response {
    if !authorized(&relay, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let (roots, path) = relay.handshake().read_scope(&req.path);
    let Some(path) = confine_any(&roots, path) else {
        return (StatusCode::BAD_REQUEST, "path is outside the workspace").into_response();
    };
    match open(&path).await {
        Ok(Opened::File { file, size }) => send(file, size),
        Ok(Opened::Missing) => (StatusCode::NOT_FOUND, "no such file").into_response(),
        Ok(Opened::NotAFile) => (StatusCode::CONFLICT, "not a file").into_response(),
        Ok(Opened::TooLarge { size }) => (
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("file is too large ({size} bytes)"),
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// `path` opened for reading. It is looked at before it is opened, since opening a FIFO would
/// wait for a writer, and its size is taken from the open file.
async fn open(path: &Path) -> std::io::Result<Opened> {
    match tokio::fs::metadata(path).await {
        Ok(meta) if !meta.is_file() => return Ok(Opened::NotAFile),
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Opened::Missing),
        Err(e) => return Err(e),
    }
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Opened::Missing),
        Err(e) => return Err(e),
    };
    let meta = file.metadata().await?;
    Ok(if !meta.is_file() {
        Opened::NotAFile
    } else if meta.len() > RAW_CAP {
        Opened::TooLarge { size: meta.len() }
    } else {
        Opened::File {
            file,
            size: meta.len(),
        }
    })
}

/// The answer carrying the first `size` bytes of `file`.
fn send(file: tokio::fs::File, size: u64) -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            ),
            (header::CONTENT_LENGTH, HeaderValue::from(size)),
        ],
        Body::from_stream(chunks(file.take(size))),
    )
        .into_response()
}

/// `reader`'s bytes, a chunk of at most [`CHUNK_BYTES`] at a time.
fn chunks(
    reader: impl AsyncRead + Unpin + Send + 'static,
) -> impl Stream<Item = std::io::Result<Vec<u8>>> + Send + 'static {
    futures::stream::try_unfold(reader, |mut reader| async move {
        let mut chunk = vec![0; CHUNK_BYTES];
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            return Ok(None);
        }
        chunk.truncate(read);
        Ok(Some((chunk, reader)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::TryStreamExt;

    #[tokio::test]
    async fn a_file_opens_with_its_size_and_anything_else_says_what_it_is() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.bin"), [0u8, 1, 2]).unwrap();
        assert!(matches!(
            open(&dir.path().join("a.bin")).await.unwrap(),
            Opened::File { size: 3, .. }
        ));
        assert!(matches!(
            open(&dir.path().join("none")).await.unwrap(),
            Opened::Missing
        ));
        assert!(matches!(open(dir.path()).await.unwrap(), Opened::NotAFile));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_fifo_is_not_a_file_and_is_not_waited_on() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo runs");
        assert!(made.success());
        let opened = tokio::time::timeout(std::time::Duration::from_secs(5), open(&fifo))
            .await
            .expect("not left waiting for a writer");
        assert!(matches!(opened.unwrap(), Opened::NotAFile));
    }

    #[tokio::test]
    async fn the_bytes_come_in_chunks_and_stop_at_the_size_announced() {
        let bytes: Vec<u8> = (0..CHUNK_BYTES * 2 + 10).map(|i| i as u8).collect();
        let whole: Vec<Vec<u8>> = chunks(std::io::Cursor::new(bytes.clone()))
            .try_collect()
            .await
            .unwrap();
        assert_eq!(whole.len(), 3);
        assert_eq!(whole.concat(), bytes);

        let cut: Vec<Vec<u8>> = chunks(std::io::Cursor::new(bytes.clone()).take(5))
            .try_collect()
            .await
            .unwrap();
        assert_eq!(cut.concat(), bytes[..5]);
    }
}
