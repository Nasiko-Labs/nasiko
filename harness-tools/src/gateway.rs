//! `ws_fetch` / `ws_save`: move files between the local [`Workspace`] and the user's shared
//! workspace (object storage) through the MCP gateway's workspace tools (`read_file`,
//! `save_file`). Request building and result parsing are pure; only [`Gateway::call`] does IO.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use rig::completion::ToolDefinition;
use rig::tool::Tool;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{ToolError, Workspace};

/// Where and how to reach the MCP gateway (`MCP_GATEWAY_URL` + `MCP_GATEWAY_TOKEN`).
#[derive(Debug, Clone)]
pub struct Gateway {
    pub url: String,
    pub token: String,
    /// W3C `traceparent` of the current flow; the gateway resolves the user from it.
    pub traceparent: Option<String>,
    http: reqwest::Client,
}

impl Gateway {
    pub fn new(
        url: impl Into<String>,
        token: impl Into<String>,
        traceparent: Option<String>,
    ) -> Self {
        Self {
            url: url.into(),
            token: token.into(),
            traceparent,
            http: reqwest::Client::new(),
        }
    }

    /// From `MCP_GATEWAY_URL` / `MCP_GATEWAY_TOKEN`; `None` when either is unset or empty.
    pub fn from_env(traceparent: Option<String>) -> Option<Self> {
        let url = std::env::var("MCP_GATEWAY_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())?;
        let token = std::env::var("MCP_GATEWAY_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty())?;
        Some(Self::new(url, token, traceparent))
    }

    async fn call_raw(&self, tool: &str, args: Value) -> Result<Value, ToolError> {
        let mut req = self
            .http
            .post(&self.url)
            .bearer_auth(&self.token)
            .json(&rpc_request(tool, args));
        if let Some(tp) = &self.traceparent {
            req = req.header("traceparent", tp);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| ToolError::Gateway(e.to_string()))?;
        let status = resp.status();
        resp.json()
            .await
            .map_err(|e| ToolError::Gateway(format!("HTTP {status}: {e}")))
    }

    async fn call(&self, tool: &str, args: Value) -> Result<String, ToolError> {
        let body = self.call_raw(tool, args).await?;
        parse_result(&body)
    }

    async fn download(&self, url: &str) -> Result<Vec<u8>, ToolError> {
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| ToolError::Gateway(format!("download failed: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(ToolError::Gateway(format!("download HTTP {status}")));
        }
        resp.bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| ToolError::Gateway(format!("download body: {e}")))
    }

    async fn fetch_bytes(&self, remote: &str) -> Result<Vec<u8>, ToolError> {
        let body = self.call_raw("read_file", json!({"path": remote})).await?;
        match parse_fetch_result(&body)? {
            FetchedContent::Bytes(bytes) => Ok(bytes),
            FetchedContent::DownloadUrl(url) => self.download(&url).await,
            FetchedContent::NeedsDownloadUrl => {
                let url_body = self
                    .call_raw("get_download_url", json!({"path": remote}))
                    .await?;
                let url = parse_download_url(&url_body)?;
                self.download(&url).await
            }
        }
    }
}

/// Decoded payload from a workspace `read_file` response.
#[derive(Debug, PartialEq, Eq)]
pub enum FetchedContent {
    Bytes(Vec<u8>),
    DownloadUrl(String),
    NeedsDownloadUrl,
}

/// Build `save_file` MCP arguments: UTF-8 text when valid, base64 otherwise.
pub fn build_save_args(remote: &str, bytes: &[u8]) -> Value {
    match std::str::from_utf8(bytes) {
        Ok(text) => json!({"path": remote, "content": text}),
        Err(_) => json!({"path": remote, "content": B64.encode(bytes), "encoding": "base64"}),
    }
}

fn check_rpc_error(body: &Value) -> Result<&Value, ToolError> {
    if let Some(err) = body.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("gateway error");
        return Err(ToolError::Gateway(msg.to_string()));
    }
    let result = body
        .get("result")
        .ok_or_else(|| ToolError::Gateway("response has no result".into()))?;
    if result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let text = joined_text(result);
        return Err(ToolError::Gateway(if text.is_empty() {
            "tool error".into()
        } else {
            text
        }));
    }
    Ok(result)
}

