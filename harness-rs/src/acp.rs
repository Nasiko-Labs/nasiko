//! ACP agent front-end: serves one connection (stdio or any transport).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use agent_client_protocol::schema::v1::{
    AgentCapabilities, CancelNotification, ContentBlock, InitializeRequest, InitializeResponse, NewSessionRequest,
    NewSessionResponse, PromptRequest, PromptResponse, SessionNotification, StopReason,
};
use agent_client_protocol::{Agent, Client, ConnectionTo, Responder};

use crate::acp_map::{AcpMapper, AcpStep};
use crate::config::HarnessConfig;

type Sessions = Arc<Mutex<HashMap<String, PathBuf>>>;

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
    let mut rx = crate::runner::run_prompt(&cfg, &root, &text)
        .await
        .map_err(|e| agent_client_protocol::Error::internal_error().data(e.to_string()))?;
    let mut mapper = AcpMapper::default();
    while let Some(ev) = rx.recv().await {
        match mapper.map(&ev) {
            AcpStep::Update(u) => cx.send_notification(SessionNotification::new(req.session_id.clone(), *u))?,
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
    Agent
        .builder()
        .on_receive_request(
            async |req: InitializeRequest, responder: Responder<InitializeResponse>, _cx: ConnectionTo<Client>| {
                responder.respond(
                    InitializeResponse::new(req.protocol_version).agent_capabilities(AgentCapabilities::default()),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: NewSessionRequest, responder: Responder<NewSessionResponse>, _cx: ConnectionTo<Client>| {
                let id = uuid::Uuid::new_v4().to_string();
                s_new.lock().unwrap().insert(id.clone(), req.cwd.clone());
                responder.respond(NewSessionResponse::new(id))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: PromptRequest, responder: Responder<PromptResponse>, cx: ConnectionTo<Client>| {
                let root = s_prompt.lock().unwrap().get(req.session_id.0.as_ref()).cloned();
                let Some(root) = root else {
                    return responder.respond_with_error(
                        agent_client_protocol::Error::invalid_params().data("unknown session"),
                    );
                };
                let cfg = cfg.clone();
                let cx2 = cx.clone();
                cx.spawn(async move {
                    let cancel = responder.cancellation();
                    match cancel.run_until_cancelled(run_prompt(cfg, root, req, cx2)).await {
                        Ok(stop) => responder.respond(PromptResponse::new(stop)),
                        Err(e) if cancel.is_cancelled() => {
                            let _ = e;
                            responder.respond(PromptResponse::new(StopReason::Cancelled))
                        }
                        Err(e) => responder.respond_with_error(e),
                    }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async |n: CancelNotification, _cx: ConnectionTo<Client>| {
                tracing::info!(session = %n.session_id.0, "cancel requested");
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(transport)
        .await
        .map_err(|e| anyhow::anyhow!("acp connection: {e}"))
}
