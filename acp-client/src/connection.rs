//! The ACP connection: a background task that owns one JSON-RPC connection to
//! an agent and drives it via a command channel.
//!
//! Why an actor? The SDK's `connect_with` runs a closure that owns the
//! connection for its whole lifetime and tears it down when the closure
//! returns. To hold a session open across many turns (so a session registry
//! can drive it later — Issue 4), that closure instead loops over a command
//! channel: each `new_session` / `prompt` / `cancel` call from the handle
//! becomes a command the loop executes against the live connection.
//!
//! One turn runs at a time per connection (the platform's one-active-turn rule).
//! What the agent sends is not routed by the command loop: the SDK's handlers
//! append every `session/update` to the connection's [`Inbox`], in order, and
//! whoever reads the connection (the running prompt, or a listener) takes from
//! it; what arrives while no one reads waits there for the next reader. The
//! command loop only sends: it marks a prompt's answer and a load's replay in
//! the inbox, so a reader knows where a turn ends and what is history.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::component::ConnectTo;
use agent_client_protocol::v1::schema::{
    CancelNotification, ClientCapabilities, ContentBlock, CreateTerminalRequest,
    CreateTerminalResponse, InitializeRequest, KillTerminalRequest, KillTerminalResponse,
    LoadSessionRequest, LoadSessionResponse, NewSessionRequest, PromptRequest, PromptResponse,
    ReadTextFileRequest, ReadTextFileResponse, ReleaseTerminalRequest, ReleaseTerminalResponse,
    RequestPermissionRequest, RequestPermissionResponse, SessionConfigId, SessionConfigOption,
    SessionConfigOptionValue, SessionId, SessionModeId, SessionModeState, SessionNotification,
    SetSessionConfigOptionRequest, SetSessionModeRequest, StopReason, SubagentCapabilities,
    TerminalOutputRequest, TerminalOutputResponse, TextContent, WaitForTerminalExitRequest,
    WaitForTerminalExitResponse, WriteTextFileRequest, WriteTextFileResponse,
};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use agent_client_protocol::{Agent, Client};
use tokio::sync::{mpsc, oneshot};

use crate::capability::{NegotiatedCapabilities, RequiredCapabilities, negotiate};
use crate::client_methods::{ClientMethods, ClientOffer};
use crate::error::AcpError;
use crate::inbox::{Inbox, ReaderId, Role};
use crate::listen::ListenStream;
use crate::modes::{ModeSurface, ModeTracker, SessionModes, SetModeOutcome};
use crate::permission::PermissionPolicy;
use crate::reader::Reader;
use crate::steering::{SteerOutcome, outcome_of, steer_request};
use crate::subagents::SessionTree;
use crate::tool_calls::StreamedCalls;
use crate::turn::{NewSessionParams, SessionInfo, TurnStream};

/// What the connection task reports once `initialize` is negotiated: the agent's capabilities,
/// and a handle on the connection the [`AcpConnection`] sends `session/cancel` through.
struct Ready {
    capabilities: NegotiatedCapabilities,
    connection: ConnectionTo<Agent>,
}

/// Holds the readiness signal until exactly one side sends it: the connection
/// task takes it to report `initialize`/negotiation, or — if the transport
/// never spawns — the task's error arm takes it to report the transport error.
type ReadySlot = Arc<Mutex<Option<oneshot::Sender<Result<Ready, AcpError>>>>>;

/// Capacity of the low-volume control channels (commands, cancels). At most one
/// command is in flight at a time in normal use (a turn holds the slot), so this
/// only guards against a pathological caller.
const CONTROL_CHANNEL_CAPACITY: usize = 64;

/// Why the SDK refused the agent's `initialize` answer, when it refused it for its protocol
/// version: the SDK checks the version itself, before [`negotiate`] sees the answer, and reports an
/// unsupported or mismatched one as `-32600` with the reason in `data`. That is an agent this client
/// can't talk to ([`AcpError::Incompatible`]), not a broken request.
fn version_refusal(e: &agent_client_protocol::Error) -> Option<String> {
    let reason = e.data.as_ref()?.as_str()?;
    (e.code == agent_client_protocol::ErrorCode::INVALID_REQUEST
        && reason.contains("ACP protocol version"))
    .then(|| reason.to_owned())
}

/// TLS material for a `wss://` endpoint, all PEM text.
#[derive(Clone)]
pub struct TlsConfig {
    /// The CA certificate(s) that sign the endpoint, trusted besides the public roots. Empty
    /// means the public roots alone (the endpoint wants only a client identity).
    pub ca_pem: String,
    /// The client certificate chain the endpoint requires, when it requires one.
    pub client_cert_pem: Option<String>,
    /// The private key of `client_cert_pem`.
    pub client_key_pem: Option<String>,
}

