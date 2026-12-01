//! Thin IO wrappers implementing `rig::tool::Tool`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rig::completion::ToolDefinition;
use rig::tool::Tool;
use serde::Deserialize;
use serde_json::json;

use crate::text::{OUTPUT_CAP, apply_edit, glob_to_regex, number_lines, truncate_output};
use crate::{ToolError, Workspace};

const DEFAULT_READ_LIMIT: usize = 2000;
const MAX_MATCHES: usize = 500;
const DEFAULT_BASH_TIMEOUT: u64 = 120;
const MAX_BASH_TIMEOUT: u64 = 600;

fn io_err(p: &Path, e: std::io::Error) -> ToolError {
    ToolError::Io(format!("{}: {e}", p.display()))
}

/// Recursively lists regular files under `dir` (sorted), skipping `.git` and not
/// following symlinks.
pub fn walk_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let p = e.path();
            if ft.is_dir() {
                if e.file_name() != ".git" {
                    stack.push(p);
                }
            } else if ft.is_file() {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

macro_rules! tool_struct {
    ($name:ident) => {
        #[derive(Debug, Clone)]
        pub struct $name {
            ws: Workspace,
        }
        impl $name {
            pub fn new(ws: Workspace) -> Self {
                Self { ws }
            }
        }
    };
}

tool_struct!(ReadFileTool);
tool_struct!(WriteFileTool);
tool_struct!(EditFileTool);
tool_struct!(GlobTool);
tool_struct!(GrepTool);
tool_struct!(BashTool);

fn def(name: &str, description: &str, parameters: serde_json::Value) -> ToolDefinition {
    ToolDefinition {
        name: name.into(),
        description: description.into(),
        parameters,
    }
}

// ─── read_file ────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct ReadFileArgs {
    pub path: String,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

impl Tool for ReadFileTool {
    const NAME: &'static str = "read_file";
    type Error = ToolError;
    type Args = ReadFileArgs;
    type Output = String;

    async fn definition(&self, _prompt: String) -> ToolDefinition {
        def(
            Self::NAME,
            "Read a text file in the workspace; returns numbered lines (offset is 1-based). Read each file once: do not re-read a file you just wrote or edited, its content is what you sent. For large files use offset/limit. When you need several files, request all the read_file calls in one response.",
            json!({"type":"object","properties":{
                "path":{"type":"string"},
                "offset":{"type":"integer","description":"1-based first line"},
                "limit":{"type":"integer","description":"max lines (default 2000)"}},
                "required":["path"]}),
        )
    }

    async fn call(&self, a: Self::Args) -> Result<String, ToolError> {
        let p = self.ws.resolve(&a.path)?;
        let bytes = tokio::fs::read(&p).await.map_err(|e| io_err(&p, e))?;
        let s = String::from_utf8_lossy(&bytes);
        let out = number_lines(
            &s,
            a.offset.unwrap_or(1),
            a.limit.unwrap_or(DEFAULT_READ_LIMIT),
        );
        Ok(truncate_output(&out, OUTPUT_CAP))
    }
}

// ─── write_file ───────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct WriteFileArgs {
    pub path: String,
    #[serde(default)]
    pub content: Option<String>,
}

/// Message returned when `write_file` arrives without `content` (output cut off).
pub(crate) fn missing_content_error(path: &str) -> ToolError {
    ToolError::Invalid(format!(
        "write_file for `{path}` had no `content`: your response was likely cut off by the output limit. Write a short skeleton of the file with write_file, then extend it with several edit_file calls. Do not retry the same full write."
    ))
}

impl Tool for WriteFileTool {
    const NAME: &'static str = "write_file";
    type Error = ToolError;
    type Args = WriteFileArgs;
    type Output = String;

    async fn definition(&self, _prompt: String) -> ToolDefinition {
        def(
            Self::NAME,
            "Create a NEW file (parent directories are created). Use only for files that do not exist yet, or when nearly the whole file changes. To change an existing file use edit_file instead: never rewrite a whole file to fix a few lines. Always pass the full content; keep files focused so the call is not cut off.",
            json!({"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},
                "required":["path","content"]}),
        )
    }

