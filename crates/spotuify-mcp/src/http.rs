//! Streamable HTTP transport for MCP.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST, ORIGIN};
use axum::http::uri::Authority;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::Value;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use url::{Host, Url};

use crate::{server::handle_message, RpcError, RpcRequest, RpcResponse};

type HeaderResult = Result<(), Box<Response>>;

#[derive(Clone)]
struct HttpState {
    token_digest: [u8; 32],
}

impl HttpState {
    fn new(token: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !token.trim().is_empty(),
            "SPOTUIFY_MCP_TOKEN must not be empty or whitespace-only"
        );
        Ok(Self {
            token_digest: Sha256::digest(token.as_bytes()).into(),
        })
    }
}

pub async fn serve(addr: SocketAddr) -> anyhow::Result<()> {
    ensure_loopback(addr)?;
    let token = std::env::var("SPOTUIFY_MCP_TOKEN")
        .map_err(|_| anyhow::anyhow!("SPOTUIFY_MCP_TOKEN is required for HTTP MCP transport"))?;
    serve_with_token(addr, &token).await
}

async fn serve_with_token(addr: SocketAddr, token: &str) -> anyhow::Result<()> {
    let state = HttpState::new(token)?;
    let listener = TcpListener::bind(addr).await?;
    serve_listener(listener, state).await
}

async fn serve_listener(listener: TcpListener, state: HttpState) -> anyhow::Result<()> {
    let app = Router::new()
        .route("/mcp", post(post_mcp).get(get_mcp))
        .with_state(state);
    axum::serve(listener, app).await?;
    Ok(())
}

fn ensure_loopback(addr: SocketAddr) -> anyhow::Result<()> {
    anyhow::ensure!(
        addr.ip().is_loopback(),
        "MCP HTTP must bind to a loopback address; got {addr}"
    );
    Ok(())
}

async fn get_mcp(State(state): State<HttpState>, headers: HeaderMap) -> Response {
    if let Err(response) = validate_headers(&state, &headers, false) {
        return *response;
    }

    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(axum::http::header::ALLOW, "POST")],
        "SSE is not supported by this endpoint",
    )
        .into_response()
}

async fn post_mcp(State(state): State<HttpState>, request: Request<Body>) -> Response {
    let (parts, body) = request.into_parts();
    if let Err(response) = validate_headers(&state, &parts.headers, true) {
        return *response;
    }

    let bytes = match axum::body::to_bytes(body, 1024 * 1024).await {
        Ok(bytes) => bytes,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, None, format!("body: {err}")),
    };
    let request: RpcRequest = match serde_json::from_slice(&bytes) {
        Ok(request) => request,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, None, format!("parse: {err}")),
    };

    match handle_message(request).await {
        Some(response) => Json(response).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

fn validate_headers(state: &HttpState, headers: &HeaderMap, require_accept: bool) -> HeaderResult {
    validate_auth(state, headers)?;
    validate_host(headers)?;
    validate_origin(headers)?;
    if require_accept {
        validate_accept(headers)?;
    }
    Ok(())
}

fn validate_auth(state: &HttpState, headers: &HeaderMap) -> HeaderResult {
    let token = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.as_bytes().strip_prefix(b"Bearer "));
    if token.is_some_and(|token| {
        let digest: [u8; 32] = Sha256::digest(token).into();
        bool::from(digest.ct_eq(&state.token_digest))
    }) {
        return Ok(());
    }
    Err(Box::new(json_error(
        StatusCode::UNAUTHORIZED,
        None,
        "missing or invalid bearer token",
    )))
}

fn validate_host(headers: &HeaderMap) -> HeaderResult {
    let allowed = headers
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<Authority>().ok())
        .filter(|authority| !authority.as_str().contains('@'))
        .and_then(|authority| Host::parse(authority.host()).ok())
        .is_some_and(is_loopback_host);
    if allowed {
        Ok(())
    } else {
        Err(Box::new(json_error(
            StatusCode::FORBIDDEN,
            None,
            "invalid Host",
        )))
    }
}

fn validate_origin(headers: &HeaderMap) -> HeaderResult {
    let Some(origin) = headers.get(ORIGIN) else {
        return Ok(());
    };
    let allowed = origin
        .to_str()
        .ok()
        .and_then(|origin| Url::parse(origin).ok())
        .is_some_and(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.username().is_empty()
                && url.password().is_none()
                && url.host().is_some_and(is_loopback_host)
        });
    if allowed {
        Ok(())
    } else {
        Err(Box::new(json_error(
            StatusCode::FORBIDDEN,
            None,
            "invalid Origin",
        )))
    }
}

fn is_loopback_host(host: Host<impl AsRef<str>>) -> bool {
    match host {
        Host::Domain(host) => host.as_ref().eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip == Ipv4Addr::LOCALHOST,
        Host::Ipv6(ip) => ip == Ipv6Addr::LOCALHOST,
    }
}

