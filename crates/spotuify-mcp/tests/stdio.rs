#![cfg(unix)]
#![allow(clippy::panic, clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use spotuify_protocol::ipc_stream::{IpcListener, IpcStream};
use spotuify_protocol::{DaemonEvent, IpcCodec, IpcMessage, IpcPayload, Request};
use tempfile::TempDir;
use tokio_util::codec::Framed;

const DEADLINE: Duration = Duration::from_secs(10);

struct McpProcess {
    child: Child,
    stdin: Option<ChildStdin>,
}

impl McpProcess {
    fn spawn(socket: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_spotuify-mcp"))
            .env("SPOTUIFY_SOCKET", socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn spotuify-mcp");
        let stdin = child.stdin.take();
        Self { child, stdin }
    }

    fn send(&mut self, id: usize, method: &str, params: Value) {
        self.send_message(
            json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
        );
    }

    fn send_message(&mut self, request: Value) {
        writeln!(self.stdin.as_mut().expect("stdin open"), "{request}").expect("write request");
    }

    fn close_stdin(&mut self) {
        drop(self.stdin.take());
    }

    fn stdout_lines(&mut self) -> Receiver<Value> {
        let stdout = self.child.stdout.take().expect("stdout piped");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let line = line.expect("read stdout");
                let value = serde_json::from_str(&line).expect("stdout line is complete JSON");
                if tx.send(value).is_err() {
                    break;
                }
            }
        });
        rx
    }

    fn wait_for_exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + DEADLINE;
        loop {
            if let Some(status) = self.child.try_wait().expect("poll child") {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "spotuify-mcp still running {DEADLINE:?} after stdin closed"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for McpProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn accept_event_subscription(listener: &mut IpcListener) -> Framed<IpcStream, IpcCodec> {
    let stream = tokio::time::timeout(DEADLINE, listener.accept())
        .await
        .expect("event listener connects")
        .expect("accept event listener");
    let mut framed = Framed::new(stream, IpcCodec::new());
    let message = tokio::time::timeout(DEADLINE, framed.next())
        .await
        .expect("subscription arrives")
        .expect("subscription frame")
        .expect("valid subscription frame");
    assert!(matches!(
        message.payload,
        IpcPayload::Request(Request::SubscribeEvents { .. })
    ));
    framed
}

async fn assert_disconnected(mut daemon_side: Framed<IpcStream, IpcCodec>) {
    let next = tokio::time::timeout(DEADLINE, daemon_side.next())
        .await
        .expect("event listener disconnects");
    assert!(
        next.is_none(),
        "unexpected frame after disconnect: {next:?}"
    );
}

#[test]
fn notifications_produce_no_stdout_lines() {
    let temp = TempDir::new().expect("temp dir");
    let mut mcp = McpProcess::spawn(&temp.path().join("absent.sock"));
    let lines = mcp.stdout_lines();

    mcp.send(1, "initialize", json!({}));
    for method in [
        "notifications/initialized",
        "notifications/cancelled",
        "ping",
    ] {
        mcp.send_message(json!({ "jsonrpc": "2.0", "method": method }));
    }
    mcp.send_message(json!({ "jsonrpc": "2.0", "id": null, "method": "ping" }));
    mcp.send(2, "ping", json!({}));
    mcp.close_stdin();

    assert!(mcp.wait_for_exit().success());
    let messages: Vec<Value> = lines.iter().collect();
    let ids: Vec<_> = messages.iter().map(|line| line["id"].clone()).collect();
    assert_eq!(ids, [json!(1), Value::Null, json!(2)]);
    assert_eq!(messages[1]["result"], json!({}));
}

#[test]
fn exits_after_stdin_eof_without_a_daemon() {
    let temp = TempDir::new().expect("temp dir");
    let mut mcp = McpProcess::spawn(&temp.path().join("absent.sock"));
    let lines = mcp.stdout_lines();

    mcp.send(1, "initialize", json!({}));
    mcp.send(
        2,
        "resources/subscribe",
        json!({ "uri": "spotuify://playback" }),
    );
    mcp.close_stdin();

    assert!(mcp.wait_for_exit().success());
    let ids: Vec<Value> = lines.iter().map(|line| line["id"].clone()).collect();
    assert_eq!(ids, [json!(1), json!(2)]);
}

#[tokio::test]
async fn exits_after_stdin_eof_while_the_daemon_stream_is_idle() {
    let temp = TempDir::new().expect("temp dir");
    let socket = temp.path().join("daemon.sock");
    let mut listener = IpcListener::bind(&socket).expect("bind fake daemon");
    let mut mcp = McpProcess::spawn(&socket);
    let daemon_side = accept_event_subscription(&mut listener).await;

    mcp.close_stdin();

    assert!(mcp.wait_for_exit().success());
    assert_disconnected(daemon_side).await;
}

#[tokio::test]
async fn exits_after_stdin_eof_with_a_resource_subscriber() {
    let temp = TempDir::new().expect("temp dir");
    let socket = temp.path().join("daemon.sock");
    let mut listener = IpcListener::bind(&socket).expect("bind fake daemon");
    let mut mcp = McpProcess::spawn(&socket);
    let lines = mcp.stdout_lines();
    let mut daemon_side = accept_event_subscription(&mut listener).await;

    mcp.send(
        1,
        "resources/subscribe",
        json!({ "uri": "spotuify://playback" }),
    );
    assert_eq!(lines.recv_timeout(DEADLINE).expect("response")["id"], 1);
    daemon_side
        .send(IpcMessage {
            id: 0,
            source: None,
            mutation_id: None,
            payload: IpcPayload::Event(DaemonEvent::PlaybackChanged {
                action: "test".to_string(),
                playback: None,
            }),
        })
        .await
        .expect("push event");
    let notification = lines.recv_timeout(DEADLINE).expect("notification");
    assert_eq!(notification["method"], "notifications/resources/updated");

    mcp.close_stdin();

    assert!(mcp.wait_for_exit().success());
    assert_disconnected(daemon_side).await;
}

#[test]
fn drains_queued_responses_before_exiting() {
    const REQUESTS: usize = 2_000;
    let temp = TempDir::new().expect("temp dir");
    let mut mcp = McpProcess::spawn(&temp.path().join("absent.sock"));

    for id in 0..REQUESTS {
        mcp.send(id, "resources/list", json!({}));
    }
    mcp.close_stdin();
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        mcp.child.try_wait().expect("poll child").is_none(),
        "exited while responses were still queued behind a full stdout pipe"
    );

    let lines = mcp.stdout_lines();

    assert!(mcp.wait_for_exit().success());
    let ids: Vec<u64> = lines
        .iter()
        .map(|line| line["id"].as_u64().expect("numeric id"))
        .collect();
    assert_eq!(ids, (0..REQUESTS as u64).collect::<Vec<_>>());
}
