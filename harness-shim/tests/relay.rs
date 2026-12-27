//! In-process end-to-end tests of the shim against fake `sh` ACP children.

use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use harness_shim::server::{Config, run};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Emits a notification then a permission request 200 ms after start, and answers every input
/// line with a result carrying the line's request id and a running count of lines received.
const FAKE_ACP: &str = r#"
(sleep 0.2
 echo '{"jsonrpc":"2.0","method":"session/update","params":{}}'
 echo '{"jsonrpc":"2.0","id":"p1","method":"session/request_permission","params":{}}') &
n=0
while IFS= read -r line; do
  n=$((n+1))
  id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
  echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"seq\":$n}}"
done
"#;
const NOTIFICATION: &str = r#"{"jsonrpc":"2.0","method":"session/update","params":{}}"#;
const PERMISSION_REQUEST: &str =
    r#"{"jsonrpc":"2.0","id":"p1","method":"session/request_permission","params":{}}"#;
const DEADLINE: Duration = Duration::from_secs(5);

struct Shim {
    addr: SocketAddr,
    done: JoinHandle<anyhow::Result<i32>>,
}

async fn start(script: &str, token: Option<&str>) -> Shim {
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        buffer_lines: 100,
        argv: Some(vec!["sh".into(), "-c".into(), script.into()]),
        mode: harness_shim::handshake::Mode::Env,
        workspace_mount: "/workspace".into(),
        reserved_ports: vec![],
        own_ports_only: false,
        files: vec![],
        token: token.map(str::to_owned),
        workspace: None,
    };
    let (tx, rx) = oneshot::channel();
    let done = tokio::spawn(run(config, Some(tx)));
    Shim {
        addr: rx.await.unwrap(),
        done,
    }
}

async fn connect(addr: SocketAddr) -> Client {
    connect_async(format!("ws://{addr}/acp")).await.unwrap().0
}

async fn next_text(client: &mut Client) -> String {
    loop {
        let msg = tokio::time::timeout(DEADLINE, client.next())
            .await
            .expect("timed out waiting for a frame")
            .expect("stream ended")
            .expect("ws error");
        if let Message::Text(text) = msg {
            return text.to_string();
        }
    }
}

async fn next_close(client: &mut Client) -> CloseFrame {
    tokio::time::timeout(DEADLINE, async {
        while let Some(msg) = client.next().await {
            if let Ok(Message::Close(Some(frame))) = msg {
                return frame;
            }
        }
        panic!("stream ended without a close frame");
    })
    .await
    .expect("timed out waiting for close")
}

async fn send_text(client: &mut Client, text: &str) {
    client.send(Message::Text(text.into())).await.unwrap();
}

/// Writes a `GET /healthz` on `stream` and returns the status and JSON body.
async fn health_on(mut stream: TcpStream) -> (u16, serde_json::Value) {
    tokio::time::timeout(DEADLINE, async {
        stream
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut body = String::new();
        stream.read_to_string(&mut body).await.unwrap();
        let status = body.split_whitespace().nth(1).unwrap().parse().unwrap();
        let json = serde_json::from_str(body.split("\r\n\r\n").nth(1).unwrap().trim()).unwrap();
        (status, json)
    })
    .await
    .expect("healthz timed out")
}

async fn health(addr: SocketAddr) -> serde_json::Value {
    health_on(TcpStream::connect(addr).await.unwrap()).await.1
}

