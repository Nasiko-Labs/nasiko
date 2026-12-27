//! Asking a background phase to end, or to stop one of its subagents: the background phases this
//! process runs, by session, and the way a request reaches one another replica runs. A harness
//! turn registers the same way to hear requests to stop one of its subagents or to steer it
//! ([`TurnRequests`]); a steer's asker in this process hears the turn's answer ([`SteerWait`]), one
//! on another replica reads a refusal from Redis ([`steer_refusal`]).
//!
//! Process-wide, like `sessions::live`: the handles mean nothing to another replica. Each replica
//! listens on every session's Redis channel ([`requests_channel`]) through one pattern
//! subscription, opened when its first phase registers and opened again, with a backoff, whenever
//! it drops; what arrives is handed to this process's phase of that session, if it runs one. So
//! [`ask`] reaches a phase from any replica: this process's first, else through Redis, where
//! `PUBLISH` says whether any replica listens ([`Delivery`]). Best effort, like every pub/sub
//! message: an asker keeps asking while it waits for the phase to let its session go, and without
//! Redis a phase on another replica never hears it.
//!
//! Requests are never overwritten: the ones not yet acted on are kept until the phase takes them,
//! the strongest wish to end ([`EndRequest`], `Preempt` ⊃ `Stop` ⊃ `Yield`) and every subagent to
//! stop, each on its own.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use futures::StreamExt;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// How a background phase is asked to end, weakest first: a stronger request takes in what a
/// weaker one asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EndRequest {
    /// Give the session up: stop listening and detach without answering the permission requests
    /// still waiting (the shim hands them to the next connection), release the lease, and leave
    /// the subagents working, for the next connection to take over. A cycle of the agent's own
    /// under way is let close first, for a few seconds at most.
    Yield,
    /// Stop the work: cancel every subagent still at work (`session/cancel` naming it), and end
    /// once the agent has wound them down, as a phase ends.
    Stop,
    /// Make way for a suspend or a delete, which stops the sandbox: cancel every subagent still at
    /// work, and end once they are idle, or a few seconds after, whatever the root does.
    Preempt,
}

/// One request to a background phase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhaseRequest {
    End(EndRequest),
    /// Stop the subagent whose session this is (`session/cancel` naming it), and only it.
    StopSubagent(String),
    /// Add a person's message to the running turn (`POST /api/sessions/{id}/steer`). Only a turn
    /// takes one; a phase answers that no turn runs.
    Steer(Steer),
}

/// A message a person sent while their session's turn runs, for the turn's agent to take in.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Steer {
    /// The id the message is saved under once the agent took it.
    pub message_id: uuid::Uuid,
    pub text: String,
    /// When the person sent it, in milliseconds since the epoch.
    pub asked_at_ms: i64,
}

/// How long the asker of a [`Steer`] waits for the turn's answer.
pub const STEER_ANSWER_WAIT: Duration = Duration::from_secs(10);

impl Steer {
    /// `text`, sent now, to be saved under a new id.
    pub fn new(text: String) -> Self {
        Self {
            message_id: uuid::Uuid::new_v4(),
            text,
            asked_at_ms: chrono::Utc::now().timestamp_millis(),
        }
    }

    /// How long ago the person sent it, by this replica's clock.
    pub fn asked_ago(&self) -> Duration {
        let ms = chrono::Utc::now().timestamp_millis() - self.asked_at_ms;
        Duration::from_millis(u64::try_from(ms).unwrap_or(0))
    }
}

/// How a turn answered a [`Steer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerAnswer {
    /// The agent took the message into the running turn, which saved it.
    Injected,
    /// No turn was there to take it: the agent found none running, or failed it, or a phase got it.
    NotRunning,
    /// The turn's agent does not advertise steering.
    Unsupported,
}

/// What a phase or a turn was asked and has not yet taken.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Asked {
    /// The strongest wish to end.
    pub end: Option<EndRequest>,
    /// The subagents to stop, in the order asked, each once.
    pub stops: Vec<String>,
    /// The messages to steer the turn with, in the order asked.
    pub steers: Vec<Steer>,
}