    async fn call(&self, a: Self::Args) -> Result<String, ToolError> {
        let Some(content) = a.content else {
            return Err(missing_content_error(&a.path));
        };
        let p = self.ws.resolve(&a.path)?;
        if let Some(parent) = p.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| io_err(parent, e))?;
        }
        tokio::fs::write(&p, &content)
            .await
            .map_err(|e| io_err(&p, e))?;
        Ok(format!(
            "wrote {} bytes to {}",
            content.len(),
            self.ws.relative(&p)
        ))
    }
}

// ─── edit_file ────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct EditFileArgs {
    pub path: String,
    pub old_string: String,
    pub new_string: String,
    #[serde(default)]
    pub replace_all: bool,
}

impl Tool for EditFileTool {
    const NAME: &'static str = "edit_file";
    type Error = ToolError;
    type Args = EditFileArgs;
    type Output = String;

    async fn definition(&self, _prompt: String) -> ToolDefinition {
        def(
            Self::NAME,
            "Change an existing file by replacing old_string with new_string. Use this for every modification to an existing file (bug fixes, filling stubs, adding functions). Keep old_string short but unique (a few lines of surrounding context); set replace_all to change every occurrence. Several independent edits can be requested in one response.",
            json!({"type":"object","properties":{
                "path":{"type":"string"},"old_string":{"type":"string"},
                "new_string":{"type":"string"},"replace_all":{"type":"boolean"}},
                "required":["path","old_string","new_string"]}),
        )
    }

    async fn call(&self, a: Self::Args) -> Result<String, ToolError> {
        let p = self.ws.resolve(&a.path)?;
        let content = tokio::fs::read_to_string(&p)
            .await
            .map_err(|e| io_err(&p, e))?;
        let (new, n) = apply_edit(&content, &a.old_string, &a.new_string, a.replace_all)?;
        tokio::fs::write(&p, new).await.map_err(|e| io_err(&p, e))?;
        Ok(format!(
            "edited {} ({n} replacement{})",
            self.ws.relative(&p),
            if n == 1 { "" } else { "s" }
        ))
    }
}

// ─── glob ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct GlobArgs {
    pub pattern: String,
    pub path: Option<String>,
}

impl Tool for GlobTool {
    const NAME: &'static str = "glob";
    type Error = ToolError;
    type Args = GlobArgs;
    type Output = String;

    async fn definition(&self, _prompt: String) -> ToolDefinition {
        def(
            Self::NAME,
            "List files matching a glob (e.g. **/*.rs) relative to path (default workspace root). Use instead of `ls`/`find` in bash.",
            json!({"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string"}},
                "required":["pattern"]}),
        )
    }

    async fn call(&self, a: Self::Args) -> Result<String, ToolError> {
        let base = self.ws.resolve(a.path.as_deref().unwrap_or("."))?;
        let re = glob_to_regex(&a.pattern)?;
        let ws = self.ws.clone();
        tokio::task::spawn_blocking(move || {
            let hits: Vec<String> = walk_files(&base)
                .into_iter()
                .filter(|f| {
                    let rel = f
                        .strip_prefix(&base)
                        .unwrap_or(f)
                        .to_string_lossy()
                        .replace('\\', "/");
                    re.is_match(&rel)
                })
                .take(MAX_MATCHES)
                .map(|f| ws.relative(&f))
                .collect();
            if hits.is_empty() {
                "no files matched".to_string()
            } else {
                truncate_output(&hits.join("\n"), OUTPUT_CAP)
            }
        })
        .await
        .map_err(|e| ToolError::Io(e.to_string()))
    }
}

// ─── grep ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct GrepArgs {
    pub pattern: String,
    pub path: Option<String>,
    pub glob: Option<String>,
}

impl Tool for GrepTool {
    const NAME: &'static str = "grep";
    type Error = ToolError;
    type Args = GrepArgs;
    type Output = String;

