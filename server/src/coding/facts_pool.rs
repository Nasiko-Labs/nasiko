//! The lookups a turn's stream asks of the MCP catalog, run beside the stream instead of in it
//! (TECH-2026-019 §6, §8).
//!
//! The stream's loop never awaits one: it hands the lookups to a [`FactsPool`], keeps taking the
//! turn's events, and folds each answer in when it arrives, so reply text and tool events go out on
//! time and `seq` still counts in sending order.
//!
//! Two bounds keep a stream of MCP calls from loading the database or the stream:
//! - at most [`LOOKUPS_IN_FLIGHT`] lookups run at once, the rest wait for a place;
//! - every lookup has [`LOOKUP_BUDGET`] from the moment it is asked for, waiting for a place
//!   included. One that is not answered in time is answered "could not be looked up" and dropped.
//!   So a lookup always ends, and whatever waits on one (an approval card, see
//!   [`sse`](super::sse)) waits at most the budget.
//!
//! The pool owns its lookups as futures, so dropping it (the stream ended, or its consumer went
//! away) cancels every one.

use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt};
use tokio::sync::Semaphore;

use super::mcp_facts::{McpCatalog, ToolFacts, ToolLookup};

/// Most lookups in flight at once for one turn.
const LOOKUPS_IN_FLIGHT: usize = 4;

/// How long a lookup may take, from being asked for. An approval card for the call waits at most
/// this long for it.
pub(super) const LOOKUP_BUDGET: Duration = Duration::from_secs(2);

/// What a lookup found: the facts, or `None` when the tool could not be looked up (it was not
/// found, the catalog failed, or the budget ran out).
pub(super) struct Looked {
    pub(super) tool_id: String,
    pub(super) name: String,
    pub(super) facts: Option<ToolFacts>,
}

pub(super) struct FactsPool {
    catalog: Option<Arc<dyn McpCatalog>>,
    places: Arc<Semaphore>,
    running: FuturesUnordered<BoxFuture<'static, Looked>>,
}

impl FactsPool {
    /// A pool over `catalog`; without one, every lookup is answered "could not be looked up" at
    /// once, so a call never waits for an answer nobody can give.
    pub(super) fn new(catalog: Option<Arc<dyn McpCatalog>>) -> Self {
        Self {
            catalog,
            places: Arc::new(Semaphore::new(LOOKUPS_IN_FLIGHT)),
            running: FuturesUnordered::new(),
        }
    }

    /// Start `lookups`, oldest first.
    pub(super) fn push(&mut self, lookups: Vec<ToolLookup>) {
        for lookup in lookups {
            self.running.push(self.look_up(lookup));
        }
    }

    /// Whether no lookup is running or waiting.
    pub(super) fn is_idle(&self) -> bool {
        self.running.is_empty()
    }

    /// The next lookup to end; `None` when the pool is idle. Safe to drop and call again.
    pub(super) async fn next(&mut self) -> Option<Looked> {
        self.running.next().await
    }

    /// The turn is over. A lookup only decorates a call, so those still running are dropped.
    pub(super) fn finish(&mut self) {
        self.running = FuturesUnordered::new();
    }

    fn look_up(&self, lookup: ToolLookup) -> BoxFuture<'static, Looked> {
        let catalog = self.catalog.clone();
        let places = self.places.clone();
        Box::pin(async move {
            let facts = match catalog {
                Some(catalog) => tokio::time::timeout(LOOKUP_BUDGET, async {
                    // Never closed, so `ok()` only ever means a place was got.
                    let _place = places.acquire_owned().await.ok()?;
                    catalog.describe(&lookup.name).await
                })
                .await
                .ok()
                .flatten(),
                None => None,
            };
            Looked {
                tool_id: lookup.tool_id,
                name: lookup.name,
                facts,
            }
        })
    }
}
