//! Hermetic end-to-end tests against an in-process fake ACP agent (NAS-836
//! review #15). No real binary, no network: the "agent" is the far end of an
//! in-process [`Channel`] pair, driven by hand as raw JSON-RPC so each test can
//! script exactly the handshake and turn behaviour it needs.
//!
//! Covers the client-loop guarantees the review called out:
//! - a full turn streams updates and finishes (ACP-1),
//! - a second `prompt` during a live turn is rejected (one active turn, #9),
//! - `cancel` reaches the agent *mid-turn* (#1),
//! - a version mismatch degrades to `Incompatible`, not a hang (ACP-2/15),
//! - subagents: offered only when asked for, then their updates read tagged with their session,
//! - nothing the agent sends is lost between prompts: a listener reads what comes after a prompt
//!   is answered, a backlog waits for the next reader, a prompt takes over from a listen, a new
//!   connection adopts the old one's subagents, and a subagent is cancelled on its own; recorded
//!   adapter traffic (`oss/server/tests/fixtures/adapter_captures`) is replayed to prove it.
//!
//! The handshake-timeout guarantee has its own test in `handshake_timeout.rs`.

use std::time::Duration;

use futures::StreamExt;
use nasiko_acp_client::sdk::schema::ProtocolVersion;
use nasiko_acp_client::sdk::v1::schema::{
    ContentBlock, ContentChunk, InitializeResponse, NewSessionResponse, PromptResponse, SessionId,
    SessionNotification, SessionUpdate, StopReason, TextContent,
};
use nasiko_acp_client::sdk::{
    Channel, RawJsonRpcId as RequestId, RawJsonRpcMessage, TransportFrame,
};
use nasiko_acp_client::{
    AcpConnectConfig, AcpConnection, AcpError, Arrival, ListenEvent, ListenStream, ModeSurface,
    NewSessionParams, PermissionDelegate, PermissionPolicy, RequestPermissionRequest,
    RequestPermissionResponse, SessionEvent, SteerOutcome, TurnEvent, TurnStream,
    select_allow_option,
};
use serde_json::{Value, json};
use tokio::sync::oneshot;

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

/// One message read from the client, reduced to what the fake agent branches on.
enum Incoming {
    Request {
        id: RequestId,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    Closed,
}

/// Read the next single message the client sent.
async fn recv(peer: &mut Channel) -> Incoming {
    match peer.rx.next().await {
        Some(TransportFrame::Single(RawJsonRpcMessage::Request(req))) => Incoming::Request {
            id: req.id.clone(),
            method: req.method.to_string(),
            params: serde_json::to_value(&req.params).unwrap_or(Value::Null),
        },
        Some(TransportFrame::Single(RawJsonRpcMessage::Notification(notif))) => {
            Incoming::Notification {
                method: notif.method.to_string(),
                params: serde_json::to_value(&notif.params).unwrap_or(Value::Null),
            }
        }
        Some(TransportFrame::Single(_)) => panic!("agent received an unexpected response message"),
        Some(_) => panic!("agent received a malformed frame"),
        None => Incoming::Closed,
    }
}

/// Reply to a request with a successful result.
fn respond(peer: &Channel, id: RequestId, result: serde_json::Value) {
    peer.tx
        .unbounded_send(TransportFrame::Single(RawJsonRpcMessage::response(
            id,
            Ok(result),
        )))
        .expect("client should accept the response");
}

/// Push a `session/update` notification to the client mid-turn.
fn notify_update(peer: &Channel, session_id: &SessionId, text: &str) {
    let raw = RawJsonRpcMessage::notification(
        "session/update".to_owned(),
        serde_json::to_value(SessionNotification::new(
            session_id.clone(),
            SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new(text),
            ))),
        ))
        .expect("session notification should serialize"),
    )
    .expect("session notification should form valid JSON-RPC");
    peer.tx
        .unbounded_send(TransportFrame::Single(raw))
        .expect("client should accept the update");
}

/// Expect the next message to be a request for `method`; return its id.
async fn expect_request(peer: &mut Channel, method: &str) -> RequestId {
    expect_request_with_params(peer, method).await.0
}

/// Expect the next message to be a request for `method`; return its id and params.
async fn expect_request_with_params(peer: &mut Channel, method: &str) -> (RequestId, Value) {
    match recv(peer).await {
        Incoming::Request {
            id,
            method: got,
            params,
        } => {
            assert_eq!(got, method, "unexpected request method");
            (id, params)
        }
        Incoming::Notification { method: got, .. } => {
            panic!("expected {method}, got notification {got}")
        }
        Incoming::Closed => panic!("client closed before sending {method}"),
    }
}

/// Answer `initialize` (v1) then `session/new`, returning the session id handed back.
async fn handshake(peer: &mut Channel) -> SessionId {
    handshake_with(peer, json!({})).await
}

/// [`handshake`], with `extra`'s fields (an agent's `modes` / `configOptions`) added to the
/// `session/new` response.
async fn handshake_with(peer: &mut Channel, extra: Value) -> SessionId {
    let init_id = expect_request(peer, "initialize").await;
    respond(
        peer,
        init_id,
        serde_json::to_value(InitializeResponse::new(ProtocolVersion::V1)).unwrap(),
    );

    let new_id = expect_request(peer, "session/new").await;
    let session_id = SessionId::new("fake-session");
    let mut response = serde_json::to_value(NewSessionResponse::new(session_id.clone())).unwrap();
    if let (Some(response), Some(extra)) = (response.as_object_mut(), extra.as_object()) {
        response.extend(extra.clone());
    }
    respond(peer, new_id, response);
    session_id
}

/// Reject a request with a JSON-RPC error, as an agent that lacks the method would.
fn respond_method_not_found(peer: &Channel, id: RequestId) {
    peer.tx
        .unbounded_send(TransportFrame::Single(RawJsonRpcMessage::response(
            id,
            Err(nasiko_acp_client::sdk::Error::method_not_found()),
        )))
        .expect("client should accept the error response");
}

/// Push an arbitrary `session/update` (given as the update's JSON) to the client.
fn notify_raw_update(peer: &Channel, update: Value) {
    notify_update_on(peer, "fake-session", update);
}

/// Push an arbitrary `session/update` of `session` to the client.
fn notify_update_on(peer: &Channel, session: &str, update: Value) {
    let raw = RawJsonRpcMessage::notification(
        "session/update".to_owned(),
        json!({ "sessionId": session, "update": update }),
    )
    .expect("session notification should form valid JSON-RPC");
    peer.tx
        .unbounded_send(TransportFrame::Single(raw))
        .expect("client should accept the update");
}

/// The modes an agent that still speaks the legacy `modes` block advertises.
fn legacy_modes(current: &str) -> Value {
    json!({ "modes": {
        "currentModeId": current,
        "availableModes": [
            { "id": "default", "name": "Default" },
            { "id": "plan", "name": "Plan" }
        ]
    }})
}

/// A `category: "mode"` config option with `current` selected.
fn mode_option(current: &str) -> Value {
    json!({
        "id": "mode", "name": "Mode", "category": "mode", "type": "select",
        "currentValue": current,
        "options": [
            { "value": "build", "name": "Build" },
            { "value": "plan", "name": "Plan" }
        ]
    })
}

/// The modes an agent that advertises them as a config option sends.
fn config_option_modes(current: &str) -> Value {
    json!({ "configOptions": [mode_option(current)] })
}

/// Poll until `check` holds, so a test waits for the client to process a notification without
/// sleeping a fixed time.
async fn eventually(mut check: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + TEST_TIMEOUT;
    while !check() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition not reached in time"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Let the fake agent finish, surfacing a panic (a failed assertion) from its task.
async fn finish(agent: tokio::task::JoinHandle<()>) {
    tokio::time::timeout(TEST_TIMEOUT, agent)
        .await
        .expect("agent task did not finish")
        .expect("agent task panicked");
}

#[tokio::test]
async fn full_turn_streams_updates_and_finishes() {
    let (transport, mut peer) = Channel::duplex();

    let agent = tokio::spawn(async move {
        let session_id = handshake(&mut peer).await;
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        notify_update(&peer, &session_id, "working on it");
        respond(
            &peer,
            prompt_id,
            serde_json::to_value(PromptResponse::new(StopReason::EndTurn)).unwrap(),
        );
        // Drain until the client drops the connection.
        while peer.rx.next().await.is_some() {}
    });

    let conn = AcpConnection::connect(transport, AcpConnectConfig::default())
        .await
        .expect("connect");
    let sid = conn
        .new_session(NewSessionParams::new("/workspace"))
        .await
        .expect("new_session")
        .id;
    let mut turn = conn.prompt(sid, "do the thing").expect("prompt");

    let mut saw_update = false;
    let stop = loop {
        match turn.recv().await {
            Some(TurnEvent::Update(_)) => saw_update = true,
            Some(TurnEvent::ModeChanged { .. } | TurnEvent::CommandsAvailable { .. }) => {}
            Some(TurnEvent::Finished(reason)) => break reason,
            Some(TurnEvent::Failed(e)) => panic!("turn failed: {e:?}"),
            None => panic!("stream ended without a terminal event"),
        }
    };
    assert!(saw_update, "expected at least one streamed update");
    assert!(matches!(stop, StopReason::EndTurn));

    drop(conn);
    let _ = tokio::time::timeout(TEST_TIMEOUT, agent).await;
}

#[tokio::test]
async fn overlapping_prompt_is_rejected() {
    let (transport, mut peer) = Channel::duplex();
    let (release_tx, release_rx) = oneshot::channel::<()>();

    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        // Hold the turn open until the test has attempted the second prompt.
        let _ = release_rx.await;
        respond(
            &peer,
            prompt_id,
            serde_json::to_value(PromptResponse::new(StopReason::EndTurn)).unwrap(),
        );
        while peer.rx.next().await.is_some() {}
    });

    let conn = AcpConnection::connect(transport, AcpConnectConfig::default())
        .await
        .expect("connect");
    let sid = conn
        .new_session(NewSessionParams::new("/workspace"))
        .await
        .expect("new_session")
        .id;
    let mut turn = conn.prompt(sid.clone(), "first").expect("first prompt");

    // A second prompt while the first turn is live must be rejected up front.
    match conn.prompt(sid, "second") {
        Err(AcpError::TurnInProgress) => {}
        Err(other) => panic!("expected TurnInProgress, got {other:?}"),
        Ok(_) => panic!("expected TurnInProgress, got a live second turn"),
    }

    // Release the held turn; it should still complete cleanly.
    let _ = release_tx.send(());
    let stop = loop {
        match turn.recv().await {
            Some(TurnEvent::Finished(reason)) => break reason,
            Some(TurnEvent::Failed(e)) => panic!("turn failed: {e:?}"),
            Some(_) => {}
            None => panic!("stream ended without a terminal event"),
        }
    };
    assert!(matches!(stop, StopReason::EndTurn));

    drop(conn);
    let _ = tokio::time::timeout(TEST_TIMEOUT, agent).await;
}

#[tokio::test]
async fn cancel_reaches_the_agent_mid_turn() {
    let (transport, mut peer) = Channel::duplex();
    // Fires once the agent has the prompt in hand, so the test cancels a turn that
    // is genuinely underway (not before `run_turn` has started).
    let (started_tx, started_rx) = oneshot::channel::<()>();
    // Fires once the agent has observed the `session/cancel` the client sent.
    let (cancelled_tx, cancelled_rx) = oneshot::channel::<()>();

    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        let _ = started_tx.send(());

        // Answer the prompt only after the client's cancel arrives.
        loop {
            match recv(&mut peer).await {
                Incoming::Notification { method, .. } if method == "session/cancel" => {
                    let _ = cancelled_tx.send(());
                    break;
                }
                Incoming::Notification { .. } | Incoming::Request { .. } => {}
                Incoming::Closed => panic!("client closed before cancelling"),
            }
        }
        respond(
            &peer,
            prompt_id,
            serde_json::to_value(PromptResponse::new(StopReason::EndTurn)).unwrap(),
        );
        while peer.rx.next().await.is_some() {}
    });

    let conn = AcpConnection::connect(transport, AcpConnectConfig::default())
        .await
        .expect("connect");
    let sid = conn
        .new_session(NewSessionParams::new("/workspace"))
        .await
        .expect("new_session")
        .id;
    let mut turn = conn.prompt(sid.clone(), "long task").expect("prompt");

    // Wait until the turn is running on the agent, then cancel it.
    tokio::time::timeout(TEST_TIMEOUT, started_rx)
        .await
        .expect("agent never received the prompt")
        .expect("start signal dropped");
    conn.cancel(sid).expect("cancel");

    let stop = loop {
        match turn.recv().await {
            Some(TurnEvent::Finished(reason)) => break reason,
            Some(TurnEvent::Failed(e)) => panic!("turn failed: {e:?}"),
            Some(_) => {}
            None => panic!("stream ended without a terminal event"),
        }
    };
    assert!(matches!(stop, StopReason::EndTurn));

    // The cancel must have reached the agent while the turn was still open.
    tokio::time::timeout(TEST_TIMEOUT, cancelled_rx)
        .await
        .expect("agent never observed the cancel")
        .expect("cancel signal dropped");

    drop(conn);
    let _ = tokio::time::timeout(TEST_TIMEOUT, agent).await;
}

