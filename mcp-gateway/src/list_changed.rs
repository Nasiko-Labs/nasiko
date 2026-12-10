//! Reacting to an upstream MCP server's `notifications/tools/list_changed`.
//!
//! A server that declares `capabilities.tools.listChanged` tells its clients when its
//! tool list changes. The gateway's calls are stateless POSTs, so it hears of that two
//! ways:
//!
//! * **Inline** — the notification arrives on the SSE body of a POST response
//!   (`GenericMcpProvider` reports it through [`ListChangedWatcher::notify`]).
//! * **On a stream** — the server-to-client `GET` event stream. [`ListChangedWatcher::watch`]
//!   keeps one listener per `(user, connector)` that the user's own calls touch.
//!
//! Each listener re-resolves the user's credentials every time it (re)connects instead of
//! holding a config: an OAuth token expires within the life of a stream, and a user who
//! disconnects or loses access ends their listener on its next attempt.
//!
//! A change becomes a [`ToolsChanged`] event. [`run_handler`] debounces them per connector,
//! re-syncs the connector's catalog, bumps the
//! connector's manifest epoch so the next `tools/list` misses the cache, and rebuilds the
//! search index (which announces itself to the other replicas).
//!
//! Bounded: at most `max_streams` listeners at once (`0` turns the feature off), a backend
//! that offers no stream is not asked again for [`UNSUPPORTED_RETRY`], and a listener whose
//! user has not touched the connector for [`IDLE_TTL`] closes.

use std::collections::HashMap;

use futures::StreamExt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::provider::generic::{ListenOpen, is_tools_list_changed};
use crate::state::McpState;
use crate::{cache, credentials, permissions};

/// Bursts of notifications for one connector within this window cost one re-sync.
const DEBOUNCE: Duration = Duration::from_secs(2);
/// How long a listener lives after the user last used the connector.
const IDLE_TTL: Duration = Duration::from_secs(30 * 60);
/// How often a quiet stream wakes to check the idle limit.
const IDLE_CHECK: Duration = Duration::from_secs(60);
/// How long a backend that offers no stream is left alone.
const UNSUPPORTED_RETRY: Duration = Duration::from_secs(60 * 60);
/// First reconnect delay; doubles up to [`MAX_BACKOFF`], resets once a stream delivered.
const MIN_BACKOFF: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(5 * 60);
/// Handshake budget for opening a stream.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// One SSE event larger than this ends the stream (a misbehaving backend).
const MAX_EVENT_BYTES: usize = 1024 * 1024;
/// How long a connector's manifest epoch outlives its last bump (well past the manifest TTL).
const EPOCH_TTL_SECS: u64 = 3600;

/// A connector's tool list changed upstream.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolsChanged {
    pub connector_id: Uuid,
    /// Whose credentials heard it, when known; the connector's owner otherwise.
    pub user_id: Option<Uuid>,
}

/// Redis key of a connector's manifest epoch (see [`manifest_epoch`]).
fn epoch_key(connector_id: Uuid) -> String {
    format!("mcp:epoch:{connector_id}")
}

/// The connector's manifest epoch: changes whenever its tools were re-synced after an
/// upstream change, and is folded into the manifest cache key. `0` when never bumped or
/// when Redis cannot answer.
pub async fn manifest_epoch(state: &McpState, connector_id: Uuid) -> u64 {
    cache::get_json::<u64>(&state.redis, &epoch_key(connector_id))
        .await
        .unwrap_or(0)
}

async fn bump_manifest_epoch(state: &McpState, connector_id: Uuid) {
    let now = chrono::Utc::now().timestamp_millis().max(1) as u64;
    cache::set_json_ex(&state.redis, &epoch_key(connector_id), &now, EPOCH_TTL_SECS).await;
}

/// Keeps the listeners and feeds [`ToolsChanged`] events to [`run_handler`].
#[derive(Clone)]
pub struct ListChangedWatcher {
    inner: Arc<Inner>,
}

struct Inner {
    max_streams: usize,
    events: mpsc::Sender<ToolsChanged>,
    listeners: Mutex<HashMap<(Uuid, Uuid), Listener>>,
    /// Backends that offered no stream, and when we last asked.
    unsupported: Mutex<HashMap<Uuid, Instant>>,
}

struct Listener {
    task: tokio::task::AbortHandle,
    last_used: Arc<Mutex<Instant>>,
}

impl ListChangedWatcher {
    /// A watcher with room for `max_streams` listeners, and the receiver for its events.
    pub fn new(max_streams: usize) -> (Self, mpsc::Receiver<ToolsChanged>) {
        let (events, rx) = mpsc::channel(256);
        let watcher = Self {
            inner: Arc::new(Inner {
                max_streams,
                events,
                listeners: Mutex::new(HashMap::new()),
                unsupported: Mutex::new(HashMap::new()),
            }),
        };
        (watcher, rx)
    }

