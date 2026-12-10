//! The harness turns running in this process: what `tasks/cancel` and `tasks/resubscribe` reach
//! them through.
//!
//! A turn's A2A task id is its turn id. While it runs, the turn is registered here under that id
//! with a [`CancellationToken`] (fired by `tasks/cancel`, observed by the turn's driver) and a
//! broadcast of its stream frames (each `message/stream` or `tasks/resubscribe` subscriber gets
//! its own receiver).
//!
//! # Replay
//!
//! A subscriber receives the frames published **from the point it subscribed onward**; a late
//! subscriber is not replayed what it missed. The broadcast keeps the last [`FRAME_BACKLOG`]
//! (256) frames for subscribers that fall behind: one that lags further than that skips the
//! frames it missed and carries on (it never sees a gap marker). The terminal frame is always the
//! last one, and the broadcast closes after it.
//!
//! # Scope
//!
//! The registry is process-wide state, not a field of `AppState`: it holds live handles that
//! mean nothing to another replica. A request that lands on a replica not running the turn is
//! answered from the session row instead (cancel through the row flag), and `tasks/resubscribe`
//! there follows the turn through Redis (below).
//!
//! # Cross-replica frames
//!
//! The pump also publishes every frame to the Redis channel [`frames_channel`]
//! (`nasiko:turn:<turn_id>:frames`, the frame's JSON as the payload) through a [`FramePublisher`]:
//! fire-and-forget, bounded by a small queue, terminal frame last. A publish failure is logged
//! once per turn and never fails the turn; same-replica subscribers never go through Redis.
//!
//! A background phase's live task differs in two ways ([`LiveTurn::register_replaying`]): it keeps
//! its most recent frames ([`REPLAY_FRAMES`], at most [`REPLAY_BYTES`]) and hands them to a new
//! subscriber before what is published after ([`LiveTurn::follow`]), each frame once; and its
//! publisher writes every frame to a capped Redis stream ([`replay_stream`], `XADD MAXLEN`) instead
//! of the channel, which a foreign replica reads from its start, then on ([`ReplayReader`]), so a
//! client that joins late still gets what the phase said recently, in order, once. The stream
//! expires an hour after its last frame; while the phase runs its publisher puts that off every
//! few minutes, frames or none.
//!
//! A registration is removed by its own drop only: a background phase taken up again in this
//! process under the task id of one still letting go keeps its place.
//!
//! A publisher that loses Redis connects again, with a backoff; the frames sent meanwhile are not
//! fanned out.
//!
//! A foreign replica's `tasks/resubscribe` calls [`subscribe_frames`] **before** it sends its Task
//! snapshot, so a frame published between the two is delivered after the snapshot (and the snapshot
//! covers any state it changed); frames published before subscribing are not replayed, the
//! same rule as for a local subscriber. Redis is optional: when it cannot be reached the foreign
//! replica falls back to the snapshot plus polling the row (state changes and the final reply, not
//! every chunk), and the row poll stays as the liveness check for a publisher that died.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use futures::{Stream, StreamExt};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;

/// Frames a lagging subscriber can fall behind by before it starts skipping.
pub const FRAME_BACKLOG: usize = 256;

/// Frames queued for Redis per turn before further non-terminal frames are dropped.
const PUBLISH_BACKLOG: usize = 256;
/// How long to wait for a Redis connection before giving up on it.
const REDIS_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// How long the terminal frame may wait for room in a full publish queue.
const TERMINAL_QUEUE_WAIT: std::time::Duration = std::time::Duration::from_secs(1);
/// The first wait before a publisher that lost Redis connects again; doubled up to
/// [`MAX_RECONNECT_BACKOFF`].
const MIN_RECONNECT_BACKOFF: std::time::Duration = std::time::Duration::from_millis(500);
const MAX_RECONNECT_BACKOFF: std::time::Duration = std::time::Duration::from_secs(30);

