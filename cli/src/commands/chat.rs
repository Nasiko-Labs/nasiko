use std::io::{BufRead, Write as _};

use anyhow::{Context, Result, bail};

use crate::commands::tui::session::{self as cp};
use crate::config;
use crate::session_store;
use nasiko_utils::term as status;

/// Client budget for one chat turn. Must stay above the server's own agent-call
/// timeout (`AGENT_CALL_TIMEOUT_SECS`, 600s): a client that gives up first turns
/// an answer the server did produce into a CLI error.
const CHAT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(660);

/// Live status line shown while the CLI waits on the backend. Re-settable:
/// each `set` clears the previous line first, so event output printed between
/// states never collides with an animation frame. Also tracks whether a
/// sub-agent's inline reply line is open, so it can be closed with a newline
/// before any other output prints.
struct Spinner {
    handle: Option<status::StatusHandle>,
    sub_open: bool,
    /// Whether the current agent call already streamed its reply inline —
    /// the result line then shrinks to a checkmark instead of repeating it.
    sub_streamed: bool,
    /// When the current agent call started, for the completion timing.
    call_started: Option<std::time::Instant>,
    /// Set whenever streamed answer text was printed to stdout without a
    /// trailing newline. The next status/progress line (stderr) checks this
    /// first so it never glues onto the end of the streamed text.
    stdout_dirty: bool,
    /// Whether the final answer's `❯ assistant` label has already been
    /// printed this turn — the label goes out once, right before the first
    /// piece of real reply text, never before status/progress chatter.
    reply_started: bool,
    /// A harness session's tool calls so far, so each shows once and later changes show as changes
    /// (`crate::tool_calls`).
    tool_calls: crate::tool_calls::ToolCalls,
}

impl Spinner {
    fn new() -> Self {
        Spinner {
            handle: None,
            sub_open: false,
            sub_streamed: false,
            call_started: None,
            stdout_dirty: false,
            reply_started: false,
            tool_calls: crate::tool_calls::ToolCalls::default(),
        }
    }

    /// Prints the `❯ assistant` label once, right before the first piece of
    /// the model's actual answer — call immediately before printing reply
    /// text, never before progress/status output, so the real answer is
    /// visually set apart from everything leading up to it.
    fn begin_reply(&mut self) {
        if !self.reply_started {
            self.reply_started = true;
            print!("\x1b[1;32m❯ assistant\x1b[0m ");
            std::io::stdout().flush().ok();
        }
    }

    /// Replace the status line with a new message (clears the old one first).
    fn set(&mut self, msg: impl Into<String>) {
        self.handle = None;
        self.handle = Some(status::start_status(msg));
    }

    /// Clear the status line (e.g. while streamed text is being printed).
    fn pause(&mut self) {
        self.handle = None;
    }

    /// End an in-progress sub-agent reply line, if one is open.
    fn close_sub(&mut self) {
        if self.sub_open {
            eprintln!("\x1b[0m");
            self.sub_open = false;
        }
    }

    /// Emit a newline to stdout if streamed answer text is still mid-line.
    /// Call this right before printing a new stderr status/progress line —
    /// NOT from `pause()`/`close_sub()`, which also run between consecutive
    /// chunks of the *same* streamed answer and must never break those apart.
    fn break_stdout(&mut self) {
        if self.stdout_dirty {
            println!();
            self.stdout_dirty = false;
        }
    }
}

/// Prior turns of a resumed CP session. Sessions themselves are owned by the
/// server: the agent proxy / orchestrator mint a `ses_*` id on the first
/// message and echo it back as the A2A `contextId` — the CLI never creates
/// one, it only reuses an id (from `--session-id` or a previous turn's echo).
fn fetch_cp_history(endpoint: &str, session_id: &str) -> Vec<cp::CpMessage> {
    let Some((base_url, token)) = cp::cp_credentials(endpoint) else {
        return Vec::new();
    };
    cp::fetch_cp_messages(&base_url, &token, session_id).unwrap_or_default()
}

/// Print a session's prior turns before resuming it, in the same visual
/// language as a live turn (`❯ you` / plain agent text), so continuing a
/// session reads as a pickup rather than starting cold.
fn print_history(history: &[cp::CpMessage]) {
    if history.is_empty() {
        return;
    }
    for msg in history {
        match msg.role.as_str() {
            "user" => println!("\x1b[1;36m❯ you\x1b[0m {}", msg.content),
            _ => println!("{}\n", msg.content),
        }
    }
    println!("\x1b[2m· resumed above — continuing below ·\x1b[0m\n");
}

/// Chat with an A2A agent (one-shot or interactive).
///
/// The URL is used as-is. The caller is responsible for providing the full endpoint:
/// - CP orchestrator: http://localhost:8080/api/orchestrator/a2a
/// - CP agent proxy:  http://localhost:8080/api/agents/{id}{transport_path}
///   (as printed by `nasiko ps` — the path comes from the agent's card)
/// - Direct agent:    http://localhost:10010/
///
/// `target_label` is what the user typed (agent name/id, or "" for the
/// orchestrator) — used verbatim in the resume hint so it can be copy-pasted.
/// Human label for an agent's `workload_kind`, or `None` for a raw URL /
/// orchestrator target (nothing to label).
fn agent_kind_label(kind: Option<&str>) -> Option<&'static str> {
    match kind {
        Some("acp_coding_agent") => Some("ACP coding agent"),
        Some("mcp_connector") => Some("MCP connector"),
        Some("agent") => Some("agent"),
        _ => None,
    }
}

