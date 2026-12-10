//! The harness process that holds a session's ACP session, and when a turn goes on with that
//! session without `session/load`.
//!
//! The shim keeps one harness process per sandbox and relays it to whichever connection is
//! attached: the ACP session a turn opened or loaded lives in that process, not in the connection.
//! A later turn that reaches the same process can prompt the session as it stands. A
//! `session/load` there would only replay the session's history, every turn, and while it is
//! replayed the root's own live activity (an agent at work on its own after a handover) cannot be
//! told from the history and is lost.
//!
//! So after each connection a turn records which process holds the session ([`record`]): the
//! shim's `boot_id` (random per run of the shim) and `child_generation` (its harness's spawn
//! count), how many of the harness's notifications the shim had dropped by then (its buffer full
//! while no client read), the ACP session, and the session's modes as the connection knows them
//! (modes are otherwise learned from the opening response, and a mode switch needs them; they are
//! recorded again when the turn and its background phase end, [`record_modes`]). The next turn
//! that reaches that same process, its child running and nothing more dropped, goes on with the
//! session and seeds the connection with the modes ([`open_root_session`]). Anything else is
//! loaded as before, the load's replay restating what was dropped: a shim that names no process
//! (an older one), another run of the shim (the sandbox restarted, resumed or was recreated),
//! another child (the harness restarted: a new configuration, a forced end), notifications dropped
//! since, another ACP session, an agent that cannot load sessions (it is given a new one every
//! turn, as before), or a session whose last turn failed ([`forget`]: the agent may no longer hold
//! it).
//!
//! The record is kept in `chat_sessions.runtime_handle`, which names the runtime instance holding a
//! session and is otherwise the exec path's: harness sessions never set it. No migration. It also
//! says which process the session's subagents run in (`sessions::background`): a suspend clears
//! it, since the process is gone.

use nasiko_acp_client::{AcpConnection, AgentMode, ModeSurface, NewSessionParams, SessionModes};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use super::handshake::ShimStatus;
use super::model::{SessionRow, SessionStore};
use crate::coding::lifecycle::TurnLease;
use crate::coding::turn::{CodingTurnError, open_acp_session};
use nasiko_acp_client::SessionId;

/// One harness process: which run of the shim, and which of its children.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HarnessProcess {
    pub boot_id: String,
    pub child_generation: u64,
}

/// What a connection found of the harness behind the shim: the process, and how many of its
/// notifications the shim had dropped by then (`None` from a shim that does not say).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reached {
    pub process: HarnessProcess,
    pub evicted: Option<u64>,
}

impl Reached {
    /// What `status` shows running; `None` when its child is not running, or the shim names no
    /// process.
    pub(crate) fn of(status: &ShimStatus) -> Option<Self> {
        if status.child != "running" {
            return None;
        }
        let process = HarnessProcess {
            boot_id: status.boot_id.clone()?,
            child_generation: status.child_generation?,
        };
        Some(Self {
            process,
            evicted: status.evicted_notifications,
        })
    }
}

/// What a connection to the harness that holds the session needs to go on with it.
#[derive(Debug, Serialize, Deserialize)]
struct Record {
    process: HarnessProcess,
    /// The shim's count of dropped notifications when the record was made.
    #[serde(default)]
    evicted: Option<u64>,
    acp_session_id: String,
    /// The session's modes, `None` when its agent advertised none.
    modes: Option<KeptModes>,
}

/// [`SessionModes`] as recorded, with the surface a switch falls back to.
#[derive(Debug, Serialize, Deserialize)]
struct KeptModes {
    current: Option<String>,
    available: Vec<KeptMode>,
    surface: KeptSurface,
    fallback: Option<KeptSurface>,
}

#[derive(Debug, Serialize, Deserialize)]
struct KeptMode {
    id: String,
    name: String,
    description: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum KeptSurface {
    Legacy,
    ConfigOption { config_id: String },
}

/// The process `row`'s session was last recorded as held by: where its subagents run, as far as
/// the platform knows. `None` when nothing is recorded (no connection yet, or a suspend since).
pub(crate) fn recorded_process(row: &SessionRow) -> Option<HarnessProcess> {
    let record: Record = serde_json::from_str(row.runtime_handle.as_deref()?).ok()?;
    Some(record.process)
}

/// The session's modes as last recorded with the process that holds it, and the surface a switch
/// falls back to: what a connection that goes on with the session without opening it seeds itself
/// with (a background phase taken up again, `sessions::reattach`). `None` when none is recorded.
pub(crate) fn recorded_modes(row: &SessionRow) -> Option<(SessionModes, Option<ModeSurface>)> {
    let record: Record = serde_json::from_str(row.runtime_handle.as_deref()?).ok()?;
    record.modes.map(KeptModes::into_parts)
}

/// Open the turn's ACP session on `conn`: go on with the session the row names when the connection
/// reaches the process recorded as holding it, seeding the modes recorded with it; otherwise load
/// it, or open a new one, as every turn did before (`open_acp_session`).
pub(crate) async fn open_root_session(
    db: &PgPool,
    conn: &AcpConnection,
    lease: &TurnLease,
    params: NewSessionParams,
    held: &Held<'_>,
) -> Result<SessionId, CodingTurnError> {
    if conn.capabilities().load_session
        && let Some(kept) = held.still_holds()
    {
        let root = SessionId::new(kept.acp_session_id.as_str());
        if let Some((modes, fallback)) = kept.modes.map(KeptModes::into_parts) {
            conn.seed_modes(&root, modes, fallback);
        }
        tracing::info!(
            session_id = %lease.session_id, acp_session_id = %root.0,
            "the harness process still holds the agent session; going on with it without session/load"
        );
        return Ok(root);
    }
    open_acp_session(db, conn, lease, params).await
}

/// What a turn knows of who holds its session's ACP session.
pub(crate) struct Held<'a> {
    /// The session row's record (`runtime_handle`).
    pub recorded: Option<&'a str>,
    /// The ACP session the row names.
    pub acp_session_id: Option<&'a str>,
    /// What the turn's connection reaches.
    pub reached: Option<&'a Reached>,
}