/// Polls `/healthz` until its `field` is `want`.
async fn wait_for_health(addr: SocketAddr, field: &str, want: impl Into<Value>) {
    let want = want.into();
    let start = Instant::now();
    while health(addr).await[field] != want {
        assert!(start.elapsed() < DEADLINE, "{field} never reached {want}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn buffers_unsolicited_frames_in_order_and_relays_responses() {
    let shim = start(FAKE_ACP, None).await;
    wait_for_health(shim.addr, "buffered", 2).await;
    assert_eq!(health(shim.addr).await["attached"], false);

    let mut first = connect(shim.addr).await;
    send_text(&mut first, r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#).await;
    assert_eq!(next_text(&mut first).await, NOTIFICATION);
    assert_eq!(next_text(&mut first).await, PERMISSION_REQUEST);
    assert!(next_text(&mut first).await.contains("\"seq\":1"));
    assert_eq!(health(shim.addr).await["attached"], true);

    let mut second = connect(shim.addr).await;
    assert_eq!(next_close(&mut first).await.code, CloseCode::Restart);
    send_text(&mut second, r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#).await;
    // `first` never answered the permission request, so `second` is given it again, first.
    assert_eq!(next_text(&mut second).await, PERMISSION_REQUEST);
    assert!(next_text(&mut second).await.contains("\"seq\":2"));
    assert_eq!(health(shim.addr).await["attached"], true);
}

#[tokio::test]
async fn child_exit_closes_client_and_fails_health() {
    let script = r#"sleep 0.5; echo '{"jsonrpc":"2.0","method":"x"}'; exit 3"#;
    let shim = start(script, None).await;
    let mut client = connect(shim.addr).await;
    // Opened before the exit: the server stops accepting once the shim winds down.
    let health_conn = TcpStream::connect(shim.addr).await.unwrap();

    assert_eq!(
        next_text(&mut client).await,
        r#"{"jsonrpc":"2.0","method":"x"}"#
    );
    let close = next_close(&mut client).await;
    assert_eq!(close.code, CloseCode::Error);
    assert!(
        close.reason.contains("exit") && close.reason.contains('3'),
        "{}",
        close.reason
    );

    let (status, body) = health_on(health_conn).await;
    assert_eq!(status, 503);
    assert_eq!(body, serde_json::json!({"child": "exited"}));
    let code = tokio::time::timeout(DEADLINE, shim.done)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(code, 3);
}

#[tokio::test]
async fn closed_stdout_with_live_child_is_fatal() {
    let shim = start("exec >&-; sleep 30", None).await;
    let code = tokio::time::timeout(Duration::from_secs(8), shim.done)
        .await
        .expect("run did not return")
        .unwrap()
        .unwrap();
    assert_ne!(code, 0);
}

#[tokio::test]
async fn repeated_initialize_is_answered_without_reaching_the_child() {
    let shim = start(FAKE_ACP, None).await;
    let mut first = connect(shim.addr).await;
    send_text(
        &mut first,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
    )
    .await;
    let mut response = next_text(&mut first).await;
    while !response.contains("\"seq\"") {
        response = next_text(&mut first).await;
    }
    assert!(response.contains("\"id\":1") && response.contains("\"seq\":1"));
    first.close(None).await.unwrap();
    drop(first);

    let mut second = connect(shim.addr).await;
    send_text(
        &mut second,
        r#"{"jsonrpc":"2.0","id":7,"method":"initialize","params":{}}"#,
    )
    .await;
    send_text(&mut second, r#"{"jsonrpc":"2.0","id":8,"method":"ping"}"#).await;
    let mut seen = Vec::new();
    while seen.len() < 2 {
        let text = next_text(&mut second).await;
        if text.contains("\"result\"") {
            seen.push(text);
        }
    }
    // Replayed answer carries the new id and the first result; the child saw only 2 lines total.
    assert!(
        seen[0].contains("\"id\":7") && seen[0].contains("\"seq\":1"),
        "{}",
        seen[0]
    );
    assert!(
        seen[1].contains("\"id\":8") && seen[1].contains("\"seq\":2"),
        "{}",
        seen[1]
    );
}

#[tokio::test]
async fn bearer_token_is_required_when_configured() {
    let shim = start(FAKE_ACP, Some("s3cret")).await;
    let url = format!("ws://{}/acp", shim.addr);
    match connect_async(url.clone()).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), 401)
        }
        other => panic!("expected HTTP 401, got {:?}", other.map(|_| ())),
    }

    let mut wrong = url.clone().into_client_request().unwrap();
    wrong
        .headers_mut()
        .insert("Authorization", "Bearer not-it".parse().unwrap());
    match connect_async(wrong).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), 401)
        }
        other => panic!(
            "expected HTTP 401 for a wrong token, got {:?}",
            other.map(|_| ())
        ),
    }

    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("Authorization", "Bearer s3cret".parse().unwrap());
    let (mut client, _) = connect_async(request).await.unwrap();
    assert_eq!(next_text(&mut client).await, NOTIFICATION);
}