pub fn chat(
    url: &str,
    message: Option<&str>,
    session_id: Option<&str>,
    new_session: bool,
    target_label: &str,
    agent_kind: Option<&str>,
    resume_flag: &str,
) -> Result<()> {
    use std::io::IsTerminal;

    let endpoint = url.trim_end_matches('/').to_string();
    let is_cp = cp::cp_credentials(&endpoint).is_some();
    // Direct-agent chats (not routed through a CP orchestrator/proxy, which
    // already carries its own correct full path) don't all answer at the
    // bare host:port — e.g. the Go `a2a-go` SDK mounts its handler at
    // `/a2a`, not `/`. Read the agent's own card to find the right path
    // instead of assuming root.
    let endpoint = if is_cp {
        endpoint
    } else {
        let (_, rpc_path) = fetch_agent_card(&endpoint);
        format!("{endpoint}{rpc_path}")
    };
    // Which conversation this chat belongs to:
    //   --session-id X  → switch to that conversation,
    //   --new           → start a fresh one (the server mints it),
    //   neither         → continue the *current* conversation remembered for this
    //                     endpoint, so successive `nasiko chat <agent> "..."` calls
    //                     stay in one conversation without repeating --session-id.
    // The chosen id is persisted below as the new current conversation.
    let mut session: Option<String> = match session_id {
        Some(sid) => Some(sid.to_string()),
        None if is_cp && !new_session => session_store::current(&endpoint),
        None => None,
    };
    let history = match session.as_deref() {
        Some(sid) if is_cp => fetch_cp_history(&endpoint, sid),
        _ => Vec::new(),
    };

    // At a terminal, a message argument is just the first turn of a
    // conversation — answer it and keep the session open. Piped/scripted
    // invocations (non-TTY) stay strictly one-shot.
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();

    // Always surface the agent's kind so a coding agent is never mistaken for a
    // normal one (and vice-versa). Printed once, above the reply/header.
    if let Some(label) = agent_kind_label(agent_kind) {
        println!("\x1b[2m{target_label} · {label}\x1b[0m");
    }

    if let Some(msg) = message {
        print_history(&history);
        if let Some(sid) = send_message(&endpoint, msg, session.as_deref())? {
            session = Some(sid);
        }
        remember_session(&endpoint, is_cp, session.as_deref());
        println!();
        if !interactive {
            print_resume_hint(is_cp, session.as_deref(), target_label, resume_flag);
            return Ok(());
        }
        println!();
    } else {
        let session_note = session
            .as_ref()
            .map(|sid| format!(" \x1b[2m· session {sid}\x1b[0m"))
            .unwrap_or_default();
        println!("\x1b[1mnasiko chat\x1b[0m \x1b[2m·\x1b[0m {endpoint}{session_note}");
        println!("\x1b[2mtype /quit to exit\x1b[0m\n");
        print_history(&history);
    }

    // Ctrl-C breaks the loop and leaves gracefully instead of erroring out.
    while let Ok(input) = status::read_text_line("\x1b[1;36m❯ you\x1b[0m") {
        if input.trim().is_empty() {
            continue;
        }
        if input.trim() == "/quit" || input.trim() == "/exit" {
            break;
        }
        println!();
        match send_message(&endpoint, &input, session.as_deref()) {
            Ok(sid) => {
                if let Some(sid) = sid {
                    session = Some(sid);
                }
                remember_session(&endpoint, is_cp, session.as_deref());
                println!("\n");
            }
            Err(e) => eprintln!("  \x1b[31merror:\x1b[0m {e}\n"),
        }
    }
    print_resume_hint(is_cp, session.as_deref(), target_label, resume_flag);
    Ok(())
}

/// Persist `session` as the current conversation for `endpoint`, so the next
/// `nasiko chat` for this agent continues it without `--session-id`. Only for CP
/// endpoints (the server owns those sessions); best-effort (see [`session_store`]).
fn remember_session(endpoint: &str, is_cp: bool, session: Option<&str>) {
    if is_cp && let Some(sid) = session {
        session_store::set_current(endpoint, sid);
    }
}

/// Tell the user which session this chat belongs to and how to pick it back
/// up. Goes to stderr so piped/scripted stdout stays clean. Only meaningful
/// for CP endpoints — the server is what stores and resumes sessions.
fn print_resume_hint(is_cp: bool, session: Option<&str>, target_label: &str, resume_flag: &str) {
    let Some(sid) = session.filter(|_| is_cp) else {
        return;
    };
    let target = if target_label.is_empty() {
        String::new()
    } else {
        format!("{target_label} ")
    };
    eprintln!(
        "\x1b[2msession: {sid} — continue with: nasiko chat {target}{resume_flag} {sid}\x1b[0m"
    );
}