    async fn definition(&self, _prompt: String) -> ToolDefinition {
        def(
            Self::NAME,
            "Search file contents with a regex; returns path:line:text. Optional glob filters files. Use instead of `grep`/`rg` in bash, and to locate code before reading whole files.",
            json!({"type":"object","properties":{
                "pattern":{"type":"string"},"path":{"type":"string"},"glob":{"type":"string"}},
                "required":["pattern"]}),
        )
    }

    async fn call(&self, a: Self::Args) -> Result<String, ToolError> {
        let base = self.ws.resolve(a.path.as_deref().unwrap_or("."))?;
        let re = regex::Regex::new(&a.pattern).map_err(|e| ToolError::Pattern(e.to_string()))?;
        let filter = a.glob.as_deref().map(glob_to_regex).transpose()?;
        let ws = self.ws.clone();
        tokio::task::spawn_blocking(move || {
            let files = if base.is_file() {
                vec![base.clone()]
            } else {
                walk_files(&base)
            };
            let mut out = Vec::new();
            'files: for f in files {
                if let Some(g) = &filter {
                    let rel = f
                        .strip_prefix(&base)
                        .unwrap_or(&f)
                        .to_string_lossy()
                        .replace('\\', "/");
                    let name = f
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if !g.is_match(&rel) && !g.is_match(&name) {
                        continue;
                    }
                }
                let Ok(bytes) = std::fs::read(&f) else {
                    continue;
                };
                if bytes.contains(&0) {
                    continue; // binary
                }
                let s = String::from_utf8_lossy(&bytes);
                for (i, line) in s.lines().enumerate() {
                    if re.is_match(line) {
                        out.push(format!("{}:{}:{}", ws.relative(&f), i + 1, line));
                        if out.len() >= MAX_MATCHES {
                            out.push(format!("[... stopped at {MAX_MATCHES} matches]"));
                            break 'files;
                        }
                    }
                }
            }
            if out.is_empty() {
                "no matches".to_string()
            } else {
                truncate_output(&out.join("\n"), OUTPUT_CAP)
            }
        })
        .await
        .map_err(|e| ToolError::Io(e.to_string()))
    }
}

// ─── bash ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct BashArgs {
    pub command: String,
    pub timeout_secs: Option<u64>,
}

impl Tool for BashTool {
    const NAME: &'static str = "bash";
    type Error = ToolError;
    type Args = BashArgs;
    type Output = String;

    async fn definition(&self, _prompt: String) -> ToolDefinition {
        def(
            Self::NAME,
            "Run a shell command (bash -c) in the workspace root; returns exit code, stdout, stderr. Use for running tests, builds and programs only. Never create or modify files with bash (no `cat > f <<EOF`, `echo >`, `sed -i`): use write_file / edit_file. Never read files with cat/head/tail: use read_file. Keep output short (e.g. `pytest -q`, `| tail -n 40`).",
            json!({"type":"object","properties":{
                "command":{"type":"string"},
                "timeout_secs":{"type":"integer","description":"default 120, max 600"}},
                "required":["command"]}),
        )
    }

    async fn call(&self, a: Self::Args) -> Result<String, ToolError> {
        let secs = a
            .timeout_secs
            .unwrap_or(DEFAULT_BASH_TIMEOUT)
            .clamp(1, MAX_BASH_TIMEOUT);
        let child = tokio::process::Command::new("bash")
            .arg("-c")
            .arg(&a.command)
            .current_dir(self.ws.root())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| ToolError::Io(format!("spawn bash: {e}")))?;
        let out = tokio::time::timeout(Duration::from_secs(secs), child.wait_with_output())
            .await
            .map_err(|_| ToolError::Timeout(secs))?
            .map_err(|e| ToolError::Io(e.to_string()))?;
        let code = out
            .status
            .code()
            .map_or("signal".to_string(), |c| c.to_string());
        let s = format!(
            "exit_code: {code}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(truncate_output(&s, OUTPUT_CAP))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, Workspace) {
        let d = tempfile::tempdir().unwrap();
        let ws = Workspace::new(d.path()).unwrap();
        (d, ws)
    }

