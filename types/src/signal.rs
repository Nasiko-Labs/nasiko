//! A seam for recording platform signals: counts of events worth watching over time, such as a
//! build that failed.
//!
//! The code where an event happens calls [`SignalSink::record`] and never sees where the count
//! goes. A distribution that watches signals installs its own sink in a [`SwappableSignalSink`],
//! which every holder of the cell then uses; with none installed, signals are kept nowhere.

use std::sync::{Arc, RwLock};
use uuid::Uuid;

/// What a signal is counted against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignalEntity {
    Agent(Uuid),
    /// An MCP connector, built and deployed by the same build worker as an agent.
    Connector(Uuid),
    /// A MAF workflow (its `mafs` row), counted across all of its runs.
    Workflow(Uuid),
}

/// The events a sink is told about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Signal {
    /// A build job ended `failed`. Counted once per job, never for a retry sent back to the queue.
    BuildFailure,
    /// A workflow run ended `failed`. Counted once per run, never for an attempt the worker
    /// retries or a run its owner stopped.
    WorkflowFailure,
    /// Tokens an agent's model calls used, counted per call as the call is metered.
    Tokens,
}

/// Receives signals. Implementations must be cheap and must not block: callers record on
/// their own hot paths.
pub trait SignalSink: Send + Sync {
    fn record(&self, entity: SignalEntity, signal: Signal, value: u64);
}

/// The most signals a cell holds while no sink is installed. Background workers start before a
/// distribution installs its sink (the build worker sweeps stuck jobs the moment it starts), so
/// the cell keeps what they record until then. A process that never installs one keeps at most
/// this many and drops the rest.
const PENDING_LIMIT: usize = 1024;

type Recorded = (SignalEntity, Signal, u64);

enum Slot {
    /// No sink yet: signals recorded so far, oldest first.
    Pending(Vec<Recorded>),
    Installed(Arc<dyn SignalSink>),
}

/// The sink a process records through, installed through this cell rather than by replacing it:
/// background workers hold a clone taken before a distribution installs its own sink.
pub struct SwappableSignalSink(RwLock<Slot>);

impl SwappableSignalSink {
    /// Hands every later signal to `sink`, for every holder of this cell, and the signals held
    /// while no sink was installed with them.
    pub fn install(&self, sink: Arc<dyn SignalSink>) {
        let previous = std::mem::replace(
            &mut *self.0.write().expect("signal sink lock poisoned"),
            Slot::Installed(sink.clone()),
        );
        if let Slot::Pending(held) = previous {
            for (entity, signal, value) in held {
                sink.record(entity, signal, value);
            }
        }
    }
}

impl Default for SwappableSignalSink {
    fn default() -> Self {
        Self(RwLock::new(Slot::Pending(Vec::new())))
    }
}

impl SignalSink for SwappableSignalSink {
    fn record(&self, entity: SignalEntity, signal: Signal, value: u64) {
        if let Slot::Installed(sink) = &*self.0.read().expect("signal sink lock poisoned") {
            sink.record(entity, signal, value);
            return;
        }
        let mut slot = self.0.write().expect("signal sink lock poisoned");
        match &mut *slot {
            Slot::Installed(sink) => sink.record(entity, signal, value),
            Slot::Pending(held) if held.len() < PENDING_LIMIT => held.push((entity, signal, value)),
            Slot::Pending(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recording(Mutex<Vec<Recorded>>);

    impl SignalSink for Recording {
        fn record(&self, entity: SignalEntity, signal: Signal, value: u64) {
            self.0.lock().unwrap().push((entity, signal, value));
        }
    }

    #[test]
    fn signals_recorded_before_install_reach_the_installed_sink() {
        let cell = SwappableSignalSink::default();
        let (early, late) = (
            SignalEntity::Agent(Uuid::new_v4()),
            SignalEntity::Connector(Uuid::new_v4()),
        );
        cell.record(early, Signal::BuildFailure, 1);

        let sink = Arc::new(Recording::default());
        cell.install(sink.clone());
        cell.record(late, Signal::BuildFailure, 1);

        assert_eq!(
            *sink.0.lock().unwrap(),
            vec![
                (early, Signal::BuildFailure, 1),
                (late, Signal::BuildFailure, 1)
            ]
        );
    }

    #[test]
    fn a_cell_with_no_sink_holds_a_bounded_number_of_signals() {
        let cell = SwappableSignalSink::default();
        let agent = SignalEntity::Agent(Uuid::nil());
        for _ in 0..PENDING_LIMIT + 10 {
            cell.record(agent, Signal::BuildFailure, 1);
        }

        let sink = Arc::new(Recording::default());
        cell.install(sink.clone());

        assert_eq!(sink.0.lock().unwrap().len(), PENDING_LIMIT);
    }
}