    /// Whether the feature is on.
    pub fn enabled(&self) -> bool {
        self.inner.max_streams > 0
    }

    /// Report a change. Never blocks; a full queue drops it (the handler is already behind,
    /// and its re-sync covers every change that came before it ran).
    pub fn notify(&self, connector_id: Uuid, user_id: Option<Uuid>) {
        if !self.enabled() {
            return;
        }
        let event = ToolsChanged {
            connector_id,
            user_id,
        };
        if self.inner.events.try_send(event).is_err() {
            tracing::debug!(%connector_id, "tools/list_changed queue full — dropped");
        }
    }

    /// Make sure a listener runs for `user_id` on `connector_id`; called after the user's own
    /// call to it succeeded. Cheap when one already runs.
    pub fn watch(&self, state: &McpState, user_id: Uuid, connector_id: Uuid) {
        if !self.enabled() || connector_id.is_nil() {
            return;
        }
        let key = (user_id, connector_id);
        let mut listeners = self
            .inner
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(l) = listeners.get(&key)
            && !l.task.is_finished()
        {
            *l.last_used.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
            return;
        }
        listeners.retain(|_, l| !l.task.is_finished());
        if listeners.len() >= self.inner.max_streams {
            tracing::debug!(%connector_id, "tools/list_changed listener cap reached — not listening");
            return;
        }
        if self.recently_unsupported(connector_id) {
            return;
        }
        let last_used = Arc::new(Mutex::new(Instant::now()));
        let task = tokio::spawn(listen_loop(
            state.clone(),
            self.clone(),
            user_id,
            connector_id,
            last_used.clone(),
        ));
        listeners.insert(
            key,
            Listener {
                task: task.abort_handle(),
                last_used,
            },
        );
    }

    fn recently_unsupported(&self, connector_id: Uuid) -> bool {
        let mut unsupported = self
            .inner
            .unsupported
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match unsupported.get(&connector_id) {
            Some(at) if at.elapsed() < UNSUPPORTED_RETRY => true,
            Some(_) => {
                unsupported.remove(&connector_id);
                false
            }
            None => false,
        }
    }

    fn mark_unsupported(&self, connector_id: Uuid) {
        self.inner
            .unsupported
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(connector_id, Instant::now());
    }

    /// Number of listeners running (tests, diagnostics).
    pub fn listener_count(&self) -> usize {
        self.inner
            .listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|l| !l.task.is_finished())
            .count()
    }
}

/// One user's listener on one connector: connect, read until the stream ends, back off,
/// reconnect, until the user loses the connector, the backend offers no stream, or the
/// connector has sat unused for [`IDLE_TTL`].
async fn listen_loop(
    state: McpState,
    watcher: ListChangedWatcher,
    user_id: Uuid,
    connector_id: Uuid,
    last_used: Arc<Mutex<Instant>>,
) {
    let mut backoff = MIN_BACKOFF;
    loop {
        if last_used
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .elapsed()
            >= IDLE_TTL
        {
            tracing::debug!(%connector_id, "tools/list_changed listener idle — closing");
            return;
        }
        // Fresh credentials every attempt: a token may have been refreshed or revoked.
        let server = match credentials::build_generic_servers(&state, user_id).await {
            Ok(built) => built
                .configs
                .into_iter()
                .find(|s| s.connector_id == connector_id),
            Err(e) => {
                tracing::debug!(%connector_id, error = %e, "resolving listener credentials failed");
                None
            }
        };
        let Some(server) = server else {
            tracing::debug!(%connector_id, %user_id, "connector no longer usable — listener ends");
            return;
        };
        if server.system || server.url.is_empty() {
            return;
        }

        match state
            .providers
            .mcp
            .open_list_changed_stream(&server, OPEN_TIMEOUT)
            .await
        {
            Ok(ListenOpen::Unsupported) => {
                watcher.mark_unsupported(connector_id);
                return;
            }
            Ok(ListenOpen::Stream(resp)) => {
                let delivered =
                    read_stream(resp, &watcher, connector_id, user_id, &last_used).await;
                backoff = if delivered {
                    MIN_BACKOFF
                } else {
                    next_backoff(backoff)
                };
            }
            Err(e) => {
                tracing::debug!(%connector_id, error = %e, "opening tools/list_changed stream failed");
                backoff = next_backoff(backoff);
            }
        }
        tokio::time::sleep(backoff).await;
    }
}

fn next_backoff(current: Duration) -> Duration {
    (current * 2).min(MAX_BACKOFF)
}