/// Send an A2A streaming request and handle the response. Returns the session
/// id this turn belongs to: the one passed in, or — on a first turn — the id
/// the server minted and echoed back as the response's `contextId`.
fn send_message(endpoint: &str, text: &str, session_id: Option<&str>) -> Result<Option<String>> {
    // A first turn arrives with no session yet — minted here, client-side, rather than left
    // `None` and delegated to the server: this same logical message can trigger *multiple*
    // separate HTTP attempts below (the method/role retry loop, for an agent that rejects the
    // first one), and the server mints a brand-new `ses_...` on any request that arrives with no
    // `contextId` — so leaving this `None` across retries silently created two unrelated
    // `chat_sessions` rows for one message (confirmed live: 30ms apart, same agent). Whichever
    // attempt the agent actually processes ends up on a different session than the one further
    // HITL resumes/retries key off, so a tool-approval retry can never match the original ask and
    // re-asks forever — not fixable server-side, since by the time the server sees the *second*
    // attempt it has no way to know it's a retry of the same logical message, not a genuinely new
    // one. Minting one id up front and reusing it on every attempt (including retries) closes
    // that gap: the server's own `INSERT ... ON CONFLICT (session_id) DO NOTHING` makes every
    // attempt but the first a no-op against the same row.
    let effective_session_id = session_id.map_or_else(
        || format!("ses_{}", uuid::Uuid::new_v4().simple()),
        String::from,
    );
    let session_id = Some(effective_session_id.as_str());
    // Agents in this repo disagree on the streaming method name depending on
    // which `a2a-sdk` version they're pinned to: newer ones accept the
    // gRPC-style `SendStreamingMessage` (confirmed against a real deployed
    // `oss/agents/translator` build), older ones only the spec-standard
    // `message/stream`. Try the spec name first — `send_with_method` below
    // retries with the other on a JSON-RPC "method not found".
    let build_body = |method: &str, role: &str, session_id: Option<&str>| {
        let mut body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": uuid::Uuid::new_v4().to_string(),
            "method": method,
            "params": {
                "message": {
                    "messageId": uuid::Uuid::new_v4().to_string(),
                    "role": role,
                    "parts": [{"text": text}]
                }
            }
        });
        if let Some(sid) = session_id {
            body["params"]["message"]["contextId"] = serde_json::Value::String(sid.to_string());
            body["params"]["metadata"] = serde_json::json!({ "session_id": sid });
        }
        body
    };
    // A known session rides as the A2A contextId; a first turn sends none and
    // the server (agent proxy / orchestrator) mints and echoes one. The
    // metadata field additionally names the session explicitly so the server
    // loads prior turns as conversation history (it also falls back to
    // contextId, but metadata is the documented contract the web UI uses).
    let http = ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .timeout_global(Some(CHAT_TIMEOUT))
            .http_status_as_error(false)
            .build(),
    );

    // Attach auth token if endpoint matches the active cluster
    let token = config::active_token().ok().flatten().filter(|_| {
        config::active_url()
            .ok()
            .map(|u| endpoint.starts_with(&u))
            .unwrap_or(false)
    });

    // Catch a locally-detectable expired token before making the request —
    // the server would only answer with an opaque 401.
    if let Some(ref t) = token
        && config::token_expired(t) == Some(true)
    {
        bail!("session expired — run: nasiko auth login");
    }

    // Generate W3C traceparent for flow tracking
    let trace_id = uuid::Uuid::new_v4().to_string().replace('-', "");
    let span_id = &trace_id[..16];
    let traceparent = format!("00-{trace_id}-{span_id}-01");

    let send_once = |body: &serde_json::Value| -> Result<ureq::http::Response<ureq::Body>> {
        let mut req = http
            .post(endpoint)
            .header("Content-Type", "application/json")
            .header("A2A-Version", nasiko_types::a2a::A2A_VERSION_HEADER_VALUE)
            .header("traceparent", &traceparent);
        if let Some(ref t) = token {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        req.send_json(body).context("failed to reach A2A endpoint")
    };

    let check_http_error = |resp: &mut ureq::http::Response<ureq::Body>| -> Result<()> {
        if resp.status().as_u16() < 400 {
            return Ok(());
        }
        let err_body = resp.body_mut().read_to_string().unwrap_or_default();
        let msg = serde_json::from_str::<serde_json::Value>(&err_body)
            .ok()
            .and_then(|v| {
                v.pointer("/error/message")
                    .and_then(|m| m.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or(err_body);
        let msg = if msg.trim().is_empty() {
            "(empty response body)".to_string()
        } else {
            msg
        };
        let hint = if resp.status().as_u16() == 401 {
            "\nhint: your session may have expired — run: nasiko auth login"
        } else {
            ""
        };
        bail!(
            "HTTP {} from {}: {}{}",
            resp.status().as_u16(),
            endpoint,
            msg,
            hint
        );
    };

    let mut spin = Spinner::new();
    spin.set("connecting");
    let mut method = "message/stream";
    let mut role = "ROLE_USER";
    let mut resp = send_once(&build_body(method, role, session_id))?;
    check_http_error(&mut resp)?;

    let mut content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    // A JSON-RPC-level rejection (method not found, a role-enum casing
    // mismatch, or streaming outright unsupported) always arrives as a plain
    // JSON body — the server never upgrades to a stream for a request it
    // rejects outright — so it's safe to read it here and retry with the
    // other convention before falling into the streaming/non-streaming
    // response handling below. These SDK disagreements are independent and
    // can compound, so this loops rather than checking once.
    let mut resp_json: Option<serde_json::Value> = None;
    for _ in 0..4 {
        if content_type.contains("text/event-stream") {
            break;
        }
        let parsed: serde_json::Value = resp
            .body_mut()
            .read_json()
            .context("invalid JSON response")?;
        let error = parsed.get("error");
        let is_streaming_method = method == "message/stream" || method == "SendStreamingMessage";
        let retry_method = method == "message/stream"
            && error.and_then(|e| e.get("code")).and_then(|c| c.as_i64()) == Some(-32601);
        let retry_role = role == "ROLE_USER" && error.is_some_and(is_role_casing_error);
        let retry_streaming =
            is_streaming_method && error.is_some_and(is_streaming_unsupported_error);
        if !retry_method && !retry_role && !retry_streaming {
            resp_json = Some(parsed);
            break;
        }
        if retry_streaming {
            method = if method == "SendStreamingMessage" {
                "SendMessage"
            } else {
                "message/send"
            };
        } else if retry_method {
            method = "SendStreamingMessage";
        }
        if retry_role {
            role = "user";
        }
        resp = send_once(&build_body(method, role, session_id))?;
        check_http_error(&mut resp)?;
        content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
    }

    let observed_session = if content_type.contains("text/event-stream") {
        spin.set("thinking");
        let (_agent_text, observed) = handle_sse_stream(resp, &mut spin, endpoint)?;
        observed
    } else {
        spin.set("thinking");
        let resp_json = match resp_json {
            Some(v) => v,
            None => resp
                .body_mut()
                .read_json()
                .context("invalid JSON response")?,
        };
        spin.pause();

        let result = resp_json.get("result").unwrap_or(&resp_json);
        if let Some(t) = nasiko_types::a2a::extract_text(result) {
            print!("{t}");
            std::io::stdout().flush().ok();
        } else if let Some(err) = resp_json.get("error") {
            bail!("A2A error: {}", err);
        } else {
            bail!("unexpected response: {}", resp_json);
        }
        event_context_id(result)
    };

    Ok(session_id.map(str::to_string).or(observed_session))
}

/// The session id a response event carries, across the A2A response shapes
/// (task-wrapped, status/artifact update events, bare message replies).
fn event_context_id(result: &serde_json::Value) -> Option<String> {
    [
        "/contextId",
        "/task/contextId",
        "/statusUpdate/contextId",
        "/artifactUpdate/contextId",
        "/message/contextId",
    ]
    .iter()
    .find_map(|p| result.pointer(p).and_then(|v| v.as_str()))
    .filter(|s| !s.is_empty())
    .map(str::to_string)
}

/// Parse SSE stream, render events to the terminal, and return the full agent text.
/// The spinner animates whenever the stream is quiet; every print pauses it
/// first so output never collides with an animation frame. `endpoint` is
/// needed only to reconnect after a HITL pause is resolved mid-stream (same
/// URL the turn was sent to — see `reconnect_after_hitl`).
fn handle_sse_stream(
    resp: ureq::http::Response<ureq::Body>,
    spin: &mut Spinner,
    endpoint: &str,
) -> Result<(String, Option<String>)> {
    let (_parts, body) = resp.into_parts();
    let buf = std::io::BufReader::new(body.into_reader());
    let mut collected = String::new();
    // Reply text not yet printed — held back rather than printed per chunk so a
    // markdown link split across two SSE chunks still gets linkified correctly;
    // flushed (and turned into real terminal hyperlinks) at the points below.
    let mut unprinted = String::new();
    let mut observed_session: Option<String> = None;

    for line in buf.lines() {
        let line = line.context("reading SSE stream")?;
        let data = match line.strip_prefix("data:") {
            Some(d) => d.trim(),
            None => continue,
        };
        if data.is_empty() {
            continue;
        }

        let event: serde_json::Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(_) => continue,
        };

        // v1.0 JSONRPC SSE: {"jsonrpc":"2.0","result":{"statusUpdate":...}} or {"result":{"artifactUpdate":...}}
        // Also supports top-level {"statusUpdate":...} for REST/proto format
        let result = event.get("result").unwrap_or(&event);

        if observed_session.is_none() {
            observed_session = event_context_id(result);
        }

        let mut is_terminal = false;

        if let Some(task) = result.get("task") {
            // A "task" event with terminal state means we're done (non-streaming response).
            // Otherwise it's the initial task submission — keep reading.
            let state = task
                .pointer("/status/state")
                .and_then(|s| s.as_str())
                .unwrap_or("");
            if matches!(
                state,
                "TASK_STATE_COMPLETED" | "TASK_STATE_FAILED" | "TASK_STATE_CANCELED"
            ) {
                spin.pause();
                spin.close_sub();
                match handle_task_result(task) {
                    Some(t) => {
                        collected.push_str(&t);
                        unprinted.push_str(&t);
                    }
                    // Failed/canceled with no extractable text — say so
                    // explicitly rather than silently falling through to
                    // the interactive prompt as if nothing happened.
                    None if state != "TASK_STATE_COMPLETED" => {
                        status::print_error(&format!("agent task {state} (no details provided)"));
                    }
                    None => {}
                }
                is_terminal = true;
            }
        } else if let Some(err) = event.get("error") {
            // Top-level JSON-RPC error (e.g. an A2A protocol-version mismatch)
            // delivered over the SSE stream itself, not wrapped in a task —
            // without this branch it matches nothing above and the loop just
            // keeps waiting for a next line that may never come.
            spin.pause();
            spin.close_sub();
            bail!("A2A error: {err}");
        } else if let Some(status_update) = result.get("statusUpdate") {
            if let Some(pause) = extract_status_hitl_pause(status_update) {
                spin.pause();
                spin.close_sub();
                spin.break_stdout();
                flush_reply(spin, &mut unprinted);
                crate::hitl::prompt_and_resolve_hitl(&pause)?;
                spin.set("resuming");
                if pause.is_coding_agent_permission() {
                    // The turn went on in this stream, which may bring the next request.
                    continue;
                }
                let resumed = reconnect_after_hitl(endpoint, &pause.id)?;
                let (resumed_text, resumed_session) = handle_sse_stream(resumed, spin, endpoint)?;
                collected.push_str(&resumed_text);
                if observed_session.is_none() {
                    observed_session = resumed_session;
                }
                is_terminal = true;
            } else {
                handle_status_update(status_update, spin);
                is_terminal = is_terminal_state(status_update);
            }
        } else if result.get("message").is_some() {
            // Bare message reply (e.g. a2a-go SDK agents): terminal, the
            // message text is the full answer.
            spin.pause();
            spin.close_sub();
            if let Some(t) = nasiko_types::a2a::extract_text(result) {
                collected.push_str(&t);
                unprinted.push_str(&t);
            }
            is_terminal = true;
        } else if let Some(artifact_update) = result.get("artifactUpdate") {
            // Answer text is flowing — held back until a flush point (see
            // `unprinted`'s doc comment) rather than printed as it arrives.
            spin.pause();
            spin.close_sub();
            if let Some(t) = handle_artifact_update(artifact_update) {
                collected.push_str(&t);
                unprinted.push_str(&t);
            }
        } else if let Some(kind) = result.get("kind").and_then(|k| k.as_str()) {
            match kind {
                "artifact-update" => {
                    spin.pause();
                    spin.close_sub();
                    if let Some(t) = handle_artifact_update(result) {
                        collected.push_str(&t);
                        unprinted.push_str(&t);
                    }
                }
                "status-update" => {
                    spin.pause();
                    handle_status_update_jsonrpc(result);
                    is_terminal = is_terminal_state(result);
                }
                _ => {}
            }
        }

        if is_terminal {
            break;
        }
    }

    spin.pause();
    spin.close_sub();
    flush_reply(spin, &mut unprinted);
    Ok((collected, observed_session))
}

/// Prints whatever reply text has accumulated since the last flush, with
/// markdown links turned into real terminal hyperlinks (`linkify_markdown_links`).
/// Held back rather than printed per-chunk — see `unprinted`'s doc comment in
/// `handle_sse_stream` — so this is the only place reply text actually reaches
/// the terminal.
fn flush_reply(spin: &mut Spinner, unprinted: &mut String) {
    use std::io::IsTerminal;

    if unprinted.is_empty() {
        return;
    }
    spin.begin_reply();
    // Piped/redirected stdout (`nasiko chat ... | tee log`) or `NO_COLOR` still gets the bare
    // link text — no reason to leave raw `[]()` markdown punctuation in a log file — just without
    // the OSC 8/color escapes a plain consumer has no use for.
    let hyperlink = std::io::stdout().is_terminal() && status::use_color();
    print!("{}", linkify_markdown_links(unprinted, hyperlink));
    std::io::stdout().flush().ok();
    spin.stdout_dirty = true;
    unprinted.clear();
}

/// Converts markdown-style `[label](url)` links into OSC 8 terminal hyperlinks when `hyperlink`
/// is true — a blue, underlined, clickable label in terminals that support it (all mainstream
/// ones do: iTerm2, Terminal.app, Windows Terminal, VS Code, Kitty, Alacritty, WezTerm, GNOME
/// Terminal...). `hyperlink` is false for piped/redirected stdout or `NO_COLOR`
/// (`flush_reply`'s caller decides which), where the OSC 8/color escapes have no business
/// appearing — in that case only the bare `label` is emitted. Either way the raw `[]()` syntax is
/// removed, so a non-hyperlink consumer at worst sees plain link text instead of markdown
/// punctuation.
fn linkify_markdown_links(text: &str, hyperlink: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        let Some(close_offset) = rest[open + 1..].find(']') else {
            break;
        };
        let close = open + 1 + close_offset;
        let after_bracket = close + 1;
        if let Some(paren_offset) = rest[after_bracket..]
            .starts_with('(')
            .then(|| rest[after_bracket + 1..].find(')'))
            .flatten()
        {
            let paren_close = after_bracket + 1 + paren_offset;
            let label = &rest[open + 1..close];
            let url = &rest[after_bracket + 1..paren_close];
            out.push_str(&rest[..open]);
            if hyperlink {
                out.push_str(&format!(
                    "\x1b]8;;{url}\x1b\\\x1b[34;4m{label}\x1b[0m\x1b]8;;\x1b\\"
                ));
            } else {
                out.push_str(label);
            }
            rest = &rest[paren_close + 1..];
        } else {
            // Not a real link (no matching "(...)") — keep the literal "["
            // and resume scanning right after it, not from the "]", since a
            // real link could immediately follow a stray "[".
            out.push_str(&rest[..open + 1]);
            rest = &rest[open + 1..];
        }
    }
    out.push_str(rest);
    out
}

/// Finds the `"type":"hitl"` data part on a `statusUpdate` event, if any.
/// The preceding `TASK_STATE_INPUT_REQUIRED`/`AUTH_REQUIRED` status (a
/// separate SSE event) carries no id and is otherwise ignored — this frame
/// has everything needed to prompt and resolve.
fn extract_status_hitl_pause(status_update: &serde_json::Value) -> Option<crate::hitl::HitlPause> {
    let parts = status_update
        .pointer("/status/message/parts")
        .and_then(|p| p.as_array())?;
    parts.iter().find_map(|part| {
        let data = part.get("data")?;
        if data.get("type").and_then(|t| t.as_str()) != Some("hitl") {
            return None;
        }
        Some(crate::hitl::HitlPause {
            id: data.get("id")?.as_str()?.to_string(),
            kind: data
                .get("kind")?
                .as_str()
                .unwrap_or("input_required")
                .to_string(),
            question: data
                .get("question")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
            agent: data
                .get("agent")
                .and_then(|a| a.as_str())
                .map(str::to_string),
        })
    })
}

/// Reconnects to the orchestrator's SSE stream after a HITL pause was
/// answered, via `metadata.reconnect_after_hitl_id` (the same mechanism
/// `oss/server/tests/hitl_reconnect.rs` exercises). Always targets
/// `/api/orchestrator/a2a` on the active cluster — resolving a pause reconnects
/// through the orchestrator regardless of which endpoint the turn was
/// originally sent to, since that already works for `agent_proxy`-origin rows
/// too, not just the orchestrator's own, so `nasiko chat -a` reconnects the
/// same way `nasiko chat` does rather than re-POSTing to the single agent's
/// own `/api/agents/{id}/...` endpoint.
/// The server itself, not an externally-implemented agent, so unlike
/// `send_message`'s SDK-quirk retry dance, this always accepts
/// `message/stream` + `ROLE_USER` directly.
fn reconnect_after_hitl(endpoint: &str, hitl_id: &str) -> Result<ureq::http::Response<ureq::Body>> {
    let (base_url, token) = cp::cp_credentials(endpoint)
        .context("cannot reconnect after HITL resolution: not a control-plane endpoint")?;
    let orchestrator_url = format!("{base_url}/api/orchestrator/a2a");

    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": uuid::Uuid::new_v4().to_string(),
        "method": "message/stream",
        "params": {
            "message": {
                "messageId": uuid::Uuid::new_v4().to_string(),
                "role": "ROLE_USER",
                "parts": []
            },
            "metadata": { "reconnect_after_hitl_id": hitl_id }
        }
    });

    let http = ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .timeout_global(Some(CHAT_TIMEOUT))
            .http_status_as_error(false)
            .build(),
    );

    let req = http
        .post(&orchestrator_url)
        .header("Content-Type", "application/json")
        .header("A2A-Version", "1.0")
        .header("Authorization", &format!("Bearer {token}"));
    let mut resp = req
        .send_json(&body)
        .context("failed to reconnect after HITL resolution")?;
    if resp.status().as_u16() >= 400 {
        let err_body = resp.body_mut().read_to_string().unwrap_or_default();
        bail!(
            "HTTP {} reconnecting after HITL resolution: {}",
            resp.status().as_u16(),
            err_body
        );
    }
    Ok(resp)
}

