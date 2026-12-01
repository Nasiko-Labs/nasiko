//! Claude-Code-like built-in coding tools (read/write/edit files, glob, grep, bash) for a
//! Rust agent harness, all confined to a [`Workspace`] root.

mod gateway;
mod text;
mod tools;
mod workspace;

pub use text::{OUTPUT_CAP, apply_edit, glob_to_regex, number_lines, truncate_output};
pub use tools::{
    BashArgs, BashTool, EditFileArgs, EditFileTool, GlobArgs, GlobTool, GrepArgs, GrepTool,
    ReadFileArgs, ReadFileTool, WriteFileArgs, WriteFileTool, walk_files,
};
pub use gateway::{
    Gateway, WsFetchArgs, WsFetchItem, WsFetchTool, WsSaveArgs, WsSaveItem, WsSaveTool,
    gateway_tools, parse_result, resolve_fetch_items, resolve_save_items, rpc_request,
};
pub use workspace::{Workspace, resolve_lexical};

/// Error returned by every built-in tool.
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("path escapes workspace: {0}")]
    OutsideWorkspace(String),
    #[error("io error: {0}")]
    Io(String),
    #[error("edit failed: {0}")]
    Edit(String),
    #[error("invalid arguments: {0}")]
    Invalid(String),
    #[error("invalid pattern: {0}")]
    Pattern(String),
    #[error("command timed out after {0}s")]
    Timeout(u64),
    #[error("workspace gateway: {0}")]
    Gateway(String),
}

/// Which built-in tools to expose.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolPolicy {
    /// When set, omits `write_file`, `edit_file` and `bash`.
    pub read_only: bool,
}

impl ToolPolicy {
    pub const READ_ONLY: Self = Self { read_only: true };
    pub const FULL: Self = Self { read_only: false };
}

/// All built-in tools with full (read-write + shell) access.
pub fn builtin_tools(ws: Workspace) -> Vec<Box<dyn rig::tool::ToolDyn>> {
    builtin_tools_with_policy(ws, ToolPolicy::FULL)
}

/// Built-in tools filtered by `policy`.
pub fn builtin_tools_with_policy(
    ws: Workspace,
    policy: ToolPolicy,
) -> Vec<Box<dyn rig::tool::ToolDyn>> {
    let mut v: Vec<Box<dyn rig::tool::ToolDyn>> = vec![
        Box::new(ReadFileTool::new(ws.clone())),
        Box::new(GlobTool::new(ws.clone())),
        Box::new(GrepTool::new(ws.clone())),
    ];
    if !policy.read_only {
        v.push(Box::new(WriteFileTool::new(ws.clone())));
        v.push(Box::new(EditFileTool::new(ws.clone())));
        v.push(Box::new(BashTool::new(ws)));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[Box<dyn rig::tool::ToolDyn>]) -> Vec<String> {
        v.iter().map(|t| t.name()).collect()
    }

    #[test]
    fn full_policy_has_all_tools() {
        let d = tempfile::tempdir().unwrap();
        let n = names(&builtin_tools(Workspace::new(d.path()).unwrap()));
        assert_eq!(
            n,
            [
                "read_file",
                "glob",
                "grep",
                "write_file",
                "edit_file",
                "bash"
            ]
        );
    }

    #[test]
    fn read_only_policy_omits_mutating_tools() {
        let d = tempfile::tempdir().unwrap();
        let n = names(&builtin_tools_with_policy(
            Workspace::new(d.path()).unwrap(),
            ToolPolicy::READ_ONLY,
        ));
        assert_eq!(n, ["read_file", "glob", "grep"]);
    }

    #[tokio::test]
    async fn dyn_call_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.txt"), "hi\n").unwrap();
        let tools = builtin_tools(Workspace::new(d.path()).unwrap());
        let out = tools[0].call(r#"{"path":"a.txt"}"#.into()).await.unwrap();
        assert!(out.contains("1\\thi"));
        let def = tools[0].definition(String::new()).await;
        assert_eq!(def.name, "read_file");
    }
}