fn validate_accept(headers: &HeaderMap) -> HeaderResult {
    let accept = headers
        .get(ACCEPT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if accept.contains("application/json") && accept.contains("text/event-stream") {
        Ok(())
    } else {
        Err(Box::new(json_error(
            StatusCode::NOT_ACCEPTABLE,
            None,
            "Accept must include application/json and text/event-stream",
        )))
    }
}

fn json_error(status: StatusCode, id: Option<Value>, message: impl Into<String>) -> Response {
    let response = RpcResponse {
        jsonrpc: "2.0",
        id: id.unwrap_or(Value::Null),
        result: None,
        error: Some(RpcError::invalid_request(message.into())),
    };
    (status, [(CONTENT_TYPE, "application/json")], Json(response)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn test_server() -> (String, tokio::task::JoinHandle<anyhow::Result<()>>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test listener should bind");
        let addr = listener.local_addr().expect("listener has local addr");
        let state = HttpState::new("test-bearer-token").expect("valid test token");
        let server = tokio::spawn(serve_listener(listener, state));
        (format!("http://{addr}/mcp"), server)
    }

    #[tokio::test]
    async fn http_post_requires_bearer_token_and_loopback_host_and_origin() {
        let (url, server) = test_server().await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");
        let body = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}});
        for (token, host, origin, expected) in [
            (
                None,
                "localhost",
                "http://localhost",
                StatusCode::UNAUTHORIZED,
            ),
            (
                Some("wrong-bearer-key!"),
                "localhost",
                "http://localhost",
                StatusCode::UNAUTHORIZED,
            ),
            (
                Some("test-bearer-token"),
                "evil.example",
                "http://localhost",
                StatusCode::FORBIDDEN,
            ),
            (
                Some("test-bearer-token"),
                "localhost",
                "https://evil.example",
                StatusCode::FORBIDDEN,
            ),
            (
                Some("test-bearer-token"),
                "127.0.0.1:1234",
                "http://127.0.0.1:1234",
                StatusCode::OK,
            ),
            (
                Some("test-bearer-token"),
                "localhost",
                "http://localhost",
                StatusCode::OK,
            ),
            (
                Some("test-bearer-token"),
                "[::1]:1234",
                "http://[::1]:1234",
                StatusCode::OK,
            ),
        ] {
            let req = client
                .post(&url)
                .header(HOST, host)
                .header(ORIGIN, origin)
                .header(ACCEPT, "application/json, text/event-stream")
                .json(&body);
            let req = match token {
                Some(token) => req.bearer_auth(token),
                None => req,
            };
            let response = req.send().await.expect("HTTP response");
            assert_eq!(response.status(), expected, "Host {host}, Origin {origin}");
            if expected == StatusCode::OK {
                let value: Value = response.json().await.expect("JSON response");
                assert_eq!(value["result"]["serverInfo"]["name"], "spotuify-mcp");
            }
        }

        server.abort();
    }

    #[tokio::test]
    async fn http_notifications_return_202_with_an_empty_body() {
        let (url, server) = test_server().await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");
        for method in [
            "notifications/initialized",
            "notifications/cancelled",
            "ping",
        ] {
            let response = client
                .post(&url)
                .bearer_auth("test-bearer-token")
                .header(ACCEPT, "application/json, text/event-stream")
                .json(&json!({"jsonrpc":"2.0","method":method}))
                .send()
                .await
                .expect("HTTP response");
            assert_eq!(response.status(), StatusCode::ACCEPTED, "{method}");
            assert!(response.bytes().await.expect("response body").is_empty());
        }
        server.abort();
    }

    #[tokio::test]
    async fn http_get_returns_405_when_sse_is_not_supported() {
        let (url, server) = test_server().await;
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client")
            .get(url)
            .bearer_auth("test-bearer-token")
            .header(ACCEPT, "text/event-stream")
            .send()
            .await
            .expect("GET request should complete");
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);

        server.abort();
    }

    #[tokio::test]
    async fn http_startup_rejects_empty_and_whitespace_only_tokens_before_bind() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let addr = occupied.local_addr().expect("listener address");
        for token in ["", " \t\n"] {
            let err = serve_with_token(addr, token)
                .await
                .expect_err("blank token must be rejected");
            assert_eq!(
                err.to_string(),
                "SPOTUIFY_MCP_TOKEN must not be empty or whitespace-only"
            );
        }
    }

    #[test]
    fn http_bind_rejects_non_loopback_addresses() {
        let addr: SocketAddr = "0.0.0.0:7777".parse().expect("valid socket addr");
        let err = ensure_loopback(addr).expect_err("wildcard bind must be rejected");
        assert!(err.to_string().contains("loopback"));
    }
}