fn handle_task_result(task: &serde_json::Value) -> Option<String> {
    nasiko_types::a2a::extract_text(task)
}

fn handle_status_update(event: &serde_json::Value, spin: &mut Spinner) {
    let state = event
        .pointer("/status/state")
        .and_then(|s| s.as_str())
        .unwrap_or("");

    match state {
        "TASK_STATE_WORKING" => {
            if let Some(parts) = event
                .pointer("/status/message/parts")
                .and_then(|p| p.as_array())
            {
                for part in parts {
                    if let Some(data) = part.get("data") {
                        render_status_data(data, spin);
                    } else if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
                        spin.pause();
                        spin.close_sub();
                        spin.break_stdout();
                        eprintln!("  \x1b[2m{text}\x1b[0m");
                        spin.set("working");
                    }
                }
            }
        }
        "TASK_STATE_FAILED" => {
            spin.pause();
            spin.close_sub();
            spin.break_stdout();
            let mut printed = false;
            if let Some(parts) = event
                .pointer("/status/message/parts")
                .and_then(|p| p.as_array())
            {
                for part in parts {
                    if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
                        status::print_error(text);
                        printed = true;
                    }
                }
            }
            // The agent reported failure but sent no error text — say so
            // explicitly rather than silently falling through to the
            // interactive prompt as if nothing happened.
            if !printed {
                status::print_error("agent task failed (no details provided)");
            }
        }
        _ => {}
    }
}

