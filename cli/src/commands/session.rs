//! `nasiko session new|show|ls|mode|suspend|rm`: harness sessions on the active cluster.

use anyhow::{Result, bail};
use nasiko_types::session_mode::SessionMode;
use nasiko_utils::display::opt_dash;
use serde::{Deserialize, Serialize};
use tabled::settings::{Alignment, Style};
use tabled::{Table, Tabled};

use crate::api::{Client, urlencode};

/// Sessions per request when listing, the server's maximum.
const PAGE_SIZE: u32 = 200;

const NOT_FOUND: &str = "session not found (or not yours)";

/// `oss/server/src/sessions/routes.rs::SessionView`.
#[derive(Debug, Deserialize, Serialize)]
pub struct Session {
    pub session_id: String,
    pub harness: Option<String>,
    pub agent_id: Option<String>,
    pub runtime_state: String,
    pub sandbox_ref: Option<String>,
    pub last_turn_at: Option<String>,
    pub suspended_at: Option<String>,
    pub workspace_repo: Option<String>,
    /// The mode the user picked; `None` until they pick one.
    #[serde(default)]
    pub desired_mode: Option<String>,
}

/// What `session ls` asks for.
pub struct ListQuery<'a> {
    pub harness: Option<&'a str>,
    pub state: Option<&'a str>,
    /// Follow every page instead of stopping after the first.
    pub all: bool,
    pub json: bool,
}

/// A paged envelope with `data` left undecoded.
#[derive(Debug, Deserialize)]
struct RawPage {
    data: Vec<serde_json::Value>,
    #[serde(default)]
    has_more: bool,
    next_cursor: Option<String>,
}

/// The envelope with `data` left undecoded, so `--json` passes unknown fields through.
#[derive(Debug, Deserialize)]
struct RawEnvelope {
    data: serde_json::Value,
}

#[derive(Serialize)]
struct NewSession<'a> {
    harness: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<&'a str>,
    /// The mode the session starts in; the server sets its sandbox up for it when it opens.
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<&'a str>,
}

#[derive(Serialize)]
struct PickMode<'a> {
    mode: &'a str,
}

/// What `PUT /sessions/{id}/mode` answers (`sessions/routes.rs::put_session_mode`).
#[derive(Debug, Deserialize)]
struct Picked {
    desired: String,
    /// The harness mode the pick runs in; absent from a server older than harness modes.
    #[serde(default)]
    mode_id: Option<String>,
    effective: String,
    #[serde(default)]
    warnings: Vec<String>,
}

/// What `GET /sessions/{id}/modes` answers (`sessions/modes.rs::ModesView`).
#[derive(Debug, Deserialize)]
struct ModesView {
    /// The harness's own modes; empty from a server older than them.
    #[serde(default)]
    modes: Vec<HarnessMode>,
    /// The harness mode the session runs in.
    #[serde(default)]
    current_mode_id: Option<String>,
    desired: Option<String>,
    effective: String,
    ceiling: String,
    #[serde(default)]
    canonical: Vec<CanonicalChoice>,
    #[serde(default)]
    agent_modes: Vec<AgentModeChoice>,
    current_agent_mode_id: Option<String>,
    #[serde(default)]
    warnings: Vec<String>,
}

/// One of the harness's own modes and the level it counts as.
#[derive(Debug, Deserialize)]
struct HarnessMode {
    id: String,
    name: String,
    level: String,
    #[serde(default)]
    default: bool,
    selectable: bool,
}

impl HarnessMode {
    fn label(&self) -> String {
        format!("{} ({})", self.name, self.level)
    }
}