#[tokio::test]
async fn a_failed_workspace_clone_is_announced_in_the_first_turn_and_the_shim_stays_up() {
    let mount = tempfile::tempdir().unwrap();
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        buffer_lines: 100,
        argv: Some(vec!["sh".into(), "-c".into(), FAKE_ACP.into()]),
        mode: harness_shim::handshake::Mode::Env,
        workspace_mount: "/workspace".into(),
        reserved_ports: vec![],
        own_ports_only: false,
        files: vec![],
        token: None,
        // `file` is not an allowed clone protocol outside the shim's own unit tests, so this
        // repository cannot be fetched.
        workspace: Some(harness_shim::workspace::CloneSpec {
            repo: "file:///no/such/repo".into(),
            token: None,
            mount: mount.path().to_owned(),
            timeout: Duration::from_secs(30),
        }),
    };
    let (tx, rx) = oneshot::channel();
    tokio::spawn(run(config, Some(tx)));
    let addr = rx.await.unwrap();
    assert_eq!(health(addr).await["child"], "running");

    let mut client = connect(addr).await;
    // The scripted child's own startup frames come first; skip to the notice.
    send_text(
        &mut client,
        r#"{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"s-1","prompt":[]}}"#,
    )
    .await;
    loop {
        let frame = next_text(&mut client).await;
        if frame.contains("clone failed") {
            assert!(frame.contains(r#""sessionId":"s-1""#), "{frame}");
            assert!(frame.contains("agent_message_chunk"), "{frame}");
            break;
        }
    }
    assert!(
        harness_shim::workspace::needs_clone(mount.path()).unwrap(),
        "the workspace is still empty, so a restart retries"
    );
}

/// Announces its process id as its first frame, then answers every line.
const BOOT_ACP: &str = r#"
echo "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"boot\":\"$$\"}}"
while IFS= read -r line; do :; done
"#;

async fn post_restart(addr: SocketAddr, bearer: Option<&str>) -> u16 {
    let auth = bearer.map_or(String::new(), |b| format!("Authorization: Bearer {b}\r\n"));
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(
            format!(
                "POST /control/restart HTTP/1.1\r\nHost: x\r\n{auth}Content-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut body = String::new();
    stream.read_to_string(&mut body).await.unwrap();
    body.split_whitespace().nth(1).unwrap().parse().unwrap()
}

#[tokio::test]
async fn a_restart_request_replaces_the_child_and_needs_the_bearer() {
    let shim = start(BOOT_ACP, Some("s3cret")).await;
    let url = format!("ws://{}/acp", shim.addr);
    let connect_authed = || async {
        let mut request = url.clone().into_client_request().unwrap();
        request
            .headers_mut()
            .insert("Authorization", "Bearer s3cret".parse().unwrap());
        connect_async(request).await.unwrap().0
    };
    let mut first = connect_authed().await;
    let boot_a = next_text(&mut first).await;
    assert!(boot_a.contains("boot"), "{boot_a}");

    assert_eq!(
        post_restart(shim.addr, None).await,
        401,
        "no bearer, no restart"
    );
    assert_eq!(post_restart(shim.addr, Some("wrong")).await, 401);
    assert_eq!(post_restart(shim.addr, Some("s3cret")).await, 200);

    // The old client is told to go; a new one finds a fresh child announcing a different pid.
    let _ = next_close(&mut first).await;
    let mut second = connect_authed().await;
    let boot_b = next_text(&mut second).await;
    assert!(boot_b.contains("boot"), "{boot_b}");
    assert_ne!(boot_a, boot_b, "a new process");
    assert_eq!(health(shim.addr).await["child"], "running");
}

const READ_FILE_REQUEST: &str =
    r#"{"jsonrpc":"2.0","id":2,"method":"fs/read_text_file","params":{"path":"/workspace/a"}}"#;
const SECOND_PERMISSION_REQUEST: &str =
    r#"{"jsonrpc":"2.0","id":"p3","method":"session/request_permission","params":{}}"#;
/// What a scripted adapter prints once its trigger file exists.
const LATE: &str = r#"{"jsonrpc":"2.0","method":"session/update","params":{"late":true}}"#;
/// Reports every line the adapter reads as a `test/received` notification carrying that line.
const ECHO_LOOP: &str = r#"
while IFS= read -r line; do
  printf '{"jsonrpc":"2.0","method":"test/received","params":%s}\n' "$line"
done
"#;

/// A fake adapter that prints `frames` at start, then [`LATE`] once `trigger` exists (if it
/// appears within 10 s), and never answers: what reaches its stdin comes back through
/// [`ECHO_LOOP`].
fn scripted_acp(frames: &[&str], trigger: Option<&Path>) -> String {
    let mut script: String = frames
        .iter()
        .map(|frame| format!("echo '{frame}'\n"))
        .collect();
    if let Some(trigger) = trigger {
        // Bounded, so a failed test does not leave the subshell polling forever; nothing is
        // printed when the wait runs out, so a run that slow fails in `queue_late_frame`.
        let trigger = trigger.display();
        script.push_str(&format!(
            "(n=0; while [ ! -e '{trigger}' ] && [ $n -lt 500 ]; do sleep 0.02; n=$((n+1)); done\n [ -e '{trigger}' ] && echo '{LATE}') &\n",
        ));
    }
    script.push_str(ECHO_LOOP);
    script
}

/// The line the adapter reports it read, when `frame` is such a report.
fn received(frame: &str) -> Option<Value> {
    let frame: Value = serde_json::from_str(frame).ok()?;
    (frame["method"] == "test/received").then(|| frame["params"].clone())
}

async fn next_texts(client: &mut Client, count: usize) -> Vec<String> {
    let mut texts = Vec::with_capacity(count);
    for _ in 0..count {
        texts.push(next_text(client).await);
    }
    texts
}

/// Sends `line` from `client` and waits for the adapter to report reading it.
async fn send_and_await_receipt(client: &mut Client, line: &str) {
    send_text(client, line).await;
    let sent: Value = serde_json::from_str(line).unwrap();
    let echoed = next_text(client).await;
    assert_eq!(received(&echoed), Some(sent), "{echoed}");
}

/// Closes `client` and waits until the shim has let go of it.
async fn detach(addr: SocketAddr, mut client: Client) {
    client.close(None).await.unwrap();
    drop(client);
    wait_for_health(addr, "attached", false).await;
}

/// Has the scripted adapter print [`LATE`] while no client is attached, so it is buffered. Fails
/// with "buffered never reached 1" when the adapter's 10 s wait for the trigger ran out first.
async fn queue_late_frame(addr: SocketAddr, trigger: &Path) {
    std::fs::write(trigger, b"").unwrap();
    wait_for_health(addr, "buffered", 1).await;
}

fn answer(id: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": {"outcome": "selected", "optionId": "allow"}}})
        .to_string()
}

#[tokio::test]
async fn an_unanswered_request_goes_first_to_the_next_client_and_its_answer_reaches_the_adapter() {
    let dir = tempfile::tempdir().unwrap();
    let trigger = dir.path().join("late");
    let script = scripted_acp(&[PERMISSION_REQUEST, NOTIFICATION], Some(&trigger));
    let shim = start(&script, None).await;

    let mut first = connect(shim.addr).await;
    assert_eq!(
        next_texts(&mut first, 2).await,
        [PERMISSION_REQUEST, NOTIFICATION]
    );
    detach(shim.addr, first).await;
    assert_eq!(health(shim.addr).await["unanswered"], 1);
    queue_late_frame(shim.addr, &trigger).await;

    let mut second = connect(shim.addr).await;
    assert_eq!(
        next_texts(&mut second, 2).await,
        [PERMISSION_REQUEST, LATE],
        "the request comes back ahead of the frame never delivered; the notification does not"
    );
    send_and_await_receipt(&mut second, &answer(json!("p1"))).await;
    assert_eq!(health(shim.addr).await["unanswered"], 0);
}

#[tokio::test]
async fn a_request_the_client_answered_is_not_given_to_the_next_one() {
    let shim = start(&scripted_acp(&[PERMISSION_REQUEST], None), None).await;

    let mut first = connect(shim.addr).await;
    assert_eq!(next_text(&mut first).await, PERMISSION_REQUEST);
    send_and_await_receipt(&mut first, &answer(json!("p1"))).await;
    detach(shim.addr, first).await;
    assert_eq!(health(shim.addr).await["unanswered"], 0);

    let mut second = connect(shim.addr).await;
    // The first frame the new client sees is the adapter reading its ping, not the request.
    send_and_await_receipt(&mut second, r#"{"jsonrpc":"2.0","id":9,"method":"ping"}"#).await;
}

#[tokio::test]
async fn unanswered_requests_are_given_again_in_their_original_order() {
    let dir = tempfile::tempdir().unwrap();
    let trigger = dir.path().join("late");
    let frames = [
        PERMISSION_REQUEST,
        NOTIFICATION,
        READ_FILE_REQUEST,
        NOTIFICATION,
        SECOND_PERMISSION_REQUEST,
    ];
    let shim = start(&scripted_acp(&frames, Some(&trigger)), None).await;

    let mut first = connect(shim.addr).await;
    assert_eq!(next_texts(&mut first, frames.len()).await, frames);
    detach(shim.addr, first).await;
    assert_eq!(health(shim.addr).await["unanswered"], 3);
    queue_late_frame(shim.addr, &trigger).await;

    let mut second = connect(shim.addr).await;
    assert_eq!(
        next_texts(&mut second, 4).await,
        [
            PERMISSION_REQUEST,
            READ_FILE_REQUEST,
            SECOND_PERMISSION_REQUEST,
            LATE
        ]
    );
}

#[tokio::test]
async fn a_replaced_client_leaves_its_unanswered_requests_to_its_successor() {
    let frames = [PERMISSION_REQUEST, NOTIFICATION, READ_FILE_REQUEST];
    let shim = start(&scripted_acp(&frames, None), None).await;

    let mut first = connect(shim.addr).await;
    assert_eq!(next_texts(&mut first, frames.len()).await, frames);
    let mut second = connect(shim.addr).await;
    assert_eq!(next_close(&mut first).await.code, CloseCode::Restart);

    assert_eq!(
        next_texts(&mut second, 2).await,
        [PERMISSION_REQUEST, READ_FILE_REQUEST]
    );
    // Nothing else was given again: the next frame is the adapter reading the answer.
    send_and_await_receipt(&mut second, &answer(json!(2))).await;
    assert_eq!(health(shim.addr).await["unanswered"], 1);
}

#[tokio::test]
async fn string_and_numeric_ids_each_settle_their_request() {
    let dir = tempfile::tempdir().unwrap();
    let trigger = dir.path().join("late");
    let frames = [
        PERMISSION_REQUEST,
        READ_FILE_REQUEST,
        SECOND_PERMISSION_REQUEST,
    ];
    let shim = start(&scripted_acp(&frames, Some(&trigger)), None).await;

    let mut first = connect(shim.addr).await;
    assert_eq!(next_texts(&mut first, frames.len()).await, frames);
    send_and_await_receipt(&mut first, &answer(json!("p1"))).await;
    send_and_await_receipt(&mut first, &answer(json!(2))).await;
    detach(shim.addr, first).await;
    assert_eq!(health(shim.addr).await["unanswered"], 1);
    queue_late_frame(shim.addr, &trigger).await;

    let mut second = connect(shim.addr).await;
    assert_eq!(
        next_texts(&mut second, 2).await,
        [SECOND_PERMISSION_REQUEST, LATE]
    );
}