/// A harness session's normalized event (tagged `event`, not `type`): today its tool calls, each
/// shown with what is known of it as it becomes known. Its other events are not drawn here.
fn render_coding_event(data: &serde_json::Value, spin: &mut Spinner) {
    let lines = spin.tool_calls.apply(data);
    if lines.is_empty() {
        return;
    }
    spin.pause();
    spin.close_sub();
    spin.break_stdout();
    for line in &lines {
        eprintln!("{}", line.painted());
    }
    spin.set("working");
}

fn render_status_data(data: &serde_json::Value, spin: &mut Spinner) {
    if data.get("event").is_some() {
        render_coding_event(data, spin);
        return;
    }
    let event_type = data.get("type").and_then(|t| t.as_str()).unwrap_or("");

    match event_type {
        "thinking" => {
            if let Some(content) = data.get("content").and_then(|c| c.as_str()) {
                if content.trim().is_empty() {
                    spin.set("thinking");
                } else {
                    spin.pause();
                    spin.close_sub();
                    spin.break_stdout();
                    eprintln!("\x1b[2m{content}\x1b[0m");
                    spin.set("thinking");
                }
            }
        }
        "tool_call" => {
            let agent = data.get("agent").and_then(|a| a.as_str()).unwrap_or("?");
            let message = data.get("message").and_then(|m| m.as_str()).unwrap_or("");
            spin.pause();
            spin.close_sub();
            spin.break_stdout();
            // The call header is the visual anchor — a bordered box, flush
            // left. Everything the agent does below it is dim and indented.
            status::print_box(Some(agent), message, "36");
            spin.sub_streamed = false;
            spin.call_started = Some(std::time::Instant::now());
            spin.set(format!("{agent} working"));
        }
        "tool_result" => {
            let agent = data.get("agent").and_then(|a| a.as_str()).unwrap_or("?");
            let success = data
                .get("success")
                .and_then(|s| s.as_bool())
                .unwrap_or(false);
            let result = data.get("result").and_then(|r| r.as_str()).unwrap_or("");
            let icon = if success { "✓" } else { "✗" };
            let color = if success { "32" } else { "31" };
            spin.pause();
            spin.close_sub();
            spin.break_stdout();
            let elapsed = spin
                .call_started
                .take()
                .map(|t| format!(" \x1b[2m({:.1}s)\x1b[0m", t.elapsed().as_secs_f64()))
                .unwrap_or_default();
            if success && spin.sub_streamed {
                // Reply already streamed above — don't repeat it.
                eprintln!("\x1b[{color}m{icon} {agent}\x1b[0m{elapsed}");
            } else {
                // Results arrive JSON-encoded ("\"…\"" with escaped
                // quotes/newlines); decode and collapse to one line so the
                // preview reads as prose.
                let decoded =
                    serde_json::from_str::<String>(result).unwrap_or_else(|_| result.to_string());
                let one_line = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
                let display = if one_line.len() > 200 {
                    let n = one_line.floor_char_boundary(200);
                    format!("{}…", &one_line[..n])
                } else {
                    one_line
                };
                eprintln!("\x1b[{color}m{icon} {agent}\x1b[0m{elapsed} \x1b[2m{display}\x1b[0m");
            }
            spin.sub_streamed = false;
            spin.set("thinking");
        }
        "sub_status" => {
            // A sub-agent's own progress (its internal tool calls), relayed
            // through the orchestrator's stream. The header above already
            // names the agent — no need to repeat it per line. Nesting is
            // shown with a dim "›" marker instead of leading spaces, so the
            // line stays flush-left and scans easily; the tool name itself
            // is highlighted (like the agent name on the header line) so
            // it's the first thing the eye catches.
            let agent = data.get("agent").and_then(|a| a.as_str()).unwrap_or("?");
            let message = data.get("message").and_then(|m| m.as_str()).unwrap_or("");
            spin.pause();
            spin.close_sub();
            spin.break_stdout();
            match message.split_once(": ") {
                Some((tool, rest)) => {
                    eprintln!("\x1b[2m›\x1b[0m \x1b[1;36m{tool}\x1b[0m\x1b[2m: {rest}\x1b[0m")
                }
                None => eprintln!("\x1b[2m› {message}\x1b[0m"),
            }
            spin.set(format!("{agent} working"));
        }
        "sub_content" => {
            // A sub-agent's reply streaming in — shown dim inline while it
            // generates; the result line closes with just a checkmark.
            let content = data.get("content").and_then(|c| c.as_str()).unwrap_or("");
            if content.is_empty() {
                return;
            }
            spin.pause();
            if !spin.sub_open {
                spin.break_stdout();
                eprint!("  \x1b[2m");
                spin.sub_open = true;
                spin.sub_streamed = true;
            }
            // Keep continuation lines aligned under the same indent.
            eprint!("\x1b[2m{}\x1b[0m", content.replace('\n', "\n  \x1b[2m"));
            let _ = std::io::Write::flush(&mut std::io::stderr());
        }
        _ => {}
    }
}

