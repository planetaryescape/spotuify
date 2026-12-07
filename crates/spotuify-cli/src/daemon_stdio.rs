use std::collections::HashMap;
use std::io::{BufRead, Read, Write};

use anyhow::{ensure, Context, Result};
use futures::{SinkExt, StreamExt};
use spotuify_protocol::{ipc_stream, IpcCodec, IpcMessage, IpcPayload, MAX_IPC_FRAME_BYTES};
use tokio::sync::mpsc;
use tokio_util::codec::Framed;

fn read_request(input: &mut impl BufRead) -> Result<Option<IpcMessage>> {
    let mut line = Vec::new();
    let size = input
        .take(MAX_IPC_FRAME_BYTES as u64 + 1)
        .read_until(b'\n', &mut line)?;
    if size == 0 {
        return Ok(None);
    }
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    ensure!(
        line.len() <= MAX_IPC_FRAME_BYTES,
        "request exceeds the IPC frame limit"
    );
    let message: IpcMessage = serde_json::from_slice(&line).context("invalid IPC request line")?;
    Ok(Some(message))
}

pub async fn run() -> Result<()> {
    let path = spotuify_protocol::default_socket_path();
    let stream = ipc_stream::connect(&path).await.with_context(|| {
        format!(
            "cannot connect to daemon at {}. Run `spotuify daemon start` first",
            path.display()
        )
    })?;
    let mut framed = Framed::new(stream, IpcCodec::new());
    let (tx, mut rx) = mpsc::channel(1);
    std::thread::Builder::new()
        .name("ipc-stdin".into())
        .spawn(move || {
            let mut stdin = std::io::stdin().lock();
            loop {
                let request = read_request(&mut stdin);
                let done = !matches!(request, Ok(Some(_)));
                if tx.blocking_send(request).is_err() || done {
                    break;
                }
            }
        })?;
    let mut pending = HashMap::new();
    let mut input_open = true;
    while input_open || !pending.is_empty() {
        let deadline = pending.values().min().copied();
        tokio::select! {
            _ = async { if let Some(at) = deadline { tokio::time::sleep_until(at).await; } }, if deadline.is_some() => {
                anyhow::bail!("daemon request timed out");
            }
            request = rx.recv(), if input_open && pending.len() < 64 => {
                match request.context("stdin reader stopped")?? {
                    Some(request) => {
                        let IpcPayload::Request(ref command) = request.payload else {
                            anyhow::bail!("expected an IPC request");
                        };
                        let deadline = tokio::time::Instant::now() + spotuify_protocol::ipc_client::request_timeout(command);
                        ensure!(pending.insert(request.id, deadline).is_none(), "duplicate pending request id {}", request.id);
                        tokio::time::timeout_at(deadline, framed.send(request)).await.context("daemon send timed out")??;
                    }
                    None => input_open = false,
                }
            }
            message = framed.next() => {
                let message = message.context("daemon connection closed")??;
                if matches!(message.payload, IpcPayload::Response(_)) {
                    pending.remove(&message.id);
                }
                let mut stdout = std::io::stdout().lock();
                serde_json::to_writer(&mut stdout, &message)?;
                stdout.write_all(b"\n")?;
                stdout.flush()?;
            }
        }
    }
    Ok(())
}
