//! A replica that stops lets its background phases go first.
//!
//! On SIGTERM the server stops accepting work (`shutdown::ShutdownSignal`). Each background phase
//! this process runs hears it too, and gives its session up as a handover does, but for another
//! replica rather than a new message: it stops listening, detaches without answering the
//! permission requests still waiting (the shim hands them to the next connection), keeps their
//! cards for that connection, records on its launching reply what it left (`background_released`:
//! the harness process and the terminals left to its subagents) but no end, since the work goes
//! on, and releases its lease still named for the phase (`recovery`). Another replica's reaper
//! takes it up again within one reaper interval, instead of a lease expiry.
//!
//! It keeps every terminal open, the root's own included (its cycle under way goes on there too),
//! and records them with the subagent or root that opened each; a phase that was stopping its
//! subagents records that too (`stop_asked`), and the phase taken up again goes on stopping them.
//! A cycle of the agent's own under way is saved as far as it got, as a phase saves what the root
//! left open when it ends; the rest, read by the phase taken up again, is saved as a cycle of its
//! own. A cycle that spans a release is two messages.
//!
//! A phase is a task of its own, not a request, so the server's drain does not wait for it: the
//! binary waits for every phase to have let its session go ([`wait_for_release`]) after it stops
//! serving, bounded by [`release_wait`]: never past the shutdown grace the phases let go within.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::sync::Notify;

/// The longest a stopping server waits for its background phases to give their sessions up, once
/// its connections are closed. A phase lets go at once (its writes take a few seconds at most);
/// what is still running after this is left for its lease to lapse.
pub const RELEASE_WAIT: Duration = Duration::from_secs(15);

/// What `background_released` says of a phase that was stopping its subagents as it let go: the
/// phase taken up again goes on stopping them.
pub(super) const STOP_ASKED: &str = "stop_asked";

/// How long a stopping server still waits for its phases once its connections are closed:
/// [`RELEASE_WAIT`] at most, and no more than `grace_left`, what is left of its shutdown grace
/// (`ShutdownSignal::grace_left`). The phases began letting go when the grace began, and the pod's
/// termination grace period counts only the drain delay, the shutdown grace and a few seconds
/// (`charts/nasiko-platform/templates/server.yaml`), so a longer wait would be cut by a kill.
pub fn release_wait(grace_left: Duration) -> Duration {
    RELEASE_WAIT.min(grace_left)
}

/// The background phases this process runs.
static PHASES: Tally = Tally::new();

/// A count of running phases, and a signal each time one settles.
struct Tally {
    running: AtomicUsize,
    settled: Notify,
}

impl Tally {
    const fn new() -> Self {
        Self {
            running: AtomicUsize::new(0),
            settled: Notify::const_new(),
        }
    }

    fn start(&'static self) -> Running {
        self.running.fetch_add(1, Ordering::SeqCst);
        Running(self)
    }

    /// Wait for the count to fall to zero, at most `within`; whether it did.
    async fn none_within(&self, within: Duration) -> bool {
        let all_gone = async {
            loop {
                let settled = self.settled.notified();
                if self.running.load(Ordering::SeqCst) == 0 {
                    return;
                }
                settled.await;
            }
        };
        tokio::time::timeout(within, all_gone).await.is_ok()
    }
}

/// One background phase, counted from its start until it has settled.
pub(super) struct Running(&'static Tally);

impl Running {
    pub(super) fn start() -> Self {
        PHASES.start()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::SeqCst);
        self.0.settled.notify_waiters();
    }
}

/// Once the server has stopped accepting work: wait for every background phase this process runs
/// to give its session up, at most `within`. Whether they all did.
pub async fn wait_for_release(within: Duration) -> bool {
    let released = PHASES.none_within(within).await;
    if !released {
        tracing::warn!(
            still_running = PHASES.running.load(Ordering::SeqCst),
            "background phases did not give their sessions up before the server stopped; their leases will lapse"
        );
    }
    released
}

/// What a phase that gives its session up for another replica records on its launching reply
/// (`background_released`): when, the harness process its subagents live in, and the terminals it
/// left to the subagents still at work, each with the subagent that opened it.
pub(super) fn released_record(
    kept_terminals: &[super::terminals::KeptTerminal],
    process: Option<&crate::sessions::process::HarnessProcess>,
) -> serde_json::Value {
    let mut released = serde_json::json!({ "at": chrono::Utc::now() });
    if !kept_terminals.is_empty() {
        released["terminals"] = super::terminals::record(kept_terminals);
    }
    if let Some(process) = process {
        released["process"] = serde_json::json!(process);
    }
    released
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_wait_ends_once_every_phase_has_settled() {
        static TALLY: Tally = Tally::new();
        let phase = TALLY.start();
        assert!(
            !TALLY.none_within(Duration::from_millis(50)).await,
            "a phase still runs"
        );
        let waiter = tokio::spawn(TALLY.none_within(Duration::from_secs(5)));
        tokio::task::yield_now().await;
        drop(phase);
        assert!(waiter.await.unwrap(), "released once it settled");
    }

    #[test]
    fn the_wait_for_the_phases_never_outlasts_the_shutdown_grace() {
        assert_eq!(release_wait(Duration::from_secs(60)), RELEASE_WAIT);
        assert_eq!(release_wait(Duration::from_secs(4)), Duration::from_secs(4));
        assert_eq!(release_wait(Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn a_release_records_the_process_and_the_terminals_left_but_no_end() {
        let kept = super::super::terminals::KeptTerminal {
            id: "term_1".into(),
            session: "child".into(),
        };
        let process = crate::sessions::process::HarnessProcess {
            boot_id: "boot".into(),
            child_generation: 3,
        };
        let record = released_record(&[kept], Some(&process));
        assert_eq!(record["process"]["child_generation"], 3);
        assert_eq!(record["terminals"][0]["session"], "child");
        assert!(record.get("reason").is_none(), "nothing ended");
    }
}
