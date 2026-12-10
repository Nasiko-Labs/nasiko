//! Wires the gateway's `tools/list_changed` handling into the server.
//!
//! The listeners and the re-sync live in `nasiko_mcp_gateway::list_changed`; this only gives the
//! provider its watcher and runs the handler that acts on what the watcher hears.

use nasiko_mcp_gateway::McpState;
use nasiko_mcp_gateway::list_changed::{ListChangedWatcher, run_handler};

/// Start hearing upstream servers' `tools/list_changed`, holding at most `max_streams`
/// event streams open (`0` leaves the feature off). `mcp` must already carry its final search
/// index, which the handler rebuilds after a re-sync.
pub fn install(mcp: &McpState, max_streams: usize) {
    if max_streams == 0 {
        return;
    }
    let (watcher, events) = ListChangedWatcher::new(max_streams);
    if !mcp.providers.mcp.install_watcher(watcher) {
        return; // a second state in the same process keeps the first one's
    }
    tokio::spawn(run_handler(mcp.clone(), events));
}
