//! ACP agent front-end: serves one connection (stdio or any transport).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, ContentBlock, InitializeRequest, InitializeResponse,
    McpCapabilities, McpServer, NewSessionRequest, NewSessionResponse, PromptRequest,
    PromptResponse, SessionNotification, StopReason,
};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use agent_client_protocol::{Agent, Client};

use tokio_util::sync::CancellationToken;

use crate::a2a_store::{MAX_TURNS_PER_CONTEXT, Turn, prompt_with_history};
use crate::acp_map::{AcpMapper, AcpStep};
use crate::config::HarnessConfig;

/// Per-session MCP gateway `(url, bearer token)` passed by the client in `session/new`.
type Gateways = Arc<Mutex<HashMap<String, (String, String)>>>;

/// First HTTP MCP server with an `Authorization: Bearer` header, as `(url, token)`.
pub fn gateway_from_servers(servers: &[McpServer]) -> Option<(String, String)> {
    servers.iter().find_map(|s| match s {
        McpServer::Http(h) => h.headers.iter().find_map(|hd| {
            if !hd.name.eq_ignore_ascii_case("authorization") {
                return None;
            }
            let tok = hd.value.strip_prefix("Bearer ")?.trim();
            (!tok.is_empty()).then(|| (h.url.clone(), tok.to_string()))
        }),
        _ => None,
    })
}

/// Per-session completed turns, replayed into the next prompt.
type Histories = Arc<Mutex<HashMap<String, Vec<Turn>>>>;

/// Append a completed turn to `id`, keeping the newest `MAX_TURNS_PER_CONTEXT`.
pub fn record_turn(map: &mut HashMap<String, Vec<Turn>>, id: &str, turn: Turn) {
    let h = map.entry(id.to_string()).or_default();
    h.push(turn);
    if h.len() > MAX_TURNS_PER_CONTEXT {
        let drop = h.len() - MAX_TURNS_PER_CONTEXT;
        h.drain(..drop);
    }
}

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
    history: Vec<Turn>,
    histories: Histories,
    gateway: Option<(String, String)>,
    cx: ConnectionTo<Client>,
) -> Result<StopReason, agent_client_protocol::Error> {
    let text = prompt_text(&req.prompt);
    let prompt = prompt_with_history(&history, &text);
    // Client-passed gateway wins; else fall back to MCP_GATEWAY_URL / MCP_GATEWAY_TOKEN.
    let gw = match gateway {
        Some((url, token)) => Some(nasiko_harness_tools::Gateway::new(url, token, None)),
        None => nasiko_harness_tools::Gateway::from_env(None),
    };
    // Dropped when the caller's select! picks cancel: that aborts the run.
    let mut run = crate::runner::run_prompt_with_gateway(&cfg, &root, &prompt, None, gw)
        .await
        .map_err(|e| agent_client_protocol::Error::internal_error().data(e.to_string()))?;
    let mut mapper = AcpMapper::default();
    let mut reply = String::new();
    while let Some(ev) = run.rx.recv().await {
        if let nasiko_react_agent::OrchestratorEvent::Content { content } = &ev {
            reply.push_str(content);
        }
        match mapper.map(&ev) {
            AcpStep::Update(u) => {
                cx.send_notification(SessionNotification::new(req.session_id.clone(), *u))?
            }
            AcpStep::Done => break,
            AcpStep::Error(m) => return Err(agent_client_protocol::Error::internal_error().data(m)),
            AcpStep::Skip => {}
        }
    }
    record_turn(
        &mut histories.lock().unwrap(),
        req.session_id.0.as_ref(),
        Turn {
            user: text,
            agent: reply,
        },
    );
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
    let histories: Histories = Arc::default();
    let gateways: Gateways = Arc::default();
    let g_new = gateways.clone();
    let g_prompt = gateways.clone();
    Agent
        .v1()
        .on_receive_request(
            async |req: InitializeRequest,
                   responder: Responder<InitializeResponse>,
                   _cx: ConnectionTo<Client>| {
                responder.respond(
                    InitializeResponse::new(req.protocol_version).agent_capabilities(
                        AgentCapabilities::default()
                            .mcp_capabilities(McpCapabilities::default().http(true)),
                    ),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: NewSessionRequest,
                        responder: Responder<NewSessionResponse>,
                        _cx: ConnectionTo<Client>| {
                let id = uuid::Uuid::new_v4().to_string();
                if let Some(gw) = gateway_from_servers(&req.mcp_servers) {
                    g_new.lock().unwrap().insert(id.clone(), gw);
                }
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
                let hist = histories.clone();
                let past = hist
                    .lock()
                    .unwrap()
                    .get(req.session_id.0.as_ref())
                    .cloned()
                    .unwrap_or_default();
                let gw = g_prompt
                    .lock()
                    .unwrap()
                    .get(req.session_id.0.as_ref())
                    .cloned();
                cx.spawn(async move {
                    let result = tokio::select! {
                        _ = token.cancelled() => Ok(StopReason::Cancelled),
                        r = run_prompt(cfg, root, req, past, hist, gw, cx2) => r,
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
    fn gateway_taken_from_http_server_bearer() {
        use agent_client_protocol::v1::schema::{HttpHeader, McpServerHttp};
        let s = McpServer::Http(
            McpServerHttp::new("nasiko-gateway", "http://gw/mcp")
                .headers(vec![HttpHeader::new("Authorization", "Bearer tok")]),
        );
        assert_eq!(
            gateway_from_servers(&[s]),
            Some(("http://gw/mcp".into(), "tok".into()))
        );
        let none = McpServer::Http(McpServerHttp::new("x", "http://x"));
        assert_eq!(gateway_from_servers(&[none]), None);
    }

    #[test]
    fn history_is_per_session_and_bounded() {
        let mut m = HashMap::new();
        for n in 0..MAX_TURNS_PER_CONTEXT + 2 {
            record_turn(
                &mut m,
                "s",
                Turn {
                    user: format!("u{n}"),
                    agent: format!("a{n}"),
                },
            );
        }
        let h = &m["s"];
        assert_eq!(h.len(), MAX_TURNS_PER_CONTEXT);
        assert_eq!(h[0].user, "u2");
        assert!(!m.contains_key("other"));
    }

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