/// Handle JSONRPC-wrapped status-update (kind: "status-update" inside result)
fn handle_status_update_jsonrpc(result: &serde_json::Value) {
    let state = result
        .pointer("/status/state")
        .and_then(|s| s.as_str())
        .unwrap_or("");

    if state == "failed"
        && let Some(msg) = result.pointer("/status/message/parts")
        && let Some(parts) = msg.as_array()
    {
        for part in parts {
            if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
                eprintln!("  \x1b[31merror: {text}\x1b[0m");
            }
        }
    }
}

fn is_terminal_state(event: &serde_json::Value) -> bool {
    let state = event
        .pointer("/status/state")
        .and_then(|s| s.as_str())
        .unwrap_or("");
    matches!(
        state,
        "TASK_STATE_COMPLETED"
            | "TASK_STATE_FAILED"
            | "TASK_STATE_CANCELED"
            | "completed"
            | "failed"
            | "canceled"
    )
}

fn handle_artifact_update(event: &serde_json::Value) -> Option<String> {
    // Support both: {"artifact": {"parts": [...]}} and {"parts": [...]} directly
    let parts = event
        .pointer("/artifact/parts")
        .or_else(|| event.get("parts"))
        .and_then(|p| p.as_array())?;

    let mut buf = String::new();
    for part in parts {
        if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
            buf.push_str(text);
        }
    }
    if buf.is_empty() { None } else { Some(buf) }
}

