//! In-process tests of the Files panel's routes: `/control/list`, `/control/file` with
//! `/control/write-file` editing against a file's version, and `/control/file-raw`.

mod common;

use std::net::SocketAddr;
use std::path::PathBuf;

use common::http;
use harness_shim::handshake::Mode;
use harness_shim::server::{Config, run};
use serde_json::{Value, json};
use tokio::sync::oneshot;

/// A handshake shim (no bearer until configured) serving a fresh workspace.
async fn shim() -> (SocketAddr, tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().canonicalize().unwrap();
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        buffer_lines: 100,
        argv: None,
        token: None,
        workspace: None,
        workspace_mount: mount.clone(),
        reserved_ports: vec![],
        own_ports_only: false,
        files: vec![],
        mode: Mode::Handshake,
    };
    let (tx, rx) = oneshot::channel();
    tokio::spawn(run(config, Some(tx)));
    (rx.await.unwrap(), dir, mount)
}

async fn post(addr: SocketAddr, path: &str, body: Value) -> (u16, Value) {
    http(addr, "POST", path, None, &body.to_string()).await
}

async fn version_of(addr: SocketAddr, path: &str) -> String {
    let (code, read) = post(addr, "/control/file", json!({ "path": path })).await;
    assert_eq!(code, 200);
    assert_eq!(read["state"], "text", "{read}");
    read["version"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn list_answers_a_directorys_entries_and_refuses_what_it_cannot_list() {
    let (addr, _dir, mount) = shim().await;
    std::fs::create_dir(mount.join("src")).unwrap();
    std::fs::write(mount.join("README.md"), "hi").unwrap();

    let (code, listing) = post(addr, "/control/list", json!({ "path": "" })).await;
    assert_eq!(code, 200);
    assert_eq!(listing["truncated"], false);
    let entries = listing["entries"].as_array().unwrap();
    assert_eq!(entries[0]["name"], "src");
    assert_eq!(entries[0]["kind"], "dir");
    assert_eq!(entries[1]["name"], "README.md");
    assert_eq!(entries[1]["kind"], "file");
    assert_eq!(entries[1]["size"], 2);
    assert!(entries[1]["modified"].is_u64());

    let (code, _) = post(addr, "/control/list", json!({})).await;
    assert_eq!(code, 200, "no path is the workspace");
    let (code, _) = post(addr, "/control/list", json!({ "path": "../" })).await;
    assert_eq!(code, 400);
    let (code, _) = post(addr, "/control/list", json!({ "path": "none" })).await;
    assert_eq!(code, 404);
    let (code, _) = post(addr, "/control/list", json!({ "path": "README.md" })).await;
    assert_eq!(code, 409);
}

#[tokio::test]
async fn a_write_against_the_version_read_lands_and_one_against_a_stale_version_is_refused() {
    let (addr, _dir, mount) = shim().await;
    std::fs::write(mount.join("a.txt"), "one\n").unwrap();
    let read = version_of(addr, "a.txt").await;

    let edit = json!({ "path": "a.txt", "content": "two\n", "if_version": read });
    let (code, written) = post(addr, "/control/write-file", edit.clone()).await;
    assert_eq!(code, 200);
    let now = version_of(addr, "a.txt").await;
    assert_eq!(written["version"], now.as_str());
    assert_ne!(now, read);

    // The same edit again names the version it was made against, which the file is no longer at.
    let (code, refused) = post(addr, "/control/write-file", edit).await;
    assert_eq!(code, 409);
    assert_eq!(refused["error"], "version_mismatch");
    assert_eq!(refused["current_version"], now.as_str());
    assert_eq!(
        std::fs::read_to_string(mount.join("a.txt")).unwrap(),
        "two\n"
    );
}

#[tokio::test]
async fn an_empty_if_version_only_creates() {
    let (addr, _dir, mount) = shim().await;
    let create = json!({ "path": "new/b.txt", "content": "fresh", "if_version": "" });
    let (code, created) = post(addr, "/control/write-file", create.clone()).await;
    assert_eq!(code, 200);
    assert_eq!(
        created["version"],
        version_of(addr, "new/b.txt").await.as_str()
    );

    let (code, refused) = post(addr, "/control/write-file", create).await;
    assert_eq!(code, 409);
    assert_eq!(refused["current_version"], created["version"]);
    assert_eq!(
        std::fs::read_to_string(mount.join("new/b.txt")).unwrap(),
        "fresh"
    );
}

/// The agent's `fs/write_text_file` names no version: its write lands whatever is there, `204`.
#[tokio::test]
async fn a_write_without_if_version_overwrites_as_before() {
    let (addr, _dir, mount) = shim().await;
    std::fs::write(mount.join("a.txt"), "one\n").unwrap();
    let write = json!({ "path": "a.txt", "content": "agent's\n" });
    let (code, body) = post(addr, "/control/write-file", write).await;
    assert_eq!((code, body), (204, Value::Null));
    assert_eq!(
        std::fs::read_to_string(mount.join("a.txt")).unwrap(),
        "agent's\n"
    );
}

/// One `POST` answered with raw bytes: the status, the head (lowercased) and the body as sent.
async fn post_raw(addr: SocketAddr, path: &str, body: Value) -> (u16, String, Vec<u8>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body = body.to_string();
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: shim\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    tokio::time::timeout(common::DEADLINE, stream.read_to_end(&mut raw))
        .await
        .unwrap()
        .unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a head");
    let head = String::from_utf8_lossy(&raw[..split]).to_lowercase();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, head, raw[split + 4..].to_vec())
}

#[tokio::test]
async fn file_raw_sends_a_files_bytes_as_they_are() {
    let (addr, _dir, mount) = shim().await;
    let bytes: Vec<u8> = (0..=255u8).cycle().take(200_000).collect();
    std::fs::create_dir(mount.join("out")).unwrap();
    std::fs::write(mount.join("out/blob.bin"), &bytes).unwrap();

    let (code, head, body) =
        post_raw(addr, "/control/file-raw", json!({ "path": "out/blob.bin" })).await;
    assert_eq!(code, 200);
    assert!(
        head.contains("content-type: application/octet-stream"),
        "{head}"
    );
    assert!(head.contains("content-length: 200000"), "{head}");
    assert_eq!(body, bytes);

    let absolute = mount.join("out/blob.bin").display().to_string();
    let (code, _, body) = post_raw(addr, "/control/file-raw", json!({ "path": absolute })).await;
    assert_eq!(
        (code, body.len()),
        (200, bytes.len()),
        "an absolute path in it"
    );
}

#[tokio::test]
async fn file_raw_refuses_what_is_not_a_file_in_the_workspace() {
    let (addr, _dir, mount) = shim().await;
    std::fs::create_dir(mount.join("src")).unwrap();
    for (path, want) in [
        ("../etc/passwd", 400),
        ("/etc/passwd", 400),
        ("none", 404),
        ("src", 409),
    ] {
        let (code, _, _) = post_raw(addr, "/control/file-raw", json!({ "path": path })).await;
        assert_eq!(code, want, "{path}");
    }
}

/// A file past axum's default 2 MiB request limit, and under the shim's 8 MiB cap, is written;
/// one past the cap is refused.
#[tokio::test]
async fn write_file_takes_a_file_up_to_its_cap() {
    let (addr, _dir, mount) = shim().await;
    let big = "line of text\n".repeat(3 * 1024 * 1024 / 13);
    let create = json!({ "path": "big.txt", "content": big, "if_version": "" });
    let (code, _) = post(addr, "/control/write-file", create).await;
    assert_eq!(code, 200);
    assert_eq!(
        std::fs::read_to_string(mount.join("big.txt"))
            .unwrap()
            .len(),
        big.len()
    );

    let too_big = "x".repeat(8 * 1024 * 1024 + 1);
    let create = json!({ "path": "huge.txt", "content": too_big, "if_version": "" });
    let (code, _) = post(addr, "/control/write-file", create).await;
    assert_eq!(code, 413);
    assert!(!mount.join("huge.txt").exists());
}
