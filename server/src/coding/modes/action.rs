//! What a permission request asks to do: the action a mode cares about, and the paths it names.
//!
//! The agent classifies its own tool calls and Nasiko takes that classification at its word — the
//! gate is a policy over what the agent says it is doing, and the sandbox, not this, is what holds
//! an agent that lies. A call with no kind, or a kind this code has not met, is [`Action::Other`],
//! which no mode below `auto` ever allows silently.

use std::collections::HashSet;
use std::path::PathBuf;

use nasiko_acp_client::RequestPermissionRequest;
use nasiko_acp_client::sdk::v1::schema::{ToolCallContent, ToolCallUpdateFields, ToolKind};
use nasiko_types::session_mode::Action;
use serde_json::Value;

/// The `rawInput` keys the harnesses carry a file path under: OpenCode's `filepath`, Claude Code's
/// `file_path` / `notebook_path`, a patch's `movePath`, and the plain `path` several use.
pub(crate) const RAW_INPUT_PATH_KEYS: [&str; 6] = [
    "filepath",
    "filePath",
    "file_path",
    "notebook_path",
    "path",
    "movePath",
];

/// What a permission request asks to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolIntent {
    pub action: Action,
    /// Every path the call names, as the agent gave it (absolute or relative to the workspace).
    pub paths: Vec<PathBuf>,
}

/// Read the action and the paths out of `request`.
pub fn action_of(request: &RequestPermissionRequest) -> ToolIntent {
    let fields = &request.tool_call.fields;
    ToolIntent {
        action: action_for(fields.kind),
        paths: paths_of(fields),
    }
}

fn action_for(kind: Option<ToolKind>) -> Action {
    match kind {
        Some(ToolKind::Read) => Action::Read,
        Some(ToolKind::Search) => Action::Search,
        Some(ToolKind::Think) => Action::Think,
        Some(ToolKind::Fetch) => Action::Fetch,
        Some(ToolKind::Edit) => Action::Edit,
        Some(ToolKind::Delete) => Action::Delete,
        Some(ToolKind::Move) => Action::Move,
        Some(ToolKind::Execute) => Action::Execute,
        Some(ToolKind::SwitchMode) => Action::SwitchMode,
        // `Other`, a missing kind, and any kind a newer protocol adds: never silently allowed.
        _ => Action::Other,
    }
}

/// The paths named by the call's locations, its diffs, and its raw input, in that order.
fn paths_of(fields: &ToolCallUpdateFields) -> Vec<PathBuf> {
    let located = fields.locations.iter().flatten().map(|l| l.path.clone());
    let diffed = fields
        .content
        .iter()
        .flatten()
        .filter_map(diff_path)
        .cloned();
    let raw = fields.raw_input.iter().flat_map(raw_input_paths);
    located.chain(diffed).chain(raw).collect()
}

/// Whether a file change's request may hide where a file ends up. An adapter whose request carries
/// no `rawInput` to read the call from (`@agentclientprotocol/codex-acp` asking about a patch) names
/// where each file *starts* in `locations`, and where each *ends up* only in its diffs: the same
/// file, or a move's destination. Each file has one location, and at most one place it ends up, so
/// when the diffs name fewer distinct files than the locations do, some file's end is not shown (a
/// move whose diff was too large to send, or a request that came before its call's diffs). Read
/// with the diffs the call streamed before it (the client completes the request with them).
pub fn hides_a_destination(fields: &ToolCallUpdateFields) -> bool {
    let starts: HashSet<&PathBuf> = fields.locations.iter().flatten().map(|l| &l.path).collect();
    let ends: HashSet<&PathBuf> = fields
        .content
        .iter()
        .flatten()
        .filter_map(diff_path)
        .collect();
    ends.len() < starts.len()
}

fn diff_path(content: &ToolCallContent) -> Option<&PathBuf> {
    match content {
        ToolCallContent::Diff(diff) => Some(&diff.path),
        _ => None,
    }
}