/// Read events until the stream ends, errors, or goes idle; notify on each `list_changed`.
/// Returns whether the stream was healthy (it delivered anything before it ended).
async fn read_stream(
    mut resp: reqwest::Response,
    watcher: &ListChangedWatcher,
    connector_id: Uuid,
    user_id: Uuid,
    last_used: &Mutex<Instant>,
) -> bool {
    let mut events = SseEvents::default();
    let mut delivered = false;
    loop {
        if last_used
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .elapsed()
            >= IDLE_TTL
        {
            return delivered;
        }
        let chunk = match tokio::time::timeout(IDLE_CHECK, resp.chunk()).await {
            Err(_) => continue, // quiet: loop to re-check the idle limit
            Ok(Ok(Some(chunk))) => chunk,
            Ok(Ok(None)) | Ok(Err(_)) => return delivered,
        };
        let Ok(batch) = events.push(&chunk) else {
            tracing::warn!(%connector_id, "tools/list_changed stream sent an oversized event — closing");
            return delivered;
        };
        delivered = true;
        let changed = batch
            .iter()
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .any(|message| is_tools_list_changed(&message));
        if changed {
            watcher.notify(connector_id, Some(user_id));
        }
    }
}

/// Incremental parser for a server-sent-events stream: bytes in, complete events' `data`
/// out. Handles `\n` and `\r\n` line endings, multi-line `data:`, comments and fields it
/// does not use; bytes split mid-character are held until complete.
#[derive(Default)]
pub(crate) struct SseEvents {
    pending: Vec<u8>,
    /// How much of `pending` is known to hold no event end, so a chunk is scanned once, not the
    /// whole buffer again (which made a large event cost O(n²) up to [`MAX_EVENT_BYTES`]).
    scanned: usize,
}

/// An SSE event grew past [`MAX_EVENT_BYTES`] without ending.
pub(crate) struct EventTooLarge;

impl SseEvents {
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<Vec<String>, EventTooLarge> {
        self.pending.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some((end, delimiter_len)) = find_event_end(&self.pending, self.scanned) {
            let raw: Vec<u8> = self.pending.drain(..end + delimiter_len).collect();
            self.scanned = 0;
            let text = String::from_utf8_lossy(&raw[..end]);
            if let Some(data) = event_data(&text) {
                out.push(data);
            }
        }
        // A delimiter is at most four bytes, so one split across chunks starts in the last three
        // bytes scanned: the next scan starts there.
        self.scanned = self.pending.len().saturating_sub(3);
        if self.pending.len() > MAX_EVENT_BYTES {
            return Err(EventTooLarge);
        }
        Ok(out)
    }
}

/// Index of the first blank line at or after `from`, and its length.
fn find_event_end(buf: &[u8], from: usize) -> Option<(usize, usize)> {
    (from..buf.len()).find_map(|i| {
        if buf[i..].starts_with(b"\r\n\r\n") {
            Some((i, 4))
        } else if buf[i..].starts_with(b"\n\n") {
            Some((i, 2))
        } else {
            None
        }
    })
}

/// The `data` of one event: its `data:` lines joined by newlines; `None` when it has none.
fn event_data(event: &str) -> Option<String> {
    let lines: Vec<&str> = event
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|d| d.strip_prefix(' ').unwrap_or(d))
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Re-sync connectors as their change events arrive, one pass per connector per burst.
/// Ends when every sender is dropped.
pub async fn run_handler(state: McpState, mut events: mpsc::Receiver<ToolsChanged>) {
    while let Some(first) = events.recv().await {
        tokio::time::sleep(DEBOUNCE).await;
        let mut batch: HashMap<Uuid, Option<Uuid>> = HashMap::new();
        let mut absorb = |e: ToolsChanged| {
            let slot = batch.entry(e.connector_id).or_insert(e.user_id);
            if slot.is_none() {
                *slot = e.user_id;
            }
        };
        absorb(first);
        while let Ok(e) = events.try_recv() {
            absorb(e);
        }
        // Concurrently, a few at a time: one backend that waits out its timeout must not hold up
        // the others, nor leave the queue to fill and drop what arrives meanwhile.
        futures::stream::iter(batch)
            .for_each_concurrent(RESYNC_CONCURRENCY, |(connector_id, user)| {
                let state = &state;
                async move { resync(state, connector_id, user).await }
            })
            .await;
    }
}

/// How many connectors one burst re-syncs at once.
const RESYNC_CONCURRENCY: usize = 4;