#[tokio::test]
async fn version_mismatch_degrades_to_incompatible() {
    let (transport, mut peer) = Channel::duplex();

    let agent = tokio::spawn(async move {
        let init_id = expect_request(&mut peer, "initialize").await;
        // Answer with a protocol version this client does not speak.
        respond(
            &peer,
            init_id,
            serde_json::to_value(InitializeResponse::new(ProtocolVersion::V0)).unwrap(),
        );
        while peer.rx.next().await.is_some() {}
    });

    match AcpConnection::connect(transport, AcpConnectConfig::default()).await {
        Err(AcpError::Incompatible(_)) => {}
        Err(other) => panic!("expected Incompatible, got {other:?}"),
        Ok(_) => panic!("expected incompatible negotiation, got a live connection"),
    }

    let _ = tokio::time::timeout(TEST_TIMEOUT, agent).await;
}

/// Connect to the fake agent and open a session in `/workspace`.
async fn open(transport: Channel) -> (AcpConnection, SessionId) {
    let conn = AcpConnection::connect(transport, AcpConnectConfig::default())
        .await
        .expect("connect");
    let sid = conn
        .new_session(NewSessionParams::new("/workspace"))
        .await
        .expect("new_session")
        .id;
    (conn, sid)
}

#[tokio::test]
async fn session_new_modes_are_tracked_and_a_legacy_switch_uses_set_mode() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        handshake_with(&mut peer, legacy_modes("default")).await;
        let (id, params) = expect_request_with_params(&mut peer, "session/set_mode").await;
        assert_eq!(params["sessionId"], "fake-session");
        assert_eq!(params["modeId"], "plan");
        respond(&peer, id, json!({}));
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    let modes = conn.modes(&sid).expect("the agent advertised modes");
    assert_eq!(modes.surface, ModeSurface::Legacy);
    assert_eq!(modes.advertised_ids(), ["default", "plan"]);
    assert_eq!(modes.current.as_deref(), Some("default"));

    let outcome = conn.set_mode(sid.clone(), "plan").await.expect("set_mode");
    assert!(
        !outcome.confirmed,
        "a legacy reply is empty, so it confirms nothing"
    );
    assert_eq!(outcome.modes.current.as_deref(), Some("plan"));
    assert_eq!(conn.modes(&sid).unwrap().current.as_deref(), Some("plan"));

    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn opening_a_session_returns_its_id_and_the_modes_it_advertised() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        handshake_with(&mut peer, legacy_modes("default")).await;
        while peer.rx.next().await.is_some() {}
    });
    let conn = AcpConnection::connect(transport, AcpConnectConfig::default())
        .await
        .expect("connect");
    let info = conn
        .new_session(NewSessionParams::new("/workspace"))
        .await
        .expect("new_session");
    assert_eq!(info.id, SessionId::new("fake-session"));
    let modes = info.modes.expect("the response advertised modes");
    assert_eq!(modes.advertised_ids(), ["default", "plan"]);
    assert_eq!(modes.current.as_deref(), Some("default"));
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn a_session_with_no_modes_opens_with_none() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        while peer.rx.next().await.is_some() {}
    });
    let conn = AcpConnection::connect(transport, AcpConnectConfig::default())
        .await
        .expect("connect");
    let info = conn
        .new_session(NewSessionParams::new("/workspace"))
        .await
        .expect("new_session");
    assert!(info.modes.is_none());
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn a_refused_config_option_switch_falls_back_to_set_mode_when_both_were_advertised() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        let mut both = legacy_modes("default");
        both["configOptions"] = json!([mode_option("build")]);
        handshake_with(&mut peer, both).await;
        let id = expect_request(&mut peer, "session/set_config_option").await;
        respond_method_not_found(&peer, id);
        let (id, params) = expect_request_with_params(&mut peer, "session/set_mode").await;
        assert_eq!(params["modeId"], "plan");
        respond(&peer, id, json!({}));
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    let outcome = conn
        .set_mode(sid.clone(), "plan")
        .await
        .expect("the fallback switch succeeds");
    assert_eq!(outcome.modes.surface, ModeSurface::Legacy);
    assert_eq!(outcome.modes.current.as_deref(), Some("plan"));
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn a_refused_switch_with_no_other_surface_is_an_error() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        handshake_with(&mut peer, config_option_modes("build")).await;
        let id = expect_request(&mut peer, "session/set_config_option").await;
        respond_method_not_found(&peer, id);
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    let refused = conn.set_mode(sid.clone(), "plan").await;
    assert!(
        matches!(refused, Err(AcpError::Protocol { code: -32601, .. })),
        "{refused:?}"
    );
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn a_config_option_switch_uses_set_config_option_and_is_confirmed() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        handshake_with(&mut peer, config_option_modes("build")).await;
        let (id, params) = expect_request_with_params(&mut peer, "session/set_config_option").await;
        assert_eq!(params["sessionId"], "fake-session");
        assert_eq!(params["configId"], "mode");
        assert_eq!(params["value"], "plan");
        respond(&peer, id, json!({ "configOptions": [mode_option("plan")] }));
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    let modes = conn
        .modes(&sid)
        .expect("the agent advertised a mode option");
    assert_eq!(
        modes.surface,
        ModeSurface::ConfigOption {
            config_id: "mode".to_owned()
        }
    );
    assert_eq!(modes.current.as_deref(), Some("build"));

    let outcome = conn.set_mode(sid.clone(), "plan").await.expect("set_mode");
    assert!(outcome.confirmed, "the reply carries the resulting state");
    assert_eq!(outcome.modes.current.as_deref(), Some("plan"));

    drop(conn);
    finish(agent).await;
}

/// A connection that goes on with a session an earlier connection to the same agent opened, with
/// no `session/load`, is seeded with the modes that connection learned, and switches on them as if
/// it had opened the session itself, falling back to the other surface as it would.
#[tokio::test]
async fn modes_seeded_for_a_session_another_connection_opened_take_a_switch() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        let init_id = expect_request(&mut peer, "initialize").await;
        respond(
            &peer,
            init_id,
            serde_json::to_value(InitializeResponse::new(ProtocolVersion::V1)).unwrap(),
        );
        let (id, params) = expect_request_with_params(&mut peer, "session/set_config_option").await;
        assert_eq!(params["sessionId"], "earlier-session");
        respond_method_not_found(&peer, id);
        let (id, params) = expect_request_with_params(&mut peer, "session/set_mode").await;
        assert_eq!(params["sessionId"], "earlier-session");
        assert_eq!(params["modeId"], "plan");
        respond(&peer, id, json!({}));
        while peer.rx.next().await.is_some() {}
    });
    let conn = AcpConnection::connect(transport, AcpConnectConfig::default())
        .await
        .expect("connect");
    let sid = SessionId::new("earlier-session");
    assert!(conn.modes(&sid).is_none(), "never opened here");
    let mode = |id: &str| nasiko_acp_client::AgentMode {
        id: id.to_owned(),
        name: id.to_owned(),
        description: None,
    };
    let seeded = nasiko_acp_client::SessionModes {
        current: Some("build".to_owned()),
        available: vec![mode("build"), mode("plan")],
        surface: ModeSurface::ConfigOption {
            config_id: "mode".to_owned(),
        },
    };
    conn.seed_modes(&sid, seeded.clone(), Some(ModeSurface::Legacy));
    assert_eq!(conn.modes(&sid), Some(seeded));
    assert_eq!(conn.mode_fallback(&sid), Some(ModeSurface::Legacy));

    let outcome = conn
        .set_mode(sid.clone(), "plan")
        .await
        .expect("the seeded modes take the switch");
    assert_eq!(outcome.modes.surface, ModeSurface::Legacy);
    assert_eq!(conn.modes(&sid).unwrap().current.as_deref(), Some("plan"));
    drop(conn);
    finish(agent).await;
}

/// What a relay hands a new connection before it answers `initialize` (the shim sends what it kept
/// while no client was attached, then the cached answer) is in the connection's inbox when
/// `connect` returns: a turn that goes on with a session without `session/load` reads it all
/// without waiting, before its prompt. A mode notice among it names the current mode of modes
/// seeded afterwards.
#[tokio::test]
async fn what_came_before_the_initialize_answer_is_there_when_connect_returns() {
    use futures::FutureExt;
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        let init_id = expect_request(&mut peer, "initialize").await;
        for text in ["one", "two", "three"] {
            notify_update_on(
                &peer,
                "earlier-session",
                json!({ "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": text } }),
            );
        }
        notify_update_on(
            &peer,
            "earlier-session",
            json!({ "sessionUpdate": "current_mode_update", "currentModeId": "plan" }),
        );
        respond(
            &peer,
            init_id,
            serde_json::to_value(InitializeResponse::new(ProtocolVersion::V1)).unwrap(),
        );
        while peer.rx.next().await.is_some() {}
    });
    let conn = AcpConnection::connect(transport, AcpConnectConfig::default())
        .await
        .expect("connect");
    let sid = SessionId::new("earlier-session");
    let mode = |id: &str| nasiko_acp_client::AgentMode {
        id: id.to_owned(),
        name: id.to_owned(),
        description: None,
    };
    conn.seed_modes(
        &sid,
        nasiko_acp_client::SessionModes {
            current: Some("default".to_owned()),
            available: vec![mode("default"), mode("plan")],
            surface: ModeSurface::Legacy,
        },
        None,
    );
    assert_eq!(
        conn.modes(&sid).unwrap().current.as_deref(),
        Some("plan"),
        "the notice that came first is newer than what was kept"
    );
    let mut listen = conn.listen(sid).expect("listen");
    let mut texts = Vec::new();
    while let Some(Some((
        ListenEvent::Session(SessionEvent::Root(TurnEvent::Update(update))),
        arrival,
    ))) = listen.recv_with_arrival().now_or_never()
    {
        assert_eq!(arrival, Arrival::Held);
        if let SessionUpdate::AgentMessageChunk(chunk) = *update
            && let ContentBlock::Text(text) = chunk.content
        {
            texts.push(text.text);
        }
    }
    assert_eq!(texts, ["one", "two", "three"], "all of it, without waiting");
    drop(listen);
    drop(conn);
    finish(agent).await;
}

