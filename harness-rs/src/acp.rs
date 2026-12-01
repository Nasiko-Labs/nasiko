//! ACP agent front-end: serves one connection (stdio or any transport).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use agent_client_protocol::schema::v1::{
    AgentCapabilities, CancelNotification, ContentBlock, InitializeRequest, InitializeResponse,
    NewSessionRequest, NewSessionResponse, PromptRequest, PromptResponse, SessionNotification,
    StopReason,
};
use agent_client_protocol::{Agent, Client, ConnectionTo, Responder};

use tokio_util::sync::CancellationToken;

use crate::acp_map::{AcpMapper, AcpStep};
use crate::config::HarnessConfig;

/// Per-session workspace root and the cancel token of the in-flight prompt.
type Sessions = Arc<Mutex<HashMap<String, (PathBuf, CancellationToken)>>>;

/// Install a fresh token for a new prompt in `id`; returns its root and token.
pub fn begin_prompt(
    map: &mut HashMap<String, (PathBuf, CancellationToken)>,
    id: &str,
) -> Option<(PathBuf, CancellationToken)> {
    let e = map.get_mut(id)?;
    e.1 = CancellationToken::new();
    Some((e.0.clone(), e.1.clone()))
}

/// Cancel the in-flight prompt of `id`; false for an unknown session.
pub fn cancel_session(map: &HashMap<String, (PathBuf, CancellationToken)>, id: &str) -> bool {
    map.get(id).map(|e| e.1.cancel()).is_some()
}

fn prompt_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn run_prompt(
    cfg: HarnessConfig,
    root: PathBuf,
    req: PromptRequest,
    cx: ConnectionTo<Client>,
) -> Result<StopReason, agent_client_protocol::Error> {
    let text = prompt_text(&req.prompt);
    let mut rx = crate::runner::run_prompt(&cfg, &root, &text, None)
        .await
        .map_err(|e| agent_client_protocol::Error::internal_error().data(e.to_string()))?;
    let mut mapper = AcpMapper::default();
    while let Some(ev) = rx.recv().await {
        match mapper.map(&ev) {
            AcpStep::Update(u) => {
                cx.send_notification(SessionNotification::new(req.session_id.clone(), *u))?
            }
            AcpStep::Done => break,
            AcpStep::Error(m) => return Err(agent_client_protocol::Error::internal_error().data(m)),
            AcpStep::Skip => {}
        }
    }
    Ok(StopReason::EndTurn)
}

/// Serve ACP over `transport` until the peer disconnects.
pub async fn serve<T>(cfg: HarnessConfig, transport: T) -> anyhow::Result<()>
where
    T: agent_client_protocol::ConnectTo<Agent> + 'static,
{
    let sessions: Sessions = Arc::default();
    let s_new = sessions.clone();
    let s_prompt = sessions.clone();
    let s_cancel = sessions.clone();
    Agent
        .builder()
        .on_receive_request(
            async |req: InitializeRequest,
                   responder: Responder<InitializeResponse>,
                   _cx: ConnectionTo<Client>| {
                responder.respond(
                    InitializeResponse::new(req.protocol_version)
                        .agent_capabilities(AgentCapabilities::default()),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: NewSessionRequest,
                        responder: Responder<NewSessionResponse>,
                        _cx: ConnectionTo<Client>| {
                let id = uuid::Uuid::new_v4().to_string();
                s_new
                    .lock()
                    .unwrap()
                    .insert(id.clone(), (req.cwd.clone(), CancellationToken::new()));
                responder.respond(NewSessionResponse::new(id))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: PromptRequest,
                        responder: Responder<PromptResponse>,
                        cx: ConnectionTo<Client>| {
                let found = begin_prompt(&mut s_prompt.lock().unwrap(), req.session_id.0.as_ref());
                let Some((root, token)) = found else {
                    return responder.respond_with_error(
                        agent_client_protocol::Error::invalid_params().data("unknown session"),
                    );
                };
                let cfg = cfg.clone();
                let cx2 = cx.clone();
                cx.spawn(async move {
                    let result = tokio::select! {
                        _ = token.cancelled() => Ok(StopReason::Cancelled),
                        r = run_prompt(cfg, root, req, cx2) => r,
                    };
                    match result {
                        Ok(stop) => responder.respond(PromptResponse::new(stop)),
                        Err(_) if token.is_cancelled() => {
                            responder.respond(PromptResponse::new(StopReason::Cancelled))
                        }
                        Err(e) => responder.respond_with_error(e),
                    }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |n: CancelNotification, _cx: ConnectionTo<Client>| {
                let found = cancel_session(&s_cancel.lock().unwrap(), n.session_id.0.as_ref());
                tracing::info!(session = %n.session_id.0, found, "cancel requested");
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(transport)
        .await
        .map_err(|e| anyhow::anyhow!("acp connection: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_hits_only_current_prompt_token() {
        let mut m = HashMap::new();
        m.insert(
            "s".to_string(),
            (PathBuf::from("/w"), CancellationToken::new()),
        );
        let (_, first) = begin_prompt(&mut m, "s").unwrap();
        assert!(cancel_session(&m, "s"));
        assert!(first.is_cancelled());
        let (root, second) = begin_prompt(&mut m, "s").unwrap();
        assert_eq!(root, PathBuf::from("/w"));
        assert!(!second.is_cancelled());
        assert!(!cancel_session(&m, "x"));
        assert!(begin_prompt(&mut m, "x").is_none());
    }
}