/// Most frames a background phase's live task keeps for a new subscriber, here and in Redis.
pub const REPLAY_FRAMES: usize = 512;
/// Most bytes of frames it keeps here. Redis caps its stream by count only.
pub const REPLAY_BYTES: usize = 2 * 1024 * 1024;
/// How long a phase's replay stream lives in Redis after its last frame, or after its publisher
/// last renewed it.
const REPLAY_TTL_SECS: u64 = 60 * 60;
/// How often a phase's publisher renews its replay stream's expiry while the phase runs, frames or
/// none: a phase that works for hours with nothing to say (a subagent at a long task, a person being
/// asked) keeps its stream, for a new follower and for the phase taken up again, which numbers on
/// from it.
const REPLAY_RENEW_EVERY: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// A running turn's handles. Cloned freely; dropping a clone does not unregister the turn (that is
/// [`LiveRegistration`]'s job).
#[derive(Clone)]
pub struct LiveTurn {
    pub cancel: CancellationToken,
    frames: broadcast::Sender<String>,
    finished: watch::Sender<bool>,
    /// A background phase's recent frames; `None` for a turn, whose subscribers get what is
    /// published from when they subscribe. Publishing and subscribing take it in turn, so a new
    /// subscriber gets each frame once, kept or live.
    replay: Option<Arc<Mutex<Replay>>>,
}

/// The most recent frames, as many as [`REPLAY_FRAMES`] and [`REPLAY_BYTES`] allow.
#[derive(Default)]
struct Replay {
    frames: VecDeque<String>,
    bytes: usize,
}

impl Replay {
    fn keep(&mut self, frame: &str) {
        self.frames.push_back(frame.to_owned());
        self.bytes += frame.len();
        while self.frames.len() > REPLAY_FRAMES || self.bytes > REPLAY_BYTES {
            match self.frames.pop_front() {
                Some(dropped) => self.bytes -= dropped.len(),
                None => break,
            }
        }
    }
}

/// A new subscriber's frames: those kept from before it subscribed, then the live ones.
pub struct Following {
    pub replayed: Vec<String>,
    pub live: broadcast::Receiver<String>,
}

/// A turn's place in the registry. Dropping it removes the entry and tells waiters the turn ended,
/// so the entry cannot outlive whatever owned it: the request being dropped while the turn was
/// still provisioning, a failed start, the driver finishing, or a panic. Held in an `Arc` by
/// everything that must keep the turn registered; the entry goes with the last one, which is the
/// driver, after it has released the session's lease. Only its own entry: a later registration
/// under the same task id (a background phase taken up again in this process) keeps its place.
pub struct LiveRegistration {
    task_id: String,
    /// Which registration under `task_id` this is.
    id: u64,
    turn: LiveTurn,
}

impl std::ops::Deref for LiveRegistration {
    type Target = LiveTurn;
    fn deref(&self) -> &LiveTurn {
        &self.turn
    }
}

impl Drop for LiveRegistration {
    fn drop(&mut self) {
        let mut live = registry();
        if live
            .get(&self.task_id)
            .is_some_and(|(id, _)| *id == self.id)
        {
            live.remove(&self.task_id);
        }
        drop(live);
        // `send_replace` stores the value even when nobody is subscribed yet, so a waiter that
        // subscribes later still sees the turn as ended.
        self.turn.finished.send_replace(true);
    }
}

/// The live tasks, by task id, each with the id of the registration that put it there.
fn registry() -> MutexGuard<'static, HashMap<String, (u64, LiveTurn)>> {
    static LIVE: OnceLock<Mutex<HashMap<String, (u64, LiveTurn)>>> = OnceLock::new();
    LIVE.get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock(replay: &Mutex<Replay>) -> MutexGuard<'_, Replay> {
    replay
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The Redis pub/sub channel a turn's frames are published on.
pub fn frames_channel(turn_id: &str) -> String {
    format!("nasiko:turn:{turn_id}:frames")
}

/// The capped Redis stream a background phase's frames are written to, each as its `frame` field.
pub fn replay_stream(task_id: &str) -> String {
    format!("nasiko:turn:{task_id}:replay")
}

/// Whether a frame ends its turn's stream (`completed`, `failed` or `canceled`).
pub fn is_terminal_frame(frame: &str) -> bool {
    use nasiko_types::a2a::{StreamDisposition, classify_stream_disposition};
    matches!(
        classify_stream_disposition(frame),
        StreamDisposition::Completed | StreamDisposition::Failed
    )
}