impl std::fmt::Debug for TlsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsConfig")
            .field("ca_pem", &self.ca_pem)
            .field("client_cert_pem", &self.client_cert_pem)
            .field(
                "client_key_pem",
                &self.client_key_pem.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Configuration for opening a connection.
#[derive(Debug, Clone)]
pub struct AcpConnectConfig {
    /// What we require of the agent at `initialize`.
    pub required: RequiredCapabilities,
    /// How to answer the agent's permission requests.
    pub permission_policy: PermissionPolicy,
    /// Budget for the `initialize` handshake. If the agent doesn't respond within
    /// this window, [`connect`](AcpConnection::connect) fails with
    /// [`AcpError::Timeout`] instead of blocking forever — so a wedged agent
    /// still lets the caller fall back to the hook path.
    pub handshake_timeout: Duration,
    /// Budget for a single post-handshake request (`session/new`, `session/load`).
    /// A turn's own wall-clock is governed separately by the caller.
    pub request_timeout: Duration,
    /// TLS material for a `wss://` endpoint: the CA that signs it and, when it requires one,
    /// the client identity. WebSocket transport only.
    pub tls: Option<TlsConfig>,
    /// The file and terminal methods offered to the agent at `initialize`.
    pub client_offer: ClientOffer,
    /// Answers the agent's file and terminal requests. Without it they are not offered, and one
    /// sent anyway is answered "method not found".
    pub client_methods: Option<Arc<dyn ClientMethods>>,
    /// Offer the agent the `subagents` capability at `initialize`, and read the updates of the
    /// subagent sessions it then announces under a turn's session
    /// ([`TurnStream::recv_with_subagents`], [`AcpConnection::listen`]). Off (the default),
    /// nothing is offered and a turn reads its own session's updates alone.
    pub subagents: bool,
    /// Declare the AIR extension's `asyncTasks` capability at `initialize`
    /// (`_meta.jetbrains.air.capabilities`), with which Claude Code's and Codex's adapters report
    /// the work they leave running past a reply (background shells, monitors, terminals) as
    /// `async_task_*` session updates. Off (the default), nothing is declared.
    pub async_tasks: bool,
}

/// The AIR extension version the `asyncTasks` declaration names.
const AIR_EXTENSION_VERSION: u64 = 1;

impl AcpConnectConfig {
    /// The capabilities offered to the agent at `initialize`.
    fn client_capabilities(&self) -> ClientCapabilities {
        let mut offered = self
            .client_offer
            .capabilities(self.client_methods.is_some());
        if self.subagents {
            offered = offered.subagents(SubagentCapabilities::new());
        }
        if self.async_tasks {
            offered.meta.get_or_insert_with(Default::default).insert(
                "jetbrains".to_owned(),
                serde_json::json!({ "air": {
                    "version": AIR_EXTENSION_VERSION,
                    "capabilities": ["asyncTasks"],
                } }),
            );
        }
        offered
    }

    /// Which sessions' updates a reader of the connection reads.
    fn session_tree(&self) -> SessionTree {
        if self.subagents {
            SessionTree::with_subagents()
        } else {
            SessionTree::root_only()
        }
    }
}

impl Default for AcpConnectConfig {
    fn default() -> Self {
        Self {
            required: RequiredCapabilities::default(),
            permission_policy: PermissionPolicy::default(),
            handshake_timeout: Duration::from_secs(30),
            request_timeout: Duration::from_secs(60),
            tls: None,
            client_offer: ClientOffer::default(),
            client_methods: None,
            subagents: false,
            async_tasks: false,
        }
    }
}

/// Claim `dispatch` when it is a `session/update` carrying one of the `asyncTasks` extension's
/// updates and the connection declared the extension (`inbox`): queue what it says (a progress
/// report says nothing read here) and keep it from the typed handlers, which cannot parse it. Any
/// other message goes on to them.
fn claim_task_update(
    inbox: Option<&Inbox>,
    dispatch: agent_client_protocol::v1::Dispatch,
) -> agent_client_protocol::Handled<agent_client_protocol::v1::Dispatch> {
    let pass = |message| agent_client_protocol::Handled::No {
        message,
        retry: false,
    };
    let Some(inbox) = inbox else {
        return pass(dispatch);
    };
    let agent_client_protocol::Dispatch::Notification(message) = &dispatch else {
        return pass(dispatch);
    };
    let is_task = message.method == SESSION_UPDATE_METHOD
        && crate::async_tasks::is_async_task_update(&message.params["update"]);
    if !is_task {
        return pass(dispatch);
    }
    if let Some(task) = crate::async_tasks::notification_of(&message.params) {
        inbox.push_task(task);
    }
    agent_client_protocol::Handled::Yes
}

/// The method of the agent's streamed session notifications.
const SESSION_UPDATE_METHOD: &str = "session/update";

/// Registers the handler for one of the agent's file or terminal requests on `$builder`: it hands
/// the request to `$methods`, on a task of its own, or answers "method not found" without one.
macro_rules! client_method {
    ($builder:expr, $methods:expr, $req:ty, $resp:ty, $call:ident) => {{
        let methods: Option<Arc<dyn ClientMethods>> = $methods.clone();
        $builder.on_receive_request(
            async move |request: $req, responder: Responder<$resp>, cx: ConnectionTo<Agent>| {
                match methods.clone() {
                    Some(methods) => {
                        cx.spawn(async move {
                            responder.respond_with_result(methods.$call(request).await)
                        })?;
                    }
                    None => responder
                        .respond_with_error(agent_client_protocol::Error::method_not_found())?,
                }
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
    }};
}

/// A handle to a live ACP agent connection.
///
/// Cloneable is deliberately *not* derived: the handle owns the shutdown of the
/// background task on drop.
pub struct AcpConnection {
    commands: mpsc::Sender<Command>,
    /// Side channel for `session/cancel`, kept separate from `commands` so a
    /// cancel can reach the agent *during* a turn — the command loop is busy
    /// awaiting that turn and can't service a queued `Command` until it ends.
    cancels: mpsc::Sender<SessionId>,
    /// Set while a prompt awaits its answer, so a second `prompt` is rejected up front
    /// rather than silently queued behind it (one active turn per connection).
    /// Cleared as the answer arrives, before the turn's stream can read it, so a
    /// caller that read a turn to its end can prompt or listen again at once.
    turn_active: Arc<AtomicBool>,
    capabilities: NegotiatedCapabilities,
    /// What each session's agent says about its modes, kept current from responses and
    /// notifications (see [`crate::modes`]).
    modes: ModeTracker,
    /// Everything the agent sends, until the connection's reader takes it.
    inbox: Arc<Inbox>,
    /// Sends `session/cancel` for any session at any time ([`cancel_session`](Self::cancel_session)),
    /// with no command loop in the way: a notification has no answer to wait for.
    connection: ConnectionTo<Agent>,
    task: tokio::task::JoinHandle<()>,
    /// The transport's inbound pump (the WebSocket reader), aborted on drop as a
    /// backstop. Its outbound twin is deliberately not held: aborting `task` drops
    /// the transport's write half, the twin sees EOF and drains itself, sending
    /// the WebSocket Close on its way out.
    reader_guard: Option<tokio::task::JoinHandle<()>>,
}

/// Commands the handle sends to the background task.
enum Command {
    NewSession {
        params: NewSessionParams,
        reply: oneshot::Sender<Result<SessionId, AcpError>>,
    },
    LoadSession {
        session_id: SessionId,
        params: NewSessionParams,
        reply: oneshot::Sender<Result<(), AcpError>>,
    },
    SetMode {
        session_id: SessionId,
        mode_id: String,
        reply: oneshot::Sender<Result<SetModeOutcome, AcpError>>,
    },
    Prompt(PromptCommand),
    Shutdown,
}

/// A prompt for the command loop to send, and the turn (the inbox reader) its answer goes to.
struct PromptCommand {
    session_id: SessionId,
    text: String,
    turn: ReaderId,
}

impl AcpConnection {
    /// Connect over an already-built transport (a spawned child, or a byte
    /// stream from a container attach). Runs `initialize`, negotiates
    /// capabilities, and returns once the agent is ready.
    ///
    /// Returns [`AcpError::Incompatible`] if the agent can't speak our protocol
    /// — the caller's cue to fall back to the hook transport.
    pub async fn connect<T>(transport: T, config: AcpConnectConfig) -> Result<Self, AcpError>
    where
        T: ConnectTo<Client> + Send + 'static,
    {
        let (cmd_tx, cmd_rx) = mpsc::channel::<Command>(CONTROL_CHANNEL_CAPACITY);
        let (cancel_tx, cancel_rx) = mpsc::channel::<SessionId>(CONTROL_CHANNEL_CAPACITY);
        // Shared between the handle (claims it in `prompt`) and the command loop
        // (releases it when the turn's answer arrives).
        let turn_active = Arc::new(AtomicBool::new(false));
        let turn_active_task = turn_active.clone();
        let (ready_tx, ready_rx) = oneshot::channel::<Result<Ready, AcpError>>();
        // Shared so the transport-error arm below can still report if the
        // connection task fails before the handshake ever runs.
        let ready_slot: ReadySlot = Arc::new(Mutex::new(Some(ready_tx)));
        let ready_for_run = ready_slot.clone();
        // Every streamed notification from the agent lands here, in order, until the connection's
        // reader takes it (see `inbox`): the notification and permission handlers fill it, the
        // command loop marks answers in it, and the task closes it as it ends.
        let inbox = Arc::new(Inbox::new(config.session_tree()));
        let notification_inbox = inbox.clone();
        let task_updates = config.async_tasks.then(|| inbox.clone());
        let permission_inbox = inbox.clone();
        let task_inbox = inbox.clone();
        // One tracker, three owners: the notification handler (which observes updates), the
        // command loop (which records responses) and the handle (which answers `modes`).
        let modes = ModeTracker::default();
        let observer = modes.clone();
        let recorder = modes.clone();
        // Written by the notification handler, read by the permission handler. Both run on the
        // connection's event loop, one message at a time in the order the agent sent them, so a
        // permission request finds every diff its tool call streamed before it.
        let streamed = StreamedCalls::default();
        let streamed_for_permissions = streamed.clone();
        let client_caps = config.client_capabilities();
        let required = config.required;
        let policy = config.permission_policy;
        let handshake_timeout = config.handshake_timeout;
        let request_timeout = config.request_timeout;
        let methods = config.client_methods;

        let task = tokio::spawn(async move {
            // Readers wait on the inbox, not on this task: however the task ends (shut down, the
            // handle dropped and it aborted, the transport failed), they must learn that nothing
            // more will come.
            let _end_readers = EndReadersOnExit(task_inbox.clone());
            let builder = Client.v1();
            let builder = client_method!(
                builder,
                methods,
                ReadTextFileRequest,
                ReadTextFileResponse,
                read_text_file
            );
            let builder = client_method!(
                builder,
                methods,
                WriteTextFileRequest,
                WriteTextFileResponse,
                write_text_file
            );
            let terminal_methods = methods.clone();
            let builder = builder.on_receive_request(
                async move |request: CreateTerminalRequest,
                            responder: Responder<CreateTerminalResponse>,
                            cx: ConnectionTo<Agent>| {
                    match terminal_methods.clone() {
                        Some(methods) => {
                            // The request's own id keys its command: the same request handed over
                            // again starts it once.
                            let request_id =
                                serde_json::to_string(responder.raw_id()).unwrap_or_default();
                            cx.spawn(async move {
                                responder.respond_with_result(
                                    methods.create_terminal_for(request, request_id).await,
                                )
                            })?;
                        }
                        None => responder
                            .respond_with_error(agent_client_protocol::Error::method_not_found())?,
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_request!(),
            );
            let builder = client_method!(
                builder,
                methods,
                TerminalOutputRequest,
                TerminalOutputResponse,
                terminal_output
            );
            let builder = client_method!(
                builder,
                methods,
                WaitForTerminalExitRequest,
                WaitForTerminalExitResponse,
                wait_for_terminal_exit
            );
            let builder = client_method!(
                builder,
                methods,
                KillTerminalRequest,
                KillTerminalResponse,
                kill_terminal
            );
            let builder = client_method!(
                builder,
                methods,
                ReleaseTerminalRequest,
                ReleaseTerminalResponse,
                release_terminal
            );
            let result = builder
                // Ahead of the typed `session/update` handler, whose parse cannot read the
                // `asyncTasks` extension's updates and would drop them: claim those, pass the rest.
                .on_receive_dispatch(
                    async move |dispatch: agent_client_protocol::v1::Dispatch, _cx| {
                        Ok(claim_task_update(task_updates.as_deref(), dispatch))
                    },
                    agent_client_protocol::on_receive_dispatch!(),
                )
                .on_receive_notification(
                    async move |notification: SessionNotification, _cx| {
                        // Track mode changes here, as they arrive: `modes` answers between turns,
                        // whether or not anyone reads the update itself yet.
                        observer.observe(&notification);
                        streamed.observe(&notification);
                        // Never waits (see `inbox` for why the agent is not held back here).
                        notification_inbox.push_update(notification);
                        Ok(())
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_request(
                    async move |request: RequestPermissionRequest,
                                responder: Responder<RequestPermissionResponse>,
                                cx: ConnectionTo<Agent>| {
                        // The tool call as it stands: the request is an update to it.
                        let request = streamed_for_permissions.complete(request);
                        // The files only the request names (see `tool_calls`), as an update of the
                        // call, after the agent's own updates of it.
                        if let Some(update) = streamed_for_permissions.locations_of(&request) {
                            permission_inbox.push_update(update);
                        }
                        match policy.delegate() {
                            // Delegated (e.g. HITL): answer from a task spawned on
                            // the connection, so a wait on a human never stalls the
                            // event loop or the turn's streamed updates. The handler
                            // itself returns immediately.
                            Some(delegate) => {
                                let delegate = delegate.clone();
                                cx.spawn(async move {
                                    responder.respond(delegate.decide(&request).await)
                                })?;
                            }
                            // Fixed policy (reject/approve all): answer inline.
                            None => {
                                responder.respond(policy.decide_fixed(&request))?;
                            }
                        }
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_with(transport, async move |conn: ConnectionTo<Agent>| {
                    run_connection(
                        conn,
                        required,
                        client_caps,
                        handshake_timeout,
                        request_timeout,
                        ready_for_run,
                        cmd_rx,
                        task_inbox,
                        cancel_rx,
                        turn_active_task,
                        recorder,
                    )
                    .await;
                    Ok(())
                })
                .await;

            if let Err(e) = result {
                // If the handshake never ran (spawn/attach failure), the slot
                // still holds the sender — report the real transport cause so
                // the caller sees it instead of a bare `ConnectionClosed`.
                if let Some(tx) = ready_slot.lock().unwrap().take() {
                    let _ = tx.send(Err(AcpError::Transport(e.to_string())));
                } else {
                    tracing::warn!(error = %e, "acp connection ended after handshake");
                }
            }
        });

        match ready_rx.await {
            Ok(Ok(Ready {
                capabilities,
                connection,
            })) => Ok(AcpConnection {
                commands: cmd_tx,
                cancels: cancel_tx,
                turn_active,
                capabilities,
                modes,
                inbox,
                connection,
                task,
                reader_guard: None,
            }),
            Ok(Err(e)) => Err(e),
            // The task ended before signaling readiness (spawn/attach failure).
            Err(_) => Err(AcpError::ConnectionClosed),
        }
    }

    /// Tie a transport's inbound pump task to this connection's lifetime.
    pub(crate) fn with_reader_guard(mut self, reader: tokio::task::JoinHandle<()>) -> Self {
        self.reader_guard = Some(reader);
        self
    }

    /// The capabilities the agent advertised at `initialize`.
    pub fn capabilities(&self) -> &NegotiatedCapabilities {
        &self.capabilities
    }

    /// Open a new session (`session/new`). Returns the agent's session id and the modes it
    /// advertised for it.
    pub async fn new_session(&self, params: NewSessionParams) -> Result<SessionInfo, AcpError> {
        ensure_absolute_cwd(&params.cwd)?;
        let (reply, reply_rx) = oneshot::channel();
        self.commands
            .send(Command::NewSession { params, reply })
            .await
            .map_err(|_| AcpError::ConnectionClosed)?;
        let id = reply_rx.await.map_err(|_| AcpError::ConnectionClosed)??;
        Ok(self.session_info(id))
    }

    /// A session and the modes its opening response reported (recorded before the reply).
    fn session_info(&self, id: SessionId) -> SessionInfo {
        SessionInfo {
            modes: self.modes(&id),
            id,
        }
    }

    /// Restore an existing session (`session/load`) by its agent-side id, so a
    /// cold turn resumes the agent's conversation state instead of starting over.
    ///
    /// Only valid when the agent advertised the `load_session` capability at
    /// `initialize` ([`capabilities`](Self::capabilities)); the caller checks that
    /// and falls back to [`new_session`](Self::new_session) otherwise. Reuses
    /// [`NewSessionParams`] because `session/load` takes the same `cwd` + MCP
    /// servers as `session/new`.
    pub async fn load_session(
        &self,
        session_id: SessionId,
        params: NewSessionParams,
    ) -> Result<SessionInfo, AcpError> {
        ensure_absolute_cwd(&params.cwd)?;
        let (reply, reply_rx) = oneshot::channel();
        self.commands
            .send(Command::LoadSession {
                session_id: session_id.clone(),
                params,
                reply,
            })
            .await
            .map_err(|_| AcpError::ConnectionClosed)?;
        reply_rx.await.map_err(|_| AcpError::ConnectionClosed)??;
        Ok(self.session_info(session_id))
    }

    /// What the agent says about `session_id`'s modes, as last reported by a `session/new` or
    /// `session/load` response, a switch, or a notification. `None` when the agent advertised no
    /// modes for the session.
    pub fn modes(&self, session_id: &SessionId) -> Option<SessionModes> {
        self.modes.get(session_id)
    }

    /// Take `modes` as `session_id`'s, with `fallback` the other surface its agent takes a switch
    /// on ([`mode_fallback`](Self::mode_fallback)), for a session this connection did not open:
    /// one an earlier connection to the same agent process opened or loaded, which this one goes on
    /// with without a `session/load` (the agent still holds it). [`modes`](Self::modes) and
    /// [`set_mode`](Self::set_mode) then work as if this connection had opened it. What this
    /// connection learned itself is newer and stays: modes an update carried are kept, and a mode
    /// notice handed to the connection before the seed names the current one. Modes are otherwise
    /// learned from a `session/new` or `session/load` response; one of those, a switch or a mode
    /// notice later replaces what is seeded here.
    pub fn seed_modes(
        &self,
        session_id: &SessionId,
        modes: SessionModes,
        fallback: Option<ModeSurface>,
    ) {
        self.modes.seed(session_id, modes, fallback);
    }

    /// The surface `session_id`'s agent also takes a mode switch on, beside the one
    /// [`modes`](Self::modes) names, when its opening response advertised both: what a caller
    /// keeps with the modes to [`seed_modes`](Self::seed_modes) them on a later connection.
    pub fn mode_fallback(&self, session_id: &SessionId) -> Option<ModeSurface> {
        self.modes.alternate(session_id)
    }

    /// Switch a session to the agent mode `mode_id`, by whichever request its agent's mode
    /// surface takes (`session/set_config_option` for a mode option, else `session/set_mode`).
    ///
    /// Between turns only: a turn holds the command loop, so a switch issued during one is
    /// refused rather than queued behind it. `InvalidParams` when the agent advertised no modes.
    /// During a listen it is sent, and a mode notice the agent answers it with reaches the
    /// listener as news ([`TurnEvent::ModeChanged`](crate::TurnEvent::ModeChanged)).
    pub async fn set_mode(
        &self,
        session_id: SessionId,
        mode_id: impl Into<String>,
    ) -> Result<SetModeOutcome, AcpError> {
        if self.turn_active.load(Ordering::Acquire) {
            return Err(AcpError::TurnInProgress);
        }
        let (reply, reply_rx) = oneshot::channel();
        self.commands
            .send(Command::SetMode {
                session_id,
                mode_id: mode_id.into(),
                reply,
            })
            .await
            .map_err(|_| AcpError::ConnectionClosed)?;
        reply_rx.await.map_err(|_| AcpError::ConnectionClosed)?
    }

    /// Send a prompt (`session/prompt`) and return the stream of turn events.
    /// Only one turn runs at a time per connection.
    ///
    /// The turn becomes the connection's reader: a listen in progress ends with
    /// [`ListenEvent::Yielded`](crate::ListenEvent::Yielded), and the subagents read so far
    /// are read by the turn too. What the agent sent while no one read reaches the turn
    /// first, as [`Arrival::Held`](crate::Arrival::Held) events
    /// ([`TurnStream::recv_with_arrival`](crate::TurnStream::recv_with_arrival)). One root
    /// session per connection, as for [`listen`](Self::listen).
    pub fn prompt(
        &self,
        session_id: SessionId,
        text: impl Into<String>,
    ) -> Result<TurnStream, AcpError> {
        // Claim the turn slot before sending, so a prompt issued while another
        // turn is live is rejected here instead of silently queued behind it. The
        // slot is released as the turn's answer arrives.
        if self
            .turn_active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(AcpError::TurnInProgress);
        }
        // Room for the command first: once the turn takes the inbox over (displacing a listener),
        // the prompt must go out.
        let Ok(send) = self.commands.try_reserve() else {
            // The task is gone and no turn will run; release the slot we claimed.
            self.turn_active.store(false, Ordering::Release);
            return Err(AcpError::ConnectionClosed);
        };
        // Refused while the last turn's stream still reads up to its answer.
        let turn = match self.inbox.attach(Role::Turn, session_id.clone()) {
            Ok(turn) => turn,
            Err(refused) => {
                self.turn_active.store(false, Ordering::Release);
                return Err(refused);
            }
        };
        let stream = TurnStream::new(Reader::new(self.inbox.clone(), turn, session_id.clone()));
        send.send(Command::Prompt(PromptCommand {
            session_id,
            text: text.into(),
            turn,
        }));
        Ok(stream)
    }

    /// Read `root`'s activity with no prompt in flight: its own updates, the ones the agent sends
    /// on it unprompted included, and its subagents' (when the connection offered subagents),
    /// until the caller drops the stream, a prompt or another listen takes the connection over
    /// ([`ListenEvent::Yielded`](crate::ListenEvent::Yielded)), or the connection closes.
    ///
    /// The listen begins with what the agent sent while no one read, in order
    /// ([`Arrival::Held`](crate::Arrival::Held)). Subagents read by an earlier turn or listen are
    /// read here too. Permission, file and terminal requests are answered as during a turn, whether
    /// or not anyone listens.
    ///
    /// One root session per connection: the connection has one reader at a time, and an update of
    /// a session outside the reader's root and its subagents is dropped when that reader reaches
    /// it.
    ///
    /// `TurnInProgress` while a prompt runs: listen once its stream has returned its terminal
    /// event.
    pub fn listen(&self, root: SessionId) -> Result<ListenStream, AcpError> {
        if self.turn_active.load(Ordering::Acquire) {
            return Err(AcpError::TurnInProgress);
        }
        let listener = self.inbox.attach(Role::Listener, root.clone())?;
        Ok(ListenStream::new(Reader::new(
            self.inbox.clone(),
            listener,
            root,
        )))
    }

    /// Read `children` as subagents of `root` from now on, as if the agent had announced them on
    /// this connection. For a connection that takes a session over from another (after a handover
    /// or a restart): the agent announced each subagent once, on the connection that saw it start,
    /// and goes on sending its updates on whichever connection is attached. Adopt them before
    /// reading. Nothing is adopted when the connection did not offer subagents.
    pub fn adopt_subagents(&self, root: &SessionId, children: impl IntoIterator<Item = SessionId>) {
        self.inbox.adopt(root, children);
    }

    /// Cancel the running turn for a session (`session/cancel`).
    ///
    /// Delivered on a side channel, not the command queue, so it reaches the agent
    /// *during* the turn it targets — the command loop is busy awaiting that turn
    /// and would not service a queued command until it ended. [`run_turn`] selects
    /// on this channel and sends `session/cancel`; the turn then resolves with a
    /// cancelled stop reason. A cancel with no matching live turn is dropped.
    /// To stop a subagent, or a session's work with no prompt in flight, use
    /// [`cancel_session`](Self::cancel_session).
    pub fn cancel(&self, session_id: SessionId) -> Result<(), AcpError> {
        self.cancels
            .try_send(session_id)
            .map_err(|_| AcpError::ConnectionClosed)
    }

    /// Send `session/cancel` naming `session_id` now, whatever runs: during a prompt, a listen,
    /// or neither. For a subagent (one whose `subagent_update` granted `cancel`), this stops that
    /// subagent's work alone; the agent reports it in the parent's `subagent_update` (state `idle`,
    /// stop reason `cancelled`). For a turn's own session it does what [`cancel`](Self::cancel)
    /// does, without waiting for a turn to aim at.
    pub fn cancel_session(&self, session_id: SessionId) -> Result<(), AcpError> {
        self.connection
            .send_notification(CancelNotification::new(session_id))
            .map_err(|_| AcpError::ConnectionClosed)
    }

    /// Steer `session_id`'s running turn with `text` (`_session/steering`), for an agent that
    /// advertised steering ([`NegotiatedCapabilities::steering`]). Sent beside the command loop,
    /// which the turn holds, as [`cancel_session`](Self::cancel_session) is: the turn's stream reads
    /// on and ends with its prompt's one answer. Waits for the agent's answer as long as it takes;
    /// the caller bounds it.
    pub async fn steer(
        &self,
        session_id: &SessionId,
        text: impl Into<String>,
    ) -> Result<SteerOutcome, AcpError> {
        let request = steer_request(session_id, text.into())?;
        let answer = self.connection.send_request(request).block_task().await?;
        outcome_of(&answer)
    }

    /// Abort the background task without waiting (used on drop as a backstop).
    fn abort(&self) {
        self.task.abort();
        if let Some(reader) = &self.reader_guard {
            reader.abort();
        }
    }
}

impl Drop for AcpConnection {
    fn drop(&mut self) {
        // Best-effort graceful shutdown; abort if the loop is already wedged.
        // Aborting the task drops the SDK connection future, which drops the
        // transport's `ChildGuard`; on a local-process transport (`AcpAgent`) that
        // guard sends SIGKILL to the whole child process group on drop, so the
        // agent subprocess and anything it spawned are reaped — not orphaned.
        let _ = self.commands.try_send(Command::Shutdown);
        self.abort();
    }
}

/// Convenience: spawn a local agent binary (e.g. `"opencode acp"`) as a child
/// process and connect to it over its stdio. Container transports call
/// [`AcpConnection::connect`] with a byte-stream transport instead.
pub async fn connect_local(
    command: &str,
    config: AcpConnectConfig,
) -> Result<AcpConnection, AcpError> {
    use std::str::FromStr;
    let agent = agent_client_protocol::AcpAgent::from_str(command)
        .map_err(|e| AcpError::Transport(e.to_string()))?;
    AcpConnection::connect(agent, config).await
}

/// The body of the connection task: initialize, negotiate, then serve commands
/// until the handle is dropped or the connection drops.
// The spawned task owns each of its channels and the handshake config outright;
// bundling them into a struct would only move the same fields behind one name.
#[allow(clippy::too_many_arguments)]
async fn run_connection(
    conn: ConnectionTo<Agent>,
    required: RequiredCapabilities,
    client_caps: ClientCapabilities,
    handshake_timeout: Duration,
    request_timeout: Duration,
    ready_slot: ReadySlot,
    mut cmd_rx: mpsc::Receiver<Command>,
    inbox: Arc<Inbox>,
    mut cancel_rx: mpsc::Receiver<SessionId>,
    turn_active: Arc<AtomicBool>,
    modes: ModeTracker,
) {
    // Claim the readiness sender; from here on this task owns signaling, and the
    // transport-error arm in `connect` finds the slot empty.
    let ready = ready_slot.lock().unwrap().take();

    // Handshake, bounded so an agent that never answers `initialize` can't wedge
    // `connect()` forever (the caller needs the failure to fall back to the hook
    // path).
    let init_request = conn
        .send_request(
            InitializeRequest::new(required.protocol_version).client_capabilities(client_caps),
        )
        .block_task();
    let init = match tokio::time::timeout(handshake_timeout, init_request).await {
        Ok(Ok(init)) => init,
        Ok(Err(e)) => {
            if let Some(tx) = ready {
                let _ = tx
                    .send(Err(version_refusal(&e)
                        .map_or_else(|| AcpError::from(e), AcpError::Incompatible)));
            }
            return;
        }
        Err(_) => {
            if let Some(tx) = ready {
                let _ = tx.send(Err(AcpError::Timeout(format!(
                    "initialize did not complete within {}s",
                    handshake_timeout.as_secs()
                ))));
            }
            return;
        }
    };

    // Note: no ACP `authenticate` step. The agent may advertise `auth_methods` at
    // `initialize`, but Nasiko does not authenticate *to* the agent over ACP — the
    // agent authenticates to Nasiko's gateway/router out of band via the Layer B
    // session JWT (TECH-2026-004 §3.5, PRD ACP-1 "authenticate (no-op)"; OpenCode's
    // `authenticate` is itself a no-op). An agent that genuinely refuses to open a
    // session without it answers `session/new` with JSON-RPC `auth_required`, which
    // surfaces as `AcpError::is_auth_required()` so the caller can fall back.
    match negotiate(&init, &required) {
        Ok(capabilities) => {
            let ready_with = Ready {
                capabilities,
                connection: conn.clone(),
            };
            if let Some(tx) = ready
                && tx.send(Ok(ready_with)).is_err()
            {
                return; // caller gave up waiting
            }
        }
        Err(reason) => {
            tracing::warn!(%reason, "acp capability negotiation failed; caller should use hook path");
            if let Some(tx) = ready {
                let _ = tx.send(Err(AcpError::Incompatible(reason)));
            }
            return;
        }
    }

    // Command loop. It never reads what the agent sends (the connection's reader takes that from
    // the inbox), so nothing it waits on can be held up behind an update no one has read.
    let input_ended = conn.incoming_closed();
    tokio::pin!(input_ended);
    let mut input_open = true;
    loop {
        let cmd = tokio::select! {
            cmd = cmd_rx.recv() => cmd,
            () = &mut input_ended, if input_open => {
                // Clean EOF: nothing more will arrive, so a listener ends once it has read the
                // rest. Requests now fail fast, so the loop serves commands on.
                input_open = false;
                inbox.input_ended();
                continue;
            }
        };
        let Some(cmd) = cmd else { break };
        match cmd {
            Command::NewSession { params, reply } => {
                let request = NewSessionRequest::new(params.cwd).mcp_servers(params.mcp_servers);
                let call = conn.send_request(request).block_task();
                let result = bounded("session/new", request_timeout, call)
                    .await
                    .map(|resp| {
                        record_modes(
                            &modes,
                            &resp.session_id,
                            resp.modes.as_ref(),
                            resp.config_options.as_deref(),
                        );
                        resp.session_id
                    });
                let _ = reply.send(result);
            }
            Command::LoadSession {
                session_id,
                params,
                reply,
            } => {
                let result = load_session(&conn, &inbox, request_timeout, &session_id, params)
                    .await
                    .map(|resp| {
                        record_modes(
                            &modes,
                            &session_id,
                            resp.modes.as_ref(),
                            resp.config_options.as_deref(),
                        );
                    });
                let _ = reply.send(result);
            }
            Command::SetMode {
                session_id,
                mode_id,
                reply,
            } => {
                let result = switch_mode(&conn, &modes, request_timeout, session_id, mode_id).await;
                let _ = reply.send(result);
            }
            Command::Prompt(prompt) => {
                run_turn(&conn, &inbox, &mut cancel_rx, &turn_active, prompt).await;
            }
            Command::Shutdown => break,
        }
    }
}

/// Ends the inbox's readers when the connection task ends, however it ends: shut down, aborted
/// with its handle, or on a transport failure.
struct EndReadersOnExit(Arc<Inbox>);

impl Drop for EndReadersOnExit {
    fn drop(&mut self) {
        self.0.connection_ended();
    }
}

/// Restore `session_id` (`session/load`), marking its replay in the inbox: what the session sends
/// between the request and its answer is its history, which no reader is given (see `inbox`).
async fn load_session(
    conn: &ConnectionTo<Agent>,
    inbox: &Arc<Inbox>,
    limit: Duration,
    session_id: &SessionId,
    params: NewSessionParams,
) -> Result<LoadSessionResponse, AcpError> {
    // Marked before the request goes out, so the replay, which can only follow it, is all after.
    let load = inbox.load_sent(session_id.clone());
    let request =
        LoadSessionRequest::new(session_id.clone(), params.cwd).mcp_servers(params.mcp_servers);
    let (answer_tx, answer_rx) = oneshot::channel();
    let answered = inbox.clone();
    // An ordered callback runs before the SDK dispatches anything the agent sent after the answer,
    // so the mark lands right after the last of the replay.
    let registered = conn
        .prepare_request(request)
        .on_receiving_result(move |result| {
            answered.load_answered(load);
            let _ = answer_tx.send(result);
            std::future::ready(Ok(()))
        });
    if let Err(refused) = registered {
        inbox.load_answered(load);
        return Err(AcpError::from(refused));
    }
    let result = answer_within("session/load", limit, answer_rx).await;
    if result.is_err() {
        // A load given up on ends its replay here (the answer's own mark, should it still come, is
        // then no news), so the session's later updates are not taken for history.
        inbox.load_answered(load);
    }
    result
}

/// Drive one prompt turn: send the prompt, and pass a cancel of the turn's session on until the
/// agent answers. The turn's updates are not read here: its stream takes them from the inbox, up to
/// the answer, which the prompt's response callback puts in its place among them.
async fn run_turn(
    conn: &ConnectionTo<Agent>,
    inbox: &Arc<Inbox>,
    cancels: &mut mpsc::Receiver<SessionId>,
    turn_active: &Arc<AtomicBool>,
    prompt: PromptCommand,
) {
    // Drop cancels left over from a prior turn so they can't abort this one before
    // it has a chance to run.
    while cancels.try_recv().is_ok() {}

    let PromptCommand {
        session_id,
        text,
        turn,
    } = prompt;
    let answer = TurnAnswer {
        inbox: inbox.clone(),
        turn_active: turn_active.clone(),
        turn,
    };
    let blocks = vec![ContentBlock::Text(TextContent::new(text))];
    let request = PromptRequest::new(session_id.clone(), blocks);
    let mut answered = match send_prompt(conn, request, answer.clone()) {
        Ok(answered) => answered,
        Err(refused) => {
            answer.deliver(Err(refused));
            return;
        }
    };

    // Once `session/cancel` is sent we stop watching for cancels and let the
    // prompt resolve — the agent still answers it, with a cancelled stop reason.
    let mut cancel_sent = false;
    // Cleared when the cancel channel closes (handle dropped), so the select arm
    // stops firing on an endlessly-ready closed receiver.
    let mut cancels_open = true;

    loop {
        tokio::select! {
            delivered = &mut answered => {
                // The callback was dropped unrun: no answer will come, so end the turn here.
                if delivered.is_err() {
                    answer.deliver(Err(AcpError::ConnectionClosed));
                }
                break;
            }
            maybe_cancel = cancels.recv(), if cancels_open && !cancel_sent => {
                match maybe_cancel {
                    // A cancel names the turn's own session; its subagents' work is the agent's to
                    // stop along with it.
                    Some(sid) if sid == session_id => {
                        // Ask the agent to end this turn early. It still answers the prompt, so we
                        // keep waiting until that answer lands.
                        let _ = conn.send_notification(CancelNotification::new(session_id.clone()));
                        cancel_sent = true;
                    }
                    Some(_) => {} // cancel aimed at another session
                    None => cancels_open = false, // handle dropped; teardown imminent
                }
            }
        }
    }
}

/// Send a prompt so that its answer lands in the inbox where the agent sent it: an ordered response
/// callback runs before the SDK dispatches anything the agent sent after the answer (and, at a clean
/// EOF, is given the error every pending request gets). The receiver completes once the answer is
/// delivered; an `Err` means the request could not be sent.
fn send_prompt(
    conn: &ConnectionTo<Agent>,
    request: PromptRequest,
    answer: TurnAnswer,
) -> Result<oneshot::Receiver<()>, AcpError> {
    let (answered_tx, answered_rx) = oneshot::channel();
    conn.prepare_request(request)
        .on_receiving_result(move |result: Result<PromptResponse, _>| {
            answer.deliver(
                result
                    .map(|response| response.stop_reason)
                    .map_err(AcpError::from),
            );
            let _ = answered_tx.send(());
            std::future::ready(Ok(()))
        })
        .map_err(AcpError::from)?;
    Ok(answered_rx)
}

/// Where a turn's answer goes, and the slot it frees.
#[derive(Clone)]
struct TurnAnswer {
    inbox: Arc<Inbox>,
    turn_active: Arc<AtomicBool>,
    turn: ReaderId,
}

impl TurnAnswer {
    /// Free the connection for the next prompt, then end the turn's stream with `result`. In that
    /// order, so a caller that read the turn to its end can prompt or listen again at once.
    fn deliver(&self, result: Result<StopReason, AcpError>) {
        self.turn_active.store(false, Ordering::Release);
        self.inbox.push_answer(self.turn, result);
    }
}

/// Await one request for at most `limit`, so a wedged agent cannot hold the command loop; `what`
/// names the request in the timeout error.
async fn bounded<T>(
    what: &str,
    limit: Duration,
    call: impl std::future::Future<Output = Result<T, agent_client_protocol::Error>>,
) -> Result<T, AcpError> {
    match tokio::time::timeout(limit, call).await {
        Ok(inner) => inner.map_err(AcpError::from),
        Err(_) => Err(timed_out(what, limit)),
    }
}

/// [`bounded`], for a request whose response callback hands its answer over on `answer`.
async fn answer_within<T>(
    what: &str,
    limit: Duration,
    answer: oneshot::Receiver<Result<T, agent_client_protocol::Error>>,
) -> Result<T, AcpError> {
    match tokio::time::timeout(limit, answer).await {
        Ok(Ok(result)) => result.map_err(AcpError::from),
        // The callback was dropped unrun: the connection is gone.
        Ok(Err(_)) => Err(AcpError::ConnectionClosed),
        Err(_) => Err(timed_out(what, limit)),
    }
}

fn timed_out(what: &str, limit: Duration) -> AcpError {
    AcpError::Timeout(format!(
        "{what} did not complete within {}s",
        limit.as_secs()
    ))
}

/// Remember the modes a `session/new` or `session/load` response reported for `session`. An
/// agent that reports none leaves the session untracked, which [`AcpConnection::modes`] shows
/// as `None`.
fn record_modes(
    tracker: &ModeTracker,
    session: &SessionId,
    legacy: Option<&SessionModeState>,
    options: Option<&[SessionConfigOption]>,
) {
    if let Some(modes) = SessionModes::from_response(legacy, options) {
        let alternate = SessionModes::alternate_in_response(legacy, options);
        tracker.record_opened(session, modes, alternate);
    }
}

/// Move `session_id` to `mode_id` by whichever request its agent's mode surface takes, and
/// remember the result.
///
/// The mode config option is preferred (ACP's stable surface, and the only one in v2). When the
/// agent advertised the legacy block too and rejects the preferred request as a method it does not
/// have, the switch is retried with `session/set_mode` (TECH-2026-019 §10: `set_mode` works on
/// either surface).
async fn switch_mode(
    conn: &ConnectionTo<Agent>,
    tracker: &ModeTracker,
    limit: Duration,
    session_id: SessionId,
    mode_id: String,
) -> Result<SetModeOutcome, AcpError> {
    let tracked = tracker.get(&session_id).ok_or_else(|| {
        AcpError::InvalidParams("the agent advertised no modes for this session".to_owned())
    })?;
    let preferred = tracked.surface.clone();
    let outcome = match switch_via(conn, limit, &session_id, preferred, &mode_id, &tracked).await {
        Err(error) if is_method_not_found(&error) => {
            let Some(alternate) = tracker.alternate(&session_id) else {
                return Err(error);
            };
            tracing::info!(%error, "acp: mode switch refused on the preferred surface; retrying");
            switch_via(conn, limit, &session_id, alternate, &mode_id, &tracked).await?
        }
        other => other?,
    };
    tracker.record(&session_id, outcome.modes.clone());
    Ok(outcome)
}

/// Switch on one surface.
async fn switch_via(
    conn: &ConnectionTo<Agent>,
    limit: Duration,
    session_id: &SessionId,
    surface: ModeSurface,
    mode_id: &str,
    tracked: &SessionModes,
) -> Result<SetModeOutcome, AcpError> {
    match surface {
        ModeSurface::ConfigOption { config_id } => {
            switch_via_config_option(conn, limit, session_id, config_id, mode_id, tracked.clone())
                .await
        }
        ModeSurface::Legacy => {
            switch_via_legacy_mode(conn, limit, session_id, mode_id, tracked.clone()).await
        }
    }
}

/// The agent does not implement the request at all (JSON-RPC `-32601`), as opposed to refusing
/// this particular switch.
fn is_method_not_found(error: &AcpError) -> bool {
    matches!(
        error,
        AcpError::Protocol { code, .. }
            if *code == i32::from(agent_client_protocol::ErrorCode::METHOD_NOT_FOUND)
    )
}

/// `session/set_config_option`: its reply is the full resulting state, so the switch can be
/// confirmed. A reply that omits the mode option is taken as accepted but unconfirmed.
async fn switch_via_config_option(
    conn: &ConnectionTo<Agent>,
    limit: Duration,
    session_id: &SessionId,
    config_id: String,
    mode_id: &str,
    tracked: SessionModes,
) -> Result<SetModeOutcome, AcpError> {
    let request = SetSessionConfigOptionRequest::new(
        session_id.clone(),
        SessionConfigId::new(config_id),
        SessionConfigOptionValue::from(mode_id),
    );
    let call = conn.send_request(request).block_task();
    let response = bounded("session/set_config_option", limit, call).await?;
    Ok(
        match SessionModes::from_config_options(&response.config_options) {
            Some(modes) => {
                let confirmed = modes.current.as_deref() == Some(mode_id);
                SetModeOutcome { modes, confirmed }
            }
            None => SetModeOutcome {
                modes: tracked.with_current(mode_id.to_owned()),
                confirmed: false,
            },
        },
    )
}

/// Legacy `session/set_mode`: the reply is empty, so success only means the request was accepted.
async fn switch_via_legacy_mode(
    conn: &ConnectionTo<Agent>,
    limit: Duration,
    session_id: &SessionId,
    mode_id: &str,
    tracked: SessionModes,
) -> Result<SetModeOutcome, AcpError> {
    let request = SetSessionModeRequest::new(session_id.clone(), SessionModeId::new(mode_id));
    let call = conn.send_request(request).block_task();
    bounded("session/set_mode", limit, call).await?;
    Ok(SetModeOutcome {
        // Accepted on the legacy surface, which is then the one this session switches on.
        modes: SessionModes {
            surface: ModeSurface::Legacy,
            ..tracked.with_current(mode_id.to_owned())
        },
        confirmed: false,
    })
}

/// Reject a non-absolute session `cwd` before it reaches the agent: the ACP
/// protocol requires an absolute path, and a relative one otherwise fails later
/// with a vaguer agent-side error.
fn ensure_absolute_cwd(cwd: &Path) -> Result<(), AcpError> {
    if cwd.is_absolute() {
        Ok(())
    } else {
        Err(AcpError::InvalidParams(format!(
            "session cwd must be an absolute path, got {}",
            cwd.display()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subagents_are_offered_only_when_asked_for() {
        let caps = serde_json::to_value(AcpConnectConfig::default().client_capabilities()).unwrap();
        assert!(caps.get("subagents").is_none(), "{caps}");
        let config = AcpConnectConfig {
            subagents: true,
            ..AcpConnectConfig::default()
        };
        let caps = serde_json::to_value(config.client_capabilities()).unwrap();
        assert_eq!(caps["subagents"], serde_json::json!({}), "{caps}");
    }

    #[test]
    fn async_tasks_are_declared_only_when_asked_for_beside_codexs_meta() {
        let caps = serde_json::to_value(AcpConnectConfig::default().client_capabilities()).unwrap();
        assert!(caps.get("_meta").is_none(), "{caps}");
        let config = AcpConnectConfig {
            async_tasks: true,
            client_offer: ClientOffer {
                terminal_output_meta: true,
                ..ClientOffer::default()
            },
            ..AcpConnectConfig::default()
        };
        let caps = serde_json::to_value(config.client_capabilities()).unwrap();
        assert_eq!(
            caps["_meta"]["jetbrains"]["air"],
            serde_json::json!({ "version": 1, "capabilities": ["asyncTasks"] }),
            "{caps}"
        );
        assert_eq!(caps["_meta"]["terminal_output"], true, "{caps}");
    }

    #[test]
    fn absolute_cwd_is_accepted_relative_is_rejected() {
        assert!(ensure_absolute_cwd(Path::new("/abs/workspace")).is_ok());
        match ensure_absolute_cwd(Path::new("rel/workspace")) {
            Err(AcpError::InvalidParams(_)) => {}
            other => panic!("expected InvalidParams, got {other:?}"),
        }
    }
}