    #[tokio::test]
    async fn read_file_numbers_and_slices() {
        let (d, ws) = setup();
        std::fs::write(d.path().join("f.txt"), "a\nb\nc\n").unwrap();
        let t = ReadFileTool::new(ws);
        let out = t
            .call(ReadFileArgs {
                path: "f.txt".into(),
                offset: Some(2),
                limit: Some(1),
            })
            .await
            .unwrap();
        assert_eq!(out, "     2\tb");
    }

    #[tokio::test]
    async fn read_file_rejects_escape_and_missing() {
        let (_d, ws) = setup();
        let t = ReadFileTool::new(ws);
        let e = t
            .call(ReadFileArgs {
                path: "../x".into(),
                offset: None,
                limit: None,
            })
            .await;
        assert!(matches!(e, Err(ToolError::OutsideWorkspace(_))));
        let e = t
            .call(ReadFileArgs {
                path: "nope".into(),
                offset: None,
                limit: None,
            })
            .await;
        assert!(matches!(e, Err(ToolError::Io(_))));
    }

    #[tokio::test]
    async fn read_file_truncates_large_output() {
        let (d, ws) = setup();
        std::fs::write(d.path().join("big"), "line\n".repeat(10_000)).unwrap();
        let out = ReadFileTool::new(ws)
            .call(ReadFileArgs {
                path: "big".into(),
                offset: None,
                limit: Some(10_000),
            })
            .await
            .unwrap();
        assert!(out.contains("truncated"));
    }

    #[tokio::test]
    async fn write_file_creates_parents() {
        let (d, ws) = setup();
        let out = WriteFileTool::new(ws)
            .call(WriteFileArgs {
                path: "a/b/c.txt".into(),
                content: Some("hey".into()),
            })
            .await
            .unwrap();
        assert!(out.contains("a/b/c.txt"));
        assert_eq!(
            std::fs::read_to_string(d.path().join("a/b/c.txt")).unwrap(),
            "hey"
        );
    }

    #[tokio::test]
    async fn write_file_rejects_absolute_outside() {
        let (_d, ws) = setup();
        let e = WriteFileTool::new(ws)
            .call(WriteFileArgs {
                path: "/tmp/evil".into(),
                content: Some("x".into()),
            })
            .await;
        assert!(matches!(e, Err(ToolError::OutsideWorkspace(_))));
    }

    #[tokio::test]
    async fn write_file_without_content_says_split_and_edit() {
        let (d, ws) = setup();
        let e = WriteFileTool::new(ws)
            .call(WriteFileArgs {
                path: "big.rs".into(),
                content: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(e, ToolError::Invalid(_)));
        let msg = e.to_string();
        assert!(msg.contains("cut off") && msg.contains("edit_file"));
        assert!(!d.path().join("big.rs").exists());
    }

    #[tokio::test]
    async fn edit_file_applies_and_errors() {
        let (d, ws) = setup();
        std::fs::write(d.path().join("f"), "x y x").unwrap();
        let t = EditFileTool::new(ws);
        let args = |o: &str, n: &str, all| EditFileArgs {
            path: "f".into(),
            old_string: o.into(),
            new_string: n.into(),
            replace_all: all,
        };
        assert!(t.call(args("x", "z", false)).await.is_err());
        assert!(t.call(args("q", "z", false)).await.is_err());
        t.call(args("y", "Y", false)).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(d.path().join("f")).unwrap(),
            "x Y x"
        );
        let out = t.call(args("x", "z", true)).await.unwrap();
        assert!(out.contains("2 replacements"));
        assert_eq!(
            std::fs::read_to_string(d.path().join("f")).unwrap(),
            "z Y z"
        );
    }