/// The other surface an opening response advertised is there to be kept with the modes.
#[tokio::test]
async fn the_fallback_surface_of_an_opened_session_can_be_read_back() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        let mut both = legacy_modes("default");
        both["configOptions"] = json!([mode_option("build")]);
        handshake_with(&mut peer, both).await;
        while peer.rx.next().await.is_some() {}
    });
    let (conn, sid) = open(transport).await;
    assert_eq!(conn.mode_fallback(&sid), Some(ModeSurface::Legacy));
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn the_config_option_is_preferred_when_an_agent_sends_both_surfaces() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        let mut both = legacy_modes("default");
        both.as_object_mut()
            .unwrap()
            .extend(config_option_modes("build").as_object().unwrap().clone());
        handshake_with(&mut peer, both).await;
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    let modes = conn.modes(&sid).expect("modes");
    assert!(matches!(modes.surface, ModeSurface::ConfigOption { .. }));
    assert_eq!(modes.advertised_ids(), ["build", "plan"]);

    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn a_rejected_switch_is_an_error_and_leaves_the_tracked_mode_alone() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        handshake_with(&mut peer, legacy_modes("default")).await;
        let id = expect_request(&mut peer, "session/set_mode").await;
        respond_method_not_found(&peer, id);
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    match conn.set_mode(sid.clone(), "plan").await {
        Err(AcpError::Protocol { .. }) => {}
        other => panic!("expected a protocol error, got {other:?}"),
    }
    assert_eq!(
        conn.modes(&sid).unwrap().current.as_deref(),
        Some("default")
    );

    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn switching_an_agent_that_advertised_no_modes_is_invalid() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        // Anything the client sent for the switch would arrive here; nothing must. The read ends
        // when the client drops the connection.
        if peer.rx.next().await.is_some() {
            panic!("the client sent a request although the agent advertised no modes");
        }
    });

    let (conn, sid) = open(transport).await;
    assert!(conn.modes(&sid).is_none());
    match conn.set_mode(sid, "plan").await {
        Err(AcpError::InvalidParams(_)) => {}
        other => panic!("expected InvalidParams, got {other:?}"),
    }

    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn an_idle_mode_update_is_tracked_without_a_turn() {
    let (transport, mut peer) = Channel::duplex();
    let (tracked_tx, tracked_rx) = oneshot::channel::<()>();
    let agent = tokio::spawn(async move {
        handshake_with(&mut peer, legacy_modes("default")).await;
        // Sent only once the client holds the session, so it cannot race ahead of the response
        // that introduces it. No turn is running, so no one reads the update yet: the tracker must
        // take it from the notification handler.
        let _ = tracked_rx.await;
        notify_raw_update(
            &peer,
            json!({ "sessionUpdate": "current_mode_update", "currentModeId": "plan" }),
        );
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    assert_eq!(
        conn.modes(&sid).unwrap().current.as_deref(),
        Some("default")
    );
    let _ = tracked_tx.send(());
    eventually(|| conn.modes(&sid).and_then(|m| m.current).as_deref() == Some("plan")).await;

    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn a_mode_update_during_a_turn_is_tracked_and_still_streamed() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        handshake_with(&mut peer, legacy_modes("default")).await;
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        notify_raw_update(
            &peer,
            json!({ "sessionUpdate": "current_mode_update", "currentModeId": "plan" }),
        );
        respond(
            &peer,
            prompt_id,
            serde_json::to_value(PromptResponse::new(StopReason::EndTurn)).unwrap(),
        );
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    let mut turn = conn.prompt(sid.clone(), "go").expect("prompt");
    let mut streamed_mode_update = false;
    let mut changed_to = Vec::new();
    loop {
        match turn.recv().await {
            Some(TurnEvent::Update(update)) => {
                streamed_mode_update |= matches!(*update, SessionUpdate::CurrentModeUpdate(_));
            }
            Some(TurnEvent::ModeChanged { mode_id }) => {
                assert!(
                    streamed_mode_update,
                    "ModeChanged follows the update that carried it"
                );
                changed_to.push(mode_id);
            }
            Some(TurnEvent::CommandsAvailable { .. }) => {}
            Some(TurnEvent::Finished(_)) => break,
            Some(TurnEvent::Failed(e)) => panic!("turn failed: {e:?}"),
            None => panic!("stream ended without a terminal event"),
        }
    }
    assert!(
        streamed_mode_update,
        "the update must still reach the turn's stream"
    );
    assert_eq!(changed_to, ["plan"], "one ModeChanged for the switch");
    assert_eq!(conn.modes(&sid).unwrap().current.as_deref(), Some("plan"));

    drop(conn);
    finish(agent).await;
}

/// An `available_commands_update` naming `names`.
fn commands_update(names: &[&str]) -> Value {
    let commands: Vec<Value> = names
        .iter()
        .map(|name| json!({ "name": name, "description": format!("run {name}") }))
        .collect();
    json!({ "sessionUpdate": "available_commands_update", "availableCommands": commands })
}

#[tokio::test]
async fn command_lists_reach_the_turn_the_latest_idle_one_first_then_each_new_one() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        let init_id = expect_request(&mut peer, "initialize").await;
        respond(
            &peer,
            init_id,
            serde_json::to_value(InitializeResponse::new(ProtocolVersion::V1)).unwrap(),
        );
        let new_id = expect_request(&mut peer, "session/new").await;
        // Sent while no turn runs, ahead of the response so the client has both before it can
        // prompt: they wait unread, and reach the turn first, the latest list as its commands.
        notify_raw_update(&peer, commands_update(&["init"]));
        notify_raw_update(&peer, commands_update(&["init", "review"]));
        respond(
            &peer,
            new_id,
            serde_json::to_value(NewSessionResponse::new(SessionId::new("fake-session"))).unwrap(),
        );
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        notify_raw_update(&peer, commands_update(&["compact"]));
        respond(
            &peer,
            prompt_id,
            serde_json::to_value(PromptResponse::new(StopReason::EndTurn)).unwrap(),
        );
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    let mut turn = conn.prompt(sid, "go").expect("prompt");
    let mut lists: Vec<Vec<String>> = Vec::new();
    let mut streamed_update = false;
    loop {
        match turn.recv().await {
            Some(TurnEvent::Update(update)) => {
                streamed_update |= matches!(*update, SessionUpdate::AvailableCommandsUpdate(_));
            }
            Some(TurnEvent::CommandsAvailable { commands }) => {
                lists.push(commands.into_iter().map(|c| c.name).collect());
            }
            Some(TurnEvent::ModeChanged { .. }) => {}
            Some(TurnEvent::Finished(_)) => break,
            Some(TurnEvent::Failed(e)) => panic!("turn failed: {e:?}"),
            None => panic!("stream ended without a terminal event"),
        }
    }
    assert_eq!(
        lists,
        [vec!["init", "review"], vec!["compact"]],
        "the latest idle list first, then the one sent during the turn"
    );
    assert!(
        streamed_update,
        "the update that carried a list during the turn still reaches the stream"
    );

    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn a_switch_while_a_turn_is_live_is_rejected() {
    let (transport, mut peer) = Channel::duplex();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let agent = tokio::spawn(async move {
        handshake_with(&mut peer, legacy_modes("default")).await;
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        let _ = release_rx.await;
        respond(
            &peer,
            prompt_id,
            serde_json::to_value(PromptResponse::new(StopReason::EndTurn)).unwrap(),
        );
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    let mut turn = conn.prompt(sid.clone(), "go").expect("prompt");
    match conn.set_mode(sid, "plan").await {
        Err(AcpError::TurnInProgress) => {}
        other => panic!("expected TurnInProgress, got {other:?}"),
    }

    let _ = release_tx.send(());
    while let Some(event) = turn.recv().await {
        if event.is_terminal() {
            break;
        }
    }

    drop(conn);
    finish(agent).await;
}

/// Answers file and terminal requests in memory, refusing writes under `/blocked`.
struct MemoryMethods {
    written: std::sync::Mutex<Vec<(String, String)>>,
}

#[async_trait::async_trait]
impl nasiko_acp_client::ClientMethods for MemoryMethods {
    async fn read_text_file(
        &self,
        _: nasiko_acp_client::sdk::v1::schema::ReadTextFileRequest,
    ) -> Result<
        nasiko_acp_client::sdk::v1::schema::ReadTextFileResponse,
        nasiko_acp_client::sdk::Error,
    > {
        Ok(nasiko_acp_client::sdk::v1::schema::ReadTextFileResponse::new("hello"))
    }
    async fn write_text_file(
        &self,
        req: nasiko_acp_client::sdk::v1::schema::WriteTextFileRequest,
    ) -> Result<
        nasiko_acp_client::sdk::v1::schema::WriteTextFileResponse,
        nasiko_acp_client::sdk::Error,
    > {
        let path = req.path.display().to_string();
        if path.starts_with("/blocked") {
            return Err(nasiko_acp_client::sdk::Error::new(
                -32003,
                "plan mode does not allow edit",
            ));
        }
        self.written.lock().unwrap().push((path, req.content));
        Ok(nasiko_acp_client::sdk::v1::schema::WriteTextFileResponse::new())
    }
    async fn create_terminal(
        &self,
        _: nasiko_acp_client::sdk::v1::schema::CreateTerminalRequest,
    ) -> Result<
        nasiko_acp_client::sdk::v1::schema::CreateTerminalResponse,
        nasiko_acp_client::sdk::Error,
    > {
        Ok(nasiko_acp_client::sdk::v1::schema::CreateTerminalResponse::new("term_1".to_owned()))
    }
    async fn terminal_output(
        &self,
        _: nasiko_acp_client::sdk::v1::schema::TerminalOutputRequest,
    ) -> Result<
        nasiko_acp_client::sdk::v1::schema::TerminalOutputResponse,
        nasiko_acp_client::sdk::Error,
    > {
        Ok(nasiko_acp_client::sdk::v1::schema::TerminalOutputResponse::new("ok\n", false))
    }
    async fn wait_for_terminal_exit(
        &self,
        _: nasiko_acp_client::sdk::v1::schema::WaitForTerminalExitRequest,
    ) -> Result<
        nasiko_acp_client::sdk::v1::schema::WaitForTerminalExitResponse,
        nasiko_acp_client::sdk::Error,
    > {
        Ok(
            nasiko_acp_client::sdk::v1::schema::WaitForTerminalExitResponse::new(
                nasiko_acp_client::sdk::v1::schema::TerminalExitStatus::new().exit_code(0),
            ),
        )
    }
    async fn kill_terminal(
        &self,
        _: nasiko_acp_client::sdk::v1::schema::KillTerminalRequest,
    ) -> Result<
        nasiko_acp_client::sdk::v1::schema::KillTerminalResponse,
        nasiko_acp_client::sdk::Error,
    > {
        Ok(nasiko_acp_client::sdk::v1::schema::KillTerminalResponse::new())
    }
    async fn release_terminal(
        &self,
        _: nasiko_acp_client::sdk::v1::schema::ReleaseTerminalRequest,
    ) -> Result<
        nasiko_acp_client::sdk::v1::schema::ReleaseTerminalResponse,
        nasiko_acp_client::sdk::Error,
    > {
        Ok(nasiko_acp_client::sdk::v1::schema::ReleaseTerminalResponse::new())
    }
}

/// Send the client a request as the agent, and return the client's response as JSON.
async fn ask_client(peer: &mut Channel, id: i64, method: &str, params: Value) -> Value {
    let raw = RawJsonRpcMessage::request(method.to_owned(), params, RequestId::Number(id))
        .expect("request should form valid JSON-RPC");
    peer.tx
        .unbounded_send(TransportFrame::Single(raw))
        .expect("client should accept the request");
    loop {
        match peer.rx.next().await {
            Some(TransportFrame::Single(msg @ RawJsonRpcMessage::Response(_))) => {
                return serde_json::to_value(&msg).unwrap();
            }
            Some(_) => continue,
            None => panic!("client closed before answering {method}"),
        }
    }
}

#[tokio::test]
async fn file_and_terminal_requests_are_offered_and_answered_by_the_client() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        let (init_id, init) = expect_request_with_params(&mut peer, "initialize").await;
        assert_eq!(init["clientCapabilities"]["fs"]["writeTextFile"], true);
        assert_eq!(init["clientCapabilities"]["terminal"], true);
        respond(
            &peer,
            init_id,
            serde_json::to_value(InitializeResponse::new(ProtocolVersion::V1)).unwrap(),
        );
        let new_id = expect_request(&mut peer, "session/new").await;
        respond(
            &peer,
            new_id,
            serde_json::to_value(NewSessionResponse::new(SessionId::new("fake-session"))).unwrap(),
        );
        let wrote = ask_client(
            &mut peer,
            900,
            "fs/write_text_file",
            json!({"sessionId": "fake-session", "path": "/workspace/a.rs", "content": "x"}),
        )
        .await;
        assert!(wrote.get("error").is_none(), "{wrote}");
        let refused = ask_client(
            &mut peer,
            901,
            "fs/write_text_file",
            json!({"sessionId": "fake-session", "path": "/blocked/b.rs", "content": "y"}),
        )
        .await;
        assert_eq!(refused["error"]["code"], -32003, "{refused}");
        let terminal = ask_client(
            &mut peer,
            902,
            "terminal/create",
            json!({"sessionId": "fake-session", "command": "cargo", "args": ["test"]}),
        )
        .await;
        assert_eq!(terminal["result"]["terminalId"], "term_1", "{terminal}");
        let exited = ask_client(
            &mut peer,
            903,
            "terminal/wait_for_exit",
            json!({"sessionId": "fake-session", "terminalId": "term_1"}),
        )
        .await;
        assert_eq!(exited["result"]["exitCode"], 0, "{exited}");
        while peer.rx.next().await.is_some() {}
    });

    let methods = std::sync::Arc::new(MemoryMethods {
        written: std::sync::Mutex::new(Vec::new()),
    });
    let config = AcpConnectConfig {
        client_offer: nasiko_acp_client::ClientOffer {
            fs: true,
            terminal: true,
            terminal_output_meta: false,
        },
        client_methods: Some(methods.clone()),
        ..AcpConnectConfig::default()
    };
    let conn = AcpConnection::connect(transport, config)
        .await
        .expect("connect");
    let _sid = conn
        .new_session(NewSessionParams::new("/workspace"))
        .await
        .expect("new_session")
        .id;
    // Let the agent's requests round-trip before the connection drops.
    for _ in 0..50 {
        if agent.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        methods.written.lock().unwrap().as_slice(),
        [("/workspace/a.rs".to_owned(), "x".to_owned())]
    );
    drop(conn);
    finish(agent).await;
}

/// A `subagent_update` announcing `child`, as its parent sends it.
fn announces(child: &str) -> Value {
    json!({ "sessionUpdate": "subagent_update", "sessionId": child, "title": format!("{child}'s task") })
}

/// An `agent_message_chunk` saying `text`.
fn says(text: &str) -> Value {
    json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } })
}