/// Publishes a turn's frames to Redis for other replicas, in order, off the turn's path. Cloning
/// shares the queue; the background task ends when the last clone is dropped, after draining.
#[derive(Clone)]
pub struct FramePublisher {
    queue: mpsc::Sender<String>,
}

/// Where a publisher puts each frame in Redis.
enum Fanout {
    /// Published on this channel: whoever subscribed hears it.
    Channel(String),
    /// Written to this capped stream ([`replay_stream`]): whoever reads it gets it, later too.
    Replayed(String),
}

impl FramePublisher {
    /// Start publishing `turn_id`'s frames through `client`. The connection is made lazily by the
    /// background task, so this never waits on Redis.
    pub fn spawn(client: &redis::Client, turn_id: &str) -> Self {
        Self::start(client, turn_id, Fanout::Channel(frames_channel(turn_id)))
    }

    /// [`spawn`](Self::spawn) for a background phase: its frames are written to its capped replay
    /// stream, which a foreign replica reads from its start.
    pub fn spawn_replayed(client: &redis::Client, task_id: &str) -> Self {
        Self::start(client, task_id, Fanout::Replayed(replay_stream(task_id)))
    }

    fn start(client: &redis::Client, task_id: &str, fanout: Fanout) -> Self {
        let (queue, frames) = mpsc::channel(PUBLISH_BACKLOG);
        tokio::spawn(publish_loop(
            client.clone(),
            fanout,
            task_id.to_owned(),
            frames,
        ));
        Self { queue }
    }

    /// Queue one frame. A full queue drops it (the turn never waits on Redis), except a terminal
    /// frame, which waits briefly for room: it is what ends remote streams promptly.
    pub async fn publish(&self, frame: String) {
        if is_terminal_frame(&frame) {
            let _ = self.queue.send_timeout(frame, TERMINAL_QUEUE_WAIT).await;
        } else {
            let _ = self.queue.try_send(frame);
        }
    }
}

async fn publish_loop(
    client: redis::Client,
    fanout: Fanout,
    turn_id: String,
    mut frames: mpsc::Receiver<String>,
) {
    let mut link = RedisLink::new(client);
    let start = tokio::time::Instant::now() + REPLAY_RENEW_EVERY;
    let mut renew = tokio::time::interval_at(start, REPLAY_RENEW_EVERY);
    loop {
        let frame = tokio::select! {
            frame = frames.recv() => match frame {
                Some(frame) => Some(frame),
                None => return,
            },
            _ = renew.tick(), if fanout.keeps_frames() => None,
        };
        let Some(conn) = link.connection(&turn_id).await else {
            continue;
        };
        let sent = match &frame {
            Some(frame) => fanout.send(conn, frame).await,
            None => fanout.renew(conn).await,
        };
        if let Err(e) = sent {
            link.lost(&turn_id, &e);
        }
    }
}

impl Fanout {
    /// Whether what it writes is kept for later readers, under an expiry ([`replay_stream`]).
    fn keeps_frames(&self) -> bool {
        matches!(self, Self::Replayed(_))
    }

    /// Put off the expiry of what it keeps, while its phase runs with nothing to say.
    async fn renew(&self, conn: &mut redis::aio::MultiplexedConnection) -> redis::RedisResult<()> {
        match self {
            Self::Channel(_) => Ok(()),
            Self::Replayed(stream) => redis::cmd("EXPIRE")
                .arg(stream)
                .arg(REPLAY_TTL_SECS)
                .query_async::<i64>(conn)
                .await
                .map(drop),
        }
    }

    async fn send(
        &self,
        conn: &mut redis::aio::MultiplexedConnection,
        frame: &str,
    ) -> redis::RedisResult<()> {
        use redis::AsyncCommands;
        match self {
            Self::Channel(channel) => conn.publish::<_, _, i64>(channel, frame).await.map(drop),
            Self::Replayed(stream) => {
                redis::pipe()
                    .cmd("XADD")
                    .arg(stream)
                    .arg("MAXLEN")
                    .arg("~")
                    .arg(REPLAY_FRAMES)
                    .arg("*")
                    .arg("frame")
                    .arg(frame)
                    .ignore()
                    .cmd("EXPIRE")
                    .arg(stream)
                    .arg(REPLAY_TTL_SECS)
                    .ignore()
                    .query_async(conn)
                    .await
            }
        }
    }
}