    #[tokio::test]
    async fn glob_finds_recursive_and_skips_git() {
        let (d, ws) = setup();
        std::fs::create_dir_all(d.path().join("src/m")).unwrap();
        std::fs::create_dir_all(d.path().join(".git")).unwrap();
        std::fs::write(d.path().join("src/m/a.rs"), "").unwrap();
        std::fs::write(d.path().join("b.rs"), "").unwrap();
        std::fs::write(d.path().join("c.md"), "").unwrap();
        std::fs::write(d.path().join(".git/x.rs"), "").unwrap();
        let t = GlobTool::new(ws);
        let out = t
            .call(GlobArgs {
                pattern: "**/*.rs".into(),
                path: None,
            })
            .await
            .unwrap();
        assert_eq!(out, "b.rs\nsrc/m/a.rs");
        let out = t
            .call(GlobArgs {
                pattern: "*.rs".into(),
                path: Some("src/m".into()),
            })
            .await
            .unwrap();
        assert_eq!(out, "src/m/a.rs");
        let out = t
            .call(GlobArgs {
                pattern: "*.zz".into(),
                path: None,
            })
            .await
            .unwrap();
        assert_eq!(out, "no files matched");
    }

    #[tokio::test]
    async fn grep_matches_with_glob_filter() {
        let (d, ws) = setup();
        std::fs::create_dir(d.path().join("s")).unwrap();
        std::fs::write(d.path().join("s/a.rs"), "fn main() {}\nlet x = 1;\n").unwrap();
        std::fs::write(d.path().join("b.md"), "fn in markdown\n").unwrap();
        std::fs::write(d.path().join("bin"), b"fn\0").unwrap();
        let t = GrepTool::new(ws);
        let out = t
            .call(GrepArgs {
                pattern: "^fn".into(),
                path: None,
                glob: None,
            })
            .await
            .unwrap();
        assert_eq!(out, "b.md:1:fn in markdown\ns/a.rs:1:fn main() {}");
        let out = t
            .call(GrepArgs {
                pattern: "fn".into(),
                path: None,
                glob: Some("*.rs".into()),
            })
            .await
            .unwrap();
        assert_eq!(out, "s/a.rs:1:fn main() {}");
        let out = t
            .call(GrepArgs {
                pattern: "let".into(),
                path: Some("s/a.rs".into()),
                glob: None,
            })
            .await
            .unwrap();
        assert_eq!(out, "s/a.rs:2:let x = 1;");
        assert!(
            t.call(GrepArgs {
                pattern: "(".into(),
                path: None,
                glob: None
            })
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn grep_caps_matches() {
        let (d, ws) = setup();
        std::fs::write(d.path().join("f"), "m\n".repeat(MAX_MATCHES + 10)).unwrap();
        let out = GrepTool::new(ws)
            .call(GrepArgs {
                pattern: "m".into(),
                path: None,
                glob: None,
            })
            .await
            .unwrap();
        assert!(out.ends_with(&format!("[... stopped at {MAX_MATCHES} matches]")));
    }

    #[tokio::test]
    async fn bash_runs_in_workspace() {
        let (d, ws) = setup();
        std::fs::write(d.path().join("marker"), "").unwrap();
        let out = BashTool::new(ws)
            .call(BashArgs {
                command: "ls; echo err >&2; exit 3".into(),
                timeout_secs: None,
            })
            .await
            .unwrap();
        assert!(out.starts_with("exit_code: 3"));
        assert!(out.contains("marker"));
        assert!(out.contains("stderr:\nerr"));
    }

    #[tokio::test]
    async fn bash_times_out() {
        let (_d, ws) = setup();
        let e = BashTool::new(ws)
            .call(BashArgs {
                command: "sleep 5".into(),
                timeout_secs: Some(1),
            })
            .await;
        assert!(matches!(e, Err(ToolError::Timeout(1))));
    }

    #[tokio::test]
    async fn bash_caps_output() {
        let (_d, ws) = setup();
        let out = BashTool::new(ws)
            .call(BashArgs {
                command: "yes | head -c 100000".into(),
                timeout_secs: None,
            })
            .await
            .unwrap();
        assert!(out.contains("truncated"));
        assert!(out.len() < OUTPUT_CAP + 100);
    }
}