/// Answer `initialize` and `session/new`, returning the client capabilities `initialize` offered.
async fn handshake_reporting_offer(peer: &mut Channel) -> Value {
    let (init_id, init) = expect_request_with_params(peer, "initialize").await;
    respond(
        peer,
        init_id,
        serde_json::to_value(InitializeResponse::new(ProtocolVersion::V1)).unwrap(),
    );
    let new_id = expect_request(peer, "session/new").await;
    respond(
        peer,
        new_id,
        serde_json::to_value(NewSessionResponse::new(SessionId::new("fake-session"))).unwrap(),
    );
    init["clientCapabilities"].clone()
}

/// End the turn the client prompted, with `end_turn`.
fn end_turn(peer: &Channel, prompt_id: RequestId) {
    respond(
        peer,
        prompt_id,
        serde_json::to_value(PromptResponse::new(StopReason::EndTurn)).unwrap(),
    );
}

/// A connection that offers subagents, opened on the fake agent's session.
async fn open_with_subagents(
    transport: Channel,
    permission_policy: PermissionPolicy,
) -> (AcpConnection, SessionId) {
    let config = AcpConnectConfig {
        subagents: true,
        permission_policy,
        ..AcpConnectConfig::default()
    };
    let conn = AcpConnection::connect(transport, config)
        .await
        .expect("connect");
    let sid = conn
        .new_session(NewSessionParams::new("/workspace"))
        .await
        .expect("new_session")
        .id;
    (conn, sid)
}

/// One update as a test reads it: the subagent it came from (`None` for the turn's own session),
/// and what it says or whom it announces.
type Seen = (Option<String>, String);

fn seen(from: Option<&str>, what: &str) -> Seen {
    (from.map(str::to_owned), what.to_owned())
}

fn describe(update: &SessionUpdate) -> String {
    match update {
        SessionUpdate::AgentMessageChunk(ContentChunk {
            content: ContentBlock::Text(text),
            ..
        }) => text.text.clone(),
        SessionUpdate::SubagentUpdate(announced) => format!("announces {}", announced.session_id),
        other => format!("{other:?}"),
    }
}

/// Read a turn to its end with its subagents, as the updates it streamed.
async fn read_with_subagents(turn: &mut TurnStream) -> Vec<Seen> {
    let mut read = Vec::new();
    loop {
        match turn.recv_with_subagents().await.expect("a terminal event") {
            SessionEvent::Root(TurnEvent::Update(update)) => read.push((None, describe(&update))),
            SessionEvent::Subagent { session_id, update } => {
                read.push((Some(session_id.to_string()), describe(&update)));
            }
            SessionEvent::Root(TurnEvent::Finished(_)) => return read,
            SessionEvent::Root(TurnEvent::Failed(e)) => panic!("turn failed: {e:?}"),
            SessionEvent::Root(_) | SessionEvent::AsyncTask(_) => {}
        }
    }
}

#[tokio::test]
async fn subagents_are_not_offered_by_default_and_a_childs_updates_are_dropped() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        let offered = handshake_reporting_offer(&mut peer).await;
        assert!(offered.get("subagents").is_none(), "{offered}");
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        // An agent that announces a child although none was offered: its announcement is the
        // root's own update, but the child's traffic reaches nobody.
        notify_update_on(&peer, "fake-session", announces("child"));
        notify_update_on(&peer, "child", says("from child"));
        notify_update_on(&peer, "fake-session", says("from root"));
        end_turn(&peer, prompt_id);
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    let mut turn = conn.prompt(sid, "go").expect("prompt");
    assert_eq!(
        read_with_subagents(&mut turn).await,
        [seen(None, "announces child"), seen(None, "from root")]
    );
    drop(conn);
    finish(agent).await;
}

/// A background task update as Claude Code's adapter sends it (`asyncTasks`).
fn task_update(kind: &str, id: &str, extra: Value) -> Value {
    let mut update = json!({ "sessionUpdate": kind, "asyncTaskId": id });
    if let (Some(fields), Some(more)) = (update.as_object_mut(), extra.as_object()) {
        fields.extend(more.clone());
    }
    update
}

/// What a turn reads, its task updates included, to its end.
async fn read_with_tasks(turn: &mut TurnStream) -> Vec<String> {
    let mut read = Vec::new();
    loop {
        match turn.recv_with_subagents().await.expect("a terminal event") {
            SessionEvent::AsyncTask(task) => {
                read.push(format!("{}: {:?}", task.session_id, task.update))
            }
            SessionEvent::Root(TurnEvent::Update(update)) => read.push(describe(&update)),
            SessionEvent::Root(TurnEvent::Finished(_)) => return read,
            SessionEvent::Root(TurnEvent::Failed(e)) => panic!("turn failed: {e:?}"),
            SessionEvent::Root(_) | SessionEvent::Subagent { .. } => {}
        }
    }
}

#[tokio::test]
async fn declared_task_updates_are_read_in_order_and_undeclared_ones_dropped() {
    for declared in [true, false] {
        let (transport, mut peer) = Channel::duplex();
        let agent = tokio::spawn(async move {
            let offered = handshake_reporting_offer(&mut peer).await;
            assert_eq!(
                offered["_meta"]["jetbrains"]["air"]["capabilities"],
                if declared {
                    json!(["asyncTasks"])
                } else {
                    Value::Null
                },
                "{offered}"
            );
            let prompt_id = expect_request(&mut peer, "session/prompt").await;
            notify_update_on(&peer, "fake-session", announces("child"));
            let spawned = json!({ "name": "Build", "taskType": "shell", "toolCallId": "call-1" });
            notify_update_on(
                &peer,
                "fake-session",
                task_update("async_task_spawned", "t1", spawned),
            );
            let progress = json!({ "outputFilePath": "/tmp/t1.output" });
            notify_update_on(
                &peer,
                "fake-session",
                task_update("async_task_progress", "t1", progress),
            );
            notify_update_on(&peer, "fake-session", says("between"));
            let done = json!({ "state": "completed" });
            notify_update_on(
                &peer,
                "child",
                task_update("async_task_state_update", "t2", done),
            );
            end_turn(&peer, prompt_id);
            while peer.rx.next().await.is_some() {}
        });
        let config = AcpConnectConfig {
            subagents: true,
            async_tasks: declared,
            ..AcpConnectConfig::default()
        };
        let conn = AcpConnection::connect(transport, config)
            .await
            .expect("connect");
        let sid = conn
            .new_session(NewSessionParams::new("/workspace"))
            .await
            .expect("new_session")
            .id;
        let mut turn = conn.prompt(sid, "go").expect("prompt");
        let read = read_with_tasks(&mut turn).await;
        let expected: Vec<&str> = if declared {
            vec![
                "announces child",
                r#"fake-session: Spawned { id: "t1", kind: "shell", name: "Build", description: None, tool_call_id: Some("call-1") }"#,
                "between",
                r#"child: State { id: "t2", state: "completed", tool_call_id: None }"#,
            ]
        } else {
            vec!["announces child", "between"]
        };
        assert_eq!(read, expected);
        drop(conn);
        finish(agent).await;
    }
}

#[tokio::test]
async fn offered_subagents_and_their_children_are_read_tagged_and_strangers_are_dropped() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        let offered = handshake_reporting_offer(&mut peer).await;
        assert_eq!(offered["subagents"], json!({}), "{offered}");
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        notify_update_on(&peer, "stranger", says("lost early"));
        notify_update_on(&peer, "fake-session", announces("child"));
        notify_update_on(&peer, "child", says("from child"));
        notify_update_on(&peer, "child", announces("grandchild"));
        notify_update_on(&peer, "grandchild", says("from grandchild"));
        // Announced by a session outside the turn, so it stays unknown too.
        notify_update_on(&peer, "stranger", announces("stranger-child"));
        notify_update_on(&peer, "stranger-child", says("lost late"));
        notify_update_on(&peer, "fake-session", says("from root"));
        end_turn(&peer, prompt_id);
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open_with_subagents(transport, PermissionPolicy::default()).await;
    let mut turn = conn.prompt(sid, "go").expect("prompt");
    assert_eq!(
        read_with_subagents(&mut turn).await,
        [
            seen(None, "announces child"),
            seen(Some("child"), "from child"),
            seen(Some("child"), "announces grandchild"),
            seen(Some("grandchild"), "from grandchild"),
            seen(None, "from root"),
        ]
    );
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn recv_keeps_to_the_turns_own_session_when_subagents_are_offered() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        notify_update_on(&peer, "fake-session", announces("child"));
        notify_update_on(&peer, "child", says("from child"));
        notify_update_on(&peer, "fake-session", says("from root"));
        end_turn(&peer, prompt_id);
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open_with_subagents(transport, PermissionPolicy::default()).await;
    let mut turn = conn.prompt(sid, "go").expect("prompt");
    let mut read = Vec::new();
    loop {
        match turn.recv().await.expect("a terminal event") {
            TurnEvent::Update(update) => read.push(describe(&update)),
            TurnEvent::Finished(_) => break,
            TurnEvent::Failed(e) => panic!("turn failed: {e:?}"),
            TurnEvent::ModeChanged { .. } | TurnEvent::CommandsAvailable { .. } => {}
        }
    }
    assert_eq!(read, ["announces child", "from root"]);
    drop(conn);
    finish(agent).await;
}

/// Approves every request, remembering which session asked.
struct RecordingDelegate {
    asked_by: std::sync::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl PermissionDelegate for RecordingDelegate {
    async fn decide(&self, request: &RequestPermissionRequest) -> RequestPermissionResponse {
        self.asked_by
            .lock()
            .unwrap()
            .push(request.session_id.to_string());
        select_allow_option(request)
    }
}

#[tokio::test]
async fn a_subagents_permission_request_reaches_the_delegate() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        notify_update_on(&peer, "fake-session", announces("child"));
        let answer = ask_client(
            &mut peer,
            910,
            "session/request_permission",
            json!({
                "sessionId": "child",
                "toolCall": { "toolCallId": "call-1", "title": "rm -rf build" },
                "options": [
                    { "optionId": "no", "name": "Reject", "kind": "reject_once" },
                    { "optionId": "yes", "name": "Allow", "kind": "allow_once" }
                ]
            }),
        )
        .await;
        assert_eq!(answer["result"]["outcome"]["optionId"], "yes", "{answer}");
        end_turn(&peer, prompt_id);
        while peer.rx.next().await.is_some() {}
    });

    let delegate = std::sync::Arc::new(RecordingDelegate {
        asked_by: std::sync::Mutex::new(Vec::new()),
    });
    let (conn, sid) =
        open_with_subagents(transport, PermissionPolicy::Delegate(delegate.clone())).await;
    let turn = conn.prompt(sid, "go").expect("prompt");
    turn.wait_for_stop().await.expect("the turn ends");
    assert_eq!(delegate.asked_by.lock().unwrap().as_slice(), ["child"]);
    drop(conn);
    finish(agent).await;
}

