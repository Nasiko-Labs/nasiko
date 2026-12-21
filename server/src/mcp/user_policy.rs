//! Policy for MCP gateway calls made by a human user (no agent).
//!
//! Default deny: only tools with `_meta["nasiko/userCallable"] == true` are
//! visible or callable. `_meta["nasiko/minRole"]` gates by role; destructive
//! tools default to `workspace_admin`.

use serde_json::{Value, json};

pub const META_USER_CALLABLE: &str = "nasiko/userCallable";
pub const META_MIN_ROLE: &str = "nasiko/minRole";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserRole {
    Member,
    WorkspaceAdmin,
    Superuser,
}

impl UserRole {
    fn rank(self) -> u8 {
        match self {
            UserRole::Member => 0,
            UserRole::WorkspaceAdmin => 1,
            UserRole::Superuser => 2,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            UserRole::Member => "member",
            UserRole::WorkspaceAdmin => "workspace_admin",
            UserRole::Superuser => "superuser",
        }
    }

    fn parse(s: &str) -> Option<UserRole> {
        match s {
            "member" => Some(UserRole::Member),
            "workspace_admin" => Some(UserRole::WorkspaceAdmin),
            "superuser" => Some(UserRole::Superuser),
            _ => None,
        }
    }
}

/// True only when `_meta["nasiko/userCallable"]` is the boolean `true`.
pub fn tool_is_user_callable(tool: &Value) -> bool {
    tool["_meta"][META_USER_CALLABLE] == Value::Bool(true)
}

/// Required role. `Err` when minRole is present but invalid (fail closed).
fn required_role(tool: &Value) -> Result<UserRole, ()> {
    match tool["_meta"].get(META_MIN_ROLE) {
        None | Some(Value::Null) => {
            if tool["annotations"]["destructiveHint"] == Value::Bool(true) {
                Ok(UserRole::WorkspaceAdmin)
            } else {
                Ok(UserRole::Member)
            }
        }
        Some(Value::String(s)) => UserRole::parse(s).ok_or(()),
        Some(_) => Err(()),
    }
}

pub fn filter_user_tools(tools: Vec<Value>, role: UserRole) -> Vec<Value> {
    tools
        .into_iter()
        .filter(|t| authorize_user_tool(t, role).is_ok())
        .collect()
}

pub fn authorize_user_tool(tool: &Value, role: UserRole) -> Result<(), String> {
    if !tool_is_user_callable(tool) {
        return Err("This tool is not available to users".to_string());
    }
    let need =
        required_role(tool).map_err(|_| "This tool is not available to users".to_string())?;
    if role.rank() < need.rank() {
        return Err(format!("This tool requires the {} role", need.as_str()));
    }
    Ok(())
}