fn raw_input_paths(raw: &Value) -> impl Iterator<Item = PathBuf> + '_ {
    RAW_INPUT_PATH_KEYS
        .iter()
        .filter_map(|key| raw.get(*key)?.as_str())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nasiko_acp_client::sdk::v1::schema::{Diff, ToolCallLocation, ToolCallUpdate};
    use serde_json::json;

    fn request(fields: ToolCallUpdateFields) -> RequestPermissionRequest {
        RequestPermissionRequest::new(
            "ses_1".to_owned(),
            ToolCallUpdate::new("call_1".to_owned(), fields),
            vec![],
        )
    }

    fn intent(kind: ToolKind) -> ToolIntent {
        action_of(&request(ToolCallUpdateFields::new().kind(kind)))
    }

    #[test]
    fn every_known_kind_maps_to_its_action() {
        let cases = [
            (ToolKind::Read, Action::Read),
            (ToolKind::Search, Action::Search),
            (ToolKind::Think, Action::Think),
            (ToolKind::Fetch, Action::Fetch),
            (ToolKind::Edit, Action::Edit),
            (ToolKind::Delete, Action::Delete),
            (ToolKind::Move, Action::Move),
            (ToolKind::Execute, Action::Execute),
            (ToolKind::SwitchMode, Action::SwitchMode),
            (ToolKind::Other, Action::Other),
        ];
        for (kind, action) in cases {
            assert_eq!(intent(kind).action, action, "{kind:?}");
        }
    }

    #[test]
    fn a_call_with_no_kind_is_other_never_a_read() {
        let none = action_of(&request(ToolCallUpdateFields::new()));
        assert_eq!(none.action, Action::Other);
        assert!(none.paths.is_empty());
    }

    #[test]
    fn paths_come_from_locations() {
        let fields = ToolCallUpdateFields::new()
            .kind(ToolKind::Edit)
            .locations(vec![
                ToolCallLocation::new("/workspace/a.rs"),
                ToolCallLocation::new("src/b.rs"),
            ]);
        assert_eq!(
            action_of(&request(fields)).paths,
            [PathBuf::from("/workspace/a.rs"), PathBuf::from("src/b.rs")]
        );
    }

    #[test]
    fn paths_come_from_diff_content() {
        let fields = ToolCallUpdateFields::new()
            .kind(ToolKind::Edit)
            .content(vec![ToolCallContent::Diff(Diff::new(
                "/workspace/c.rs",
                "new",
            ))]);
        assert_eq!(
            action_of(&request(fields)).paths,
            [PathBuf::from("/workspace/c.rs")]
        );
    }

    #[test]
    fn paths_come_from_the_raw_input_keys_each_harness_uses() {
        for key in RAW_INPUT_PATH_KEYS {
            let fields = ToolCallUpdateFields::new()
                .kind(ToolKind::Edit)
                .raw_input(json!({ key: "/workspace/d.rs", "other": "ignored" }));
            assert_eq!(
                action_of(&request(fields)).paths,
                [PathBuf::from("/workspace/d.rs")],
                "{key}"
            );
        }
    }

    #[test]
    fn a_non_string_raw_input_value_is_not_a_path() {
        let fields = ToolCallUpdateFields::new()
            .kind(ToolKind::Edit)
            .raw_input(json!({ "path": 7, "filepath": null }));
        assert!(action_of(&request(fields)).paths.is_empty());
    }

    fn patch(starts: &[&str], ends: &[&str]) -> ToolCallUpdateFields {
        ToolCallUpdateFields::new()
            .kind(ToolKind::Edit)
            .locations(
                starts
                    .iter()
                    .map(|p| ToolCallLocation::new(*p))
                    .collect::<Vec<_>>(),
            )
            .content(
                ends.iter()
                    .map(|p| ToolCallContent::Diff(Diff::new(*p, "new")))
                    .collect::<Vec<_>>(),
            )
    }

    #[test]
    fn a_patch_whose_diffs_show_every_file_hides_nothing() {
        // An update shows its own file, once per hunk; a move shows its destination.
        assert!(!hides_a_destination(&patch(&["/w/a"], &["/w/a", "/w/a"])));
        assert!(!hides_a_destination(&patch(&["/w/a"], &["/etc/b"])));
        assert!(!hides_a_destination(&patch(
            &["/w/a", "/w/b"],
            &["/w/a", "/w/c"]
        )));
        assert!(!hides_a_destination(&ToolCallUpdateFields::new()));
    }

    #[test]
    fn a_patch_with_fewer_diffs_than_files_may_hide_a_destination() {
        assert!(hides_a_destination(&patch(&["/w/a"], &[])));
        let no_content = ToolCallUpdateFields::new()
            .kind(ToolKind::Edit)
            .locations(vec![ToolCallLocation::new("/w/a")]);
        assert!(hides_a_destination(&no_content));
        // One file moved to a shown place, another whose diff never came.
        assert!(hides_a_destination(&patch(&["/w/a", "/w/b"], &["/w/c"])));
    }

    #[test]
    fn a_move_names_both_its_source_and_destination() {
        let fields = ToolCallUpdateFields::new()
            .kind(ToolKind::Move)
            .locations(vec![ToolCallLocation::new("/workspace/old.rs")])
            .raw_input(json!({ "movePath": "/etc/new.rs" }));
        assert_eq!(
            action_of(&request(fields)).paths,
            [
                PathBuf::from("/workspace/old.rs"),
                PathBuf::from("/etc/new.rs")
            ]
        );
    }
}