/// More subagents than one connection tracks at a time (256), announced in batches, each ending with
/// a root message the test acknowledges: the one heard of least recently is forgotten to make room.
#[tokio::test]
async fn past_the_tracked_limit_the_subagent_heard_of_least_recently_is_forgotten() {
    const ANNOUNCED: usize = 257;
    const BATCH: usize = 64;
    let (transport, mut peer) = Channel::duplex();
    let (read_tx, mut read_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        let children: Vec<String> = (0..ANNOUNCED).map(|n| format!("child-{n}")).collect();
        for batch in children.chunks(BATCH) {
            for child in batch {
                notify_update_on(&peer, "fake-session", announces(child));
                notify_update_on(&peer, child, says("working"));
            }
            notify_update_on(&peer, "fake-session", says("batch sent"));
            read_rx.recv().await.expect("the test reads each batch");
        }
        notify_update_on(&peer, "child-0", says("after being forgotten"));
        notify_update_on(
            &peer,
            &format!("child-{}", ANNOUNCED - 1),
            says("the newest"),
        );
        end_turn(&peer, prompt_id);
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open_with_subagents(transport, PermissionPolicy::default()).await;
    let mut turn = conn.prompt(sid, "go").expect("prompt");
    let mut heard_from = std::collections::BTreeSet::new();
    let mut later = Vec::new();
    loop {
        match turn.recv_with_subagents().await.expect("a terminal event") {
            SessionEvent::Subagent { session_id, update } => {
                let said = describe(&update);
                if said != "working" {
                    later.push(seen(Some(&session_id.to_string()), &said));
                }
                heard_from.insert(session_id.to_string());
            }
            SessionEvent::Root(TurnEvent::Update(update)) if describe(&update) == "batch sent" => {
                let _ = read_tx.send(());
            }
            SessionEvent::Root(TurnEvent::Finished(_)) => break,
            SessionEvent::Root(TurnEvent::Failed(e)) => panic!("turn failed: {e:?}"),
            SessionEvent::Root(_) | SessionEvent::AsyncTask(_) => {}
        }
    }
    assert_eq!(
        heard_from.len(),
        ANNOUNCED,
        "each was read while it was known"
    );
    assert_eq!(
        later,
        [seen(
            Some(&format!("child-{}", ANNOUNCED - 1)),
            "the newest"
        )],
        "the oldest made room for the newest, and is a stranger until reported on again"
    );
    drop(conn);
    finish(agent).await;
}

/// Answer `initialize` and `session/new`, handing out `session` as the session's id.
async fn handshake_as(peer: &mut Channel, session: &str) {
    let init_id = expect_request(peer, "initialize").await;
    respond(
        peer,
        init_id,
        serde_json::to_value(InitializeResponse::new(ProtocolVersion::V1)).unwrap(),
    );
    let new_id = expect_request(peer, "session/new").await;
    respond(
        peer,
        new_id,
        serde_json::to_value(NewSessionResponse::new(SessionId::new(session))).unwrap(),
    );
}

/// Answer `initialize`, then a `session/load` of `fake-session`, first replaying `replay` as the
/// session's history (root updates), as an agent restoring a session does.
async fn handshake_with_load(peer: &mut Channel, replay: &[Value]) {
    let init_id = expect_request(peer, "initialize").await;
    respond(
        peer,
        init_id,
        serde_json::to_value(InitializeResponse::new(ProtocolVersion::V1)).unwrap(),
    );
    let (load_id, params) = expect_request_with_params(peer, "session/load").await;
    assert_eq!(params["sessionId"], "fake-session");
    for update in replay {
        notify_update_on(peer, "fake-session", update.clone());
    }
    respond(peer, load_id, json!({}));
}

/// A connection offering subagents that has loaded `fake-session` (its agent answered with
/// [`handshake_with_load`]).
async fn connect_and_load(transport: Channel) -> (AcpConnection, SessionId) {
    let config = AcpConnectConfig {
        subagents: true,
        ..AcpConnectConfig::default()
    };
    let conn = AcpConnection::connect(transport, config)
        .await
        .expect("connect");
    let sid = SessionId::new("fake-session");
    conn.load_session(sid.clone(), NewSessionParams::new("/workspace"))
        .await
        .expect("load_session");
    (conn, sid)
}

/// Make the client handle every message sent before this one: it answers requests in the order
/// they arrive, after dispatching the notifications ahead of them.
async fn round_trip(peer: &mut Channel, id: i64) {
    let answer = ask_client(
        peer,
        id,
        "fs/read_text_file",
        json!({ "sessionId": "fake-session", "path": "/workspace/x" }),
    )
    .await;
    assert!(
        answer.get("error").is_some(),
        "no file methods are offered: {answer}"
    );
}

/// Wait for the client's `session/cancel` and return the session it names.
async fn expect_cancel(peer: &mut Channel) -> String {
    loop {
        match recv(peer).await {
            Incoming::Notification { method, params } if method == "session/cancel" => {
                return params["sessionId"].as_str().unwrap_or_default().to_owned();
            }
            Incoming::Notification { .. } | Incoming::Request { .. } => {}
            Incoming::Closed => panic!("client closed before cancelling"),
        }
    }
}

/// One event of a listen, as a test reads it.
async fn next_listened(listen: &mut ListenStream) -> ListenEvent {
    tokio::time::timeout(TEST_TIMEOUT, listen.recv())
        .await
        .expect("the listen went quiet")
        .expect("the listen already ended")
}

/// Read `count` updates of a listen (the root's and its subagents'), as [`read_with_subagents`]
/// reads a turn's; the events derived from them are skipped.
async fn listen_for(listen: &mut ListenStream, count: usize) -> Vec<Seen> {
    let mut read = Vec::new();
    while read.len() < count {
        match next_listened(listen).await {
            ListenEvent::Session(SessionEvent::Root(TurnEvent::Update(update))) => {
                read.push((None, describe(&update)));
            }
            ListenEvent::Session(SessionEvent::Subagent { session_id, update }) => {
                read.push((Some(session_id.to_string()), describe(&update)));
            }
            ListenEvent::Session(SessionEvent::Root(_)) => {}
            ended => panic!("the listen ended after {read:?}: {ended:?}"),
        }
    }
    read
}

/// What a turn streamed (its own updates and its subagents'), read to its end.
async fn turn_texts(turn: &mut TurnStream) -> Vec<String> {
    read_with_subagents(turn)
        .await
        .into_iter()
        .map(|(_, what)| what)
        .collect()
}

#[tokio::test]
async fn updates_after_the_prompt_is_answered_reach_a_listener_and_not_the_turn() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        notify_update_on(&peer, "fake-session", announces("child"));
        notify_update_on(&peer, "child", says("before the answer"));
        end_turn(&peer, prompt_id);
        // Sent at once, so they race the client's reading of the answer: none may join the turn.
        notify_update_on(&peer, "child", says("after one"));
        notify_update_on(&peer, "child", says("after two"));
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open_with_subagents(transport, PermissionPolicy::default()).await;
    let mut turn = conn.prompt(sid.clone(), "go").expect("prompt");
    assert_eq!(
        read_with_subagents(&mut turn).await,
        [
            seen(None, "announces child"),
            seen(Some("child"), "before the answer")
        ]
    );
    let mut listen = conn.listen(sid).expect("listen once the turn has ended");
    assert_eq!(
        listen_for(&mut listen, 2).await,
        [
            seen(Some("child"), "after one"),
            seen(Some("child"), "after two")
        ]
    );
    drop(listen);
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn a_permission_request_with_no_prompt_in_flight_is_answered_with_its_session() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        notify_update_on(&peer, "fake-session", announces("child"));
        end_turn(&peer, prompt_id);
        let answer = ask_client(
            &mut peer,
            920,
            "session/request_permission",
            json!({
                "sessionId": "child",
                "toolCall": { "toolCallId": "call-1", "title": "touch /tmp/scout.txt" },
                "options": [
                    { "optionId": "no", "name": "Reject", "kind": "reject_once" },
                    { "optionId": "yes", "name": "Allow", "kind": "allow_once" }
                ]
            }),
        )
        .await;
        assert_eq!(answer["result"]["outcome"]["optionId"], "yes", "{answer}");
        notify_update_on(&peer, "child", says("done"));
        while peer.rx.next().await.is_some() {}
    });

    let delegate = std::sync::Arc::new(RecordingDelegate {
        asked_by: std::sync::Mutex::new(Vec::new()),
    });
    let (conn, sid) =
        open_with_subagents(transport, PermissionPolicy::Delegate(delegate.clone())).await;
    conn.prompt(sid.clone(), "go")
        .expect("prompt")
        .wait_for_stop()
        .await
        .expect("the turn ends");
    // No prompt runs and no one listens: the request is answered all the same.
    eventually(|| delegate.asked_by.lock().unwrap().as_slice() == ["child"]).await;
    let mut listen = conn.listen(sid).expect("listen");
    assert_eq!(
        listen_for(&mut listen, 1).await,
        [seen(Some("child"), "done")]
    );
    drop(listen);
    drop(conn);
    finish(agent).await;
}

/// Far more than the 256 updates the client once buffered before shedding the rest.
const BACKLOG: usize = 1000;

fn numbered(n: usize) -> String {
    format!("update {n}")
}