impl Held<'_> {
    /// The record, when the connection reaches the process it names, holding the ACP session the
    /// row names, and the shim has dropped nothing since it was made.
    fn still_holds(&self) -> Option<Record> {
        let record: Record = serde_json::from_str(self.recorded?).ok()?;
        let reached = self.reached?;
        let same_process = record.process == reached.process;
        let nothing_dropped = record.evicted.is_some() && record.evicted == reached.evicted;
        let same_session = Some(record.acp_session_id.as_str()) == self.acp_session_id;
        (same_process && nothing_dropped && same_session).then_some(record)
    }
}

/// Record, for the turn holding `lease`, that `reached` holds `root` on `conn`, with its modes as
/// `conn` knows them; with no process to name (an older shim), forget any earlier record, so the
/// next turn loads. Best effort: a missed write only costs the next turn a load.
pub(crate) async fn record(
    db: &PgPool,
    lease: &TurnLease,
    conn: &AcpConnection,
    root: &SessionId,
    reached: Option<&Reached>,
) {
    let record = reached.map(|reached| Record {
        process: reached.process.clone(),
        evicted: reached.evicted,
        acp_session_id: root.0.to_string(),
        modes: kept_modes(conn, root),
    });
    let text = record.and_then(|record| serde_json::to_string(&record).ok());
    let written = SessionStore::new(db.clone())
        .set_harness_record_fenced(lease, text.as_deref())
        .await;
    warn_missed(
        lease,
        written,
        "the harness process holding the session was not recorded",
    );
}

/// The session's modes as `conn` knows them now (the agent may have changed its own since its
/// connection was recorded), as [`record_modes`] records them; `None` when it knows none.
pub(crate) fn modes_now(conn: &AcpConnection, root: &SessionId) -> Option<serde_json::Value> {
    kept_modes(conn, root).and_then(|modes| serde_json::to_value(modes).ok())
}

/// Record `modes` ([`modes_now`]) on the record a connection made, for the turn or background phase
/// holding `lease`, as it ends. Best effort.
pub(crate) async fn record_modes(db: &PgPool, lease: &TurnLease, modes: &serde_json::Value) {
    let written = SessionStore::new(db.clone())
        .set_harness_record_modes_fenced(lease, modes)
        .await;
    warn_missed(lease, written, "the session's modes were not recorded");
}

/// Forget which process holds the session, for the turn holding `lease`: the next turn loads it.
/// After a turn that failed, the agent may no longer hold the session as recorded.
pub(crate) async fn forget(db: &PgPool, lease: &TurnLease) {
    let written = SessionStore::new(db.clone())
        .set_harness_record_fenced(lease, None)
        .await;
    warn_missed(lease, written, "the harness process record was not cleared");
}

/// The modes `conn` knows for `root`, as recorded.
fn kept_modes(conn: &AcpConnection, root: &SessionId) -> Option<KeptModes> {
    conn.modes(root)
        .map(|modes| KeptModes::of(modes, conn.mode_fallback(root)))
}

fn warn_missed(lease: &TurnLease, written: sqlx::Result<bool>, what: &str) {
    if let Err(e) = written {
        tracing::warn!(session_id = %lease.session_id, error = %e, "{what}");
    }
}

impl KeptModes {
    fn of(modes: SessionModes, fallback: Option<ModeSurface>) -> Self {
        Self {
            current: modes.current,
            available: modes
                .available
                .into_iter()
                .map(|mode| KeptMode {
                    id: mode.id,
                    name: mode.name,
                    description: mode.description,
                })
                .collect(),
            surface: KeptSurface::of(modes.surface),
            fallback: fallback.map(KeptSurface::of),
        }
    }

    fn into_parts(self) -> (SessionModes, Option<ModeSurface>) {
        let modes = SessionModes {
            current: self.current,
            available: self
                .available
                .into_iter()
                .map(|mode| AgentMode {
                    id: mode.id,
                    name: mode.name,
                    description: mode.description,
                })
                .collect(),
            surface: self.surface.into_surface(),
        };
        (modes, self.fallback.map(KeptSurface::into_surface))
    }
}

