use std::path::Path;

use serde_json::Value;

use crate::facts::{CodeFacts, locate};
use crate::rules::id;
use crate::schema::{Finding, Outcome};

const CARD_FILE: &str = "AgentCard.json";

/// The agent card rules, over the same manifest file
/// `detect_version_from_dir` (`oss/server/src/agents/upload.rs`) reads.
pub fn collect(dir: &Path, code: &CodeFacts) -> Vec<Finding> {
    let card = read_card(dir);
    let mut findings: Vec<Finding> = card_problem(&card, code).into_iter().collect();
    if let CardFile::Parsed { text, card } = &card {
        findings.extend(skills_problem(text, card));
    }
    findings
}

/// What is on disk at `AgentCard.json`.
enum CardFile {
    Absent,
    Unreadable,
    Invalid,
    Parsed { text: String, card: Value },
}

fn read_card(dir: &Path) -> CardFile {
    let path = dir.join(CARD_FILE);
    if !path.exists() {
        return CardFile::Absent;
    }
    let Ok(text) = std::fs::read_to_string(&path) else {
        return CardFile::Unreadable;
    };
    match serde_json::from_str(&text) {
        Ok(card) => CardFile::Parsed { text, card },
        Err(_) => CardFile::Invalid,
    }
}

/// `invocation.no_agent_card`: a card that is absent, unreadable or missing
/// the two fields that make an agent routable via A2A (`protocolVersion`,
/// `preferredTransport`) leaves the agent equally unroutable; the detail says
/// which. Key presence only, not value type, matching `nasiko validate`
/// (`oss/cli/src/commands/validate.rs`): a numeric `protocolVersion` was
/// confirmed to build and run fine.
fn card_problem(card: &CardFile, code: &CodeFacts) -> Option<Finding> {
    let (outcome, detail) = match card {
        // Confirmed false gap, verified against a real deployed agent: no
        // static card, yet the agent builds one in code and served it. A
        // file-only check can't tell that from an unreachable agent, so it is
        // `Unknown` and the live check settles it.
        CardFile::Absent => {
            return Some(match &code.agent_card_construction {
                Some(construction) => Finding::in_source(
                    id::NO_AGENT_CARD,
                    Outcome::Unknown,
                    "There is no AgentCard.json, but the code builds an AgentCard at runtime.",
                )
                .at(construction.clone()),
                None => Finding::in_source(
                    id::NO_AGENT_CARD,
                    Outcome::Gap,
                    "There is no AgentCard.json, and the code does not build an AgentCard.",
                ),
            });
        }
        CardFile::Unreadable => (
            Outcome::Unknown,
            "AgentCard.json exists but could not be read.".to_string(),
        ),
        CardFile::Invalid => (
            Outcome::Gap,
            "AgentCard.json is not valid JSON.".to_string(),
        ),
        CardFile::Parsed { card, .. } => {
            let missing: Vec<&str> = ["protocolVersion", "preferredTransport"]
                .into_iter()
                .filter(|field| card.get(field).is_none())
                .collect();
            if missing.is_empty() {
                return None;
            }
            (
                Outcome::Gap,
                format!("AgentCard.json is missing {}.", missing.join(" and ")),
            )
        }
    };
    Some(Finding::in_source(id::NO_AGENT_CARD, outcome, detail))
}

/// `invocation.card_without_skills`: the orchestrator routes on a card's
/// skills and their descriptions, so a card with none, or with a skill it
/// cannot read, is rarely chosen. A card built in code is settled by the live
/// check instead.
fn skills_problem(text: &str, card: &Value) -> Option<Finding> {
    let detail = match card.get("skills").and_then(Value::as_array) {
        None => "AgentCard.json lists no skills.".to_string(),
        Some(skills) if skills.is_empty() => "AgentCard.json lists no skills.".to_string(),
        Some(skills) => {
            let undescribed: Vec<String> = skills
                .iter()
                .enumerate()
                .filter(|(_, skill)| !has_description(skill))
                .map(|(index, skill)| skill_name(skill, index))
                .collect();
            if undescribed.is_empty() {
                return None;
            }
            format!(
                "AgentCard.json has skills with no description: {}.",
                undescribed.join(", ")
            )
        }
    };
    let at = text.find("\"skills\"").map_or_else(
        || locate(CARD_FILE, text, 0, 0),
        |start| locate(CARD_FILE, text, start, start + "\"skills\"".len()),
    );
    Some(Finding::in_source(id::CARD_WITHOUT_SKILLS, Outcome::Gap, detail).at(at))
}

fn has_description(skill: &Value) -> bool {
    skill
        .get("description")
        .and_then(Value::as_str)
        .is_some_and(|d| !d.trim().is_empty())
}