/// Detects the `a2a-sdk` (Python) role-enum casing rejection: some pins only
/// accept the spec-standard lowercase `"user"`/`"agent"` and reject the
/// gRPC-style `"ROLE_USER"` this CLI sends by default, as a pydantic
/// validation error on `params.message.role` — distinct from a JSON-RPC
/// "method not found" (-32601), so it needs its own detection rather than
/// piggybacking on that check.
fn is_role_casing_error(error: &serde_json::Value) -> bool {
    error.get("code").and_then(|c| c.as_i64()) == Some(-32602)
        && error
            .get("data")
            .and_then(|d| d.as_array())
            .is_some_and(|items| {
                items.iter().any(|item| {
                    item.get("loc")
                        .and_then(|l| l.as_array())
                        .is_some_and(|loc| loc.iter().any(|v| v.as_str() == Some("role")))
                })
            })
}

/// Detects an agent rejecting the streaming call outright (some SDKs report
/// `capabilities.streaming: false` on their card and reject `message/stream`/
/// `SendStreamingMessage` with a generic internal error rather than just
/// answering as if `message/send` had been called) — the message text is the
/// only signal here, there's no dedicated JSON-RPC code for this.
fn is_streaming_unsupported_error(error: &serde_json::Value) -> bool {
    error
        .get("message")
        .and_then(|m| m.as_str())
        .map(|m| m.to_ascii_lowercase())
        .is_some_and(|m| {
            m.contains("stream") && (m.contains("not support") || m.contains("unsupported"))
        })
}

/// Extracts the path (and beyond) from an absolute URL, e.g.
/// `http://localhost:8000/a2a` -> `/a2a`. Falls back to `/` when the input
/// isn't an absolute URL with a path — agent cards vary on whether they set
/// this at all, and some report an unreachable host (`0.0.0.0`), so callers
/// combine this path with their own known-good host rather than trusting the
/// card's host outright.
fn path_from_url(url: &str) -> String {
    let after_scheme = url.find("://").map(|i| &url[i + 3..]).unwrap_or(url);
    match after_scheme.find('/') {
        Some(i) if !after_scheme[i..].is_empty() => after_scheme[i..].to_string(),
        _ => "/".to_string(),
    }
}