fn joined_text(result: &Value) -> String {
    result
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// Parse a `read_file` response into raw bytes or a download-URL indirection.
pub fn parse_fetch_result(body: &Value) -> Result<FetchedContent, ToolError> {
    let result = check_rpc_error(body)?;
    if let Some(structured) = result.get("structuredContent") {
        if let Some(c) = structured.get("content").and_then(Value::as_str) {
            return Ok(FetchedContent::Bytes(c.as_bytes().to_vec()));
        }
        if let Some(url) = structured.get("url").and_then(Value::as_str) {
            return Ok(FetchedContent::DownloadUrl(url.to_string()));
        }
        if structured
            .get("reference")
            .and_then(Value::as_str)
            .is_some()
        {
            return Ok(FetchedContent::NeedsDownloadUrl);
        }
    }
    if let Some(blocks) = result.get("content").and_then(Value::as_array) {
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("image")
                && let Some(data) = block.get("data").and_then(Value::as_str)
            {
                let bytes = B64
                    .decode(data)
                    .map_err(|e| ToolError::Gateway(format!("invalid base64 image: {e}")))?;
                return Ok(FetchedContent::Bytes(bytes));
            }
        }
    }
    Ok(FetchedContent::Bytes(joined_text(result).into_bytes()))
}

/// Extract `structuredContent.url` from a `get_download_url` response.
pub fn parse_download_url(body: &Value) -> Result<String, ToolError> {
    let result = check_rpc_error(body)?;
    result
        .get("structuredContent")
        .and_then(|s| s.get("url"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| ToolError::Gateway("get_download_url response missing url".into()))
}

/// JSON-RPC `tools/call` body.
pub fn rpc_request(tool: &str, args: Value) -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":tool,"arguments":args}})
}

/// Text of a `tools/call` response; JSON-RPC errors and `isError` results become errors.
/// Prefers `structuredContent.content` (raw file text) over the joined text blocks.
pub fn parse_result(body: &Value) -> Result<String, ToolError> {
    if let Some(err) = body.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("gateway error");
        return Err(ToolError::Gateway(msg.to_string()));
    }
    let result = body
        .get("result")
        .ok_or_else(|| ToolError::Gateway("response has no result".into()))?;
    let text: String = result
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    if result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err(ToolError::Gateway(if text.is_empty() {
            "tool error".into()
        } else {
            text
        }));
    }
    if let Some(c) = result
        .get("structuredContent")
        .and_then(|s| s.get("content"))
        .and_then(Value::as_str)
    {
        return Ok(c.to_string());
    }
    Ok(text)
}

/// Fetches a shared-workspace file into the local workspace.
#[derive(Debug, Clone)]
pub struct WsFetchTool {
    ws: Workspace,
    gw: Gateway,
}

/// Saves a local workspace file to the shared workspace.
#[derive(Debug, Clone)]
pub struct WsSaveTool {
    ws: Workspace,
    gw: Gateway,
}

impl WsFetchTool {
    pub fn new(ws: Workspace, gw: Gateway) -> Self {
        Self { ws, gw }
    }
}
impl WsSaveTool {
    pub fn new(ws: Workspace, gw: Gateway) -> Self {
        Self { ws, gw }
    }
}

/// One entry in a batch `ws_fetch` call: either a bare remote path (saved to the same local path)
/// or an explicit `{ remote, local }` pair.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum WsFetchItem {
    Path(String),
    Pair {
        remote: String,
        #[serde(default)]
        local: Option<String>,
    },
}

/// One entry in a batch `ws_save` call: either a bare local path (uploaded to the same remote path)
/// or an explicit `{ local, remote }` pair.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum WsSaveItem {
    Path(String),
    Pair {
        local: String,
        #[serde(default)]
        remote: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
pub struct WsFetchArgs {
    /// Path in the shared user workspace (single-file mode).
    #[serde(default)]
    pub remote: Option<String>,
    /// Local destination; defaults to `remote` (single-file mode).
    #[serde(default)]
    pub local: Option<String>,
    /// Batch of files to fetch in one call (strings or `{remote, local}` objects).
    #[serde(default)]
    pub files: Option<Vec<WsFetchItem>>,
}

#[derive(Debug, Deserialize)]
pub struct WsSaveArgs {
    /// Local file to upload (single-file mode).
    #[serde(default)]
    pub local: Option<String>,
    /// Destination in the shared workspace; defaults to `local` (single-file mode).
    #[serde(default)]
    pub remote: Option<String>,
    /// Batch of files to upload in one call (strings or `{local, remote}` objects).
    #[serde(default)]
    pub files: Option<Vec<WsSaveItem>>,
}

/// Normalize single or batch `ws_fetch` arguments into `(remote, local)` pairs.
pub fn resolve_fetch_items(a: WsFetchArgs) -> Result<Vec<(String, String)>, ToolError> {
    if let Some(files) = a.files {
        if files.is_empty() {
            return Err(ToolError::Gateway(
                "ws_fetch `files` must not be empty".into(),
            ));
        }
        return Ok(files
            .into_iter()
            .map(|item| match item {
                WsFetchItem::Path(p) => (p.clone(), p),
                WsFetchItem::Pair { remote, local } => {
                    let loc = local.unwrap_or_else(|| remote.clone());
                    (remote, loc)
                }
            })
            .collect());
    }
    let remote = a
        .remote
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| ToolError::Gateway("ws_fetch requires `remote` or `files`".into()))?;
    let local = a.local.unwrap_or_else(|| remote.clone());
    Ok(vec![(remote, local)])
}

