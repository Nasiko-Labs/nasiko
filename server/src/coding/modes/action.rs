//! What a permission request asks to do: the action a mode cares about, and the paths it names.
//!
//! The agent classifies its own tool calls and Nasiko takes that classification at its word — the
//! gate is a policy over what the agent says it is doing, and the sandbox, not this, is what holds
//! an agent that lies. A call with no kind, or a kind this code has not met, is [`Action::Other`],
//! which no mode below `auto` ever allows silently.

use std::path::PathBuf;

use nasiko_acp_client::RequestPermissionRequest;
use nasiko_acp_client::sdk::schema::v1::{ToolCallContent, ToolCallUpdateFields, ToolKind};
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
        .filter_map(|content| match content {
            ToolCallContent::Diff(diff) => Some(diff.path.clone()),
            _ => None,
        });
    let raw = fields.raw_input.iter().flat_map(raw_input_paths);
    located.chain(diffed).chain(raw).collect()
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
    use nasiko_acp_client::sdk::schema::v1::{Diff, ToolCallLocation, ToolCallUpdate};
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