#[derive(Debug, Deserialize)]
struct CanonicalChoice {
    mode: String,
    enabled: bool,
    /// Why it cannot be picked (`above_ceiling`, `mode_unsupported_harness`).
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AgentModeChoice {
    id: String,
    counts_as: String,
    selectable: bool,
}

/// Fetch one of the caller's sessions as the server sent it; a 404 reads
/// "not found (or not yours)".
fn fetch_raw(client: &Client, id: &str) -> Result<serde_json::Value> {
    match client.get_json_or_status::<RawEnvelope>(&format!("/sessions/{id}"), &[404])? {
        Ok(env) => Ok(env.data),
        Err(_) => bail!(NOT_FOUND),
    }
}

pub fn new(harness: &str, repo: Option<&str>, mode: Option<&str>, json: bool) -> Result<()> {
    let client = Client::from_active_cluster()?;
    // A mode the server refuses (above the cap, unknown) fails the open with its own message,
    // before any session is created.
    let raw: RawEnvelope = client.post_json(
        "/sessions",
        &NewSession {
            harness,
            repo,
            mode,
        },
    )?;
    if json {
        return print_json(&raw.data);
    }
    let created: Session = serde_json::from_value(raw.data)?;
    println!("Session:  {}", created.session_id);
    println!("State:    {}", created.runtime_state);
    if let Some(mode) = &created.desired_mode {
        println!("Mode:     {mode}");
    }
    println!("Chat with: nasiko chat --session {}", created.session_id);
    Ok(())
}

/// `PUT /sessions/{id}/mode`. A mode the server refuses (above the cap, unknown) fails with the
/// server's own message.
fn put_mode(client: &Client, id: &str, mode: &str) -> Result<RawEnvelope> {
    client.put_json(&format!("/sessions/{id}/mode"), &PickMode { mode })
}

/// `nasiko session mode <id> [mode]`: show the session's mode, or pick one for its next turn.
pub fn mode(id: &str, pick: Option<&str>, json: bool) -> Result<()> {
    let client = Client::from_active_cluster()?;
    match pick {
        Some(mode) => {
            let raw = put_mode(&client, id, mode)?;
            if json {
                return print_json(&raw.data);
            }
            let picked: Picked = serde_json::from_value(raw.data)?;
            print!("{}", render_picked(&picked));
        }
        None => {
            let path = format!("/sessions/{id}/modes");
            let Ok(raw) = client.get_json_or_status::<RawEnvelope>(&path, &[404])? else {
                bail!(NOT_FOUND);
            };
            if json {
                return print_json(&raw.data);
            }
            let view: ModesView = serde_json::from_value(raw.data)?;
            print!("{}", render_modes(&view));
        }
    }
    Ok(())
}

fn render_picked(picked: &Picked) -> String {
    let mut out = format!("Mode:     {}\n", picked.desired);
    match &picked.mode_id {
        Some(mode_id) => out.push_str(&format!("Runs as:  {mode_id} ({})\n", picked.effective)),
        None if picked.effective != picked.desired => {
            out.push_str(&format!("Held to:  {}\n", picked.effective));
        }
        None => {}
    }
    out.push_str("Takes effect at the next turn.\n");
    for warning in &picked.warnings {
        out.push_str(&format!("Note:     {warning}\n"));
    }
    out
}

fn render_modes(view: &ModesView) -> String {
    let mut out = format!("Mode:       {}\n", describe_mode(view));
    out.push_str(&format!("Cap:        {}\n", view.ceiling));
    out.push_str(&format!("Can pick:   {}\n", pickable(&view.canonical)));
    if let Some(current) = &view.current_agent_mode_id {
        out.push_str(&format!("Agent mode: {current}\n"));
    }
    if !view.modes.is_empty() {
        out.push_str(&harness_modes(&view.modes));
    } else if !view.agent_modes.is_empty() {
        out.push_str("The agent's own modes (pick one with `agent:<id>`):\n");
        for mode in &view.agent_modes {
            let note = if mode.selectable {
                ""
            } else {
                "  (not selectable)"
            };
            out.push_str(&format!(
                "  {:<20} counts as {}{note}\n",
                mode.id, mode.counts_as
            ));
        }
    }
    for warning in &view.warnings {
        out.push_str(&format!("Note:       {warning}\n"));
    }
    out
}

/// The harness's own modes, each with its name, level and whether it can be picked.
fn harness_modes(modes: &[HarnessMode]) -> String {
    let mut out = "This harness's modes (pick one with `agent:<id>`):\n".to_owned();
    for mode in modes {
        let default = if mode.default { "  (default)" } else { "" };
        let blocked = if mode.selectable {
            ""
        } else {
            "  (above the cap)"
        };
        out.push_str(&format!(
            "  {:<20} {:<20} {}{default}{blocked}\n",
            mode.id, mode.name, mode.level
        ));
    }
    out
}

/// The mode, and how it came to be: picked, held down by the cap, or the default for a session
/// that never picked one. "Held by the cap" only when the cap is what held it: a pick the harness
/// has no mode for runs as another mode too, and the warnings say why.
fn describe_mode(view: &ModesView) -> String {
    let current = view
        .current_mode_id
        .as_deref()
        .and_then(|id| view.modes.iter().find(|mode| mode.id == id));
    let running = current.map_or_else(|| view.effective.clone(), HarnessMode::label);
    let Some(desired) = &view.desired else {
        return format!("{running} (you have not picked one)");
    };
    let picked = picked_mode(view, desired);
    let picked_label = picked.map_or_else(|| desired.clone(), HarnessMode::label);
    let picked_level = picked.map_or(desired.as_str(), |mode| mode.level.as_str());
    let as_picked = match (picked, current) {
        (Some(picked), Some(current)) => picked.id == current.id,
        _ => picked_level == view.effective,
    };
    if as_picked {
        picked_label
    } else if above(picked_level, &view.ceiling) {
        format!("{picked_label} (held to {running} by the agent's cap)")
    } else {
        format!("{picked_label} (runs as {running})")
    }
}

/// The harness mode a stored pick names: `agent:<id>`, or a level name standing for the mode at
/// that level.
fn picked_mode<'a>(view: &'a ModesView, desired: &str) -> Option<&'a HarnessMode> {
    match desired.strip_prefix("agent:") {
        Some(id) => view.modes.iter().find(|mode| mode.id == id),
        None => view.modes.iter().find(|mode| mode.level == desired),
    }
}