#[tokio::test]
async fn a_thousand_updates_sent_while_no_one_reads_reach_the_next_listener_in_order() {
    let (transport, mut peer) = Channel::duplex();
    let (sent_tx, sent_rx) = oneshot::channel::<()>();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        for n in 0..BACKLOG {
            notify_update_on(&peer, "fake-session", says(&numbered(n)));
        }
        round_trip(&mut peer, 930).await;
        let _ = sent_tx.send(());
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    tokio::time::timeout(TEST_TIMEOUT, sent_rx)
        .await
        .expect("the agent sent its updates")
        .expect("sent signal dropped");
    let mut listen = conn.listen(sid).expect("listen");
    let read = listen_for(&mut listen, BACKLOG).await;
    let expected: Vec<Seen> = (0..BACKLOG).map(|n| seen(None, &numbered(n))).collect();
    assert_eq!(read, expected);
    drop(listen);
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn a_turn_read_only_after_the_agent_answered_loses_none_of_a_thousand_updates() {
    let (transport, mut peer) = Channel::duplex();
    let (sent_tx, sent_rx) = oneshot::channel::<()>();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        for n in 0..BACKLOG {
            notify_update_on(&peer, "fake-session", says(&numbered(n)));
        }
        end_turn(&peer, prompt_id);
        let _ = sent_tx.send(());
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    let mut turn = conn.prompt(sid, "go").expect("prompt");
    tokio::time::timeout(TEST_TIMEOUT, sent_rx)
        .await
        .expect("the agent answered")
        .expect("sent signal dropped");
    let expected: Vec<String> = (0..BACKLOG).map(numbered).collect();
    assert_eq!(turn_texts(&mut turn).await, expected);
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn a_prompt_during_a_listen_yields_it_and_the_turn_reads_its_subagents() {
    let (transport, mut peer) = Channel::duplex();
    let (go_tx, go_rx) = oneshot::channel::<()>();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        let first = expect_request(&mut peer, "session/prompt").await;
        notify_update_on(&peer, "fake-session", announces("child"));
        end_turn(&peer, first);
        go_rx.await.expect("the test listens");
        notify_update_on(&peer, "child", says("while listening"));
        let second = expect_request(&mut peer, "session/prompt").await;
        notify_update_on(&peer, "child", says("during the second turn"));
        end_turn(&peer, second);
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open_with_subagents(transport, PermissionPolicy::default()).await;
    let mut first = conn.prompt(sid.clone(), "launch it").expect("prompt");
    assert_eq!(
        read_with_subagents(&mut first).await,
        [seen(None, "announces child")]
    );
    let mut listen = conn.listen(sid.clone()).expect("listen");
    let _ = go_tx.send(());
    assert_eq!(
        listen_for(&mut listen, 1).await,
        [seen(Some("child"), "while listening")]
    );

    let mut second = conn
        .prompt(sid, "and now?")
        .expect("a prompt takes the connection over");
    assert!(matches!(
        next_listened(&mut listen).await,
        ListenEvent::Yielded
    ));
    assert!(listen.recv().await.is_none(), "a yielded listen has ended");
    assert_eq!(
        read_with_subagents(&mut second).await,
        [seen(Some("child"), "during the second turn")],
        "the child the listen read is the turn's too"
    );
    drop(conn);
    finish(agent).await;
}

/// The agent's side of a connection that took `fake-session` over from another one: it loads the
/// session, then, once the test says so, the child announced on the old connection reports, and
/// so does the root.
async fn agent_after_a_handover(mut peer: Channel, go: oneshot::Receiver<()>) {
    handshake_with_load(&mut peer, &[]).await;
    go.await.expect("the test listens");
    notify_update_on(&peer, "child", says("still working"));
    notify_update_on(&peer, "fake-session", says("root news"));
    while peer.rx.next().await.is_some() {}
}

#[tokio::test]
async fn a_new_connection_reads_a_child_of_the_old_one_once_adopted() {
    // The old connection, where the agent announced its child.
    let (transport, mut peer) = Channel::duplex();
    let old = tokio::spawn(async move {
        handshake(&mut peer).await;
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        notify_update_on(&peer, "fake-session", announces("child"));
        end_turn(&peer, prompt_id);
        while peer.rx.next().await.is_some() {}
    });
    let (conn, sid) = open_with_subagents(transport, PermissionPolicy::default()).await;
    let mut turn = conn.prompt(sid.clone(), "launch it").expect("prompt");
    assert_eq!(
        read_with_subagents(&mut turn).await,
        [seen(None, "announces child")]
    );
    drop(conn);
    finish(old).await;

    // A new connection that adopts the child reads it.
    let (transport, peer) = Channel::duplex();
    let (go_tx, go_rx) = oneshot::channel::<()>();
    let adopting = tokio::spawn(agent_after_a_handover(peer, go_rx));
    let (conn, sid) = connect_and_load(transport).await;
    conn.adopt_subagents(&sid, [SessionId::new("child")]);
    let mut listen = conn.listen(sid).expect("listen");
    let _ = go_tx.send(());
    assert_eq!(
        listen_for(&mut listen, 2).await,
        [
            seen(Some("child"), "still working"),
            seen(None, "root news")
        ]
    );
    drop(listen);
    drop(conn);
    finish(adopting).await;

    // One that does not adopt it takes it for a stranger.
    let (transport, peer) = Channel::duplex();
    let (go_tx, go_rx) = oneshot::channel::<()>();
    let forgetful = tokio::spawn(agent_after_a_handover(peer, go_rx));
    let (conn, sid) = connect_and_load(transport).await;
    let mut listen = conn.listen(sid).expect("listen");
    let _ = go_tx.send(());
    assert_eq!(listen_for(&mut listen, 1).await, [seen(None, "root news")]);
    drop(listen);
    drop(conn);
    finish(forgetful).await;
}

#[tokio::test]
async fn cancel_session_names_a_child_during_a_turn_during_a_listen_and_with_neither() {
    let (transport, mut peer) = Channel::duplex();
    let (done_tx, done_rx) = oneshot::channel::<()>();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        notify_update_on(&peer, "fake-session", announces("child"));
        assert_eq!(expect_cancel(&mut peer).await, "child", "during the turn");
        end_turn(&peer, prompt_id);
        assert_eq!(expect_cancel(&mut peer).await, "child", "during the listen");
        notify_update_on(&peer, "fake-session", says("cancel heard"));
        assert_eq!(expect_cancel(&mut peer).await, "child", "with neither");
        let _ = done_tx.send(());
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open_with_subagents(transport, PermissionPolicy::default()).await;
    let child = SessionId::new("child");
    let mut turn = conn.prompt(sid.clone(), "go").expect("prompt");
    match turn.recv_with_subagents().await.expect("the announcement") {
        SessionEvent::Root(TurnEvent::Update(update)) => {
            assert_eq!(describe(&update), "announces child");
        }
        other => panic!("expected the announcement, got {other:?}"),
    }
    conn.cancel_session(child.clone())
        .expect("cancel during the turn");
    turn.wait_for_stop().await.expect("the turn ends");

    let mut listen = conn.listen(sid).expect("listen");
    conn.cancel_session(child.clone())
        .expect("cancel during the listen");
    assert_eq!(
        listen_for(&mut listen, 1).await,
        [seen(None, "cancel heard")]
    );
    drop(listen);
    conn.cancel_session(child).expect("cancel with neither");
    tokio::time::timeout(TEST_TIMEOUT, done_rx)
        .await
        .expect("the agent heard every cancel")
        .expect("done signal dropped");
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn an_unprompted_root_update_reaches_a_listener_with_its_meta() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        end_turn(&peer, prompt_id);
        // The agent acting on its own, as Claude Code does when a background subagent ends.
        notify_update_on(&peer, "fake-session", says("FOLLOWUP"));
        notify_update_on(
            &peer,
            "fake-session",
            json!({
                "sessionUpdate": "usage_update", "used": 2, "size": 1000000,
                "_meta": { "_claude/origin": { "kind": "task-notification" } }
            }),
        );
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    conn.prompt(sid.clone(), "go")
        .expect("prompt")
        .wait_for_stop()
        .await
        .expect("the turn ends");
    let mut listen = conn.listen(sid).expect("listen");
    assert_eq!(listen_for(&mut listen, 1).await, [seen(None, "FOLLOWUP")]);
    match next_listened(&mut listen).await {
        ListenEvent::Session(SessionEvent::Root(TurnEvent::Update(update))) => match *update {
            SessionUpdate::UsageUpdate(usage) => {
                let meta = usage.meta.expect("the update's _meta is passed on");
                assert_eq!(meta["_claude/origin"]["kind"], "task-notification");
            }
            other => panic!("expected the usage update, got {other:?}"),
        },
        other => panic!("expected the usage update, got {other:?}"),
    }
    drop(listen);
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn a_load_replay_reaches_no_reader_but_its_command_list_does_as_held_state() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        handshake_with_load(
            &mut peer,
            &[says("an old reply"), commands_update(&["init"])],
        )
        .await;
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        notify_update_on(&peer, "fake-session", says("the new reply"));
        end_turn(&peer, prompt_id);
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = connect_and_load(transport).await;
    let mut turn = conn.prompt(sid, "go").expect("prompt");
    assert_eq!(
        turn_arrivals(&mut turn).await,
        [
            arrived("available_commands_update", Arrival::Held),
            arrived("commands init", Arrival::Held),
            arrived("the new reply", Arrival::Live),
            arrived("finished", Arrival::Live),
        ]
    );
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn root_activity_sent_while_no_one_reads_reaches_the_next_turn_first() {
    let (transport, mut peer) = Channel::duplex();
    let (sent_tx, sent_rx) = oneshot::channel::<()>();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        notify_update_on(&peer, "fake-session", says("on its own"));
        round_trip(&mut peer, 940).await;
        let _ = sent_tx.send(());
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        notify_update_on(&peer, "fake-session", says("the answer"));
        end_turn(&peer, prompt_id);
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    tokio::time::timeout(TEST_TIMEOUT, sent_rx)
        .await
        .expect("the agent spoke")
        .expect("sent signal dropped");
    let mut turn = conn.prompt(sid, "go").expect("prompt");
    assert_eq!(turn_texts(&mut turn).await, ["on its own", "the answer"]);
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn what_a_dropped_listener_did_not_read_goes_to_the_next_reader() {
    let (transport, mut peer) = Channel::duplex();
    let (sent_tx, sent_rx) = oneshot::channel::<()>();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        for text in ["a", "b", "c"] {
            notify_update_on(&peer, "fake-session", says(text));
        }
        round_trip(&mut peer, 950).await;
        let _ = sent_tx.send(());
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    tokio::time::timeout(TEST_TIMEOUT, sent_rx)
        .await
        .expect("the agent spoke")
        .expect("sent signal dropped");
    let mut first = conn.listen(sid.clone()).expect("listen");
    assert_eq!(listen_for(&mut first, 1).await, [seen(None, "a")]);
    drop(first);
    let mut second = conn.listen(sid).expect("listen again");
    assert_eq!(
        listen_for(&mut second, 2).await,
        [seen(None, "b"), seen(None, "c")]
    );
    drop(second);
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn a_listen_ends_closed_when_the_agent_goes_away() {
    let (transport, mut peer) = Channel::duplex();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        notify_update_on(&peer, "fake-session", says("last words"));
        // Returning drops the agent's end: the client reads end-of-input.
    });

    let (conn, sid) = open(transport).await;
    let mut listen = conn.listen(sid).expect("listen");
    assert_eq!(listen_for(&mut listen, 1).await, [seen(None, "last words")]);
    assert!(matches!(
        next_listened(&mut listen).await,
        ListenEvent::Closed
    ));
    assert!(listen.recv().await.is_none());
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn a_listen_is_refused_while_a_prompt_runs_and_allowed_once_it_has_ended() {
    let (transport, mut peer) = Channel::duplex();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        let _ = release_rx.await;
        end_turn(&peer, prompt_id);
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    let turn = conn.prompt(sid.clone(), "go").expect("prompt");
    assert!(matches!(
        conn.listen(sid.clone()),
        Err(AcpError::TurnInProgress)
    ));
    let _ = release_tx.send(());
    turn.wait_for_stop().await.expect("the turn ends");
    assert!(conn.listen(sid.clone()).is_ok());
    assert!(
        conn.prompt(sid, "again").is_ok(),
        "the next prompt needs no wait either"
    );
    drop(conn);
    finish(agent).await;
}

/// One frame of a recorded adapter capture (see the README beside the captures): what the
/// adapter wrote, in order.
enum Frame {
    Update { session: String, update: Value },
    Permission { params: Value },
    TurnEnd,
}

/// A recorded capture as it was written.
fn recording(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../server/tests/fixtures/adapter_captures")
        .join(name);
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).expect("a capture is JSON")
}

/// A recorded capture: its root session and its frames.
fn capture(name: &str) -> (String, Vec<Frame>) {
    let recorded = recording(name);
    let frames = recorded["frames"]
        .as_array()
        .expect("a capture has frames")
        .iter()
        .map(|frame| {
            if frame.get("turn_end").is_some() {
                Frame::TurnEnd
            } else if let Some(params) = frame.get("permission_request") {
                Frame::Permission {
                    params: params.clone(),
                }
            } else {
                Frame::Update {
                    session: frame["session_id"].as_str().expect("a session").to_owned(),
                    update: frame["update"].clone(),
                }
            }
        })
        .collect();
    let root = recorded["root_session_id"]
        .as_str()
        .expect("a root session")
        .to_owned();
    (root, frames)
}

/// Write one recorded frame to the client: an update as a notification, a permission request as a
/// request (`id`) the client must answer. `false` for the turn's end, which the caller answers.
async fn write_frame(peer: &mut Channel, frame: &Frame, id: i64) -> bool {
    match frame {
        Frame::Update { session, update } => notify_update_on(peer, session, update.clone()),
        Frame::Permission { params } => {
            let answer = ask_client(peer, id, "session/request_permission", params.clone()).await;
            assert!(
                answer["result"]["outcome"]["optionId"].is_string(),
                "{answer}"
            );
        }
        Frame::TurnEnd => return false,
    }
    true
}

/// Play a recorded turn to the client: its frames up to the turn's end, when the prompt is
/// answered. Returns the frames after it.
async fn play_turn<'a>(
    peer: &mut Channel,
    frames: &'a [Frame],
    prompt_id: RequestId,
) -> &'a [Frame] {
    for (at, frame) in frames.iter().enumerate() {
        if !write_frame(peer, frame, 1000 + at as i64).await {
            end_turn(peer, prompt_id);
            return &frames[at + 1..];
        }
    }
    panic!("the recording has no turn end");
}

/// Play what a recording has after its turn's end.
async fn play_after_turn(peer: &mut Channel, frames: &[Frame]) {
    assert!(!frames.is_empty(), "the recording goes on after the turn");
    for (at, frame) in frames.iter().enumerate() {
        assert!(
            write_frame(peer, frame, 2000 + at as i64).await,
            "one turn only"
        );
    }
}

/// The recorded frames up to the turn's end, and those after it.
fn split_at_turn_end(frames: &[Frame]) -> (&[Frame], &[Frame]) {
    let at = frames
        .iter()
        .position(|frame| matches!(frame, Frame::TurnEnd))
        .expect("the turn ended");
    (&frames[..at], &frames[at + 1..])
}

/// What a reader should read of `frames`: each update, from its session (`None` for the root),
/// by its kind.
fn expected_of(root: &str, frames: &[Frame]) -> Vec<Seen> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::Update { session, update } => Some((
                (session != root).then(|| session.clone()),
                update["sessionUpdate"].as_str().expect("a kind").to_owned(),
            )),
            Frame::Permission { .. } | Frame::TurnEnd => None,
        })
        .collect()
}