/// A publisher's connection to Redis: made when needed, made again after it is lost, no sooner
/// than a backoff allows, so a Redis outage costs the publisher a connect attempt now and then.
struct RedisLink {
    client: redis::Client,
    conn: Option<redis::aio::MultiplexedConnection>,
    retry_at: Option<tokio::time::Instant>,
    backoff: std::time::Duration,
    /// Whether this outage was logged already.
    warned: bool,
}

impl RedisLink {
    fn new(client: redis::Client) -> Self {
        Self {
            client,
            conn: None,
            retry_at: None,
            backoff: MIN_RECONNECT_BACKOFF,
            warned: false,
        }
    }

    /// The connection, made now if there is none and the backoff allows; `None` meanwhile.
    async fn connection(
        &mut self,
        turn_id: &str,
    ) -> Option<&mut redis::aio::MultiplexedConnection> {
        if self.conn.is_none()
            && self
                .retry_at
                .is_none_or(|at| tokio::time::Instant::now() >= at)
        {
            match connect(&self.client).await {
                Ok(conn) => {
                    self.conn = Some(conn);
                    self.backoff = MIN_RECONNECT_BACKOFF;
                    self.retry_at = None;
                    self.warned = false;
                }
                Err(why) => self.wait(turn_id, &why),
            }
        }
        self.conn.as_mut()
    }

    /// The connection failed: drop it, and connect again after the backoff.
    fn lost(&mut self, turn_id: &str, error: &redis::RedisError) {
        self.conn = None;
        self.wait(turn_id, &error.to_string());
    }

    fn wait(&mut self, turn_id: &str, why: &str) {
        if !std::mem::replace(&mut self.warned, true) {
            tracing::warn!(%turn_id, %why, "turn frames are not fanned out until redis answers again");
        }
        self.retry_at = Some(tokio::time::Instant::now() + self.backoff);
        self.backoff = (self.backoff * 2).min(MAX_RECONNECT_BACKOFF);
    }
}

/// A new connection to Redis, given up after [`REDIS_CONNECT_TIMEOUT`].
async fn connect(client: &redis::Client) -> Result<redis::aio::MultiplexedConnection, String> {
    match tokio::time::timeout(
        REDIS_CONNECT_TIMEOUT,
        client.get_multiplexed_tokio_connection(),
    )
    .await
    {
        Ok(Ok(conn)) => Ok(conn),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("connect timed out".to_owned()),
    }
}

/// Reads a background phase's frames from its replay stream ([`replay_stream`]), from its oldest
/// kept frame on, each once, in order: what a foreign replica's `tasks/resubscribe` relays.
pub struct ReplayReader {
    client: redis::Client,
    stream: String,
    /// The id of the last entry read.
    after: String,
    conn: Option<redis::aio::MultiplexedConnection>,
}

impl ReplayReader {
    pub fn new(client: &redis::Client, task_id: &str) -> Self {
        Self {
            client: client.clone(),
            stream: replay_stream(task_id),
            after: "0-0".to_owned(),
            conn: None,
        }
    }

    /// The frames written since the last read, waiting up to `block` for one; none when none came.
    /// An error when Redis cannot be reached; the next read connects again, from where this one
    /// was.
    pub async fn read(&mut self, block: std::time::Duration) -> Result<Vec<String>, String> {
        let conn = match self.conn.as_mut() {
            Some(conn) => conn,
            None => self.conn.insert(connect(&self.client).await?),
        };
        let millis = u64::try_from(block.as_millis()).unwrap_or(u64::MAX).max(1);
        let reply: redis::RedisResult<redis::Value> = redis::cmd("XREAD")
            .arg("COUNT")
            .arg(REPLAY_FRAMES)
            .arg("BLOCK")
            .arg(millis)
            .arg("STREAMS")
            .arg(&self.stream)
            .arg(&self.after)
            .query_async(conn)
            .await;
        let reply = reply.map_err(|e| {
            self.conn = None;
            e.to_string()
        })?;
        let entries = stream_entries(reply);
        if let Some((last, _)) = entries.last() {
            self.after.clone_from(last);
        }
        Ok(entries.into_iter().map(|(_, frame)| frame).collect())
    }
}