/// Re-sync one connector's catalog after its server said its tools changed.
pub(crate) async fn resync(state: &McpState, connector_id: Uuid, user: Option<Uuid>) {
    let user_id = match user {
        Some(u) => Some(u),
        None => crate::repo::get_connector_by_id(&state.db, connector_id)
            .await
            .ok()
            .flatten()
            .and_then(|c| c.owner_id),
    };
    let Some(user_id) = user_id else {
        tracing::debug!(%connector_id, "tools changed but no user to resolve credentials for");
        return;
    };
    match permissions::sync_connector_tools_by_id(state, user_id, connector_id).await {
        Ok(()) => {
            bump_manifest_epoch(state, connector_id).await;
            tracing::info!(%connector_id, "connector tools re-synced after tools/list_changed");
        }
        Err(e) => {
            tracing::warn!(%connector_id, error = %e, "re-sync after tools/list_changed failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_all(parts: &[&[u8]]) -> Vec<String> {
        let mut p = SseEvents::default();
        let mut out = Vec::new();
        for part in parts {
            out.extend(p.push(part).ok().unwrap());
        }
        out
    }

    /// A panic elsewhere while a lock was held leaves it poisoned; the watcher's maps hold plain
    /// data, so later calls take the lock over and carry on instead of panicking every request
    /// that touches it.
    #[test]
    fn a_poisoned_lock_does_not_take_the_watcher_down() {
        let (watcher, _rx) = ListChangedWatcher::new(4);
        let inner = watcher.inner.clone();
        let poisoner = std::thread::spawn(move || {
            let _held = inner.listeners.lock().unwrap();
            let _also = inner.unsupported.lock().unwrap();
            panic!("a panic while the locks are held");
        });
        assert!(poisoner.join().is_err());
        assert!(watcher.inner.listeners.is_poisoned());
        assert!(watcher.inner.unsupported.is_poisoned());

        let connector = Uuid::new_v4();
        assert_eq!(watcher.listener_count(), 0);
        watcher.mark_unsupported(connector);
        assert!(watcher.recently_unsupported(connector));
    }

    #[test]
    fn parses_events_split_across_chunks() {
        let got = push_all(&[b"data: {\"a\":", b"1}\n", b"\ndata: {\"b\":2}\n\n"]);
        assert_eq!(got, vec![r#"{"a":1}"#, r#"{"b":2}"#]);
    }

    /// The scan resumes where the last chunk ended, so a blank line split anywhere across chunks
    /// (one byte at a time, too) still ends its event.
    #[test]
    fn finds_a_delimiter_split_across_chunks_byte_by_byte() {
        let stream = b"data: a\r\n\r\ndata: b\n\ndata: c\r\n\r\n";
        let parts: Vec<&[u8]> = stream.chunks(1).collect();
        assert_eq!(push_all(&parts), vec!["a", "b", "c"]);
        let parts: Vec<&[u8]> = stream.chunks(3).collect();
        assert_eq!(push_all(&parts), vec!["a", "b", "c"]);
    }

    #[test]
    fn handles_crlf_comments_and_other_fields() {
        let got = push_all(&[b": keepalive\r\n\r\nevent: message\r\nid: 7\r\ndata: x\r\n\r\n"]);
        assert_eq!(got, vec!["x"]);
    }

    #[test]
    fn joins_multiline_data() {
        assert_eq!(push_all(&[b"data: a\ndata: b\n\n"]), vec!["a\nb"]);
    }

    #[test]
    fn holds_a_partial_multibyte_character_until_complete() {
        let bytes = "data: é\n\n".as_bytes();
        let (a, b) = bytes.split_at(7); // splits the two-byte `é`
        assert_eq!(push_all(&[a, b]), vec!["é"]);
    }

    #[test]
    fn rejects_an_event_that_never_ends() {
        let mut p = SseEvents::default();
        assert!(p.push(&vec![b'x'; MAX_EVENT_BYTES + 1]).is_err());
    }

    #[test]
    fn backoff_doubles_to_a_cap() {
        let mut b = MIN_BACKOFF;
        for _ in 0..20 {
            b = next_backoff(b);
        }
        assert_eq!(b, MAX_BACKOFF);
    }

    #[test]
    fn epoch_key_is_per_connector() {
        let a = Uuid::new_v4();
        assert_ne!(epoch_key(a), epoch_key(Uuid::new_v4()));
        assert!(epoch_key(a).starts_with("mcp:epoch:"));
    }

    #[tokio::test]
    async fn disabled_watcher_ignores_notifications() {
        let (w, mut rx) = ListChangedWatcher::new(0);
        w.notify(Uuid::new_v4(), None);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn enabled_watcher_queues_notifications() {
        let (w, mut rx) = ListChangedWatcher::new(4);
        let c = Uuid::new_v4();
        w.notify(c, None);
        assert_eq!(rx.try_recv().unwrap().connector_id, c);
    }
}