/// What a replay test heard: the updates the adapter wrote, by session (`None` for the root) and
/// kind; how many the client added (a bare `tool_call_update` giving a call the files its
/// permission request names, when the call streamed none); and the root updates' `_meta`.
#[derive(Default)]
struct Heard {
    written: Vec<Seen>,
    added_by_client: usize,
    root_meta: Vec<Value>,
}

impl Heard {
    fn hear(&mut self, session: Option<String>, update: &SessionUpdate) {
        let value = serde_json::to_value(update).expect("serializable");
        let kind = value["sessionUpdate"].as_str().expect("a kind").to_owned();
        if kind == "tool_call_update"
            && value.get("locations").is_some()
            && value.get("status").is_none()
            && value.get("_meta").is_none()
        {
            self.added_by_client += 1;
            return;
        }
        if session.is_none()
            && let Some(meta) = value.get("_meta")
        {
            self.root_meta.push(meta.clone());
        }
        self.written.push((session, kind));
    }

    /// Hear `event`; `false` when it ends the stream.
    fn hear_event(&mut self, event: SessionEvent) -> bool {
        match event {
            SessionEvent::Root(TurnEvent::Update(update)) => self.hear(None, &update),
            SessionEvent::Subagent { session_id, update } => {
                self.hear(Some(session_id.to_string()), &update);
            }
            SessionEvent::Root(TurnEvent::Failed(e)) => panic!("turn failed: {e:?}"),
            SessionEvent::Root(event) => return !event.is_terminal(),
            SessionEvent::AsyncTask(_) => {}
        }
        true
    }
}

/// Everything a turn says, to its end.
async fn hear_turn(turn: &mut TurnStream) -> Heard {
    let mut heard = Heard::default();
    while heard.hear_event(turn.recv_with_subagents().await.expect("a terminal event")) {}
    heard
}

/// A listen, until `count` updates the adapter wrote have arrived.
async fn hear_listen(listen: &mut ListenStream, count: usize) -> Heard {
    let mut heard = Heard::default();
    while heard.written.len() < count {
        match next_listened(listen).await {
            ListenEvent::Session(event) => {
                heard.hear_event(event);
            }
            ended => panic!("the listen ended after {:?}: {ended:?}", heard.written),
        }
    }
    heard
}

/// The fake agent's side of a recorded run: it opens the recording's session, plays the turn to
/// its end, waits for `between` (what the recording's client did after the turn), then plays the
/// rest.
async fn replay_recording<F>(mut peer: Channel, root: String, frames: Vec<Frame>, between: F)
where
    F: AsyncFnOnce(&mut Channel),
{
    handshake_as(&mut peer, &root).await;
    let prompt_id = expect_request(&mut peer, "session/prompt").await;
    let after = play_turn(&mut peer, &frames, prompt_id).await;
    between(&mut peer).await;
    play_after_turn(&mut peer, after).await;
    while peer.rx.next().await.is_some() {}
}

/// A permission delegate that approves everything and remembers who asked.
fn recording_delegate() -> std::sync::Arc<RecordingDelegate> {
    std::sync::Arc::new(RecordingDelegate {
        asked_by: std::sync::Mutex::new(Vec::new()),
    })
}

