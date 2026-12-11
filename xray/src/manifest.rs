use std::path::Path;

use serde_json::Value;

use crate::languages::python::ENTRYPOINTS;
use crate::schema::AgentFacts;

/// Reads `AgentCard.json`'s declared `skills`/`capabilities`, plus which
/// entry-point file is present, satisfying PRD 9.2 ("what the agent does").
/// Deliberately declarative only: reports what the manifest says, never
/// infers purpose (§17.7 — inferring purpose would breach the 9.1
/// static-analysis boundary the same way executing the agent would).
pub fn collect_facts(dir: &Path) -> AgentFacts {
    let entry_point = ENTRYPOINTS
        .iter()
        .find(|p| dir.join(p).exists())
        .map(|p| p.to_string());

    let card_path = dir.join("AgentCard.json");
    // No card on disk at all is a normal, well-understood shape — several real
    // agents build their card in code instead (see
    // `invocation::constructs_agent_card_dynamically`). So absence yields empty
    // facts *without* the unreadable flag; only a card we tried and failed to
    // use sets it.
    if !card_path.exists() {
        return AgentFacts {
            entry_point,
            ..Default::default()
        };
    }

    let unreadable = || AgentFacts {
        entry_point: entry_point.clone(),
        card_unreadable: true,
        ..Default::default()
    };

    let Ok(contents) = std::fs::read_to_string(&card_path) else {
        return unreadable();
    };
    let Ok(card) = serde_json::from_str::<Value>(&contents) else {
        return unreadable();
    };

    AgentFacts {
        entry_point,
        skills: declared_skills(&card),
        capabilities: enabled_capabilities(&card),
        card_unreadable: false,
        source_not_read: None,
    }
}

fn declared_skills(card: &Value) -> Vec<String> {
    card.get("skills")
        .and_then(Value::as_array)
        .map(|skills| {
            skills
                .iter()
                .filter_map(|skill| skill.get("name").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// `AgentCard.json`'s `capabilities` object is a map of flags
/// (`{"streaming": true, "pushNotifications": false, ...}`) — only the ones
/// declared `true` count as an enabled capability.
fn enabled_capabilities(card: &Value) -> Vec<String> {
    card.get("capabilities")
        .and_then(Value::as_object)
        .map(|capabilities| {
            capabilities
                .iter()
                .filter(|(_, enabled)| enabled.as_bool() == Some(true))
                .map(|(name, _)| name.clone())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn empty_facts_when_nothing_present() {
        let dir = tempdir().unwrap();
        let facts = collect_facts(dir.path());
        assert_eq!(facts.entry_point, None);
        assert!(facts.skills.is_empty());
        assert!(facts.capabilities.is_empty());
        // No card is a normal shape, not a broken one.
        assert!(!facts.card_unreadable);
    }

    /// Regression: a malformed card and a card declaring nothing produced
    /// byte-identical facts, so an empty facts block couldn't be interpreted.
    #[test]
    fn a_malformed_card_is_distinguishable_from_one_that_declares_nothing() {
        let broken = tempdir().unwrap();
        fs::write(broken.path().join("AgentCard.json"), "{\"skills\": [ oops").unwrap();
        let broken_facts = collect_facts(broken.path());

        let empty = tempdir().unwrap();
        fs::write(empty.path().join("AgentCard.json"), "{}").unwrap();
        let empty_facts = collect_facts(empty.path());

        assert!(broken_facts.card_unreadable);
        assert!(!empty_facts.card_unreadable);
        // Both still report nothing declared — the flag is the only difference,
        // and it's the one that makes the two tellable apart.
        assert!(broken_facts.skills.is_empty() && empty_facts.skills.is_empty());
    }

    /// The entry point is read off the filesystem, not the card, so a broken
    /// card must not cost us that fact too.
    #[test]
    fn a_malformed_card_still_reports_the_entry_point() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("main.py"), "").unwrap();
        fs::write(dir.path().join("AgentCard.json"), "not json").unwrap();
        let facts = collect_facts(dir.path());
        assert_eq!(facts.entry_point.as_deref(), Some("main.py"));
        assert!(facts.card_unreadable);
    }

    #[test]
    fn reads_entry_point_skills_and_enabled_capabilities() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("main.py"), "").unwrap();
        fs::write(
            dir.path().join("AgentCard.json"),
            r#"{
                "skills": [{"name": "Answer Questions"}, {"name": "Summarize"}],
                "capabilities": {"streaming": true, "pushNotifications": false}
            }"#,
        )
        .unwrap();

        let facts = collect_facts(dir.path());
        assert_eq!(facts.entry_point.as_deref(), Some("main.py"));
        assert_eq!(facts.skills, vec!["Answer Questions", "Summarize"]);
        assert_eq!(facts.capabilities, vec!["streaming"]);
    }
}