/// Whether a request may have reached a background phase. Pub/sub says only who subscribed, not
/// whether a phase of the session runs there: `Heard` is a request handed to this process's phase,
/// or published where some replica listens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// This process's phase got it, or some replica listens on the session's channel.
    Heard,
    /// Nobody can have heard it: no phase runs here and no replica listens (Redis is down, or
    /// nobody subscribed).
    Unheard,
}

/// The pattern every replica listens on.
const REQUESTS_PATTERN: &str = "nasiko:session:*:background";
/// How long one attempt to subscribe may take.
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(2);
/// First wait before subscribing again after the subscription failed or dropped; doubled up to
/// [`MAX_BACKOFF`], and back to this once a subscription held.
const MIN_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// The Redis pub/sub channel requests for `session_id`'s background phase travel on.
pub fn requests_channel(session_id: &str) -> String {
    format!("nasiko:session:{session_id}:background")
}

impl PhaseRequest {
    /// The request as it travels between replicas.
    fn wire(&self) -> String {
        match self {
            Self::End(EndRequest::Yield) => "yield".to_owned(),
            Self::End(EndRequest::Stop) => "stop".to_owned(),
            Self::End(EndRequest::Preempt) => "preempt".to_owned(),
            Self::StopSubagent(subagent) => format!("stop-subagent:{subagent}"),
            Self::Steer(steer) => format!("steer:{}", serde_json::json!(steer)),
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "yield" => Some(Self::End(EndRequest::Yield)),
            "stop" => Some(Self::End(EndRequest::Stop)),
            "preempt" => Some(Self::End(EndRequest::Preempt)),
            other => other
                .strip_prefix("stop-subagent:")
                .filter(|subagent| !subagent.is_empty())
                .map(|subagent| Self::StopSubagent(subagent.to_owned()))
                .or_else(|| {
                    let steer = other.strip_prefix("steer:")?;
                    serde_json::from_str(steer).ok().map(Self::Steer)
                }),
        }
    }
}

impl Asked {
    /// Keep `request` with what is already asked.
    fn add(&mut self, request: PhaseRequest) {
        match request {
            PhaseRequest::End(end) => self.end = self.end.max(Some(end)),
            PhaseRequest::StopSubagent(subagent) => {
                if !self.stops.contains(&subagent) {
                    self.stops.push(subagent);
                }
            }
            PhaseRequest::Steer(steer) => self.steers.push(steer),
        }
    }

    fn is_empty(&self) -> bool {
        self.end.is_none() && self.stops.is_empty() && self.steers.is_empty()
    }
}

/// Hand `request` to the background phase this process runs for `session_id`. `false` when it
/// runs none.
pub fn request(session_id: &str, request: PhaseRequest) -> bool {
    let Some(inbox) = registry().get(session_id).map(|entry| entry.inbox.clone()) else {
        return false;
    };
    inbox.add(request);
    true
}

/// [`request`] to end the phase.
pub fn request_end(session_id: &str, end: EndRequest) -> bool {
    request(session_id, PhaseRequest::End(end))
}

/// Whether a background phase, or a harness turn, of `session_id` runs in this process: the
/// reaper never takes such a session up again here, whatever its lease says (a phase that missed
/// its heartbeats while the database was out of reach renews it at its next beat).
pub fn held_here(session_id: &str) -> bool {
    registry().contains_key(session_id)
}

/// Ask the background phase of `session_id`, wherever it runs: this process's, else through the
/// session's channel, which every replica listens on. This replica's own subscription is no
/// hearer: it runs no phase of the session.
pub async fn ask(
    redis: &nasiko_redis::SharedRedis,
    session_id: &str,
    asked: PhaseRequest,
) -> Delivery {
    if request(session_id, asked.clone()) {
        return Delivery::Heard;
    }
    let here = i64::from(SUBSCRIBED_HERE.load(std::sync::atomic::Ordering::Relaxed));
    if subscribers(redis, session_id, &asked).await > here {
        Delivery::Heard
    } else {
        Delivery::Unheard
    }
}

/// [`ask`] the phase to end.
pub async fn ask_to_end(
    redis: &nasiko_redis::SharedRedis,
    session_id: &str,
    end: EndRequest,
) -> Delivery {
    ask(redis, session_id, PhaseRequest::End(end)).await
}