#[tokio::test]
async fn recorded_claude_background_subagent_is_read_by_the_turn_then_by_a_listener() {
    let (root, frames) = capture("claude-code/subagents/background.json");
    let (during, after) = split_at_turn_end(&frames);
    let (during, after) = (expected_of(&root, during), expected_of(&root, after));
    let (transport, peer) = Channel::duplex();
    let agent = tokio::spawn(replay_recording(peer, root.clone(), frames, async |_| {}));

    let delegate = recording_delegate();
    let (conn, sid) =
        open_with_subagents(transport, PermissionPolicy::Delegate(delegate.clone())).await;
    assert_eq!(sid.to_string(), root);
    let mut turn = conn
        .prompt(sid.clone(), "make the changes")
        .expect("prompt");
    let in_turn = hear_turn(&mut turn).await;
    assert_eq!(
        in_turn.written, during,
        "the turn ends at the prompt's answer"
    );
    assert_eq!(in_turn.added_by_client, 0);

    let mut listen = conn.listen(sid).expect("listen");
    let after_turn = hear_listen(&mut listen, after.len()).await;
    assert_eq!(after_turn.written, after);
    assert_eq!(
        after_turn.added_by_client, 1,
        "the Bash call streamed no files and its permission request names one"
    );
    let child = after
        .iter()
        .find_map(|(session, _)| session.clone())
        .expect("the child reports");
    assert_eq!(
        delegate.asked_by.lock().unwrap().as_slice(),
        [child.clone(), child],
        "both permission requests came from the child, after the turn"
    );
    assert!(
        after_turn
            .root_meta
            .iter()
            .any(|meta| meta["_claude/origin"]["kind"] == "task-notification"),
        "the agent's own cycle is told apart by its _meta: {:?}",
        after_turn.root_meta
    );
    drop(listen);
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn recorded_claude_background_cancel_stops_the_child_from_a_listen() {
    let (root, frames) = capture("claude-code/subagents/background_cancel.json");
    let after = expected_of(&root, split_at_turn_end(&frames).1);
    let (transport, peer) = Channel::duplex();
    let (cancelled_tx, cancelled_rx) = oneshot::channel::<String>();
    // The recording's client cancelled the child once the turn ended; the adapter answered with
    // the rest.
    let agent = tokio::spawn(replay_recording(
        peer,
        root.clone(),
        frames,
        async move |peer: &mut Channel| {
            let _ = cancelled_tx.send(expect_cancel(peer).await);
        },
    ));

    let (conn, sid) = open_with_subagents(transport, PermissionPolicy::default()).await;
    let mut turn = conn
        .prompt(sid.clone(), "make the changes")
        .expect("prompt");
    let mut child = None;
    loop {
        match turn.recv_with_subagents().await.expect("a terminal event") {
            SessionEvent::Root(TurnEvent::Update(update)) => {
                if let SessionUpdate::SubagentUpdate(announced) = *update {
                    child.get_or_insert(announced.session_id);
                }
            }
            SessionEvent::Root(TurnEvent::Finished(_)) => break,
            SessionEvent::Root(TurnEvent::Failed(e)) => panic!("turn failed: {e:?}"),
            _ => {}
        }
    }
    let child = child.expect("the turn announced its child");
    let mut listen = conn.listen(sid).expect("listen");
    conn.cancel_session(child.clone())
        .expect("cancel the child");
    assert_eq!(hear_listen(&mut listen, after.len()).await.written, after);
    assert_eq!(
        cancelled_rx.await.expect("the agent saw a cancel"),
        child.to_string()
    );
    drop(listen);
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn recorded_codex_subagent_working_past_the_turn_is_read_by_a_listener() {
    let (root, frames) = capture("codex/subagents/spawn_agent.json");
    let (during, after) = split_at_turn_end(&frames);
    let (during, after) = (expected_of(&root, during), expected_of(&root, after));
    let (transport, peer) = Channel::duplex();
    let agent = tokio::spawn(replay_recording(peer, root.clone(), frames, async |_| {}));

    let delegate = recording_delegate();
    let (conn, sid) =
        open_with_subagents(transport, PermissionPolicy::Delegate(delegate.clone())).await;
    let mut turn = conn
        .prompt(sid.clone(), "make the changes")
        .expect("prompt");
    assert_eq!(hear_turn(&mut turn).await.written, during);
    let mut listen = conn.listen(sid).expect("listen");
    assert_eq!(hear_listen(&mut listen, after.len()).await.written, after);
    let asked = delegate.asked_by.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert!(
        asked[0].starts_with(&format!("{root}:subagent:")),
        "Codex names a child after its root: {asked:?}"
    );
    drop(listen);
    drop(conn);
    finish(agent).await;
}

/// The fake agent's side of a recorded steer: it advertises steering as the adapter did, plays the
/// turn, takes the client's `_session/steering` where the adapter answered it, and answers the
/// prompt as the adapter did.
async fn replay_steer(mut peer: Channel, recorded: Value) {
    let init_id = expect_request(&mut peer, "initialize").await;
    let mut init = serde_json::to_value(InitializeResponse::new(ProtocolVersion::V1)).unwrap();
    init["_meta"] = recorded["initialize"]["_meta"].clone();
    respond(&peer, init_id, init);
    let new_id = expect_request(&mut peer, "session/new").await;
    let root = &recorded["root_session_id"];
    respond(&peer, new_id, json!({ "sessionId": root }));
    let prompt_id = expect_request(&mut peer, "session/prompt").await;
    let sent = &recorded["client_sent"][0]["message"];
    for frame in recorded["frames"].as_array().expect("frames") {
        let Some(response) = frame.get("response") else {
            let session = frame["session_id"].as_str().expect("a session");
            notify_update_on(&peer, session, frame["update"].clone());
            continue;
        };
        if response["id"] == sent["id"] {
            let (id, params) = expect_request_with_params(&mut peer, "_session/steering").await;
            assert_eq!(
                (&params["sessionId"], &params["prompt"]),
                (root, &sent["params"]["prompt"])
            );
            assert_eq!(
                params["_meta"]["steering"]["idleBehavior"],
                "promptRequired"
            );
            respond(&peer, id, response["result"].clone());
        } else {
            respond(&peer, prompt_id.clone(), response["result"].clone());
        }
    }
    while peer.rx.next().await.is_some() {}
}

/// Claude Code's adapter, recorded: it advertises steering, takes a steer sent while the turn runs
/// (`injected`), and answers the turn's prompt once, at its end, with the steered work in it.
#[tokio::test]
async fn recorded_claude_steer_is_injected_and_the_prompt_is_answered_once_at_the_end() {
    let recorded = recording("claude-code/steer/steering_request_mid_turn.json");
    let sent = recorded["client_sent"][0].clone();
    let (transport, peer) = Channel::duplex();
    let agent = tokio::spawn(replay_steer(peer, recorded));

    let (conn, sid) = open(transport).await;
    assert!(conn.capabilities().steering);
    let mut turn = conn.prompt(sid.clone(), "STEER-ONE").expect("prompt");
    let mut said = Vec::new();
    let stop = loop {
        if Some(said.len() as u64) == sent["frames_before"].as_u64() {
            let text = sent["message"]["params"]["prompt"][0]["text"].as_str();
            let outcome = conn.steer(&sid, text.expect("a text")).await;
            assert_eq!(outcome.expect("answered"), SteerOutcome::Injected);
        }
        match tokio::time::timeout(TEST_TIMEOUT, turn.recv()).await {
            Ok(Some(TurnEvent::Update(update))) => said.push(summary(&update)),
            Ok(Some(TurnEvent::Finished(stop))) => break stop,
            other => panic!("unexpected {other:?} after {said:?}"),
        }
    };
    assert_eq!(stop, StopReason::EndTurn);
    // A turn reads up to its prompt's answer: the one answer came after the steered work.
    assert!(
        said.iter().any(|t| t.contains("STEER-TWO seen")),
        "{said:?}"
    );
    drop(conn);
    finish(agent).await;
}

/// An event as an arrival test reads it, and when its update came.
type Arrived = (String, Arrival);

fn arrived(what: &str, arrival: Arrival) -> Arrived {
    (what.to_owned(), arrival)
}

/// What an update says, short: a message's text, a subagent report's child and state, or its kind.
fn summary(update: &SessionUpdate) -> String {
    let value = serde_json::to_value(update).expect("serializable");
    match value["sessionUpdate"].as_str().expect("a kind") {
        "agent_message_chunk" => value["content"]["text"].as_str().unwrap_or("").to_owned(),
        "subagent_update" => format!(
            "reports {} {}",
            value["sessionId"].as_str().unwrap_or(""),
            value["state"]["state"].as_str().unwrap_or("-")
        ),
        kind => kind.to_owned(),
    }
}

/// `event` as an arrival test reads it.
fn summary_of(event: &SessionEvent) -> String {
    match event {
        SessionEvent::Root(TurnEvent::Update(update)) => summary(update),
        SessionEvent::Subagent { session_id, update } => {
            format!("{session_id}: {}", summary(update))
        }
        SessionEvent::AsyncTask(task) => format!("{}: task {:?}", task.session_id, task.update),
        SessionEvent::Root(TurnEvent::CommandsAvailable { commands }) => format!(
            "commands {}",
            commands
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
                .join(",")
        ),
        SessionEvent::Root(TurnEvent::ModeChanged { mode_id }) => format!("mode {mode_id}"),
        SessionEvent::Root(TurnEvent::Finished(_)) => "finished".to_owned(),
        SessionEvent::Root(TurnEvent::Failed(e)) => panic!("turn failed: {e:?}"),
    }
}

/// A turn read to its end, with when each event came.
async fn turn_arrivals(turn: &mut TurnStream) -> Vec<Arrived> {
    let mut read = Vec::new();
    loop {
        let (event, arrival) = tokio::time::timeout(TEST_TIMEOUT, turn.recv_with_arrival())
            .await
            .expect("the turn went quiet")
            .expect("a terminal event");
        read.push((summary_of(&event), arrival));
        if matches!(event, SessionEvent::Root(ref e) if e.is_terminal()) {
            return read;
        }
    }
}

/// `count` events of a listen, with when each came.
async fn listen_arrivals(listen: &mut ListenStream, count: usize) -> Vec<Arrived> {
    let mut read = Vec::new();
    while read.len() < count {
        match tokio::time::timeout(TEST_TIMEOUT, listen.recv_with_arrival())
            .await
            .expect("the listen went quiet")
            .expect("the listen already ended")
        {
            (ListenEvent::Session(event), arrival) => read.push((summary_of(&event), arrival)),
            (ended, _) => panic!("the listen ended after {read:?}: {ended:?}"),
        }
    }
    read
}

#[tokio::test]
async fn held_updates_are_marked_held_for_a_turn_and_for_a_listener() {
    let (transport, mut peer) = Channel::duplex();
    let (sent_tx, sent_rx) = oneshot::channel::<()>();
    let (after_tx, after_rx) = oneshot::channel::<()>();
    let (listening_tx, listening_rx) = oneshot::channel::<()>();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        notify_update_on(&peer, "fake-session", says("while no one read"));
        round_trip(&mut peer, 960).await;
        let _ = sent_tx.send(());
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        notify_update_on(&peer, "fake-session", says("the turn's own"));
        end_turn(&peer, prompt_id);
        notify_update_on(&peer, "fake-session", says("after the turn"));
        round_trip(&mut peer, 961).await;
        let _ = after_tx.send(());
        listening_rx.await.expect("the test listens");
        notify_update_on(&peer, "fake-session", says("while listening"));
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    sent_rx.await.expect("the agent spoke");
    let mut turn = conn.prompt(sid.clone(), "go").expect("prompt");
    assert_eq!(
        turn_arrivals(&mut turn).await,
        [
            arrived("while no one read", Arrival::Held),
            arrived("the turn's own", Arrival::Live),
            arrived("finished", Arrival::Live),
        ]
    );
    after_rx.await.expect("the agent spoke again");
    let mut listen = conn.listen(sid).expect("listen");
    assert_eq!(
        listen_arrivals(&mut listen, 1).await,
        [arrived("after the turn", Arrival::Held)]
    );
    let _ = listening_tx.send(());
    assert_eq!(
        listen_arrivals(&mut listen, 1).await,
        [arrived("while listening", Arrival::Live)]
    );
    drop(listen);
    drop(conn);
    finish(agent).await;
}

/// A connection offering subagents with `request_timeout`, on the fake agent's session.
async fn open_waiting(transport: Channel, request_timeout: Duration) -> (AcpConnection, SessionId) {
    let config = AcpConnectConfig {
        subagents: true,
        request_timeout,
        ..AcpConnectConfig::default()
    };
    let conn = AcpConnection::connect(transport, config)
        .await
        .expect("connect");
    let sid = conn
        .new_session(NewSessionParams::new("/workspace"))
        .await
        .expect("new_session")
        .id;
    (conn, sid)
}

/// A `subagent_update` reporting `child` idle, its turn ended.
fn reports_idle(child: &str) -> Value {
    json!({
        "sessionUpdate": "subagent_update", "sessionId": child,
        "state": { "state": "idle", "stopReason": "end_turn" }
    })
}

/// Expect the client's `session/load` of `fake-session`; its request id.
async fn expect_load(peer: &mut Channel) -> RequestId {
    let (load_id, params) = expect_request_with_params(peer, "session/load").await;
    assert_eq!(params["sessionId"], "fake-session");
    load_id
}

#[tokio::test]
async fn during_a_load_a_known_subagents_traffic_is_live_and_reports_on_it_come_after_as_held_state()
 {
    let (transport, mut peer) = Channel::duplex();
    let (listening_tx, listening_rx) = oneshot::channel::<()>();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        let prompt_id = expect_request(&mut peer, "session/prompt").await;
        notify_update_on(&peer, "fake-session", announces("kid"));
        end_turn(&peer, prompt_id);
        listening_rx.await.expect("the test listens");
        let load_id = expect_load(&mut peer).await;
        // History, as a load replays it, with the live subagent's work among it.
        notify_update_on(&peer, "fake-session", says("an old reply"));
        notify_update_on(&peer, "kid", says("live during the load"));
        notify_update_on(&peer, "fake-session", reports_idle("kid"));
        // The agent acting on its own while it is loaded: no different on the wire from history.
        notify_update_on(&peer, "fake-session", says("FOLLOWUP during the load"));
        respond(&peer, load_id, json!({}));
        notify_update_on(&peer, "fake-session", says("after the load"));
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open_with_subagents(transport, PermissionPolicy::default()).await;
    conn.prompt(sid.clone(), "launch it")
        .expect("prompt")
        .wait_for_stop()
        .await
        .expect("the turn ends");
    let mut listen = conn.listen(sid.clone()).expect("listen");
    let _ = listening_tx.send(());
    conn.load_session(sid, NewSessionParams::new("/workspace"))
        .await
        .expect("load_session");
    assert_eq!(
        listen_arrivals(&mut listen, 3).await,
        [
            arrived("kid: live during the load", Arrival::Live),
            arrived("reports kid idle", Arrival::Held),
            arrived("after the load", Arrival::Live),
        ],
        "the root's own text in the load is taken for history, the live one too"
    );
    drop(listen);
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn a_subagent_first_announced_in_a_replay_is_history_until_the_load_is_answered() {
    let (transport, mut peer) = Channel::duplex();
    let (loaded_tx, loaded_rx) = oneshot::channel::<()>();
    let agent = tokio::spawn(async move {
        handshake_with_load(&mut peer, &[]).await;
        let load_id = expect_load(&mut peer).await;
        notify_update_on(&peer, "fake-session", announces("historic"));
        notify_update_on(&peer, "historic", says("old work"));
        notify_update_on(&peer, "fake-session", reports_idle("historic"));
        respond(&peer, load_id, json!({}));
        loaded_rx.await.expect("the test loaded");
        notify_update_on(&peer, "historic", says("given more work"));
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = connect_and_load(transport).await;
    // A second load on the same connection: the one whose replay names the subagent.
    conn.load_session(sid.clone(), NewSessionParams::new("/workspace"))
        .await
        .expect("load_session");
    let mut listen = conn.listen(sid).expect("listen");
    let _ = loaded_tx.send(());
    assert_eq!(
        listen_arrivals(&mut listen, 2).await,
        [
            arrived("reports historic idle", Arrival::Held),
            arrived("historic: given more work", Arrival::Live),
        ],
        "its replayed work is not delivered, its last report is, and it is known from then on"
    );
    drop(listen);
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn a_load_that_times_out_ends_its_replay_and_what_follows_is_live() {
    let (transport, mut peer) = Channel::duplex();
    let (timed_out_tx, timed_out_rx) = oneshot::channel::<()>();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        let load_id = expect_load(&mut peer).await;
        notify_update_on(&peer, "fake-session", says("an old reply"));
        timed_out_rx.await.expect("the client gave up");
        notify_update_on(&peer, "fake-session", says("after the timeout"));
        // The answer comes too late to matter.
        respond(&peer, load_id, json!({}));
        notify_update_on(&peer, "fake-session", says("after the late answer"));
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open_waiting(transport, Duration::from_millis(200)).await;
    match conn
        .load_session(sid.clone(), NewSessionParams::new("/workspace"))
        .await
    {
        Err(AcpError::Timeout(_)) => {}
        other => panic!("expected the load to time out, got {other:?}"),
    }
    let mut listen = conn.listen(sid).expect("listen");
    let _ = timed_out_tx.send(());
    assert_eq!(
        listen_arrivals(&mut listen, 2).await,
        [
            arrived("after the timeout", Arrival::Live),
            arrived("after the late answer", Arrival::Live),
        ]
    );
    drop(listen);
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn a_listen_recv_dropped_mid_wait_by_a_select_loses_nothing() {
    const SENT: usize = 200;
    let (transport, mut peer) = Channel::duplex();
    let (go_tx, go_rx) = oneshot::channel::<()>();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        go_rx.await.expect("the test listens");
        for n in 0..SENT {
            notify_update_on(&peer, "fake-session", says(&numbered(n)));
            // Pauses long enough for the reader's wait to be dropped while it is pending.
            if n % 25 == 0 {
                tokio::time::sleep(Duration::from_millis(3)).await;
            }
        }
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    let mut listen = conn.listen(sid).expect("listen");
    tokio::select! {
        event = listen.recv() => panic!("nothing was sent yet: {event:?}"),
        () = tokio::time::sleep(Duration::from_millis(20)) => {}
    }
    let _ = go_tx.send(());
    let mut read = Vec::new();
    let mut dropped_waits = 0;
    let deadline = tokio::time::Instant::now() + TEST_TIMEOUT;
    while read.len() < SENT {
        assert!(tokio::time::Instant::now() < deadline, "read {read:?}");
        tokio::select! {
            event = listen.recv() => match event {
                Some(ListenEvent::Session(SessionEvent::Root(TurnEvent::Update(update)))) => {
                    read.push(describe(&update));
                }
                other => panic!("unexpected {other:?}"),
            },
            () = tokio::time::sleep(Duration::from_millis(1)) => dropped_waits += 1,
        }
    }
    let expected: Vec<String> = (0..SENT).map(numbered).collect();
    assert_eq!(read, expected);
    assert!(dropped_waits > 0, "some waits were dropped mid-way");
    drop(listen);
    drop(conn);
    finish(agent).await;
}

#[tokio::test]
async fn a_command_list_a_dropped_listener_never_read_goes_to_the_next_reader() {
    let (transport, mut peer) = Channel::duplex();
    let (listening_tx, listening_rx) = oneshot::channel::<()>();
    let agent = tokio::spawn(async move {
        handshake(&mut peer).await;
        listening_rx.await.expect("the test listens");
        notify_raw_update(&peer, commands_update(&["review"]));
        while peer.rx.next().await.is_some() {}
    });

    let (conn, sid) = open(transport).await;
    let mut first = conn.listen(sid.clone()).expect("listen");
    let _ = listening_tx.send(());
    assert_eq!(
        listen_arrivals(&mut first, 1).await,
        [arrived("available_commands_update", Arrival::Live)],
        "the update is read; the command list it carries is not, yet"
    );
    drop(first);
    let mut second = conn.listen(sid).expect("listen again");
    assert_eq!(
        listen_arrivals(&mut second, 1).await,
        [arrived("commands review", Arrival::Held)]
    );
    drop(second);
    drop(conn);
    finish(agent).await;
}