/// Fetches an agent's card, trying the current spec path before the legacy
/// one (footgun: `A2A_PROTOCOL.md` documents both as valid, and different
/// SDKs in this repo only serve one or the other). Returns the display name
/// and the JSON-RPC path to actually call, read from the card's own `url`
/// (or `supportedInterfaces[0].url`) — this is what varies by SDK (`/` vs
/// `/a2a`) instead of assuming every agent answers at the root path.
fn fetch_agent_card(base: &str) -> (String, String) {
    let card = ureq::get(&format!("{base}/.well-known/agent-card.json"))
        .call()
        .ok()
        .or_else(|| {
            ureq::get(&format!("{base}/.well-known/agent.json"))
                .call()
                .ok()
        })
        .and_then(|mut r| r.body_mut().read_json::<serde_json::Value>().ok());

    let name = card
        .as_ref()
        .and_then(|c| c.get("name"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "Agent".to_string());

    let rpc_path = card
        .as_ref()
        .and_then(|c| {
            c.get("url").and_then(|u| u.as_str()).or_else(|| {
                c.get("supportedInterfaces")
                    .and_then(|i| i.as_array())
                    .and_then(|i| i.first())
                    .and_then(|i| i.get("url"))
                    .and_then(|u| u.as_str())
            })
        })
        .map(path_from_url)
        .unwrap_or_else(|| "/".to_string());

    (name, rpc_path)
}

/// Chat directly with a locally running agent via A2A JSON-RPC (used by `nasiko agents chat`).
pub fn agent_chat(url: &str, message: Option<&str>, session_id: Option<&str>) -> Result<()> {
    let base = url.trim_end_matches('/');
    let (agent_name, rpc_path) = fetch_agent_card(base);
    let rpc_url = format!("{base}{rpc_path}");

    println!("Chatting with '{}' at {}", agent_name, base);
    if let Some(sid) = session_id {
        println!("Session: {}", sid);
    }
    println!("Type 'exit' to quit.\n");

    let send_msg = |msg: &str, ctx_id: Option<String>| -> Result<Option<String>> {
        let msg_id = format!(
            "{:x}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let build_payload = |method: &str, role: &str| {
            let mut payload = serde_json::json!({
                "jsonrpc": "2.0", "method": method, "id": &msg_id,
                "params": { "message": {
                    "role": role, "parts": [{ "text": msg }],
                    "messageId": &msg_id,
                }}
            });
            if let Some(ref cid) = ctx_id {
                payload["params"]["message"]["contextId"] = serde_json::Value::String(cid.clone());
            }
            payload
        };
        let send_once = |method: &str, role: &str| -> Result<serde_json::Value> {
            ureq::post(&rpc_url)
                .header("Content-Type", "application/json")
                .header("A2A-Version", nasiko_types::a2a::A2A_VERSION_HEADER_VALUE)
                .send_json(build_payload(method, role))
                .map_err(|e| anyhow::anyhow!("failed to reach agent: {}", e))?
                .body_mut()
                .read_json()
                .map_err(Into::into)
        };

        let spin = status::start_status(format!("{agent_name} is thinking"));
        // SDKs in this repo disagree on both the RPC method name (spec-current
        // `message/send` vs the Go `a2a-go` SDK's `SendMessage`) and the role
        // enum casing (gRPC-style `ROLE_USER` vs the spec-standard lowercase
        // `user` some `a2a-sdk` pins require). Try the spec conventions first
        // and retry with the alternate on the matching JSON-RPC error —
        // cheaper than guessing from the card, and self-correcting if either
        // SDK's convention changes. The two mismatches are independent, so
        // this loops rather than checking once.
        let mut method = "message/send";
        let mut role = "ROLE_USER";
        let mut raw = send_once(method, role)?;
        for _ in 0..2 {
            let error = raw.get("error");
            let retry_method = method == "message/send"
                && error.and_then(|e| e.get("code")).and_then(|c| c.as_i64()) == Some(-32601);
            let retry_role = role == "ROLE_USER" && error.is_some_and(is_role_casing_error);
            if !retry_method && !retry_role {
                break;
            }
            if retry_method {
                method = "SendMessage";
            }
            if retry_role {
                role = "user";
            }
            raw = send_once(method, role)?;
        }
        drop(spin);
        if let Some(err) = raw.get("error") {
            bail!("A2A error: {}", err);
        }
        let result = raw.get("result").cloned().unwrap_or_default();
        // Shared with `nasiko chat`'s `send_message`: handles both the flat
        // 0.3.x shape and the 1.0 task-wrapped shape (`result.task.artifacts[]`)
        // — a hand-rolled chain here previously only checked the flat shape
        // directly under `result` and silently printed "(no response)" for
        // any agent (e.g. the Rust `a2a-server-lf` sample) that wraps its
        // reply in a task.
        let new_ctx = event_context_id(&result);
        let text =
            nasiko_types::a2a::extract_text(&result).unwrap_or_else(|| "(no response)".to_string());
        println!("Agent: {}\n", text);
        Ok(new_ctx.or(ctx_id))
    };

    let initial_ctx = session_id.map(|s| s.to_string());
    if let Some(msg) = message {
        send_msg(msg, initial_ctx)?;
        return Ok(());
    }

    let mut ctx_id: Option<String> = initial_ctx;
    // Ctrl-C breaks the loop and leaves gracefully instead of erroring out.
    while let Ok(input) = status::read_text_line("\x1b[1;36m❯ you\x1b[0m") {
        let input = input.trim();
        if input.is_empty() {
            continue;
        }
        if input == "exit" || input == "quit" {
            println!("Goodbye.");
            break;
        }
        ctx_id = send_msg(input, ctx_id)?;
    }
    Ok(())
}

#[cfg(test)]
mod linkify_tests {
    use super::linkify_markdown_links;

    #[test]
    fn converts_a_single_link() {
        let out = linkify_markdown_links("see [here](https://example.com/x) for details", true);
        assert_eq!(
            out,
            "see \x1b]8;;https://example.com/x\x1b\\\x1b[34;4mhere\x1b[0m\x1b]8;;\x1b\\ for details"
        );
    }

    #[test]
    fn converts_multiple_links() {
        let out = linkify_markdown_links("[a](https://a.com) and [b](https://b.com)", true);
        assert!(out.contains("\x1b]8;;https://a.com\x1b\\\x1b[34;4ma\x1b[0m"));
        assert!(out.contains("\x1b]8;;https://b.com\x1b\\\x1b[34;4mb\x1b[0m"));
        // No leftover raw markdown syntax — just the hyperlink escape sequences.
        assert!(!out.contains("(https://"));
    }

    #[test]
    fn leaves_plain_text_untouched() {
        let out = linkify_markdown_links("no links here, just text", true);
        assert_eq!(out, "no links here, just text");
    }

    #[test]
    fn leaves_a_bracket_with_no_matching_paren_as_is() {
        let out = linkify_markdown_links("this is [not a link] at all", true);
        assert_eq!(out, "this is [not a link] at all");
    }

    #[test]
    fn leaves_an_unclosed_bracket_as_is() {
        let out = linkify_markdown_links("oops [unterminated", true);
        assert_eq!(out, "oops [unterminated");
    }

    #[test]
    fn a_stray_bracket_does_not_swallow_a_real_link_right_after() {
        let out = linkify_markdown_links("[nope] then [yes](https://example.com)", true);
        assert!(out.starts_with("[nope] then "));
        assert!(out.contains("\x1b]8;;https://example.com\x1b\\\x1b[34;4myes\x1b[0m"));
    }

    #[test]
    fn non_hyperlink_mode_strips_markdown_syntax_with_no_escape_codes() {
        let out = linkify_markdown_links("see [here](https://example.com/x) for details", false);
        assert_eq!(out, "see here for details");
        assert!(!out.contains('\x1b'));
    }
}

#[cfg(test)]
mod agent_kind_tests {
    use super::agent_kind_label;

    #[test]
    fn labels_each_known_kind_and_skips_url_or_orchestrator() {
        assert_eq!(
            agent_kind_label(Some("acp_coding_agent")),
            Some("ACP coding agent")
        );
        assert_eq!(
            agent_kind_label(Some("mcp_connector")),
            Some("MCP connector")
        );
        assert_eq!(agent_kind_label(Some("agent")), Some("agent"));
        // None (raw URL / orchestrator) and unknown kinds produce no label.
        assert_eq!(agent_kind_label(None), None);
        assert_eq!(agent_kind_label(Some("bogus")), None);
    }
}
