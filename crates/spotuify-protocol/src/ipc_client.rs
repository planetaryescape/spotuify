use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{bail, Result};
use futures::{SinkExt, StreamExt};
use tokio::time::timeout;
use tokio_util::codec::Framed;

use crate::ipc_stream::{self, IpcStream};
use crate::{
    DaemonEvent, IpcCodec, IpcMessage, IpcPayload, MutationId, OperationSource, Request, Response,
};

pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAINTENANCE_REQUEST_TIMEOUT: Duration = Duration::from_secs(600);
pub const LIBRARY_LIST_PAGE_LIMIT: u32 = 2_000;
pub const LIBRARY_LIST_FRAME_ERROR: &str = "LibraryList page exceeds the IPC frame limit";

pub fn request_timeout(request: &Request) -> Duration {
    match request {
        Request::Reindex | Request::Sync { .. } | Request::AnalyticsRebuild { .. } => {
            MAINTENANCE_REQUEST_TIMEOUT
        }
        _ => DEFAULT_REQUEST_TIMEOUT,
    }
}

/// Default daemon socket path. Same resolution logic as the daemon
/// uses to pick where to bind; honours `SPOTUIFY_SOCKET` override.
pub fn default_socket_path() -> std::path::PathBuf {
    crate::paths::socket_path()
}

pub struct IpcClient {
    framed: Framed<IpcStream, IpcCodec>,
    next_id: AtomicU64,
    source: Option<OperationSource>,
    events_subscribed: bool,
    pending_events: VecDeque<DaemonEvent>,
}

impl IpcClient {
    pub async fn connect() -> Result<Self> {
        Self::connect_to(&default_socket_path()).await
    }

    pub async fn connect_with_source(source: OperationSource) -> Result<Self> {
        Self::connect_to_with_source(&default_socket_path(), source).await
    }

    pub async fn connect_to(socket_path: &Path) -> Result<Self> {
        Self::connect_to_inner(socket_path, None).await
    }

    pub async fn connect_to_with_source(
        socket_path: &Path,
        source: OperationSource,
    ) -> Result<Self> {
        Self::connect_to_inner(socket_path, Some(source)).await
    }

    async fn connect_to_inner(socket_path: &Path, source: Option<OperationSource>) -> Result<Self> {
        let stream = ipc_stream::connect(socket_path).await.map_err(|err| {
            anyhow::anyhow!(
                "Cannot connect to daemon at {}: {}. Try: spotuify daemon start",
                socket_path.display(),
                err
            )
        })?;
        Ok(Self {
            framed: Framed::new(stream, IpcCodec::new()),
            next_id: AtomicU64::new(1),
            source,
            events_subscribed: false,
            pending_events: VecDeque::new(),
        })
    }

    pub async fn request(&mut self, request: Request) -> Result<Response> {
        let mutation_id = request.requires_mutation_id().then(MutationId::new_v7);
        let duration = request_timeout(&request);
        self.request_with_mutation_id_and_timeout(request, mutation_id, duration)
            .await
    }

    /// Send a request with a caller-owned mutation key. Retry paths must use
    /// this method so a lost response cannot execute the remote write twice.
    pub async fn request_with_mutation_id(
        &mut self,
        request: Request,
        mutation_id: Option<MutationId>,
    ) -> Result<Response> {
        let duration = request_timeout(&request);
        self.request_with_mutation_id_and_timeout(request, mutation_id, duration)
            .await
    }

    pub async fn request_with_timeout(
        &mut self,
        request: Request,
        duration: Duration,
    ) -> Result<Response> {
        let mutation_id = request.requires_mutation_id().then(MutationId::new_v7);
        self.request_with_mutation_id_and_timeout(request, mutation_id, duration)
            .await
    }

