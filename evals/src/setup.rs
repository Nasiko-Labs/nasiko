//! What an eval run tests: a model with request parameters, or a planner then an executor.
//! Parsing of `--model` values, labels, folder-safe slugs and router tags. Pure.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::grade::AgentExit;

/// Reasoning effort, as OpenRouter names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    const ALL: [(Effort, &'static str); 7] = [
        (Effort::None, "none"),
        (Effort::Minimal, "minimal"),
        (Effort::Low, "low"),
        (Effort::Medium, "medium"),
        (Effort::High, "high"),
        (Effort::Xhigh, "xhigh"),
        (Effort::Max, "max"),
    ];

    fn name(self) -> &'static str {
        Effort::ALL
            .iter()
            .find(|(e, _)| *e == self)
            .map_or("none", |(_, n)| n)
    }

    fn parse(text: &str) -> Option<Effort> {
        Effort::ALL
            .iter()
            .find(|(_, n)| *n == text)
            .map(|(e, _)| *e)
    }
}

/// Request parameters the router applies to every call of a phase. Fields are alphabetical:
/// that is the label order and the header's key order.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Params {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
}

impl Params {
    /// `k=v[,k=v]` with the keys effort, max_tokens, temperature and top_p.
    pub fn parse(text: &str) -> Result<Params, SetupError> {
        if text.trim().is_empty() {
            return Err(SetupError::EmptyParams);
        }
        let mut params = Params::default();
        let mut seen = BTreeSet::new();
        for pair in text.split(',') {
            let (key, value) = pair.split_once('=').ok_or_else(|| SetupError::BadValue {
                key: pair.to_string(),
                value: String::new(),
            })?;
            let (key, value) = (key.trim(), value.trim());
            if !seen.insert(key.to_string()) {
                return Err(SetupError::DuplicateKey(key.to_string()));
            }
            let bad = || SetupError::BadValue {
                key: key.to_string(),
                value: value.to_string(),
            };
            match key {
                "effort" => params.effort = Some(Effort::parse(value).ok_or_else(bad)?),
                "max_tokens" => {
                    params.max_tokens = Some(valid(value, |n: &u32| *n >= 1).ok_or_else(bad)?);
                }
                "temperature" => {
                    params.temperature =
                        Some(valid(value, |t: &f64| (0.0..=2.0).contains(t)).ok_or_else(bad)?);
                }
                "top_p" => {
                    params.top_p =
                        Some(valid(value, |p: &f64| *p > 0.0 && *p <= 1.0).ok_or_else(bad)?);
                }
                other => return Err(SetupError::UnknownKey(other.to_string())),
            }
        }
        Ok(params)
    }

    /// `effort=low,temperature=0.2`: set keys in alphabetical order; empty when none is set.
    pub fn canonical(&self) -> String {
        let mut parts = Vec::new();
        if let Some(e) = self.effort {
            parts.push(format!("effort={}", e.name()));
        }
        if let Some(n) = self.max_tokens {
            parts.push(format!("max_tokens={n}"));
        }
        if let Some(t) = self.temperature {
            parts.push(format!("temperature={t}"));
        }
        if let Some(p) = self.top_p {
            parts.push(format!("top_p={p}"));
        }
        parts.join(",")
    }

    /// The `x-nasiko-eval-params` header value: compact JSON of the set keys, alphabetical;
    /// `None` when no key is set.
    pub fn header_json(&self) -> Option<String> {
        if *self == Params::default() {
            return None;
        }
        serde_json::to_string(self).ok()
    }
}

/// `text` parsed as a `T` that passes `ok`.
fn valid<T: std::str::FromStr>(text: &str, ok: impl Fn(&T) -> bool) -> Option<T> {
    text.parse().ok().filter(ok)
}

/// One phase: a model short name from `config.json` and its parameters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PhaseSetup {
    pub model: String,
    pub params: Params,
}