impl KeptSurface {
    fn of(surface: ModeSurface) -> Self {
        match surface {
            ModeSurface::Legacy => Self::Legacy,
            ModeSurface::ConfigOption { config_id } => Self::ConfigOption { config_id },
        }
    }

    fn into_surface(self) -> ModeSurface {
        match self {
            Self::Legacy => ModeSurface::Legacy,
            Self::ConfigOption { config_id } => ModeSurface::ConfigOption { config_id },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(boot: &str, generation: u64) -> HarnessProcess {
        HarnessProcess {
            boot_id: boot.into(),
            child_generation: generation,
        }
    }

    fn reached(boot: &str, generation: u64, evicted: Option<u64>) -> Reached {
        Reached {
            process: process(boot, generation),
            evicted,
        }
    }

    fn recorded(at: &Reached, acp: &str) -> String {
        let modes = SessionModes {
            current: Some("default".into()),
            available: vec![AgentMode {
                id: "default".into(),
                name: "Default".into(),
                description: None,
            }],
            surface: ModeSurface::ConfigOption {
                config_id: "mode".into(),
            },
        };
        serde_json::to_string(&Record {
            process: at.process.clone(),
            evicted: at.evicted,
            acp_session_id: acp.into(),
            modes: Some(KeptModes::of(modes, Some(ModeSurface::Legacy))),
        })
        .unwrap()
    }

    fn holds(recorded: Option<&str>, acp: Option<&str>, now: Option<&Reached>) -> bool {
        Held {
            recorded,
            acp_session_id: acp,
            reached: now,
        }
        .still_holds()
        .is_some()
    }

    #[test]
    fn only_the_same_process_holding_the_same_session_with_nothing_dropped_is_gone_on_with() {
        let then = reached("boot-a", 3, Some(0));
        let record = recorded(&then, "acp-1");
        assert!(holds(Some(&record), Some("acp-1"), Some(&then)));
        assert!(
            !holds(
                Some(&record),
                Some("acp-1"),
                Some(&reached("boot-a", 4, Some(0)))
            ),
            "the harness restarted"
        );
        assert!(
            !holds(
                Some(&record),
                Some("acp-1"),
                Some(&reached("boot-b", 3, Some(0)))
            ),
            "another run of the shim"
        );
        assert!(
            !holds(
                Some(&record),
                Some("acp-1"),
                Some(&reached("boot-a", 3, Some(2)))
            ),
            "the shim dropped notifications since: the load restates them"
        );
        assert!(
            !holds(
                Some(&record),
                Some("acp-1"),
                Some(&reached("boot-a", 3, None))
            ),
            "a shim that does not say what it dropped"
        );
        assert!(
            !holds(Some(&record), Some("acp-2"), Some(&then)),
            "the row names another ACP session"
        );
        assert!(
            !holds(Some(&record), Some("acp-1"), None),
            "the shim names no running process"
        );
        assert!(!holds(None, Some("acp-1"), Some(&then)), "nothing recorded");
        assert!(
            !holds(Some("not a record"), Some("acp-1"), Some(&then)),
            "an unreadable record is no record"
        );
    }

    #[test]
    fn recorded_modes_come_back_as_they_were_kept() {
        let record: Record =
            serde_json::from_str(&recorded(&reached("b", 1, Some(0)), "acp")).unwrap();
        let (modes, fallback) = record.modes.unwrap().into_parts();
        assert_eq!(modes.current.as_deref(), Some("default"));
        assert_eq!(modes.advertised_ids(), ["default"]);
        assert_eq!(
            modes.surface,
            ModeSurface::ConfigOption {
                config_id: "mode".into()
            }
        );
        assert_eq!(fallback, Some(ModeSurface::Legacy));
    }

    #[test]
    fn only_a_running_child_with_a_named_shim_is_reached() {
        let status = |child: &str, boot: Option<&str>, generation: Option<u64>| ShimStatus {
            mode: "env".into(),
            configured: false,
            env_hash: None,
            child: child.into(),
            evicting: false,
            running_env_hash: None,
            child_generation: generation,
            workspace: None,
            boot_id: boot.map(Into::into),
            evicted_notifications: Some(5),
        };
        assert_eq!(
            Reached::of(&status("running", Some("b"), Some(2))),
            Some(reached("b", 2, Some(5)))
        );
        assert_eq!(Reached::of(&status("exited", Some("b"), Some(2))), None);
        assert_eq!(Reached::of(&status("running", None, Some(2))), None);
        assert_eq!(Reached::of(&status("running", Some("b"), None)), None);
    }

    #[test]
    fn the_recorded_process_is_read_back_from_the_row() {
        let mut row = crate::sessions::start::tests::row(None, None);
        assert_eq!(recorded_process(&row), None);
        row.runtime_handle = Some(recorded(&reached("b", 7, Some(0)), "acp"));
        assert_eq!(recorded_process(&row), Some(process("b", 7)));
    }
}