/// Normalize single or batch `ws_save` arguments into `(local, remote)` pairs.
pub fn resolve_save_items(a: WsSaveArgs) -> Result<Vec<(String, String)>, ToolError> {
    if let Some(files) = a.files {
        if files.is_empty() {
            return Err(ToolError::Gateway(
                "ws_save `files` must not be empty".into(),
            ));
        }
        return Ok(files
            .into_iter()
            .map(|item| match item {
                WsSaveItem::Path(p) => (p.clone(), p),
                WsSaveItem::Pair { local, remote } => {
                    let rem = remote.unwrap_or_else(|| local.clone());
                    (local, rem)
                }
            })
            .collect());
    }
    let local = a
        .local
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| ToolError::Gateway("ws_save requires `local` or `files`".into()))?;
    let remote = a.remote.unwrap_or_else(|| local.clone());
    Ok(vec![(local, remote)])
}

impl Tool for WsFetchTool {
    const NAME: &'static str = "ws_fetch";
    type Error = ToolError;
    type Args = WsFetchArgs;
    type Output = String;

    async fn definition(&self, _prompt: String) -> ToolDefinition {
        ToolDefinition {
            name: Self::NAME.into(),
            description:
                "Download one or more files (text or binary) from the user's shared workspace \
                (shared by all agents and the orchestrator) into the local workspace. Prefer \
                passing `files` to fetch multiple files in a single parallel call."
                    .into(),
            parameters: json!({"type":"object","properties":{
                "remote":{"type":"string","description":"single-file path in the shared workspace, e.g. runs/r1/in/svc_01.py"},
                "local":{"type":"string","description":"single-file local path (default: same as remote)"},
                "files":{"type":"array","description":"batch of files to fetch in parallel; each item is either a path string or {\"remote\": \"...\", \"local\": \"...\"}",
                    "items":{"oneOf":[
                        {"type":"string"},
                        {"type":"object","properties":{"remote":{"type":"string"},"local":{"type":"string"}},"required":["remote"]}
                    ]}}
            }}),
        }
    }

    async fn call(&self, a: Self::Args) -> Result<String, ToolError> {
        let items = resolve_fetch_items(a)?;
        // Validate all destination paths before issuing any network calls.
        let mut resolved = Vec::with_capacity(items.len());
        for (remote, local) in items {
            let dest = self.ws.resolve(&local)?;
            resolved.push((remote, dest));
        }

        let mut set = tokio::task::JoinSet::new();
        for (idx, (remote, dest)) in resolved.into_iter().enumerate() {
            let ws = self.ws.clone();
            let gw = self.gw.clone();
            set.spawn(async move {
                let bytes = gw.fetch_bytes(&remote).await?;
                if let Some(parent) = dest.parent() {
                    tokio::fs::create_dir_all(parent)
                        .await
                        .map_err(|e| ToolError::Io(e.to_string()))?;
                }
                tokio::fs::write(&dest, &bytes)
                    .await
                    .map_err(|e| ToolError::Io(e.to_string()))?;
                Ok::<(usize, String), ToolError>((
                    idx,
                    format!(
                        "fetched {remote} ({} bytes) to {}",
                        bytes.len(),
                        ws.relative(&dest)
                    ),
                ))
            });
        }

        let mut lines = Vec::new();
        while let Some(res) = set.join_next().await {
            let (idx, line) = res.map_err(|e| ToolError::Io(e.to_string()))??;
            lines.push((idx, line));
        }
        lines.sort_by_key(|(idx, _)| *idx);
        Ok(lines
            .into_iter()
            .map(|(_, l)| l)
            .collect::<Vec<_>>()
            .join("\n"))
    }
}

impl Tool for WsSaveTool {
    const NAME: &'static str = "ws_save";
    type Error = ToolError;
    type Args = WsSaveArgs;
    type Output = String;

