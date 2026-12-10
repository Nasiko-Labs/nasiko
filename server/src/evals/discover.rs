//! Who is looking and which of their sessions can become tasks: the Evals pages' context, the
//! session list New eval picks from, and the labels Observe › Sessions shows beside Claude Code
//! sessions.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

use super::forge;
use super::insights::CLAUDE;
use super::sessions::{self, Ineligible, SessionSummary};
use super::store::{self, Dataset};
use super::view::default_name;
use crate::state::AppState;

/// Sessions the New eval list shows, newest first (plus any it is asked to include).
const SESSIONS_SHOWN: i64 = 100;
/// Evals read to tell which sessions are already in one.
const EVALS_READ: i64 = 200;

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Context {
    /// `engineer` everywhere this server answers: the organisation views come with teams.
    pub role: &'static str,
    pub team: Option<String>,
    pub email: String,
    pub teams: Vec<String>,
    pub repos: Vec<String>,
    #[schema(value_type = Option<Object>)]
    pub coverage: Option<serde_json::Value>,
    #[schema(value_type = Vec<Object>)]
    pub schedules: Vec<serde_json::Value>,
    /// Whether the person's GitHub account is connected (repositories are read through it).
    pub github_connected: bool,
    /// Whether this server keeps coding sessions' chat history, which tasks are built from.
    pub chat_history: bool,
    /// Whether this server builds and runs evals (`EVAL_ENABLED` and a container backend).
    pub runner_available: bool,
    /// Whether the person may see everyone's eval results (`GET /api/evals/team`): admins.
    pub can_view_team: bool,
}

pub async fn context(
    state: &AppState,
    user_id: Uuid,
    runner_available: bool,
    can_view_team: bool,
) -> Result<Context> {
    let email: Option<String> = sqlx::query_scalar("SELECT email FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_optional(&state.db)
        .await?;
    Ok(Context {
        role: "engineer",
        team: None,
        email: email.unwrap_or_default(),
        teams: Vec::new(),
        repos: Vec::new(),
        coverage: None,
        schedules: Vec::new(),
        github_connected: forge::connection(state, user_id).await.is_ok(),
        chat_history: state.config.coding_agent_ingest.accept_chat_history,
        runner_available,
        can_view_team,
    })
}

/// One session in New eval's list.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct EvalSession {
    pub id: String,
    pub title: String,
    pub repo: String,
    pub started_at: DateTime<Utc>,
    pub turns: i64,
    pub cost: f64,
    /// Can it become a task: `ready`, `no_tests`, `no_code` or `no_commit`.
    pub label: &'static str,
    /// `not_tried`, `building`, `in_eval` or `cant_use`.
    pub status: &'static str,
    pub eval_name: Option<String>,
    pub reason: Option<&'static str>,
    pub person: String,
    pub team: String,
    /// `bug_fix`, `feature`, `review`, `refactor`, `tests` or `unknown` (an estimate).
    #[schema(value_type = String)]
    pub work_type: nasiko_evals::work_type::WorkType,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SessionGroup {
    pub repo: String,
    pub team: String,
    pub sessions: usize,
    pub spend: f64,
    pub built: usize,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct EvalSessions {
    pub sessions: Vec<EvalSession>,
    pub groups: Vec<SessionGroup>,
}

/// What earlier evals learned about a session: the newest outcome, and the eval it is in.
#[derive(Default)]
struct Seen<'a> {
    outcome: Option<&'a str>,
    building: bool,
    in_eval: Option<String>,
}

fn seen<'a>(evals: &'a [Dataset], session_id: &str) -> Seen<'a> {
    let mut seen = Seen::default();
    // Newest first: the first answer wins.
    for d in evals
        .iter()
        .filter(|d| d.session_ids.iter().any(|s| s == session_id))
    {
        let outcome = d.outcomes.0.get(session_id).map(String::as_str);
        if outcome.is_none() && matches!(d.status.as_str(), "harvesting" | "preparing") {
            seen.building = true;
        }
        if seen.outcome.is_none() {
            seen.outcome = outcome;
        }
        if seen.in_eval.is_none() && outcome == Some("task") {
            seen.in_eval = Some(
                d.name
                    .clone()
                    .unwrap_or_else(|| default_name(None, d.created_at)),
            );
        }
    }
    seen
}

/// The label for a session: what an earlier eval found, else what can be told without GitHub's
/// history.
fn label(outcome: Option<&str>, ineligible: Option<Ineligible>) -> &'static str {
    match outcome {
        Some("task") => return "ready",
        Some("no_tests") => return "no_tests",
        Some(o) => match super::view::session_reason(o) {
            "no_code" => return "no_code",
            "no_commit" => return "no_commit",
            _ => {}
        },
        None => {}
    }
    match ineligible {
        None => "ready",
        Some(Ineligible::NoChatHistory | Ineligible::NoEdits | Ineligible::UnsupportedHarness) => {
            "no_code"
        }
        Some(_) => "no_commit",
    }
}

