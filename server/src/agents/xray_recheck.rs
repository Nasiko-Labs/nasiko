//! Agent X-ray again when its rules change (PRD 009, Phase 3). A server that starts with a new
//! rules version (`nasiko_xray::rules::RULE_VERSION`) re-checks every deployed agent from its
//! image, so the agent page shows what the current rules find, not what older ones found.
//!
//! One replica does it (`nasiko_leader::single_flight`), a few agents at a time, in the
//! background. Each check is an ordinary image check (`xray_image`) stored with the way in
//! `recheck`; nothing else happens: no agent is stopped, woken or redeployed, and there is no live
//! check (a parked agent stays parked). An agent is due when its latest report was made under
//! another rules version, or it has none (it was deployed before X-ray). A server stopped part way
//! leaves the rest due, and the next start goes on with them.
//!
//! Only images X-ray reads are re-checked: one in the platform's registry. Any other image stores
//! no report, so the agent stays due; finding that costs no request.

use futures::StreamExt;
use nasiko_xray::rules;
use uuid::Uuid;

use super::xray::WayIn;
use super::xray_image::{self, ImageAt, ImageCheck};
use crate::state::AppState;

/// Agents checked at once. Each image check holds its layers in memory (up to
/// `xray_image::MAX_IMAGE_BYTES`), so this stays small.
const AT_ONCE: usize = 2;

/// Agents read from the database per page.
const PAGE: i64 = 50;

const LOCK: nasiko_leader::LockKey = nasiko_leader::LockKey::named("server.xray_recheck");

/// The startup pass: re-checks every agent that is due, on one replica. Does nothing while
/// `XRAY_ENABLED` is off or another replica is already doing it.
pub async fn run_at_startup(state: AppState) {
    if !state.config.xray_enabled {
        return;
    }
    let db = state.db.clone();
    let done = nasiko_leader::single_flight(&db, LOCK, || recheck_due(&state)).await;
    match done {
        Some(Ok(0)) | None => {}
        Some(Ok(checked)) => tracing::info!(
            checked,
            rules = rules::RULE_VERSION,
            "agent x-ray: re-checked agents under the current rules"
        ),
        Some(Err(e)) => tracing::warn!(error = %e, "agent x-ray: re-check stopped"),
    }
}

/// Re-checks every agent that is due, [`AT_ONCE`] at a time. Returns how many were checked.
pub async fn recheck_due(state: &AppState) -> Result<usize, sqlx::Error> {
    let mut checked = 0;
    let mut after = Uuid::nil();
    loop {
        let due = due_agents(&state.db, after).await?;
        let Some(last) = due.last() else {
            return Ok(checked);
        };
        after = last.id;
        checked += futures::stream::iter(due)
            .map(|agent| recheck(state, agent))
            .buffer_unordered(AT_ONCE)
            .filter(|stored| std::future::ready(*stored))
            .count()
            .await;
    }
}

#[derive(sqlx::FromRow)]
struct DueAgent {
    id: Uuid,
    image: String,
}

/// The next page of deployed agents, after `after`, whose latest report is not under the current
/// rules. Framework agents only: a connector, a coding agent or a harness agent gets no report,
/// and an external agent has no image.
async fn due_agents(db: &sqlx::PgPool, after: Uuid) -> Result<Vec<DueAgent>, sqlx::Error> {
    sqlx::query_as(
        "SELECT a.id, a.image FROM agents a \
         WHERE a.id > $1 AND a.deleted_at IS NULL AND a.workload_kind = 'agent' \
           AND a.status IN ('running', 'parked', 'stopped') \
           AND a.image IS NOT NULL AND a.image <> '' \
           AND (SELECT r.rule_version FROM agent_xray_reports r WHERE r.agent_id = a.id \
                ORDER BY r.created_at DESC LIMIT 1) IS DISTINCT FROM $2 \
         ORDER BY a.id LIMIT $3",
    )
    .bind(after)
    .bind(rules::RULE_VERSION)
    .bind(PAGE)
    .fetch_all(db)
    .await
}

/// Checks one agent's image against what a redeploy would give it: its own env names and the
/// ports its last deploy routed to. `true` when a report was stored.
async fn recheck(state: &AppState, agent: DueAgent) -> bool {
    let mut env = state.agent_env(agent.id).await;
    let ports = super::recorded_ports(&state.db, agent.id, &mut env).await;
    let image = super::qualify_deploy_image(&state.config.agent_image_registry, &agent.image);
    let check = ImageCheck {
        agent_id: agent.id,
        actor_id: None,
        way_in: WayIn::Recheck,
        image: ImageAt::Platform(image),
        caller_env_names: Vec::new(),
        ports,
    };
    xray_image::check_image(state, check).await.is_some()
}
