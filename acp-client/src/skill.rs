//! Which skill a tool call loads, for a harness that loads skills through a tool.
//!
//! Claude Code's adapter reports a skill load as an ordinary call of its `Skill` tool, titled
//! `Load skill: <name>` (`tests/fixtures/adapter_captures/claude-code/skills/skill_call.json` in
//! the server). Its first frame names only the tool; the next carries the skill, in
//! `_meta.jetbrains.air.skill.name` for a client that declared an AIR capability and in the call's
//! input (`{"skill": <name>}`) for every client.

use nasiko_types::coding_agent::CODING_AGENT_NAME_MAX_BYTES;
use serde_json::{Map, Value};

/// The tool name a skill load is a call of.
const SKILL_TOOL: &str = "Skill";

/// The kind a skill load is kept and shown as, in place of the agent's `other`.
pub const SKILL_KIND: &str = "skill";

/// The skill the call loads, from what it has streamed so far: its `_meta`, its tool's name (ACP
/// `name`, else Claude Code's `_meta.claudeCode.toolName`) and its input. `None` for any other
/// call, and for a skill load whose skill is not named yet. A name longer than a kept call's name
/// may be (`CODING_AGENT_NAME_MAX_BYTES`, which the model's input does not respect) reads as the
/// tool's own name, so the call, and the turn's record with it, is still kept.
pub fn skill_loaded(
    meta: Option<&Map<String, Value>>,
    tool_name: Option<&str>,
    raw_input: Option<&Value>,
) -> Option<String> {
    let named = |value: &Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(|name| {
                if name.len() > CODING_AGENT_NAME_MAX_BYTES {
                    SKILL_TOOL.to_owned()
                } else {
                    name.to_owned()
                }
            })
    };
    if let Some(name) = meta
        .and_then(|meta| meta.get("jetbrains"))
        .and_then(|jetbrains| jetbrains.pointer("/air/skill/name"))
        .and_then(named)
    {
        return Some(name);
    }
    let tool = tool_name.or_else(|| {
        meta.and_then(|meta| meta.get("claudeCode"))
            .and_then(|claude| claude.get("toolName"))
            .and_then(Value::as_str)
    })?;
    (tool == SKILL_TOOL)
        .then(|| {
            raw_input
                .and_then(|input| input.get("skill"))
                .and_then(named)
        })
        .flatten()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn meta(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn a_skill_load_names_its_skill_by_meta_or_input_and_no_other_call_does() {
        let air = meta(
            json!({ "jetbrains": { "air": { "version": 1, "skill": { "name": "simplify" } } } }),
        );
        assert_eq!(
            skill_loaded(Some(&air), None, None).as_deref(),
            Some("simplify")
        );
        let claude = meta(json!({ "claudeCode": { "toolName": "Skill" } }));
        let input = json!({ "skill": "verify" });
        assert_eq!(
            skill_loaded(Some(&claude), None, Some(&input)).as_deref(),
            Some("verify")
        );
        assert_eq!(
            skill_loaded(None, Some("Skill"), Some(&input)).as_deref(),
            Some("verify")
        );
        // The first frame names the tool but not the skill yet.
        assert_eq!(skill_loaded(Some(&claude), Some("Skill"), None), None);
        assert_eq!(skill_loaded(None, Some("Bash"), Some(&input)), None);
        assert_eq!(skill_loaded(None, None, Some(&input)), None);
    }
}