/// The most recent frames, at most `count`, of the background phase `task_id`'s replay stream,
/// newest first: what a phase taken up again numbers on from. None when the stream is gone (it
/// expires an hour after its last frame); an error when Redis cannot be reached.
pub async fn recent_replay_frames(
    client: &redis::Client,
    task_id: &str,
    count: usize,
) -> Result<Vec<String>, String> {
    let mut conn = connect(client).await?;
    let reply: redis::Value = redis::cmd("XREVRANGE")
        .arg(replay_stream(task_id))
        .arg("+")
        .arg("-")
        .arg("COUNT")
        .arg(count)
        .query_async(&mut conn)
        .await
        .map_err(|e| e.to_string())?;
    let redis::Value::Array(entries) = reply else {
        return Ok(Vec::new());
    };
    Ok(entries
        .into_iter()
        .filter_map(stream_entry)
        .map(|(_, frame)| frame)
        .collect())
}

/// The `(id, frame)` entries of an `XREAD` reply on one stream (`[[key, [[id, [field, value,
/// ...]], ...]]]`, or nil when none came); an entry with no `frame` field is skipped.
fn stream_entries(reply: redis::Value) -> Vec<(String, String)> {
    let redis::Value::Array(streams) = reply else {
        return Vec::new();
    };
    let entries = streams.into_iter().find_map(|stream| match stream {
        redis::Value::Array(parts) => parts.into_iter().nth(1),
        _ => None,
    });
    let Some(redis::Value::Array(entries)) = entries else {
        return Vec::new();
    };
    entries.into_iter().filter_map(stream_entry).collect()
}

fn stream_entry(entry: redis::Value) -> Option<(String, String)> {
    let redis::Value::Array(parts) = entry else {
        return None;
    };
    let mut parts = parts.into_iter();
    let id = text(parts.next()?)?;
    let redis::Value::Array(fields) = parts.next()? else {
        return None;
    };
    let mut fields = fields.into_iter();
    while let (Some(name), Some(value)) = (fields.next(), fields.next()) {
        if text(name).as_deref() == Some("frame") {
            return Some((id, text(value)?));
        }
    }
    None
}

fn text(value: redis::Value) -> Option<String> {
    match value {
        redis::Value::BulkString(bytes) => String::from_utf8(bytes).ok(),
        redis::Value::SimpleString(text) => Some(text),
        _ => None,
    }
}

/// Subscribe to `turn_id`'s frames from other replicas. `None` when Redis cannot be reached (the
/// caller falls back to polling the row). The subscriber is live when this returns, so call it
/// before reading the snapshot it complements.
pub async fn subscribe_frames(
    client: &redis::Client,
    turn_id: &str,
) -> Option<std::pin::Pin<Box<dyn Stream<Item = String> + Send>>> {
    let connect = tokio::time::timeout(REDIS_CONNECT_TIMEOUT, async {
        let mut pubsub = client.get_async_pubsub().await?;
        pubsub.subscribe(frames_channel(turn_id)).await?;
        redis::RedisResult::Ok(pubsub)
    })
    .await;
    match connect {
        Ok(Ok(pubsub)) => {
            Some(Box::pin(pubsub.into_on_message().filter_map(
                |msg| async move { msg.get_payload::<String>().ok() },
            )))
        }
        Ok(Err(e)) => {
            tracing::debug!(%turn_id, error = %e, "could not subscribe to redis frames; polling the row");
            None
        }
        Err(_) => {
            tracing::debug!(%turn_id, "subscribing to redis frames timed out; polling the row");
            None
        }
    }
}

/// Frames as an SSE response, ending when the broadcast closes. A subscriber that fell more than
/// [`FRAME_BACKLOG`] behind skips what it missed. Keep-alive comments are sent so an idle stream
/// (a turn waiting on a human) is not cut by a proxy.
pub fn sse(frames: broadcast::Receiver<String>) -> axum::response::Response {
    following_sse(Following {
        replayed: Vec::new(),
        live: frames,
    })
}