    async fn definition(&self, _prompt: String) -> ToolDefinition {
        ToolDefinition {
            name: Self::NAME.into(),
            description:
                "Upload one or more local files (text or binary) to the user's shared workspace so \
                the orchestrator and other agents can read them. Prefer passing `files` to upload \
                multiple files in a single parallel call."
                    .into(),
            parameters: json!({"type":"object","properties":{
                "local":{"type":"string","description":"single-file local path"},
                "remote":{"type":"string","description":"single-file shared-workspace path (default: same as local), e.g. runs/r1/out/svc_01.py"},
                "files":{"type":"array","description":"batch of files to upload in parallel; each item is either a path string or {\"local\": \"...\", \"remote\": \"...\"}",
                    "items":{"oneOf":[
                        {"type":"string"},
                        {"type":"object","properties":{"local":{"type":"string"},"remote":{"type":"string"}},"required":["local"]}
                    ]}}
            }}),
        }
    }

    async fn call(&self, a: Self::Args) -> Result<String, ToolError> {
        let items = resolve_save_items(a)?;
        // Validate all local paths before reading or uploading.
        let mut resolved = Vec::with_capacity(items.len());
        for (local, remote) in items {
            let src = self.ws.resolve(&local)?;
            resolved.push((local, src, remote));
        }

        let mut set = tokio::task::JoinSet::new();
        for (idx, (local, src, remote)) in resolved.into_iter().enumerate() {
            let gw = self.gw.clone();
            set.spawn(async move {
                let bytes = tokio::fs::read(&src)
                    .await
                    .map_err(|e| ToolError::Io(e.to_string()))?;
                let args = build_save_args(&remote, &bytes);
                let out = gw.call("save_file", args).await?;
                Ok::<(usize, String), ToolError>((
                    idx,
                    format!("saved {local} ({} bytes) to {remote}: {out}", bytes.len()),
                ))
            });
        }

        let mut lines = Vec::new();
        while let Some(res) = set.join_next().await {
            let (idx, line) = res.map_err(|e| ToolError::Io(e.to_string()))??;
            lines.push((idx, line));
        }
        lines.sort_by_key(|(idx, _)| *idx);
        Ok(lines
            .into_iter()
            .map(|(_, l)| l)
            .collect::<Vec<_>>()
            .join("\n"))
    }
}