/// Whether `level` is looser than `ceiling`; unknown names are never said to be.
fn above(level: &str, ceiling: &str) -> bool {
    match (level.parse::<SessionMode>(), ceiling.parse::<SessionMode>()) {
        (Ok(level), Ok(ceiling)) => level > ceiling,
        _ => false,
    }
}

fn pickable(choices: &[CanonicalChoice]) -> String {
    choices
        .iter()
        .map(|choice| match (choice.enabled, choice.reason.as_deref()) {
            (true, _) => choice.mode.clone(),
            (false, Some("mode_unsupported_harness")) => {
                format!("({}: this harness has no mode at that level)", choice.mode)
            }
            (false, _) => format!("({}: above the cap)", choice.mode),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn show(id: &str, json: bool) -> Result<()> {
    let client = Client::from_active_cluster()?;
    let raw = fetch_raw(&client, id)?;
    if json {
        return print_json(&raw);
    }
    let s: Session = serde_json::from_value(raw)?;
    print!("{}", render_session(&s));
    Ok(())
}

pub fn suspend(id: &str) -> Result<()> {
    let client = Client::from_active_cluster()?;
    match client.post_void_or_status(&format!("/sessions/{id}/suspend"), &[404])? {
        Ok(()) => {
            println!("Suspended session {id}");
            Ok(())
        }
        Err(_) => bail!(NOT_FOUND),
    }
}

pub fn ls(query: &ListQuery) -> Result<()> {
    let client = Client::from_active_cluster()?;
    let (items, more) = list_raw(&client, query)?;
    if query.json {
        return print_json(&serde_json::Value::Array(items));
    }
    let sessions: Vec<Session> = items
        .into_iter()
        .map(serde_json::from_value)
        .collect::<Result<_, _>>()?;
    if sessions.is_empty() {
        println!("No sessions.");
        return Ok(());
    }
    print!("{}", render_table(&sessions));
    if more {
        println!("More sessions exist; use --all to list them.");
    }
    Ok(())
}

/// The caller's sessions as the server sent them, and whether more exist beyond the page
/// returned (always false with `all`, which follows the cursor to the end).
fn list_raw(client: &Client, query: &ListQuery) -> Result<(Vec<serde_json::Value>, bool)> {
    let mut items = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page: RawPage = client.get_json(&list_path(query, cursor.as_deref()))?;
        items.extend(page.data);
        match page.next_cursor.filter(|_| page.has_more) {
            Some(next) if query.all => cursor = Some(next),
            more => return Ok((items, more.is_some())),
        }
    }
}

fn list_path(query: &ListQuery, cursor: Option<&str>) -> String {
    let mut path = format!("/sessions?limit={PAGE_SIZE}");
    for (key, value) in [
        ("harness", query.harness),
        ("state", query.state),
        ("cursor", cursor),
    ] {
        if let Some(value) = value {
            path.push_str(&format!("&{key}={}", urlencode(value)));
        }
    }
    path
}

pub fn rm(id: &str, yes: bool) -> Result<()> {
    if !yes {
        let confirmed = dialoguer::Confirm::new()
            .with_prompt(format!("Delete session '{id}' and its sandbox?"))
            .default(false)
            .interact()?;
        if !confirmed {
            println!("Cancelled.");
            return Ok(());
        }
    }
    remove(&Client::from_active_cluster()?, id)?;
    println!("Deleted session {id}");
    Ok(())
}

fn remove(client: &Client, id: &str) -> Result<()> {
    match client.delete_or_status(&format!("/sessions/{id}"), &[404, 409])? {
        Ok(()) => Ok(()),
        Err(409) => bail!("a turn is running; `nasiko session suspend {id}` first"),
        Err(_) => bail!(NOT_FOUND),
    }
}

#[derive(Tabled)]
struct SessionTableRow {
    #[tabled(rename = "ID")]
    id: String,
    #[tabled(rename = "HARNESS")]
    harness: String,
    #[tabled(rename = "STATE")]
    state: String,
    #[tabled(rename = "MODE")]
    mode: String,
    #[tabled(rename = "LAST TURN")]
    last_turn: String,
    #[tabled(rename = "REPO")]
    repo: String,
}

fn render_table(sessions: &[Session]) -> String {
    let rows: Vec<SessionTableRow> = sessions
        .iter()
        .map(|s| SessionTableRow {
            id: s.session_id.clone(),
            harness: opt_dash(&s.harness),
            state: s.runtime_state.clone(),
            mode: opt_dash(&s.desired_mode),
            last_turn: opt_dash(&s.last_turn_at),
            repo: opt_dash(&s.workspace_repo),
        })
        .collect();
    let mut table = Table::new(rows);
    table.with(Style::blank()).with(Alignment::left());
    format!("{table}\n")
}

/// `nasiko chat --session <id> [--mode m] [message]`: resolve the session to its agent, then run
/// the ordinary chat loop against that agent's proxy URL with the session id as the A2A
/// `contextId`. With `--session` the one positional is the message, never a target. A `--mode` is
/// picked first, so it applies to the turn this chat starts.
pub fn chat(
    session: &str,
    mode: Option<&str>,
    first: Option<String>,
    second: Option<String>,
) -> Result<()> {
    let message = message_from_positionals(first, second)?;
    let client = Client::from_active_cluster()?;
    let s: Session = serde_json::from_value(fetch_raw(&client, session)?)?;
    if let Some(mode) = mode {
        let picked: Picked = serde_json::from_value(put_mode(&client, session, mode)?.data)?;
        eprint!("{}", render_picked(&picked));
    }
    let Some(agent_id) = s.agent_id else {
        bail!(
            "session {session} has no harness agent yet; try again shortly or open a new one \
             with `nasiko session new`"
        );
    };
    let endpoint = format!(
        "{}/api/agents/{agent_id}",
        client.base_url().trim_end_matches('/')
    );
    // No target label: the resume hint is then `nasiko chat --session <id>`, the one command
    // that resolves the session to its agent (a harness agent is named after the harness id,
    // see `seed.rs::upsert_harness_agent`, so a label would also work but teach a second form).
    super::chat::chat(
        &endpoint,
        message.as_deref(),
        Some(session),
        false,
        "",
        None,
        "--session",
    )
}

/// With `--session` the agent is fixed, so the only positional allowed is the message; clap
/// fills the first positional slot (`url`) first, hence one value may arrive in either slot.
fn message_from_positionals(
    first: Option<String>,
    second: Option<String>,
) -> Result<Option<String>> {
    if first.is_some() && second.is_some() {
        bail!("--session picks the agent; pass only a message, not a target and a message");
    }
    Ok(first.or(second))
}

fn print_json(s: &serde_json::Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(s)?);
    Ok(())
}

fn render_session(s: &Session) -> String {
    format!(
        "Session:      {}\nHarness:      {}\nState:        {}\nMode:         {}\nSandbox:      {}\n\
         Last turn:    {}\nSuspended at: {}\nRepo:         {}\n",
        s.session_id,
        opt_dash(&s.harness),
        s.runtime_state,
        opt_dash(&s.desired_mode),
        opt_dash(&s.sandbox_ref),
        opt_dash(&s.last_turn_at),
        opt_dash(&s.suspended_at),
        opt_dash(&s.workspace_repo),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_the_server_envelope() {
        let body = r#"{"data":{"session_id":"s1","harness":"opencode",
            "agent_id":"7b0f3c1e-0000-4000-8000-000000000001","runtime_state":"running",
            "sandbox_ref":"docker:abc","last_turn_at":"2026-10-28T10:00:00Z",
            "suspended_at":null,"workspace_repo":"https://x/y.git"}}"#;
        let env: RawEnvelope = serde_json::from_str(body).unwrap();
        let s: Session = serde_json::from_value(env.data).unwrap();
        let out = render_session(&s);
        assert!(out.contains("running"));
        assert!(out.contains("docker:abc"));
        assert!(out.contains("Suspended at: -"));
    }

    fn session_json(id: &str, harness: &str) -> String {
        format!(
            r#"{{"session_id":"{id}","harness":"{harness}","agent_id":null,
            "runtime_state":"parked","sandbox_ref":null,"last_turn_at":null,
            "suspended_at":null,"workspace_repo":null}}"#
        )
    }

    fn query(all: bool) -> ListQuery<'static> {
        ListQuery {
            harness: Some("opencode"),
            state: None,
            all,
            json: false,
        }
    }

    #[test]
    fn ls_sends_the_filters_and_follows_the_cursor_only_with_all() {
        let mut srv = mockito::Server::new();
        let first = srv
            .mock("GET", "/api/sessions?limit=200&harness=opencode")
            .with_body(format!(
                r#"{{"data":[{}],"has_more":true,"next_cursor":"c1","prev_cursor":null}}"#,
                session_json("s1", "opencode")
            ))
            .expect(2)
            .create();
        let second = srv
            .mock("GET", "/api/sessions?limit=200&harness=opencode&cursor=c1")
            .with_body(format!(
                r#"{{"data":[{}],"has_more":false,"next_cursor":null,"prev_cursor":null}}"#,
                session_json("s2", "opencode")
            ))
            .expect(1)
            .create();
        let client = Client::for_test(&srv.url(), None);

        let (one_page, more) = list_raw(&client, &query(false)).unwrap();
        assert_eq!((one_page.len(), more), (1, true));
        let (every, more) = list_raw(&client, &query(true)).unwrap();
        assert_eq!((every.len(), more), (2, false));
        first.assert();
        second.assert();
    }

    #[test]
    fn the_table_lists_id_harness_state_last_turn_and_repo() {
        let s: Session = serde_json::from_str(&session_json("s1", "opencode")).unwrap();
        let out = render_table(&[s]);
        for header in ["ID", "HARNESS", "STATE", "LAST TURN", "REPO"] {
            assert!(out.contains(header), "{header}");
        }
        assert!(out.contains("s1") && out.contains("opencode") && out.contains("parked"));
    }

    #[test]
    fn rm_succeeds_on_204_and_explains_a_busy_or_missing_session() {
        let mut srv = mockito::Server::new();
        let gone = srv
            .mock("DELETE", "/api/sessions/ok")
            .with_status(204)
            .create();
        srv.mock("DELETE", "/api/sessions/busy")
            .with_status(409)
            .create();
        srv.mock("DELETE", "/api/sessions/nope")
            .with_status(404)
            .create();
        let client = Client::for_test(&srv.url(), None);

        remove(&client, "ok").unwrap();
        gone.assert();
        let busy = remove(&client, "busy").unwrap_err().to_string();
        assert_eq!(
            busy,
            "a turn is running; `nasiko session suspend busy` first"
        );
        assert_eq!(remove(&client, "nope").unwrap_err().to_string(), NOT_FOUND);
    }

    #[test]
    fn one_positional_is_the_message_in_either_slot() {
        let hi = Some("hi".to_string());
        assert_eq!(message_from_positionals(hi.clone(), None).unwrap(), hi);
        assert_eq!(message_from_positionals(None, hi.clone()).unwrap(), hi);
        assert_eq!(message_from_positionals(None, None).unwrap(), None);
    }

    #[test]
    fn target_plus_message_is_refused() {
        let a = Some("a".to_string());
        assert!(message_from_positionals(a.clone(), a).is_err());
    }

    #[test]
    fn omits_repo_and_mode_when_absent() {
        let body = serde_json::to_string(&NewSession {
            harness: "opencode",
            repo: None,
            mode: None,
        })
        .unwrap();
        assert_eq!(body, r#"{"harness":"opencode"}"#);
    }

    #[test]
    fn sends_the_mode_to_open_the_session_in() {
        let body = serde_json::to_string(&NewSession {
            harness: "opencode",
            repo: None,
            mode: Some("plan"),
        })
        .unwrap();
        assert_eq!(body, r#"{"harness":"opencode","mode":"plan"}"#);
    }

    #[test]
    fn the_table_and_the_detail_show_the_mode_or_a_dash() {
        let unpicked: Session = serde_json::from_str(&session_json("s1", "opencode")).unwrap();
        assert_eq!(unpicked.desired_mode, None, "an older server sends no mode");
        assert!(render_session(&unpicked).contains("Mode:         -"));
        assert!(render_table(&[unpicked]).contains("MODE"));

        let mut picked: Session = serde_json::from_str(&session_json("s2", "opencode")).unwrap();
        picked.desired_mode = Some("auto_edit".to_owned());
        assert!(render_session(&picked).contains("Mode:         auto_edit"));
        assert!(render_table(&[picked]).contains("auto_edit"));
    }

    #[test]
    fn picking_a_mode_puts_it_and_decodes_the_answer() {
        let mut srv = mockito::Server::new();
        let put = srv
            .mock("PUT", "/api/sessions/s1/mode")
            .match_body(mockito::Matcher::Json(serde_json::json!({ "mode": "plan" })))
            .with_body(
                r#"{"data":{"desired":"plan","effective":"plan","applies":"next_turn","warnings":[]}}"#,
            )
            .create();
        let client = Client::for_test(&srv.url(), None);

        let raw = put_mode(&client, "s1", "plan").unwrap();
        put.assert();
        let picked: Picked = serde_json::from_value(raw.data).unwrap();
        assert_eq!(
            (picked.desired.as_str(), picked.effective.as_str()),
            ("plan", "plan")
        );
    }

    #[test]
    fn a_refused_pick_fails_with_the_servers_reason() {
        let mut srv = mockito::Server::new();
        srv.mock("PUT", "/api/sessions/s1/mode")
            .with_status(403)
            .with_body(
                r#"{"error":"that mode is above what this agent allows","code":"mode_above_ceiling"}"#,
            )
            .create();
        let client = Client::for_test(&srv.url(), None);

        let refusal = put_mode(&client, "s1", "auto").unwrap_err().to_string();
        assert!(
            refusal.contains("above what this agent allows"),
            "{refusal}"
        );
    }

    fn modes_view(json: &str) -> ModesView {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn a_session_that_never_picked_says_so() {
        let view = modes_view(
            r#"{"desired":null,"effective":"auto_edit","ceiling":"auto_edit",
            "canonical":[{"mode":"plan","enabled":true},{"mode":"auto_edit","enabled":true},
                         {"mode":"auto","enabled":false,"reason":"above_ceiling"}],
            "agent_modes":[],"current_agent_mode_id":null,"warnings":[]}"#,
        );
        let out = render_modes(&view);
        assert!(out.contains("auto_edit (you have not picked one)"), "{out}");
        assert!(out.contains("Can pick:   plan, auto_edit"), "{out}");
        assert!(
            !out.contains("Agent mode:"),
            "nothing is known of the agent yet: {out}"
        );
    }

    #[test]
    fn a_pick_held_down_by_the_cap_and_the_modes_above_it_are_shown() {
        let view = modes_view(
            r#"{"desired":"auto","effective":"ask","ceiling":"ask",
            "canonical":[{"mode":"plan","enabled":true},{"mode":"ask","enabled":true},
                         {"mode":"auto_edit","enabled":false,"reason":"above_ceiling"}],
            "agent_modes":[
              {"id":"plan","name":"Plan","description":null,"selectable":true,"counts_as":"plan"},
              {"id":"bypassPermissions","name":"Bypass","description":null,"selectable":false,"counts_as":"auto"}],
            "current_agent_mode_id":"default",
            "warnings":["this agent allows at most ask, so auto runs as ask"]}"#,
        );
        let out = render_modes(&view);
        assert!(
            out.contains("auto (held to ask by the agent's cap)"),
            "{out}"
        );
        assert!(out.contains("(auto_edit: above the cap)"), "{out}");
        assert!(out.contains("Agent mode: default"), "{out}");
        assert!(
            out.contains("bypassPermissions") && out.contains("(not selectable)"),
            "{out}"
        );
        assert!(
            out.contains("Note:       this agent allows at most ask"),
            "{out}"
        );
    }

    #[test]
    fn a_result_held_to_a_lower_mode_than_picked_says_so() {
        let picked = Picked {
            desired: "auto".to_owned(),
            mode_id: None,
            effective: "ask".to_owned(),
            warnings: vec!["held down".to_owned()],
        };
        let out = render_picked(&picked);
        assert!(
            out.contains("Mode:     auto") && out.contains("Held to:  ask"),
            "{out}"
        );
        assert!(out.contains("Takes effect at the next turn."), "{out}");
        assert!(out.contains("Note:     held down"), "{out}");

        let exact = Picked {
            desired: "plan".to_owned(),
            mode_id: None,
            effective: "plan".to_owned(),
            warnings: vec![],
        };
        assert!(!render_picked(&exact).contains("Held to"));
    }

    #[test]
    fn a_harness_mode_pick_says_which_mode_it_runs_as_and_never_held() {
        let picked = Picked {
            desired: "agent:acceptEdits".to_owned(),
            mode_id: Some("acceptEdits".to_owned()),
            effective: "auto_edit".to_owned(),
            warnings: vec![],
        };
        let out = render_picked(&picked);
        assert!(out.contains("Runs as:  acceptEdits (auto_edit)"), "{out}");
        assert!(!out.contains("Held to"), "{out}");
    }

    /// A view from a server with harness modes: Claude Code under a cap of `cap`.
    fn claude_view(desired: Option<&str>, current: &str, effective: &str, cap: &str) -> ModesView {
        let desired = desired.map_or("null".to_owned(), |d| format!("\"{d}\""));
        modes_view(&format!(
            r#"{{"modes":[
              {{"id":"plan","name":"Plan","level":"plan","default":false,"selectable":true}},
              {{"id":"default","name":"Manual","level":"ask","default":true,"selectable":true}},
              {{"id":"acceptEdits","name":"Accept edits","level":"auto_edit","default":false,"selectable":true}},
              {{"id":"bypassPermissions","name":"Bypass permissions","level":"auto","default":false,"selectable":false,"reason":"above_ceiling"}}],
            "current_mode_id":"{current}","desired":{desired},"effective":"{effective}","ceiling":"{cap}",
            "canonical":[{{"mode":"plan","enabled":true}}],"agent_modes":[],
            "current_agent_mode_id":null,"warnings":[]}}"#
        ))
    }

    #[test]
    fn a_harness_mode_pick_shows_its_name_and_is_held_only_by_the_cap() {
        let exact = render_modes(&claude_view(
            Some("agent:acceptEdits"),
            "acceptEdits",
            "auto_edit",
            "auto_edit",
        ));
        assert!(
            exact.contains("Mode:       Accept edits (auto_edit)\n"),
            "{exact}"
        );
        let held = render_modes(&claude_view(
            Some("agent:bypassPermissions"),
            "acceptEdits",
            "auto_edit",
            "auto_edit",
        ));
        assert!(
            held.contains(
                "Bypass permissions (auto) (held to Accept edits (auto_edit) by the agent's cap)"
            ),
            "{held}"
        );
        let unpicked = render_modes(&claude_view(None, "default", "ask", "auto"));
        assert!(
            unpicked.contains("Manual (ask) (you have not picked one)"),
            "{unpicked}"
        );
        assert!(unpicked.contains("This harness's modes"), "{unpicked}");
        assert!(
            unpicked.contains("default") && unpicked.contains("(default)"),
            "{unpicked}"
        );
        assert!(unpicked.contains("(above the cap)"), "{unpicked}");
    }

    #[test]
    fn a_level_the_harness_has_no_mode_at_is_not_blamed_on_the_cap() {
        let view = modes_view(
            r#"{"modes":[
              {"id":"plan","name":"plan","level":"plan","default":false,"selectable":true},
              {"id":"auto-edit","name":"auto-edit","level":"auto_edit","default":true,"selectable":true},
              {"id":"build","name":"build","level":"auto","default":false,"selectable":true}],
            "current_mode_id":"plan","desired":"ask","effective":"plan","ceiling":"auto",
            "canonical":[{"mode":"plan","enabled":true},
                         {"mode":"ask","enabled":false,"reason":"mode_unsupported_harness"}],
            "agent_modes":[],"current_agent_mode_id":null,
            "warnings":["this harness has no mode ask; running as plan"]}"#,
        );
        let out = render_modes(&view);
        assert!(out.contains("ask (runs as plan (plan))"), "{out}");
        assert!(!out.contains("by the agent's cap"), "{out}");
        assert!(
            out.contains("(ask: this harness has no mode at that level)"),
            "{out}"
        );
    }
}