/// Publish `request` on `session_id`'s channel: heard when some replica listens, this one
/// included.
pub async fn publish(
    redis: &nasiko_redis::SharedRedis,
    session_id: &str,
    request: &PhaseRequest,
) -> Delivery {
    if subscribers(redis, session_id, request).await > 0 {
        Delivery::Heard
    } else {
        Delivery::Unheard
    }
}

/// Publish `request` on `session_id`'s channel: how many subscriptions got it, none when Redis
/// could not be reached.
async fn subscribers(
    redis: &nasiko_redis::SharedRedis,
    session_id: &str,
    request: &PhaseRequest,
) -> i64 {
    use redis::AsyncCommands;
    let channel = requests_channel(session_id);
    let published: redis::RedisResult<i64> = match redis.connection().await {
        Ok(mut connection) => connection.publish(&channel, request.wire()).await,
        Err(e) => Err(e),
    };
    published.unwrap_or_else(|e| {
        tracing::debug!(%session_id, error = %e, "background: a request to the phase could not go through redis");
        0
    })
}

/// Whether this replica's listener is subscribed to the phases' channels now.
static SUBSCRIBED_HERE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// [`SUBSCRIBED_HERE`] while it lives: cleared however the listener stops (its subscription
/// dropped, or its task ended with the runtime).
struct SubscribedHere;

impl SubscribedHere {
    fn mark() -> Self {
        SUBSCRIBED_HERE.store(true, std::sync::atomic::Ordering::Relaxed);
        Self
    }
}

