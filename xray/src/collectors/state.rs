//! `state.memory_only`: conversation or task state kept only in the process.
//! A parked agent's workload is scaled to zero, so that state is gone on its
//! next call.
//!
//! Only partly visible in files: a module-level container written from a
//! function is the shape, but whether that function serves requests cannot be
//! told. So the rule warns and never blocks.

use crate::facts::CodeFacts;
use crate::rules::id;
use crate::schema::{Finding, Outcome};

pub fn collect(code: &CodeFacts) -> Vec<Finding> {
    if code.uses_state_api {
        return Vec::new();
    }
    code.shared_state_writes
        .iter()
        .map(|write| {
            Finding::in_source(
                id::STATE_MEMORY_ONLY,
                Outcome::Gap,
                format!(
                    "The code keeps state in the module-level {}, written per call.",
                    write.value
                ),
            )
            .at(write.at.clone())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collectors::rule_ids;
    use crate::languages::python::facts_from_source;

    /// The PRD's example: conversations kept in a dict.
    #[test]
    fn a_module_dict_written_per_call_is_memory_only_state() {
        let findings = collect(&facts_from_source(
            "conversations = {}\n\
             async def handle(user, msg):\n\
             \x20\x20\x20\x20conversations.setdefault(user, []).append(msg)\n\
             \x20\x20\x20\x20conversations[user] = msg\n",
        ));
        assert_eq!(rule_ids(&findings), [id::STATE_MEMORY_ONLY]);
        assert!(findings[0].detail.contains("conversations"));
        assert_eq!(findings[0].location.as_ref().map(|at| at.line), Some(3));
    }

    #[test]
    fn an_agent_using_the_state_api_is_fine() {
        let findings = collect(&facts_from_source(
            "import os\nSTATE = os.environ[\"NASIKO_STATE_URL\"]\ncache = {}\n\
             def handle(k, v):\n    cache[k] = v\n",
        ));
        assert!(findings.is_empty());
    }

    /// A container only read in requests, or only filled at import, is fine.
    #[test]
    fn a_container_never_written_per_call_is_fine() {
        let findings = collect(&facts_from_source(
            "TOOLS = {}\nTOOLS[\"a\"] = 1\ndef handle(k):\n    return TOOLS.get(k)\n",
        ));
        assert!(findings.is_empty());
    }
}