    pub async fn request_with_mutation_id_and_timeout(
        &mut self,
        request: Request,
        mutation_id: Option<MutationId>,
        duration: Duration,
    ) -> Result<Response> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        // The SEND sits inside the timeout too: "every external op has
        // a timeout" — a wedged daemon with a full socket buffer used
        // to hang the client forever before the receive deadline even
        // started.
        timeout(duration, async {
            self.framed
                .send(IpcMessage {
                    id,
                    source: self.source,
                    mutation_id,
                    payload: IpcPayload::Request(request),
                })
                .await?;
            loop {
                match self.framed.next().await {
                    Some(Ok(message)) => match message.payload {
                        IpcPayload::Response(response) if message.id == id => return Ok(response),
                        IpcPayload::Event(event) => self.pending_events.push_back(event),
                        IpcPayload::Response(_) if message.id < id => {
                            // Late ack from an earlier fire-and-forget
                            // send (the lazy SubscribeEvents): harmless,
                            // skip it. Bailing here crashed long-running
                            // `lyrics follow` sessions when a track
                            // change raced the subscribe ack.
                        }
                        IpcPayload::Response(_) => bail!(
                            "IPC protocol error: received response id {} while waiting for {id}",
                            message.id
                        ),
                        IpcPayload::Request(_) => bail!(
                            "IPC protocol error: received request while waiting for response {id}"
                        ),
                    },
                    Some(Err(err)) => bail!("{}", describe_ipc_failure(&err.to_string())),
                    None => bail!(
                        "Daemon connection closed unexpectedly. Retry or run `spotuify daemon restart`."
                    ),
                }
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("IPC request timed out after {}", format_timeout(duration)))?
    }

    pub async fn next_event(&mut self) -> Result<DaemonEvent> {
        if let Some(event) = self.pending_events.pop_front() {
            return Ok(event);
        }
        self.subscribe_events().await?;
        loop {
            match self.framed.next().await {
                Some(Ok(message)) => match message.payload {
                    IpcPayload::Event(event) => return Ok(event),
                    IpcPayload::Response(_) | IpcPayload::Request(_) => {}
                },
                Some(Err(err)) => bail!("{}", describe_ipc_failure(&err.to_string())),
                None => bail!(
                    "Daemon connection closed unexpectedly. Retry or run `spotuify daemon restart`."
                ),
            }
        }
    }

    /// Opt this connection into the daemon's event broadcast. Streaming
    /// flows (SearchStream/SearchPage) MUST call this BEFORE sending
    /// their request: events broadcast before the subscribe frame are
    /// not replayed, so an early page was silently lost.
    pub async fn subscribe_events(&mut self) -> Result<()> {
        if self.events_subscribed {
            return Ok(());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.framed
            .send(IpcMessage {
                id,
                source: self.source,
                mutation_id: None,
                payload: IpcPayload::Request(Request::SubscribeEvents {
                    provider_policy: true,
                }),
            })
            .await?;
        self.events_subscribed = true;
        Ok(())
    }
}

fn format_timeout(duration: Duration) -> String {
    if duration.as_millis() < 1_000 {
        format!("{}ms", duration.as_millis())
    } else {
        format!("{}s", duration.as_secs())
    }
}

fn describe_ipc_failure(message: &str) -> String {
    if message.contains("unknown variant") || message.contains("missing field") {
        format!("IPC protocol mismatch: {message}. Restart the daemon after upgrading.")
    } else {
        format!("IPC error: {message}")
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::panic, clippy::unwrap_used)]

    use std::path::PathBuf;
    use std::time::Duration;

    use futures::{SinkExt, StreamExt};
    use tempfile::TempDir;
    use tokio_util::codec::Framed;

    use super::{default_socket_path, IpcClient};
    use crate::ipc_stream::IpcListener;
    use crate::{DaemonEvent, IpcCodec, IpcMessage, IpcPayload, Request, Response, ResponseData};

    #[test]
    fn library_list_defaults_to_the_first_page_on_old_wire_requests() {
        let request: Request = serde_json::from_str(r#"{"cmd":"library-list","limit":100}"#)
            .expect("decode older library request");
        assert!(matches!(
            request,
            Request::LibraryList {
                limit: 100,
                offset: 0,
                provider: None
            }
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn maintenance_request_can_receive_a_reply_after_thirty_seconds() {
        let temp = TempDir::new().unwrap();
        let socket = test_ipc_path(&temp, "maintenance.sock");
        let mut listener = IpcListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let mut framed = Framed::new(stream, IpcCodec::new());
            let request = framed.next().await.unwrap().unwrap();
            assert!(matches!(
                request.payload,
                IpcPayload::Request(Request::Reindex)
            ));
            tokio::time::sleep(Duration::from_secs(31)).await;
            framed
                .send(IpcMessage {
                    id: request.id,
                    source: None,
                    mutation_id: None,
                    payload: IpcPayload::Response(Response::Ok {
                        data: ResponseData::Reindex {
                            stats: crate::ReindexStats {
                                indexed: 0,
                                index_documents: 0,
                            },
                        },
                    }),
                })
                .await
                .unwrap();
        });
        let mut client = IpcClient::connect_to(&socket).await.unwrap();

        let response = client
            .request_with_mutation_id(Request::Reindex, None)
            .await
            .unwrap();

        assert!(matches!(
            response,
            Response::Ok {
                data: ResponseData::Reindex { .. }
            }
        ));
    }

    #[test]
    fn maintenance_requests_share_the_daemon_timeout() {
        for request in [
            Request::Reindex,
            Request::Sync {
                target: crate::SyncTargetData::Library,
                provider: None,
            },
            Request::AnalyticsRebuild { since_ms: None },
        ] {
            assert_eq!(super::request_timeout(&request), Duration::from_secs(600));
        }
        assert_eq!(
            super::request_timeout(&Request::Ping),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn default_socket_path_uses_shared_runtime_resolver() {
        let _guard = crate::TEST_ENV_LOCK
            .lock()
            .expect("env lock should not be poisoned");
        std::env::remove_var("SPOTUIFY_SOCKET");
        std::env::set_var("SPOTUIFY_RUNTIME_DIR", "/tmp/spotuify-runtime-test");

        #[cfg(unix)]
        assert_eq!(
            default_socket_path(),
            PathBuf::from("/tmp/spotuify-runtime-test/daemon.sock")
        );
        #[cfg(windows)]
        assert!(
            default_socket_path()
                .to_string_lossy()
                .starts_with(r"\\.\pipe\"),
            "windows IPC should use a named-pipe address"
        );

        std::env::remove_var("SPOTUIFY_RUNTIME_DIR");
    }

    #[cfg(unix)]
    fn test_ipc_path(temp: &TempDir, name: &str) -> PathBuf {
        temp.path().join(name)
    }

    #[cfg(windows)]
    fn test_ipc_path(_temp: &TempDir, name: &str) -> PathBuf {
        PathBuf::from(format!(
            r"\\.\pipe\spotuify-test-{}-{name}",
            std::process::id()
        ))
    }

    #[tokio::test]
    async fn request_with_timeout_returns_actionable_error_when_daemon_stalls() {
        let temp = TempDir::new().unwrap();
        let socket = test_ipc_path(&temp, "stall.sock");
        let mut listener = IpcListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let _stream = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
        });
        let mut client = IpcClient::connect_to(&socket).await.unwrap();

        let err = client
            .request_with_timeout(Request::Ping, Duration::from_millis(20))
            .await
            .unwrap_err();

        assert!(
            err.to_string().contains("IPC request timed out after 20ms"),
            "timeout should be surfaced to callers, got {err:#}"
        );
    }

    #[tokio::test]
    async fn request_buffers_events_that_arrive_before_matching_response() {
        let temp = TempDir::new().unwrap();
        let socket = test_ipc_path(&temp, "events.sock");
        let mut listener = IpcListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let mut framed = Framed::new(stream, IpcCodec::new());
            let request = framed.next().await.unwrap().unwrap();
            framed
                .send(IpcMessage {
                    id: 0,
                    source: None,
                    mutation_id: None,
                    payload: IpcPayload::Event(DaemonEvent::ShutdownRequested),
                })
                .await
                .unwrap();
            framed
                .send(IpcMessage {
                    id: request.id,
                    source: None,
                    mutation_id: None,
                    payload: IpcPayload::Response(Response::Ok {
                        data: ResponseData::Pong,
                    }),
                })
                .await
                .unwrap();
        });
        let mut client = IpcClient::connect_to(&socket).await.unwrap();

        let response = client
            .request_with_timeout(Request::Ping, Duration::from_secs(1))
            .await
            .unwrap();

        assert!(matches!(
            response,
            Response::Ok {
                data: ResponseData::Pong
            }
        ));
        assert!(matches!(
            client.next_event().await.unwrap(),
            DaemonEvent::ShutdownRequested
        ));
    }

    #[tokio::test]
    async fn request_sends_configured_operation_source() {
        let temp = TempDir::new().expect("temp dir should be created");
        let socket = test_ipc_path(&temp, "source.sock");
        let mut listener = IpcListener::bind(&socket).expect("listener should bind");
        tokio::spawn(async move {
            let stream = listener.accept().await.expect("client should connect");
            let mut framed = Framed::new(stream, IpcCodec::new());
            let request = framed
                .next()
                .await
                .expect("client should send a frame")
                .expect("request frame should decode");
            assert_eq!(request.source, Some(crate::OperationSource::Tui));
            framed
                .send(IpcMessage {
                    id: request.id,
                    source: None,
                    mutation_id: None,
                    payload: IpcPayload::Response(Response::Ok {
                        data: ResponseData::Pong,
                    }),
                })
                .await
                .expect("response should send");
        });
        let mut client = IpcClient::connect_to_with_source(&socket, crate::OperationSource::Tui)
            .await
            .expect("client should connect");

        let response = client
            .request_with_timeout(Request::Ping, Duration::from_secs(1))
            .await
            .expect("request should receive pong");

        assert!(matches!(
            response,
            Response::Ok {
                data: ResponseData::Pong
            }
        ));
    }

    #[tokio::test]
    async fn next_event_returns_broadcast_daemon_events() {
        let temp = TempDir::new().unwrap();
        let socket = test_ipc_path(&temp, "event-stream.sock");
        let mut listener = IpcListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let mut framed = Framed::new(stream, IpcCodec::new());
            let subscribe = framed.next().await.unwrap().unwrap();
            assert!(matches!(
                subscribe.payload,
                IpcPayload::Request(Request::SubscribeEvents {
                    provider_policy: true
                })
            ));
            framed
                .send(IpcMessage {
                    id: 0,
                    source: None,
                    mutation_id: None,
                    payload: IpcPayload::Event(DaemonEvent::QueueChanged {
                        action: "queue".to_string(),
                        uris: vec!["spotify:track:1".to_string()],
                        queue: None,
                    }),
                })
                .await
                .unwrap();
        });
        let mut client = IpcClient::connect_to(&socket).await.unwrap();

        let event = client.next_event().await.unwrap();

        assert_eq!(
            event,
            DaemonEvent::QueueChanged {
                action: "queue".to_string(),
                uris: vec!["spotify:track:1".to_string()],
                queue: None,
            }
        );
    }
}