impl Drop for SubscribedHere {
    fn drop(&mut self) {
        SUBSCRIBED_HERE.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Where a phase's requests wait for it.
#[derive(Default)]
struct Inbox {
    asked: Mutex<Asked>,
    arrived: Notify,
}

impl Inbox {
    fn add(&self, request: PhaseRequest) {
        self.lock().add(request);
        self.arrived.notify_one();
    }

    fn lock(&self) -> MutexGuard<'_, Asked> {
        self.asked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The phase's side of its inbox.
pub(super) struct Requests(Arc<Inbox>);

impl Requests {
    /// The strongest wish to end asked and not yet taken, left for [`next`](Self::next) to take.
    pub(super) fn end_asked(&self) -> Option<EndRequest> {
        self.0.lock().end
    }

    /// Everything asked since the last call, once anything is.
    pub(super) async fn next(&mut self) -> Asked {
        loop {
            let arrived = self.0.arrived.notified();
            let taken = std::mem::take(&mut *self.0.lock());
            if !taken.is_empty() {
                return taken;
            }
            arrived.await;
        }
    }
}

/// A harness turn's ear for requests to stop one of its subagents or to steer it, registered as a
/// phase is so a request reaches it from any replica ([`ask`]). A wish to end is not the turn's to
/// take (a turn ends by its own cancel; a hand-over or a preempt is asked of a phase only) and is
/// let go.
pub(crate) struct TurnRequests {
    _registration: Registration,
    requests: Requests,
    redis: Option<nasiko_redis::SharedRedis>,
}

impl TurnRequests {
    /// Register the turn of `session_id`, hearing other replicas through `redis` when given.
    pub(crate) fn register(session_id: &str, redis: Option<&nasiko_redis::SharedRedis>) -> Self {
        let (registration, requests) = register(session_id, redis.map(|redis| redis.client()));
        Self {
            _registration: registration,
            requests,
            redis: redis.cloned(),
        }
    }

    /// Where the turn records the steers it refuses, for askers on other replicas.
    pub(crate) fn redis(&self) -> Option<&nasiko_redis::SharedRedis> {
        self.redis.as_ref()
    }

    /// The subagent stops and steers asked since the last call, once any is.
    pub(crate) async fn next(&mut self) -> Asked {
        loop {
            let asked = self.requests.next().await;
            if !asked.stops.is_empty() || !asked.steers.is_empty() {
                return asked;
            }
        }
    }
}

impl Drop for TurnRequests {
    /// The steers the turn did not take are answered now: no turn takes them any more.
    fn drop(&mut self) {
        let left = std::mem::take(&mut self.requests.0.lock().steers);
        for steer in left {
            answer_steer(steer.message_id, SteerAnswer::NotRunning);
        }
    }
}

/// An asker's wait, in this process, for a turn's answer to its [`Steer`]: a turn on another
/// replica cannot answer here (it saves the message, or records its refusal,
/// [`record_steer_refusal`]). Dropping it stops waiting.
pub(crate) struct SteerWait {
    message_id: uuid::Uuid,
    answer: tokio::sync::oneshot::Receiver<SteerAnswer>,
}

impl SteerWait {
    /// Wait for the answer to the steer saved as `message_id`.
    pub(crate) fn new(message_id: uuid::Uuid) -> Self {
        let (tx, answer) = tokio::sync::oneshot::channel();
        steer_waits().insert(message_id, tx);
        Self { message_id, answer }
    }

    /// The answer, once a turn of this process gave it. Cancel-safe.
    pub(crate) async fn answer(&mut self) -> SteerAnswer {
        (&mut self.answer).await.unwrap_or(SteerAnswer::NotRunning)
    }
}

impl Drop for SteerWait {
    fn drop(&mut self) {
        steer_waits().remove(&self.message_id);
    }
}

/// Answer the steer saved as `message_id` to whoever waits for it in this process. `false` when
/// nobody does: its asker is on another replica, or gone.
pub(crate) fn answer_steer(message_id: uuid::Uuid, answer: SteerAnswer) -> bool {
    steer_waits()
        .remove(&message_id)
        .is_some_and(|waiting| waiting.send(answer).is_ok())
}

/// How long a recorded refusal is kept: a little over what its asker waits.
const REFUSAL_TTL: Duration = STEER_ANSWER_WAIT.saturating_add(Duration::from_secs(5));

fn refusal_key(session_id: &str, message_id: uuid::Uuid) -> String {
    format!("nasiko:session:{session_id}:steer:{message_id}")
}

/// Record, for an asker on another replica, that the turn of `session_id`, which runs here,
/// refused the steer `message_id`. Only the turn's own replica may: every replica hears the
/// request. An injected steer needs no record (its message is saved). Best effort.
pub async fn record_steer_refusal(
    redis: &nasiko_redis::SharedRedis,
    session_id: &str,
    message_id: uuid::Uuid,
    answer: SteerAnswer,
) {
    use redis::AsyncCommands;
    let refusal = match answer {
        SteerAnswer::Injected => return,
        SteerAnswer::NotRunning => REFUSED_NOT_RUNNING,
        SteerAnswer::Unsupported => REFUSED_UNSUPPORTED,
    };
    let key = refusal_key(session_id, message_id);
    let recorded: redis::RedisResult<()> = match redis.connection().await {
        Ok(mut connection) => connection.set_ex(key, refusal, REFUSAL_TTL.as_secs()).await,
        Err(e) => Err(e),
    };
    if let Err(e) = recorded {
        tracing::debug!(%session_id, error = %e, "background: a steer's refusal was not recorded");
    }
}

/// The refusal another replica's turn recorded for the steer `message_id`; `None` when there is
/// none (yet), or Redis cannot say.
pub async fn steer_refusal(
    redis: &nasiko_redis::SharedRedis,
    session_id: &str,
    message_id: uuid::Uuid,
) -> Option<SteerAnswer> {
    use redis::AsyncCommands;
    let mut connection = redis.connection().await.ok()?;
    let refusal: Option<String> = connection
        .get(refusal_key(session_id, message_id))
        .await
        .ok()?;
    match refusal?.as_str() {
        REFUSED_NOT_RUNNING => Some(SteerAnswer::NotRunning),
        REFUSED_UNSUPPORTED => Some(SteerAnswer::Unsupported),
        _ => None,
    }
}

/// The recorded forms of [`SteerAnswer::NotRunning`] and [`SteerAnswer::Unsupported`].
const REFUSED_NOT_RUNNING: &str = "not_running";
const REFUSED_UNSUPPORTED: &str = "unsupported";

type SteerWaits = HashMap<uuid::Uuid, tokio::sync::oneshot::Sender<SteerAnswer>>;

fn steer_waits() -> MutexGuard<'static, SteerWaits> {
    static WAITS: OnceLock<Mutex<SteerWaits>> = OnceLock::new();
    WAITS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A background phase's place in the registry; dropping it removes the entry.
pub(crate) struct Registration {
    session_id: String,
    id: u64,
}

struct Entry {
    id: u64,
    inbox: Arc<Inbox>,
}

/// Register the phase of `session_id`, making sure this replica listens on every session's
/// channel through `redis` when given: its registration, and where its requests arrive.
pub(crate) fn register(
    session_id: &str,
    redis: Option<&redis::Client>,
) -> (Registration, Requests) {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    if let Some(client) = redis {
        listen_on_redis(client);
    }
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let inbox = Arc::new(Inbox::default());
    registry().insert(
        session_id.to_owned(),
        Entry {
            id,
            inbox: inbox.clone(),
        },
    );
    let registration = Registration {
        session_id: session_id.to_owned(),
        id,
    };
    (registration, Requests(inbox))
}

/// Start this replica's listener on every session's channel, unless it runs already: one per
/// process, started again should the runtime it ran on have ended.
fn listen_on_redis(client: &redis::Client) {
    static LISTENER: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
    let mut listener = LISTENER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if listener.as_ref().is_none_or(JoinHandle::is_finished) {
        *listener = Some(tokio::spawn(listen_forever(client.clone())));
    }
}

/// Hand every request published on a session's channel to this process's phase of that session,
/// subscribing again, with a backoff, whenever the subscription fails or drops.
async fn listen_forever(client: redis::Client) {
    let mut backoff = MIN_BACKOFF;
    loop {
        match subscribe(&client).await {
            Ok(pubsub) => {
                backoff = MIN_BACKOFF;
                let subscribed = SubscribedHere::mark();
                dispatch(pubsub).await;
                drop(subscribed);
                tracing::warn!(
                    "background: the subscription to phase requests dropped; subscribing again"
                );
            }
            Err(why) => {
                tracing::warn!(%why, "background: phases cannot hear other replicas' requests for now");
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn subscribe(client: &redis::Client) -> Result<redis::aio::PubSub, String> {
    let subscribed = tokio::time::timeout(SUBSCRIBE_TIMEOUT, async {
        let mut pubsub = client.get_async_pubsub().await?;
        pubsub.psubscribe(REQUESTS_PATTERN).await?;
        redis::RedisResult::Ok(pubsub)
    })
    .await;
    match subscribed {
        Ok(Ok(pubsub)) => Ok(pubsub),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("subscribe timed out".to_owned()),
    }
}

/// Hand each message on `pubsub` to its session's phase here, until the subscription drops.
async fn dispatch(pubsub: redis::aio::PubSub) {
    let mut messages = pubsub.into_on_message();
    while let Some(message) = messages.next().await {
        let channel = message.get_channel_name();
        let Some(session_id) = channel
            .strip_prefix("nasiko:session:")
            .and_then(|rest| rest.strip_suffix(":background"))
        else {
            continue;
        };
        match message
            .get_payload::<String>()
            .ok()
            .as_deref()
            .and_then(PhaseRequest::parse)
        {
            // A phase another replica runs is not here: nothing to do.
            Some(asked) => {
                request(session_id, asked);
            }
            None => {
                tracing::debug!(%session_id, "background: ignored an unknown request on a phase's channel");
            }
        }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut phases = registry();
        // A later phase of the same session may have registered since; its entry stays.
        if phases
            .get(&self.session_id)
            .is_some_and(|entry| entry.id == self.id)
        {
            phases.remove(&self.session_id);
        }
    }
}

fn registry() -> MutexGuard<'static, HashMap<String, Entry>> {
    static PHASES: OnceLock<Mutex<HashMap<String, Entry>>> = OnceLock::new();
    PHASES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_request_reaches_the_phase_of_its_session_while_it_is_registered() {
        assert!(!request_end("ses-control-1", EndRequest::Yield));
        let (registration, mut requests) = register("ses-control-1", None);
        assert!(request_end("ses-control-1", EndRequest::Stop));
        assert_eq!(requests.next().await.end, Some(EndRequest::Stop));
        drop(registration);
        assert!(!request_end("ses-control-1", EndRequest::Yield));
    }

    /// What the reaper and a phase taken up again read before they act: whether the session is
    /// held here, and a wish to end waiting, left in place for the phase to take.
    #[tokio::test]
    async fn a_session_is_held_here_while_registered_and_a_waiting_end_is_read_without_taking_it() {
        assert!(!held_here("ses-control-6"));
        let (registration, mut requests) = register("ses-control-6", None);
        assert!(held_here("ses-control-6"));
        assert_eq!(requests.end_asked(), None);
        request_end("ses-control-6", EndRequest::Yield);
        assert_eq!(requests.end_asked(), Some(EndRequest::Yield));
        assert_eq!(
            requests.next().await.end,
            Some(EndRequest::Yield),
            "still there to take"
        );
        drop(registration);
        assert!(!held_here("ses-control-6"));
    }

    #[test]
    fn an_older_registration_leaves_a_newer_one_in_place() {
        let (older, _) = register("ses-control-2", None);
        let (_newer, _) = register("ses-control-2", None);
        drop(older);
        assert!(request_end("ses-control-2", EndRequest::Yield));
    }

    /// A preempt and a yield asked before the phase reads: the preempt is not lost behind the
    /// yield, whichever came first; and every subagent asked to stop is kept.
    #[tokio::test]
    async fn requests_are_kept_by_strength_and_subagent_stops_each_on_its_own() {
        let (_registration, mut requests) = register("ses-control-4", None);
        request_end("ses-control-4", EndRequest::Preempt);
        request_end("ses-control-4", EndRequest::Yield);
        request("ses-control-4", PhaseRequest::StopSubagent("a".into()));
        request("ses-control-4", PhaseRequest::StopSubagent("b".into()));
        request("ses-control-4", PhaseRequest::StopSubagent("a".into()));
        let asked = requests.next().await;
        assert_eq!(asked.end, Some(EndRequest::Preempt));
        assert_eq!(asked.stops, ["a", "b"]);

        request_end("ses-control-4", EndRequest::Yield);
        request_end("ses-control-4", EndRequest::Stop);
        assert_eq!(requests.next().await.end, Some(EndRequest::Stop));
    }

    /// A turn hears the subagents it is asked to stop, and lets a wish to end go.
    #[tokio::test]
    async fn a_turn_hears_only_the_subagents_it_is_asked_to_stop() {
        let mut stops = TurnRequests::register("ses-control-5", None);
        request_end("ses-control-5", EndRequest::Yield);
        request("ses-control-5", PhaseRequest::StopSubagent("a".into()));
        assert_eq!(stops.next().await.stops, ["a"]);
        request_end("ses-control-5", EndRequest::Preempt);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), stops.next())
                .await
                .is_err(),
            "nothing to stop"
        );
        drop(stops);
        assert!(!request_end("ses-control-5", EndRequest::Yield));
    }

    #[test]
    fn a_request_reads_back_as_it_was_sent_between_replicas() {
        for request in [
            PhaseRequest::End(EndRequest::Yield),
            PhaseRequest::End(EndRequest::Stop),
            PhaseRequest::End(EndRequest::Preempt),
            PhaseRequest::StopSubagent("child-1".into()),
            PhaseRequest::Steer(Steer::new("also: steer:x\nok".into())),
        ] {
            assert_eq!(PhaseRequest::parse(&request.wire()), Some(request));
        }
        assert_eq!(PhaseRequest::parse("restart"), None);
        assert_eq!(PhaseRequest::parse("stop-subagent:"), None);
        assert_eq!(requests_channel("ses-1"), "nasiko:session:ses-1:background");
        assert!(EndRequest::Yield < EndRequest::Stop && EndRequest::Stop < EndRequest::Preempt);
    }

    /// Nothing listens on port 1: a phase this process does not run, with Redis out of reach, is
    /// told nothing, and the caller learns so at once.
    #[tokio::test]
    async fn a_request_nobody_can_hear_is_unheard() {
        let redis = nasiko_redis::SharedRedis::new(
            redis::Client::open("redis://127.0.0.1:1/").expect("a valid url"),
        );
        let started = std::time::Instant::now();
        assert_eq!(
            ask_to_end(&redis, "ses-control-3", EndRequest::Yield).await,
            Delivery::Unheard
        );
        assert!(started.elapsed() < Duration::from_secs(3));
        let (_registration, _) = register("ses-control-3", None);
        assert_eq!(
            ask_to_end(&redis, "ses-control-3", EndRequest::Yield).await,
            Delivery::Heard,
            "this process's phase hears it without Redis"
        );
    }
}