/// Both tools, for a harness that has gateway credentials.
pub fn gateway_tools(ws: Workspace, gw: Gateway) -> Vec<Box<dyn rig::tool::ToolDyn>> {
    vec![
        Box::new(WsFetchTool::new(ws.clone(), gw.clone())),
        Box::new(WsSaveTool::new(ws, gw)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_is_tools_call() {
        let r = rpc_request("read_file", json!({"path":"a"}));
        assert_eq!(r["method"], "tools/call");
        assert_eq!(r["params"]["name"], "read_file");
        assert_eq!(r["params"]["arguments"]["path"], "a");
    }

    #[test]
    fn structured_content_wins() {
        let b = json!({"result":{"content":[{"type":"text","text":"summary"}],
            "structuredContent":{"content":"raw\n"}}});
        assert_eq!(parse_result(&b).unwrap(), "raw\n");
    }

    #[test]
    fn text_blocks_joined() {
        let b =
            json!({"result":{"content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]}});
        assert_eq!(parse_result(&b).unwrap(), "a\nb");
    }

    #[test]
    fn is_error_and_rpc_error_fail() {
        let e = json!({"result":{"isError":true,"content":[{"type":"text","text":"nope"}]}});
        assert!(parse_result(&e).unwrap_err().to_string().contains("nope"));
        let r = json!({"error":{"code":-32603,"message":"boom"}});
        assert!(parse_result(&r).unwrap_err().to_string().contains("boom"));
    }

    #[test]
    fn build_save_args_utf8_vs_binary() {
        let text = build_save_args("a.txt", b"hello\n");
        assert_eq!(text["path"], "a.txt");
        assert_eq!(text["content"], "hello\n");
        assert!(text.get("encoding").is_none());

        let raw: &[u8] = &[0x00, 0x01, 0xff, 0xfe];
        let bin = build_save_args("clip.mp4", raw);
        assert_eq!(bin["path"], "clip.mp4");
        assert_eq!(bin["encoding"], "base64");
        assert_eq!(B64.decode(bin["content"].as_str().unwrap()).unwrap(), raw);
    }

    #[test]
    fn parse_fetch_result_handles_text_image_url_and_reference() {
        let text = json!({"result":{"structuredContent":{"content":"abc"}}});
        assert_eq!(
            parse_fetch_result(&text).unwrap(),
            FetchedContent::Bytes(b"abc".to_vec())
        );

        let img_bytes = vec![0x89, 0x50, 0x4e, 0x47];
        let img = json!({"result":{"content":[
            {"type":"text","text":"image"},
            {"type":"image","data":B64.encode(&img_bytes),"mimeType":"image/png"}
        ],"structuredContent":{"path":"a.png","size":4,"mime":"image/png"}}});
        assert_eq!(
            parse_fetch_result(&img).unwrap(),
            FetchedContent::Bytes(img_bytes)
        );

        let url = json!({"result":{"structuredContent":{"url":"https://example.com/clip.mp4"}}});
        assert_eq!(
            parse_fetch_result(&url).unwrap(),
            FetchedContent::DownloadUrl("https://example.com/clip.mp4".into())
        );

        let reference = json!({"result":{"structuredContent":{"reference":"tok-123"}}});
        assert_eq!(
            parse_fetch_result(&reference).unwrap(),
            FetchedContent::NeedsDownloadUrl
        );

        let dl = json!({"result":{"structuredContent":{"path":"clip.mp4","url":"https://s3/x"}}});
        assert_eq!(parse_download_url(&dl).unwrap(), "https://s3/x");
    }

    #[test]
    fn resolve_fetch_items_single_and_batch() {
        let single: WsFetchArgs = serde_json::from_value(json!({"remote": "a/b.py"})).unwrap();
        assert_eq!(
            resolve_fetch_items(single).unwrap(),
            vec![("a/b.py".into(), "a/b.py".into())]
        );

        let batch: WsFetchArgs = serde_json::from_value(json!({
            "files": ["a.py", {"remote": "r/b.py", "local": "l/b.py"}, {"remote": "c.py"}]
        }))
        .unwrap();
        assert_eq!(
            resolve_fetch_items(batch).unwrap(),
            vec![
                ("a.py".into(), "a.py".into()),
                ("r/b.py".into(), "l/b.py".into()),
                ("c.py".into(), "c.py".into()),
            ]
        );

        let empty: WsFetchArgs = serde_json::from_value(json!({"files": []})).unwrap();
        assert!(resolve_fetch_items(empty).is_err());

        let missing: WsFetchArgs = serde_json::from_value(json!({})).unwrap();
        assert!(resolve_fetch_items(missing).is_err());
    }

    #[test]
    fn resolve_save_items_single_and_batch() {
        let single: WsSaveArgs =
            serde_json::from_value(json!({"local": "a.py", "remote": "out/a.py"})).unwrap();
        assert_eq!(
            resolve_save_items(single).unwrap(),
            vec![("a.py".into(), "out/a.py".into())]
        );

        let batch: WsSaveArgs = serde_json::from_value(json!({
            "files": ["a.py", {"local": "l/b.py", "remote": "r/b.py"}, {"local": "c.py"}]
        }))
        .unwrap();
        assert_eq!(
            resolve_save_items(batch).unwrap(),
            vec![
                ("a.py".into(), "a.py".into()),
                ("l/b.py".into(), "r/b.py".into()),
                ("c.py".into(), "c.py".into()),
            ]
        );

        let empty: WsSaveArgs = serde_json::from_value(json!({"files": []})).unwrap();
        assert!(resolve_save_items(empty).is_err());

        let missing: WsSaveArgs = serde_json::from_value(json!({})).unwrap();
        assert!(resolve_save_items(missing).is_err());
    }

    #[tokio::test]
    async fn fetch_rejects_escaping_local_path() {
        let d = tempfile::tempdir().unwrap();
        let t = WsFetchTool::new(
            Workspace::new(d.path()).unwrap(),
            Gateway::new("http://127.0.0.1:1", "t", None),
        );
        let e = t
            .call(WsFetchArgs {
                remote: Some("x".into()),
                local: Some("../x".into()),
                files: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(e, ToolError::OutsideWorkspace(_)));

        let e_batch = t
            .call(WsFetchArgs {
                remote: None,
                local: None,
                files: Some(vec![
                    WsFetchItem::Path("ok.py".into()),
                    WsFetchItem::Pair {
                        remote: "x".into(),
                        local: Some("../escape.py".into()),
                    },
                ]),
            })
            .await
            .unwrap_err();
        assert!(matches!(e_batch, ToolError::OutsideWorkspace(_)));
    }

    #[tokio::test]
    async fn save_missing_local_file_is_io_error() {
        let d = tempfile::tempdir().unwrap();
        let t = WsSaveTool::new(
            Workspace::new(d.path()).unwrap(),
            Gateway::new("http://127.0.0.1:1", "t", None),
        );
        let e = t
            .call(WsSaveArgs {
                local: Some("missing.py".into()),
                remote: None,
                files: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(e, ToolError::Io(_)));
    }
}