/// The person's Claude Code sessions with their labels: the newest, with `include` first.
pub async fn sessions(state: &AppState, user_id: Uuid, include: &[String]) -> Result<EvalSessions> {
    let db = &state.db;
    let mut list = if include.is_empty() {
        Vec::new()
    } else {
        sessions::sessions(
            db,
            user_id,
            CLAUDE,
            None,
            Some(include),
            include.len() as i64,
        )
        .await?
    };
    for s in sessions::sessions(db, user_id, CLAUDE, None, None, SESSIONS_SHOWN).await? {
        if !list.iter().any(|x| x.session_id == s.session_id) {
            list.push(s);
        }
    }
    let out = describe(state, user_id, list).await?;
    let mut groups: BTreeMap<String, SessionGroup> = BTreeMap::new();
    for s in out.iter().filter(|s| !s.repo.is_empty()) {
        let g = groups
            .entry(s.repo.clone())
            .or_insert_with(|| SessionGroup {
                repo: s.repo.clone(),
                team: String::new(),
                sessions: 0,
                spend: 0.0,
                built: 0,
            });
        g.sessions += 1;
        g.spend = ((g.spend + s.cost) * 100.0).round() / 100.0;
        g.built += usize::from(s.status == "in_eval");
    }
    Ok(EvalSessions {
        sessions: out,
        groups: groups.into_values().collect(),
    })
}

/// Labels and status for each session, from earlier evals and what can be checked now.
async fn describe(
    state: &AppState,
    user_id: Uuid,
    list: Vec<SessionSummary>,
) -> Result<Vec<EvalSession>> {
    let db = &state.db;
    let evals = store::users_datasets(db, user_id, EVALS_READ).await?;
    let person: String =
        sqlx::query_scalar("SELECT COALESCE(display_name, username) FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_optional(db)
            .await?
            .unwrap_or_default();
    let readable = readable_repos(state, user_id, &list).await;
    let mut out = Vec::with_capacity(list.len());
    for mut s in list {
        sessions::judge(CLAUDE, &mut s, |repo| {
            readable.as_ref().map(|r| r.contains(repo))
        });
        let seen = seen(&evals, &s.session_id);
        let label = label(seen.outcome, s.ineligible_reason);
        let (status, reason) = if seen.building {
            ("building", None)
        } else if seen.in_eval.is_some() {
            ("in_eval", None)
        } else if matches!(label, "no_tests" | "no_code") {
            ("cant_use", Some(label))
        } else {
            ("not_tried", None)
        };
        out.push(EvalSession {
            work_type: nasiko_evals::work_type::estimate(
                s.first_prompt.as_deref().unwrap_or(&s.title),
                &[],
            ),
            id: s.session_id,
            title: s.title,
            repo: s.repo.unwrap_or_default(),
            started_at: s.started_at,
            turns: s.turns,
            cost: (s.cost_usd * 100.0).round() / 100.0,
            label,
            status,
            eval_name: seen.in_eval.filter(|_| status == "in_eval"),
            reason,
            person: person.clone(),
            team: String::new(),
        });
    }
    Ok(out)
}

/// Labels for Observe › Sessions rows: Claude Code sessions as New eval labels them, other
/// harnesses' as not supported (`codex`), and anything else (an agent's chat) as `agent`.
pub async fn eligibility(
    state: &AppState,
    user_id: Uuid,
    ids: &[String],
) -> Result<BTreeMap<String, &'static str>> {
    let claude = sessions::sessions(
        &state.db,
        user_id,
        CLAUDE,
        None,
        Some(ids),
        ids.len() as i64,
    )
    .await?;
    let mut labels: BTreeMap<String, &'static str> = describe(state, user_id, claude)
        .await?
        .into_iter()
        .map(|s| (s.id, s.label))
        .collect();
    let missing: Vec<String> = ids
        .iter()
        .filter(|id| !labels.contains_key(*id))
        .cloned()
        .collect();
    if !missing.is_empty() {
        let kinds: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT cs.session_id, a.coding_agent_integration_id FROM chat_sessions cs \
             LEFT JOIN agents a ON a.id = cs.agent_id \
             WHERE cs.user_id = $1 AND cs.session_id = ANY($2)",
        )
        .bind(user_id)
        .bind(&missing)
        .persistent(false)
        .fetch_all(&state.db)
        .await?;
        for (id, integration) in kinds {
            let label = match integration.as_deref() {
                Some(CLAUDE) => continue,
                Some(_) => "codex",
                None => "agent",
            };
            labels.insert(id, label);
        }
    }
    Ok(labels)
}

/// The GitHub repositories among the sessions' that the person's account can read; `None` when
/// GitHub is not connected.
pub async fn readable_repos(
    state: &AppState,
    user_id: Uuid,
    list: &[SessionSummary],
) -> Option<BTreeSet<String>> {
    let (svc, token) = forge::connection(state, user_id).await.ok()?;
    let repos: BTreeSet<&str> = list
        .iter()
        .filter(|s| s.repo_host.as_deref() == Some("github.com"))
        .filter_map(|s| s.repo.as_deref())
        .collect();
    let mut readable = BTreeSet::new();
    for repo in repos {
        if let Ok(Some(info)) = svc.repo(&token, repo).await {
            readable.insert(repo.to_string());
            readable.insert(info.full_name);
        }
    }
    Some(readable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_earlier_outcome_decides_the_label_before_the_checks() {
        assert_eq!(label(Some("task"), Some(Ineligible::NoRepo)), "ready");
        assert_eq!(label(Some("no_tests"), None), "no_tests");
        assert_eq!(label(Some("no_match"), None), "no_commit");
        assert_eq!(label(Some("unreadable"), None), "ready");
        assert_eq!(label(None, Some(Ineligible::NoEdits)), "no_code");
        assert_eq!(label(None, Some(Ineligible::NotGithub)), "no_commit");
        assert_eq!(label(None, None), "ready");
    }
}