/// A skill's `id`, else its `name`, else its position.
fn skill_name(skill: &Value, index: usize) -> String {
    ["id", "name"]
        .iter()
        .find_map(|key| skill.get(key).and_then(Value::as_str))
        .map_or_else(|| format!("skill {}", index + 1), str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::languages::LanguageReader;
    use crate::languages::python::PythonReader;

    fn load_sources(dir: &Path) -> CodeFacts {
        PythonReader.read(dir)
    }
    use crate::collectors::{outcome, rule_ids};
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn gap_when_agent_card_missing() {
        let dir = tempdir().unwrap();
        assert_eq!(
            outcome(&collect(dir.path(), &load_sources(dir.path()))),
            Outcome::Gap
        );
    }

    /// Regression test for a confirmed false-gap, verified end-to-end against
    /// a real deployed agent: no AgentCard.json on disk, but the source
    /// builds one in code — the agent served a fully valid card and
    /// completed a real A2A chat task through the platform. Mirrors the real
    /// agent's actual import/construction shape.
    #[test]
    fn unknown_not_gap_when_agent_card_is_built_in_code() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("main.py"),
            "from a2a.types import AgentCapabilities, AgentCard, AgentInterface, AgentSkill\n\
             \n\
             agent_card = AgentCard(\n\
             \x20\x20\x20\x20name=\"Translator Agent\",\n\
             )\n",
        )
        .unwrap();
        let result = collect(dir.path(), &load_sources(dir.path()));
        assert_eq!(outcome(&result), Outcome::Unknown);
        assert_eq!(rule_ids(&result), [id::NO_AGENT_CARD]);
    }

    /// Merely importing the name (without ever constructing one) is not
    /// evidence of a dynamic card — stays a confident Gap.
    #[test]
    fn gap_when_agent_card_only_imported_never_constructed() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("main.py"),
            "from a2a.types import AgentCard\n# never actually built\n",
        )
        .unwrap();
        assert_eq!(
            outcome(&collect(dir.path(), &load_sources(dir.path()))),
            Outcome::Gap
        );
    }

    /// A vendored copy of the SDK's own class definition isn't a call site —
    /// must not be mistaken for the agent's own code constructing a card.
    #[test]
    fn gap_when_only_a_class_definition_is_present() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("vendored_types.py"),
            "import dataclasses\nclass AgentCard(BaseModel):\n    name: str\n",
        )
        .unwrap();
        assert_eq!(
            outcome(&collect(dir.path(), &load_sources(dir.path()))),
            Outcome::Gap
        );
    }

    #[test]
    fn gap_when_fields_missing() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("AgentCard.json"), "{\"name\": \"test\"}").unwrap();
        assert_eq!(
            outcome(&collect(dir.path(), &load_sources(dir.path()))),
            Outcome::Gap
        );
    }

    #[test]
    fn pass_when_both_fields_present() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("AgentCard.json"),
            r#"{"protocolVersion": "0.2.9", "preferredTransport": "JSONRPC", "skills": [{"id": "echo", "description": "Echoes"}]}"#,
        )
        .unwrap();
        assert_eq!(
            outcome(&collect(dir.path(), &load_sources(dir.path()))),
            Outcome::Pass
        );
    }

    /// Regression test for a confirmed false-gap bug: a non-string
    /// `protocolVersion` was verified end-to-end to build and deploy fine,
    /// and the platform's own `nasiko validate` CLI only checks key
    /// presence — but this collector previously also required a string type.
    #[test]
    fn pass_when_protocol_version_is_not_a_string() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("AgentCard.json"),
            r#"{"protocolVersion": 0.29, "preferredTransport": "JSONRPC", "skills": [{"id": "echo", "description": "Echoes"}]}"#,
        )
        .unwrap();
        assert_eq!(
            outcome(&collect(dir.path(), &load_sources(dir.path()))),
            Outcome::Pass
        );
    }

    /// Regression: confirmed false gap. An aliased import meant the call site
    /// used a different name, so the agent was reported as not A2A-addressable
    /// at blocking severity — the most damaging claim this collector makes.
    #[test]
    fn unknown_not_gap_when_the_agent_card_is_built_under_an_alias() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("main.py"),
            "from a2a.types import AgentCard as Card\n\
             card = Card(name=\"x\")\n",
        )
        .unwrap();
        let r = collect(dir.path(), &load_sources(dir.path()));
        assert_eq!(outcome(&r), Outcome::Unknown);
        assert_eq!(rule_ids(&r), [id::NO_AGENT_CARD]);
    }

    fn with_card(card: &str) -> Vec<Finding> {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("AgentCard.json"), card).unwrap();
        collect(dir.path(), &load_sources(dir.path()))
    }

    const ROUTABLE: &str = r#""protocolVersion": "0.3.0", "preferredTransport": "JSONRPC""#;

    #[test]
    fn a_card_with_no_skills_warns() {
        for skills in ["", r#", "skills": []"#, r#", "skills": "x""#] {
            let findings = with_card(&format!("{{{ROUTABLE}{skills}}}"));
            assert_eq!(rule_ids(&findings), [id::CARD_WITHOUT_SKILLS], "{skills}");
        }
    }

    #[test]
    fn a_skill_without_a_description_is_named_and_located() {
        let card = format!(
            "{{{ROUTABLE},\n\"skills\": [\n{{\"id\": \"translate\", \"description\": \"Translates\"}},\n{{\"id\": \"summarise\"}},\n{{\"description\": \" \"}}]}}"
        );
        let findings = with_card(&card);
        assert_eq!(rule_ids(&findings), [id::CARD_WITHOUT_SKILLS]);
        assert!(
            findings[0].detail.contains("summarise, skill 3"),
            "{}",
            findings[0].detail
        );
        assert_eq!(findings[0].location.as_ref().map(|at| at.line), Some(2));
    }

    #[test]
    fn described_skills_are_fine() {
        let card =
            format!("{{{ROUTABLE}, \"skills\": [{{\"id\": \"a\", \"description\": \"Does a\"}}]}}");
        assert!(with_card(&card).is_empty());
    }

    /// A card built in code is checked live, not here.
    #[test]
    fn no_card_file_means_no_skills_finding() {
        let dir = tempdir().unwrap();
        let findings = collect(dir.path(), &load_sources(dir.path()));
        assert_eq!(rule_ids(&findings), [id::NO_AGENT_CARD]);
    }
}