/// Mark a tool spec user-callable, optionally with a minimum role.
/// Passing `None` removes any existing minRole (default member / destructive rule).
pub fn mark_user_callable(spec: &mut Value, min_role: Option<UserRole>) {
    if !spec.is_object() {
        return;
    }
    if !spec["_meta"].is_object() {
        spec["_meta"] = json!({});
    }
    let meta = spec["_meta"].as_object_mut().expect("meta is object");
    meta.insert(META_USER_CALLABLE.into(), Value::Bool(true));
    match min_role {
        Some(r) => {
            meta.insert(META_MIN_ROLE.into(), Value::String(r.as_str().into()));
        }
        None => {
            meta.remove(META_MIN_ROLE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use UserRole::*;

    fn tool(name: &str) -> Value {
        json!({"name": name})
    }
    fn callable(name: &str) -> Value {
        let mut t = tool(name);
        mark_user_callable(&mut t, None);
        t
    }

    #[test]
    fn default_deny() {
        for r in [Member, WorkspaceAdmin, Superuser] {
            assert!(authorize_user_tool(&tool("a"), r).is_err());
        }
        assert!(!tool_is_user_callable(&json!({"_meta": {}})));
    }

    #[test]
    fn flag_must_be_boolean_true() {
        for v in [json!("true"), json!(1), json!(false), json!(null)] {
            let t = json!({"_meta": {META_USER_CALLABLE: v}});
            assert!(!tool_is_user_callable(&t));
        }
    }

    #[test]
    fn member_allowed() {
        assert!(authorize_user_tool(&callable("a"), Member).is_ok());
    }

    #[test]
    fn min_role_gates() {
        let mut t = tool("a");
        mark_user_callable(&mut t, Some(WorkspaceAdmin));
        assert!(authorize_user_tool(&t, Member).is_err());
        assert!(authorize_user_tool(&t, WorkspaceAdmin).is_ok());
        assert!(authorize_user_tool(&t, Superuser).is_ok());
        mark_user_callable(&mut t, Some(Superuser));
        assert!(authorize_user_tool(&t, WorkspaceAdmin).is_err());
        assert!(authorize_user_tool(&t, Superuser).is_ok());
    }

    #[test]
    fn destructive_needs_admin() {
        let mut t = callable("d");
        t["annotations"] = json!({"destructiveHint": true});
        assert!(authorize_user_tool(&t, Member).is_err());
        assert!(authorize_user_tool(&t, WorkspaceAdmin).is_ok());
    }

    #[test]
    fn explicit_min_role_overrides_destructive() {
        let mut t = tool("d");
        mark_user_callable(&mut t, Some(Member));
        t["annotations"] = json!({"destructiveHint": true});
        assert!(authorize_user_tool(&t, Member).is_ok());
        let mut t2 = tool("d");
        mark_user_callable(&mut t2, Some(Superuser));
        t2["annotations"] = json!({"destructiveHint": true});
        assert!(authorize_user_tool(&t2, WorkspaceAdmin).is_err());
    }

    #[test]
    fn destructive_false_is_member() {
        let mut t = callable("d");
        t["annotations"] = json!({"destructiveHint": false});
        assert!(authorize_user_tool(&t, Member).is_ok());
    }

    #[test]
    fn invalid_min_role_fails_closed() {
        for v in [json!("root"), json!(5)] {
            let mut t = callable("a");
            t["_meta"][META_MIN_ROLE] = v;
            assert!(authorize_user_tool(&t, Superuser).is_err());
        }
    }

    #[test]
    fn filter_keeps_allowed_only() {
        let mut admin = tool("admin");
        mark_user_callable(&mut admin, Some(WorkspaceAdmin));
        let tools = vec![tool("hidden"), callable("open"), admin];
        let names = |v: Vec<Value>| -> Vec<String> {
            v.iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(names(filter_user_tools(tools.clone(), Member)), ["open"]);
        assert_eq!(
            names(filter_user_tools(tools.clone(), WorkspaceAdmin)),
            ["open", "admin"]
        );
        assert_eq!(
            names(filter_user_tools(tools, Superuser)),
            ["open", "admin"]
        );
        assert!(filter_user_tools(vec![], Member).is_empty());
    }

    #[test]
    fn mark_preserves_meta_and_clears_role() {
        let mut t = json!({"name": "x", "_meta": {"other": 1}});
        mark_user_callable(&mut t, Some(Superuser));
        assert_eq!(t["_meta"]["other"], 1);
        assert_eq!(t["_meta"][META_MIN_ROLE], "superuser");
        mark_user_callable(&mut t, None);
        assert!(t["_meta"].get(META_MIN_ROLE).is_none());
        assert!(tool_is_user_callable(&t));
    }

    #[test]
    fn mark_replaces_non_object_meta_and_ignores_non_object_spec() {
        let mut t = json!({"_meta": 3});
        mark_user_callable(&mut t, None);
        assert!(tool_is_user_callable(&t));
        let mut s = json!("str");
        mark_user_callable(&mut s, None);
        assert_eq!(s, json!("str"));
    }

    #[test]
    fn error_messages_short() {
        let e = authorize_user_tool(&tool("a"), Superuser).unwrap_err();
        assert_eq!(e, "This tool is not available to users");
        let mut t = tool("a");
        mark_user_callable(&mut t, Some(WorkspaceAdmin));
        assert_eq!(
            authorize_user_tool(&t, Member).unwrap_err(),
            "This tool requires the workspace_admin role"
        );
    }
}
