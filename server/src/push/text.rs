//! What a push says on the lock screen. Mirrors the app's own one-line summary
//! (`ui/ee/mobile/app/src/features/hitl/logic.ts` `summary`), so the notification and the
//! request it opens say the same thing.

use nasiko_config::PushContent;
use serde_json::Value;

/// Longest body a push carries, in characters. Longer text is cut at a word with "…".
pub const MAX_BODY_CHARS: usize = 140;

const NEUTRAL_TITLE: &str = "Nasiko";
const NEUTRAL_BODY: &str = "A request needs you";

/// Title and body for a new request of `kind` (`tool_approval`, `auth_required`,
/// `input_required`) from the agent named `agent`.
pub fn notification_text(
    content: PushContent,
    agent: &str,
    kind: &str,
    question: &Value,
) -> (String, String) {
    let agent = clean(agent, 60);
    match content {
        PushContent::None => (NEUTRAL_TITLE.into(), NEUTRAL_BODY.into()),
        PushContent::Agent => (title(&agent), fixed_line(kind).into()),
        PushContent::Full => (title(&agent), summary(kind, question)),
    }
}

fn title(agent: &str) -> String {
    if agent.is_empty() {
        NEUTRAL_TITLE.into()
    } else {
        agent.into()
    }
}

fn fixed_line(kind: &str) -> &'static str {
    match kind {
        "tool_approval" => "Wants your approval to run a tool",
        "auth_required" => "Needs you to sign in to a connected service",
        _ => "Has a question for you",
    }
}

fn summary(kind: &str, q: &Value) -> String {
    let text = |key: &str| {
        q.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let line = match kind {
        "tool_approval" => {
            let tool = text("tool_name").or_else(|| {
                q.get("action")
                    .and_then(|a| a.get("type"))
                    .and_then(Value::as_str)
            });
            match tool {
                Some(tool) => format!("Wants to run {tool}"),
                None => "Wants to run a tool".into(),
            }
        }
        "auth_required" => text("message")
            .unwrap_or("Needs you to sign in to a connected service")
            .into(),
        _ => text("header")
            .or_else(|| text("message"))
            .unwrap_or("Has a question for you")
            .into(),
    };
    clean(&line, MAX_BODY_CHARS)
}

/// One line of plain text, at most `max` characters: control characters become spaces, runs of
/// whitespace one space, and a cut ends at a word with "…".
fn clean(text: &str, max: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max - 1).collect();
    let at_word = match cut.rfind(' ') {
        Some(i) if i > max / 2 => &cut[..i],
        _ => cut.as_str(),
    };
    format!("{}…", at_word.trim_end())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn full_says_what_the_agent_wants() {
        let (title, body) = notification_text(
            PushContent::Full,
            "invoice-bot",
            "tool_approval",
            &json!({ "tool_name": "stripe.refund" }),
        );
        assert_eq!(title, "invoice-bot");
        assert_eq!(body, "Wants to run stripe.refund");

        let (_, body) = notification_text(
            PushContent::Full,
            "invoice-bot",
            "input_required",
            &json!({ "message": "Pay $4,200 to Acme?" }),
        );
        assert_eq!(body, "Pay $4,200 to Acme?");

        // A coding agent's approval names its action instead of a tool.
        let (_, body) = notification_text(
            PushContent::Full,
            "claude",
            "tool_approval",
            &json!({ "action": { "type": "command", "command": "rm -rf /" } }),
        );
        assert_eq!(body, "Wants to run command");
    }

    #[test]
    fn agent_and_none_keep_the_request_text_off_the_lock_screen() {
        let q = json!({ "message": "Pay $4,200 to Acme?" });
        let (title, body) =
            notification_text(PushContent::Agent, "invoice-bot", "input_required", &q);
        assert_eq!(
            (title.as_str(), body.as_str()),
            ("invoice-bot", "Has a question for you")
        );
        let (title, body) =
            notification_text(PushContent::None, "invoice-bot", "input_required", &q);
        assert_eq!(
            (title.as_str(), body.as_str()),
            ("Nasiko", "A request needs you")
        );
    }

    #[test]
    fn text_is_one_short_line() {
        let long = format!("Line one\nline\ttwo {}", "word ".repeat(60));
        let (_, body) = notification_text(
            PushContent::Full,
            "a",
            "input_required",
            &json!({ "message": long }),
        );
        assert!(body.chars().count() <= MAX_BODY_CHARS, "{body}");
        assert!(body.starts_with("Line one line two word"));
        assert!(body.ends_with('…'));
        assert!(!body.contains('\n'));
    }

    #[test]
    fn missing_fields_fall_back_to_a_fixed_line() {
        let (title, body) =
            notification_text(PushContent::Full, "  ", "input_required", &json!({}));
        assert_eq!(
            (title.as_str(), body.as_str()),
            ("Nasiko", "Has a question for you")
        );
    }
}
