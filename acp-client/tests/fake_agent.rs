//! Hermetic end-to-end tests against an in-process fake ACP agent (NAS-836
//! review #15). No real binary, no network: the "agent" is the far end of an
//! in-process [`Channel`] pair, driven by hand as raw JSON-RPC so each test can
//! script exactly the handshake and turn behaviour it needs.
//!
//! Covers the client-loop guarantees the review called out:
//! - a full turn streams updates and finishes (ACP-1),
//! - a second `prompt` during a live turn is rejected (one active turn, #9),
//! - `cancel` reaches the agent *mid-turn* (#1),
//! - a version mismatch degrades to `Incompatible`, not a hang (ACP-2/15).
//!
//! The handshake-timeout guarantee has its own test in `handshake_timeout.rs`.

use std::time::Duration;

use futures::StreamExt;
use nasiko_acp_client::sdk::schema::ProtocolVersion;
use nasiko_acp_client::sdk::schema::v1::{
    ContentBlock, ContentChunk, InitializeResponse, NewSessionResponse, PromptResponse, RequestId,
    SessionId, SessionNotification, SessionUpdate, StopReason, TextContent,
};
use nasiko_acp_client::sdk::{Channel, RawJsonRpcMessage, TransportFrame};
use nasiko_acp_client::{
    AcpConnectConfig, AcpConnection, AcpError, ModeSurface, NewSessionParams, TurnEvent,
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
            }
        }
        Some(TransportFrame::Single(_)) => panic!("agent received an unexpected response message"),
        Some(TransportFrame::Batch(_)) => panic!("agent received an unexpected batch"),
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
        Incoming::Notification { method: got } => {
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
    let raw = RawJsonRpcMessage::notification(
        "session/update".to_owned(),
        json!({ "sessionId": "fake-session", "update": update }),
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
            Some(TurnEvent::ModeChanged { .. }) => {}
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
                Incoming::Notification { method } if method == "session/cancel" => {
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
        // that introduces it. No turn is running, so the pre-turn drain would discard this from
        // the event stream: the tracker must take it from the notification handler.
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
        _: nasiko_acp_client::sdk::schema::v1::ReadTextFileRequest,
    ) -> Result<
        nasiko_acp_client::sdk::schema::v1::ReadTextFileResponse,
        nasiko_acp_client::sdk::Error,
    > {
        Ok(nasiko_acp_client::sdk::schema::v1::ReadTextFileResponse::new("hello"))
    }
    async fn write_text_file(
        &self,
        req: nasiko_acp_client::sdk::schema::v1::WriteTextFileRequest,
    ) -> Result<
        nasiko_acp_client::sdk::schema::v1::WriteTextFileResponse,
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
        Ok(nasiko_acp_client::sdk::schema::v1::WriteTextFileResponse::new())
    }
    async fn create_terminal(
        &self,
        _: nasiko_acp_client::sdk::schema::v1::CreateTerminalRequest,
    ) -> Result<
        nasiko_acp_client::sdk::schema::v1::CreateTerminalResponse,
        nasiko_acp_client::sdk::Error,
    > {
        Ok(nasiko_acp_client::sdk::schema::v1::CreateTerminalResponse::new("term_1".to_owned()))
    }
    async fn terminal_output(
        &self,
        _: nasiko_acp_client::sdk::schema::v1::TerminalOutputRequest,
    ) -> Result<
        nasiko_acp_client::sdk::schema::v1::TerminalOutputResponse,
        nasiko_acp_client::sdk::Error,
    > {
        Ok(nasiko_acp_client::sdk::schema::v1::TerminalOutputResponse::new("ok\n", false))
    }
    async fn wait_for_terminal_exit(
        &self,
        _: nasiko_acp_client::sdk::schema::v1::WaitForTerminalExitRequest,
    ) -> Result<
        nasiko_acp_client::sdk::schema::v1::WaitForTerminalExitResponse,
        nasiko_acp_client::sdk::Error,
    > {
        Ok(
            nasiko_acp_client::sdk::schema::v1::WaitForTerminalExitResponse::new(
                nasiko_acp_client::sdk::schema::v1::TerminalExitStatus::new().exit_code(0),
            ),
        )
    }
    async fn kill_terminal(
        &self,
        _: nasiko_acp_client::sdk::schema::v1::KillTerminalRequest,
    ) -> Result<
        nasiko_acp_client::sdk::schema::v1::KillTerminalResponse,
        nasiko_acp_client::sdk::Error,
    > {
        Ok(nasiko_acp_client::sdk::schema::v1::KillTerminalResponse::new())
    }
    async fn release_terminal(
        &self,
        _: nasiko_acp_client::sdk::schema::v1::ReleaseTerminalRequest,
    ) -> Result<
        nasiko_acp_client::sdk::schema::v1::ReleaseTerminalResponse,
        nasiko_acp_client::sdk::Error,
    > {
        Ok(nasiko_acp_client::sdk::schema::v1::ReleaseTerminalResponse::new())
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