/// [`sse`] of a subscriber that is first replayed what was kept for it ([`LiveTurn::follow`]).
pub fn following_sse(following: Following) -> axum::response::Response {
    use axum::response::IntoResponse;
    use axum::response::sse::{Event, KeepAlive, Sse};
    let Following {
        replayed,
        live: mut frames,
    } = following;
    let stream = async_stream::stream! {
        for frame in replayed {
            yield Ok::<Event, std::convert::Infallible>(Event::default().data(frame));
        }
        loop {
            match frames.recv().await {
                Ok(frame) => yield Ok::<Event, std::convert::Infallible>(Event::default().data(frame)),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    };
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

impl LiveTurn {
    /// Register a turn under its task id and return its registration with the first subscriber,
    /// taken before anything is published so it misses no frame.
    pub fn register(
        task_id: &str,
    ) -> (
        std::sync::Arc<LiveRegistration>,
        broadcast::Receiver<String>,
    ) {
        let (frames, first) = broadcast::channel(FRAME_BACKLOG);
        (Self::enter(task_id, frames, None), first)
    }

    /// Register a background phase under its task id: it keeps its recent frames for a new
    /// subscriber ([`follow`](Self::follow)).
    pub fn register_replaying(task_id: &str) -> std::sync::Arc<LiveRegistration> {
        let (frames, _) = broadcast::channel(FRAME_BACKLOG);
        Self::enter(task_id, frames, Some(Arc::default()))
    }

    /// Put a task's handles in the registry under `task_id`.
    fn enter(
        task_id: &str,
        frames: broadcast::Sender<String>,
        replay: Option<Arc<Mutex<Replay>>>,
    ) -> std::sync::Arc<LiveRegistration> {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (finished, _) = watch::channel(false);
        let turn = Self {
            cancel: CancellationToken::new(),
            frames,
            finished,
            replay,
        };
        registry().insert(task_id.to_owned(), (id, turn.clone()));
        std::sync::Arc::new(LiveRegistration {
            task_id: task_id.to_owned(),
            id,
            turn,
        })
    }

    /// The running turn for `task_id`, if this process runs it.
    pub fn get(task_id: &str) -> Option<Self> {
        registry().get(task_id).map(|(_, turn)| turn.clone())
    }

    /// How many turns this process has registered (diagnostics and tests).
    pub fn registered() -> usize {
        registry().len()
    }

    /// A new subscriber: frames published from now on.
    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.frames.subscribe()
    }

    /// A new subscriber: the frames kept from before (a background phase's), then those
    /// published from now on, each once.
    pub fn follow(&self) -> Following {
        let Some(replay) = &self.replay else {
            return Following {
                replayed: Vec::new(),
                live: self.subscribe(),
            };
        };
        let kept = lock(replay);
        Following {
            replayed: kept.frames.iter().cloned().collect(),
            live: self.frames.subscribe(),
        }
    }

    /// Publish one frame to every subscriber, and keep it for later ones (a background phase's).
    pub fn publish(&self, frame: String) {
        // No subscriber left is fine: the turn does not depend on anyone listening.
        let Some(replay) = &self.replay else {
            let _ = self.frames.send(frame);
            return;
        };
        let mut kept = lock(replay);
        kept.keep(&frame);
        let _ = self.frames.send(frame);
    }

    /// A watch that turns `true` when the turn has ended and been unregistered.
    pub fn finished(&self) -> watch::Receiver<bool> {
        self.finished.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_travel_on_a_channel_named_for_the_turn() {
        assert_eq!(frames_channel("t-1"), "nasiko:turn:t-1:frames");
    }

    #[test]
    fn only_a_finished_status_update_is_a_terminal_frame() {
        use nasiko_types::a2a::{canceled, completed, failed, status_event, to_sse_data, working};
        let frame = |event| to_sse_data(&status_event(event));
        assert!(!is_terminal_frame(&frame(working("t", "c"))));
        assert!(is_terminal_frame(&frame(completed("t", "c"))));
        assert!(is_terminal_frame(&frame(failed("t", "c", "no"))));
        assert!(is_terminal_frame(&frame(canceled("t", "c"))));
        assert!(!is_terminal_frame("not json"));
    }

    #[tokio::test]
    async fn a_subscriber_gets_frames_from_its_subscription_point_onward() {
        let (reg, mut first) = LiveTurn::register("t-live-1");
        reg.publish("a".into());
        let mut late = LiveTurn::get("t-live-1").unwrap().subscribe();
        reg.publish("b".into());
        assert_eq!(first.recv().await.unwrap(), "a");
        assert_eq!(first.recv().await.unwrap(), "b");
        assert_eq!(
            late.recv().await.unwrap(),
            "b",
            "no replay of what it missed"
        );
        drop(reg);
        assert!(LiveTurn::get("t-live-1").is_none());
    }

    #[tokio::test]
    async fn dropping_the_registration_closes_the_stream_and_wakes_waiters() {
        let (reg, mut first) = LiveTurn::register("t-live-2");
        let mut done = reg.finished();
        let handle = reg.turn.clone();
        drop(reg);
        assert!(LiveTurn::get("t-live-2").is_none(), "unregistered on drop");
        assert!(done.changed().await.is_ok());
        assert!(*done.borrow());
        drop(handle);
        assert!(
            first.recv().await.is_err(),
            "closed once the last sender is gone"
        );
    }

    /// A phase's late subscriber gets what was kept, then what comes, each frame once and in
    /// order; what is past the bound is no longer kept.
    #[tokio::test]
    async fn a_phases_late_subscriber_is_replayed_its_recent_frames_once() {
        let reg = LiveTurn::register_replaying("t-live-4");
        reg.publish("a".into());
        reg.publish("b".into());
        let Following { replayed, mut live } = LiveTurn::get("t-live-4").unwrap().follow();
        assert_eq!(replayed, ["a", "b"]);
        reg.publish("c".into());
        assert_eq!(live.recv().await.unwrap(), "c");
        assert!(live.try_recv().is_err(), "nothing twice");
        for n in 0..REPLAY_FRAMES {
            reg.publish(format!("{n}"));
        }
        let kept = reg.follow().replayed;
        assert_eq!(kept.len(), REPLAY_FRAMES);
        assert_eq!(kept.first().map(String::as_str), Some("0"));
        let mut big = Replay::default();
        big.keep(&"x".repeat(REPLAY_BYTES));
        big.keep("y");
        assert_eq!(big.frames, ["y"], "kept within its bytes");
        let (turn, _) = LiveTurn::register("t-live-5");
        turn.publish("a".into());
        assert!(turn.follow().replayed.is_empty(), "a turn keeps nothing");
    }

    #[test]
    fn a_replay_streams_entries_are_read_in_order_with_their_ids() {
        use redis::Value::{Array, BulkString};
        let bulk = |text: &str| BulkString(text.as_bytes().to_vec());
        let entry =
            |id: &str, frame: &str| Array(vec![bulk(id), Array(vec![bulk("frame"), bulk(frame)])]);
        let reply = Array(vec![Array(vec![
            bulk("nasiko:turn:t:replay"),
            Array(vec![entry("1-0", "a"), entry("2-0", "b")]),
        ])]);
        assert_eq!(
            stream_entries(reply),
            [
                ("1-0".to_owned(), "a".to_owned()),
                ("2-0".to_owned(), "b".to_owned())
            ]
        );
        assert!(stream_entries(redis::Value::Nil).is_empty());
        assert_eq!(replay_stream("t"), "nasiko:turn:t:replay");
    }

    /// A phase taken up again in this process registers under the task id of the one letting go:
    /// the older one's drop leaves the newer in place, and tells only its own waiters it ended.
    #[tokio::test]
    async fn an_older_registration_leaves_a_newer_one_under_the_same_task_in_place() {
        let older = LiveTurn::register_replaying("t-live-6");
        let older_done = older.finished();
        let newer = LiveTurn::register_replaying("t-live-6");
        newer.publish("from the newer".into());
        drop(older);
        assert!(*older_done.borrow(), "the older one ended");
        let found = LiveTurn::get("t-live-6").expect("the newer one is still registered");
        assert_eq!(found.follow().replayed, ["from the newer"]);
        assert!(!*found.finished().borrow());
        drop(newer);
        assert!(LiveTurn::get("t-live-6").is_none());
    }

    #[tokio::test]
    async fn a_waiter_that_subscribes_after_the_end_still_sees_it() {
        let (reg, _first) = LiveTurn::register("t-live-3");
        let handle = reg.turn.clone();
        drop(reg);
        assert!(*handle.finished().borrow());
    }
}