impl PhaseSetup {
    /// `short` or `short@<canonical params>`.
    pub fn label(&self) -> String {
        match self.params.canonical().as_str() {
            "" => self.model.clone(),
            params => format!("{}@{params}", self.model),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Setup {
    Single(PhaseSetup),
    Planned { plan: PhaseSetup, build: PhaseSetup },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Plan,
    Build,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Phase::Plan => "plan",
            Phase::Build => "build",
        }
    }
}

/// One thing a run tests: its label in records and reports, its folder-safe slug, its setup.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub label: String,
    pub slug: String,
    pub setup: Setup,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum SetupError {
    #[error("unknown model {0:?}: not in config.json \"models\"")]
    UnknownModel(String),
    #[error("unknown parameter {0:?}: use effort, max_tokens, temperature or top_p")]
    UnknownKey(String),
    #[error("bad value {value:?} for {key}")]
    BadValue { key: String, value: String },
    #[error("parameter {0} is given twice")]
    DuplicateKey(String),
    #[error("empty parameter list after '@'")]
    EmptyParams,
    #[error("a planned setup needs a {} phase", .0.name())]
    MissingPhase(Phase),
    #[error("bad setup name {0:?}")]
    BadName(String),
    #[error("two entries (or a reserved name) share the folder name {0:?}")]
    SlugCollision(String),
    #[error("router tag {0:?} is longer than 128 characters")]
    TagTooLong(String),
}

/// The longest plan handed to the build phase; a longer one is cut on a character boundary.
pub const PLAN_MAX_BYTES: usize = 32 * 1024;

/// Whether a plan phase produced something the build phase can use.
#[derive(Debug, Clone, PartialEq)]
pub enum PlanOutcome {
    Usable { plan: String, truncated: bool },
    Failed(AgentExit),
}

/// Usable only when the planner finished (or hit its step limit) and left a non-empty final
/// reply. There is no fallback to building without a plan.
pub fn plan_outcome(exit: AgentExit, reply: Option<&str>) -> PlanOutcome {
    let text = reply.map(str::trim).unwrap_or_default();
    if !matches!(exit, AgentExit::Finished | AgentExit::StepLimit) || text.is_empty() {
        return PlanOutcome::Failed(exit);
    }
    if text.len() <= PLAN_MAX_BYTES {
        return PlanOutcome::Usable {
            plan: text.to_string(),
            truncated: false,
        };
    }
    let mut end = PLAN_MAX_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    PlanOutcome::Usable {
        plan: text[..end].to_string(),
        truncated: true,
    }
}

/// Longest slug, so tags stay well under the router's limit.
pub const MAX_SLUG: usize = 48;
/// The router's limit on an attempt tag.
pub const MAX_TAG: usize = 128;
/// A slug no entry may take: preflight tags use it.
pub const RESERVED_SLUG: &str = "preflight";

/// Parses `short[@params]` or `plan=<single>+build=<single>`. The label is `name` when given,
/// otherwise the canonical spec.
pub fn parse_entry(
    spec: &str,
    name: Option<&str>,
    models: &BTreeSet<String>,
) -> Result<Entry, SetupError> {
    let spec = spec.trim();
    let setup = if spec.starts_with("plan=") || spec.starts_with("build=") {
        parse_planned(spec, models)?
    } else {
        Setup::Single(parse_single(spec, models)?)
    };
    let label = match name {
        Some(n) if n.trim().is_empty() => return Err(SetupError::BadName(n.to_string())),
        Some(n) => n.to_string(),
        None => match &setup {
            Setup::Single(p) => p.label(),
            Setup::Planned { plan, build } => {
                format!("plan={}+build={}", plan.label(), build.label())
            }
        },
    };
    Ok(Entry {
        slug: slug(&label),
        label,
        setup,
    })
}

fn parse_single(spec: &str, models: &BTreeSet<String>) -> Result<PhaseSetup, SetupError> {
    let (model, params) = match spec.split_once('@') {
        Some((model, params)) => (model, Params::parse(params)?),
        None => (spec, Params::default()),
    };
    if !models.contains(model) {
        return Err(SetupError::UnknownModel(model.to_string()));
    }
    Ok(PhaseSetup {
        model: model.to_string(),
        params,
    })
}

fn parse_planned(spec: &str, models: &BTreeSet<String>) -> Result<Setup, SetupError> {
    let rest = spec
        .strip_prefix("plan=")
        .ok_or(SetupError::MissingPhase(Phase::Plan))?;
    let (plan, build) = rest
        .split_once("+build=")
        .ok_or(SetupError::MissingPhase(Phase::Build))?;
    Ok(Setup::Planned {
        plan: parse_single(plan, models)?,
        build: parse_single(build, models)?,
    })
}

/// The label with every character outside `[A-Za-z0-9._-]` made `-`, at most 48 characters.
pub fn slug(label: &str) -> String {
    label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .take(MAX_SLUG)
        .collect()
}

/// No entry may use the reserved slug, and no two entries one slug.
pub fn check_slugs(entries: &[Entry]) -> Result<(), SetupError> {
    let mut seen = BTreeSet::new();
    for e in entries {
        if e.slug == RESERVED_SLUG || !seen.insert(e.slug.as_str()) {
            return Err(SetupError::SlugCollision(e.slug.clone()));
        }
    }
    Ok(())
}

fn checked(tag: String) -> Result<String, SetupError> {
    if tag.len() > MAX_TAG {
        Err(SetupError::TagTooLong(tag))
    } else {
        Ok(tag)
    }
}

/// `<run>:<slug>:<instance>:<n>`.
pub fn attempt_tag(run: &str, slug: &str, instance: &str, n: u32) -> Result<String, SetupError> {
    checked(format!("{run}:{slug}:{instance}:{n}"))
}

/// The attempt tag plus `:plan` or `:build`.
pub fn phase_tag(attempt_tag: &str, phase: Phase) -> Result<String, SetupError> {
    checked(format!("{attempt_tag}:{}", phase.name()))
}

/// `<run>:preflight:<slug>.<phase>`.
pub fn preflight_tag(run: &str, slug: &str, phase: Phase) -> Result<String, SetupError> {
    checked(format!("{run}:{RESERVED_SLUG}:{slug}.{}", phase.name()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn models() -> BTreeSet<String> {
        ["sonnet", "opus", "haiku"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    fn entry(spec: &str) -> Result<Entry, SetupError> {
        parse_entry(spec, None, &models())
    }

    #[test]
    fn inline_params_canonicalise_order() {
        let e = entry("sonnet@temperature=0.2,effort=low").expect("parses");
        assert_eq!(e.label, "sonnet@effort=low,temperature=0.2");
        assert_eq!(e.slug, "sonnet-effort-low-temperature-0.2");
        let plain = entry("sonnet").expect("parses");
        assert_eq!(
            (plain.label.as_str(), plain.slug.as_str()),
            ("sonnet", "sonnet")
        );
    }

    #[test]
    fn bad_keys_values_and_duplicates_are_refused() {
        let bad = |spec: &str| entry(spec).expect_err(spec);
        assert!(matches!(
            bad("sonnet@effort=turbo"),
            SetupError::BadValue { .. }
        ));
        assert!(matches!(
            bad("sonnet@temperature=9"),
            SetupError::BadValue { .. }
        ));
        assert!(matches!(bad("sonnet@top_p=0"), SetupError::BadValue { .. }));
        assert!(matches!(
            bad("sonnet@max_tokens=0"),
            SetupError::BadValue { .. }
        ));
        assert_eq!(bad("sonnet@foo=1"), SetupError::UnknownKey("foo".into()));
        assert_eq!(
            bad("sonnet@effort=low,effort=high"),
            SetupError::DuplicateKey("effort".into())
        );
        assert_eq!(bad("sonnet@"), SetupError::EmptyParams);
        assert_eq!(
            bad("gpt@effort=low"),
            SetupError::UnknownModel("gpt".into())
        );
    }

    #[test]
    fn every_effort_value_parses() {
        for (text, effort) in [
            ("none", Effort::None),
            ("minimal", Effort::Minimal),
            ("low", Effort::Low),
            ("medium", Effort::Medium),
            ("high", Effort::High),
            ("xhigh", Effort::Xhigh),
            ("max", Effort::Max),
        ] {
            let p = Params::parse(&format!("effort={text}")).expect(text);
            assert_eq!(p.effort, Some(effort));
            assert_eq!(p.canonical(), format!("effort={text}"));
        }
    }

    #[test]
    fn a_planned_spec_names_both_phases() {
        let e = entry("plan=opus@effort=high+build=haiku").expect("parses");
        let Setup::Planned { plan, build } = &e.setup else {
            panic!("expected a planned setup");
        };
        assert_eq!(plan.model, "opus");
        assert_eq!(plan.params.effort, Some(Effort::High));
        assert_eq!(build.model, "haiku");
        assert_eq!(build.params, Params::default());
        assert_eq!(e.label, "plan=opus@effort=high+build=haiku");
        let named = parse_entry(
            "plan=opus@effort=high+build=haiku",
            Some("opus-plans-haiku"),
            &models(),
        )
        .expect("parses");
        assert_eq!(named.label, "opus-plans-haiku");
    }

    #[test]
    fn a_planned_spec_missing_a_phase_is_refused() {
        assert_eq!(
            entry("plan=opus"),
            Err(SetupError::MissingPhase(Phase::Build))
        );
    }

    #[test]
    fn slugs_hold_only_tag_characters_and_collisions_are_refused() {
        let long = format!("{}@x y/z", "a".repeat(54));
        let s = slug(&long);
        assert_eq!(s.len(), 48);
        assert!(
            s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        );
        let named = |label: &str| Entry {
            label: label.into(),
            slug: slug(label),
            setup: Setup::Single(PhaseSetup {
                model: "sonnet".into(),
                params: Params::default(),
            }),
        };
        assert_eq!(
            check_slugs(&[named("preflight")]),
            Err(SetupError::SlugCollision("preflight".into()))
        );
        assert_eq!(
            check_slugs(&[named("a b"), named("a/b")]),
            Err(SetupError::SlugCollision("a-b".into()))
        );
        assert_eq!(check_slugs(&[named("a"), named("b")]), Ok(()));
    }

    #[test]
    fn a_tag_past_128_is_refused_and_phase_tags_extend_it() {
        let instance = "i".repeat(125 - "r:s::1".len());
        let tag = attempt_tag("r", "s", &instance, 1).expect("125 characters fit");
        assert_eq!(tag.len(), 125);
        assert!(matches!(
            phase_tag(&tag, Phase::Build),
            Err(SetupError::TagTooLong(_))
        ));
        assert_eq!(
            phase_tag("r:s:i:1", Phase::Plan).expect("short"),
            "r:s:i:1:plan"
        );
        assert_eq!(
            preflight_tag("r", "s", Phase::Plan).expect("short"),
            "r:preflight:s.plan"
        );
    }

    #[test]
    fn a_plan_is_usable_only_when_finished_with_text() {
        let usable = |exit, reply| matches!(plan_outcome(exit, reply), PlanOutcome::Usable { .. });
        assert!(usable(AgentExit::Finished, Some("do x")));
        assert!(usable(AgentExit::StepLimit, Some("do x")));
        assert_eq!(
            plan_outcome(AgentExit::TimeLimit, Some("do x")),
            PlanOutcome::Failed(AgentExit::TimeLimit)
        );
        assert_eq!(
            plan_outcome(AgentExit::Crashed, None),
            PlanOutcome::Failed(AgentExit::Crashed)
        );
        assert_eq!(
            plan_outcome(AgentExit::Finished, Some("  ")),
            PlanOutcome::Failed(AgentExit::Finished)
        );
        let long = "é".repeat(20_000);
        let PlanOutcome::Usable { plan, truncated } =
            plan_outcome(AgentExit::Finished, Some(&long))
        else {
            panic!("a long plan is still usable");
        };
        assert!(truncated);
        assert!(plan.len() <= PLAN_MAX_BYTES && plan.len() > PLAN_MAX_BYTES - 4);
        assert!(plan.chars().all(|c| c == 'é'));
        let PlanOutcome::Usable { truncated, .. } = plan_outcome(AgentExit::Finished, Some("x"))
        else {
            panic!("usable");
        };
        assert!(!truncated);
    }

    #[test]
    fn the_header_value_is_the_wire_contract() {
        let p = Params::parse("temperature=0.2,effort=low").expect("parses");
        assert_eq!(
            p.header_json().as_deref(),
            Some(r#"{"effort":"low","temperature":0.2}"#)
        );
        assert_eq!(Params::default().header_json(), None);
    }
}
