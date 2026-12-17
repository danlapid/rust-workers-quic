//! Production Cloudflare Worker serving HTTP/3 (QUIC) over inbound UDP using
//! `quinn` + `h3` + `rustls` (`ring`) compiled to `wasm32-unknown-emscripten`.
//!
//! - `#[event(connect)]` receives inbound UDP flows (from Spectrum UDP in prod
//!   or `wrangler dev` locally) and terminates QUIC + TLS 1.3 + HTTP/3 in Rust.
//! - `#[event(fetch)]` serves an HTTP status/health endpoint.

mod tls;
mod udp;

use std::sync::Arc;
use std::time::Duration;

use bytes::{Buf, Bytes};
use http::{Method, Request as HttpRequest, Response as HttpResponse, StatusCode};
use quinn::{Endpoint, EndpointConfig, TokioRuntime};
use serde::Serialize;
use worker::{
    console_debug, console_error, console_log, event, worker_sys, Context, Env, Error, Request,
    Response,
};

use crate::udp::WorkerUdpHandle;

fn main() {}

#[derive(Serialize)]
struct StatusBody<'a> {
    ok: bool,
    stack: &'static str,
    tls: &'static str,
    protocol: &'a str,
    cert_mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    peer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'static str>,
}

#[event(fetch)]
async fn fetch(req: Request, env: Env, _ctx: Context) -> worker::Result<Response> {
    let cert_mode = tls::cert_mode(&env).as_str();
    match req.path().as_str() {
        "/health" => Response::from_json(&StatusBody {
            ok: true,
            stack: "quinn",
            tls: "rustls+ring",
            protocol: "HTTP",
            cert_mode,
            peer: None,
            path: Some("/health".to_string()),
            message: None,
        }),
        "/" => Response::from_json(&StatusBody {
            ok: true,
            stack: "quinn",
            tls: "rustls+ring",
            protocol: "HTTP",
            cert_mode,
            peer: None,
            path: Some("/".to_string()),
            message: Some("Send HTTP/3 over UDP to this Worker's Spectrum UDP endpoint."),
        }),
        _ => Response::error("Not Found", 404),
    }
}

#[event(connect(udp))]
async fn connect(socket: worker_sys::Socket, env: Env, _ctx: Context) -> worker::Result<()> {
    if socket.protocol().as_deref() != Some("udp") {
        return Err(Error::RustError(format!(
            "quinn-h3-worker expects UDP ingress, got {:?}",
            socket.protocol()
        )));
    }

    let (server_config, cert_mode) = tls::load_server_config(&env)
        .map_err(|e| Error::RustError(format!("TLS config error: {e:#}")))?;
    let handle = WorkerUdpHandle::from_inbound(socket)
        .await
        .map_err(|e| Error::RustError(format!("UDP init error: {e:#}")))?;

    let peer = handle.peer_addr;
    let flow_closed = handle.flow_closed.clone();

    let endpoint = Endpoint::new_with_abstract_socket(
        EndpointConfig::default(),
        Some(server_config),
        handle.socket.clone(),
        Arc::new(TokioRuntime),
    )
    .map_err(|e| Error::RustError(format!("quinn endpoint error: {e}")))?;

    // Serve QUIC connections arriving on this peer's UDP flow until the flow
    // closes or the client finishes its session.
    let closed_fut = flow_closed.notified();
    tokio::pin!(closed_fut);

    loop {
        let incoming = tokio::select! {
            _ = &mut closed_fut => break,
            inc = endpoint.accept() => match inc {
                Some(inc) => inc,
                None => break,
            },
        };

        let cert_mode_str = cert_mode.as_str();
        let connection = tokio::select! {
            _ = &mut closed_fut => break,
            conn = incoming => match conn {
                Ok(conn) => conn,
                Err(e) => {
                    console_error!("quinn handshake failed from {peer}: {e}");
                    continue;
                }
            },
        };

        console_log!("quinn QUIC connection established from {peer}");
        if let Err(e) = serve_h3_connection(connection, peer.to_string(), cert_mode_str).await {
            let msg = format!("{e:#}");
            if msg.contains("absence of any error") || msg.contains("H3_NO_ERROR") {
                console_debug!("quinn H3 connection closed cleanly ({peer})");
            } else {
                console_error!("quinn H3 connection ended ({peer}): {msg}");
            }
        }
        // Give the outbound writer task a moment to flush CONNECTION_CLOSE frames.
        tokio::time::sleep(Duration::from_millis(25)).await;
        break;
    }

    endpoint.close(0u32.into(), b"done");
    tokio::time::sleep(Duration::from_millis(10)).await;
    handle.close();
    Ok(())
}

async fn serve_h3_connection(
    connection: quinn::Connection,
    peer: String,
    cert_mode: &'static str,
) -> anyhow::Result<()> {
    let mut h3_conn: h3::server::Connection<h3_quinn::Connection, Bytes> =
        h3::server::Connection::new(h3_quinn::Connection::new(connection)).await?;

    while let Some(resolver) = h3_conn.accept().await? {
        let (req, stream) = resolver.resolve_request().await?;
        let peer = peer.clone();
        tokio::task::spawn_local(async move {
            if let Err(e) = handle_h3_request(req, stream, peer, cert_mode).await {
                console_error!("quinn H3 request error: {e:#}");
            }
        });
    }
    Ok(())
}

async fn handle_h3_request(
    req: HttpRequest<()>,
    mut stream: h3::server::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>,
    peer: String,
    cert_mode: &'static str,
) -> anyhow::Result<()> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    let (status, content_type, body) = match (method, path.as_str()) {
        (Method::GET, "/") => {
            let payload = serde_json::to_vec(&StatusBody {
                ok: true,
                stack: "quinn",
                tls: "rustls+ring",
                protocol: "HTTP/3",
                cert_mode,
                peer: Some(peer),
                path: Some(path),
                message: Some("Hello from HTTP/3 on Cloudflare Workers (quinn)!"),
            })?;
            (StatusCode::OK, "application/json", Bytes::from(payload))
        }
        (Method::GET, "/health") => {
            let payload = serde_json::to_vec(&StatusBody {
                ok: true,
                stack: "quinn",
                tls: "rustls+ring",
                protocol: "HTTP/3",
                cert_mode,
                peer: Some(peer),
                path: Some(path),
                message: None,
            })?;
            (StatusCode::OK, "application/json", Bytes::from(payload))
        }
        (Method::POST, "/echo") => {
            let mut echoed = Vec::new();
            while let Some(mut chunk) = stream.recv_data().await? {
                while chunk.has_remaining() {
                    let slice = chunk.chunk();
                    echoed.extend_from_slice(slice);
                    let n = slice.len();
                    chunk.advance(n);
                }
            }
            (
                StatusCode::OK,
                "application/octet-stream",
                Bytes::from(echoed),
            )
        }
        _ => {
            let payload = serde_json::to_vec(&serde_json::json!({
                "ok": false,
                "error": "not found",
                "path": path,
            }))?;
            (
                StatusCode::NOT_FOUND,
                "application/json",
                Bytes::from(payload),
            )
        }
    };

    let response = HttpResponse::builder()
        .status(status)
        .header("content-type", content_type)
        .header("server", "rust-workers-quic/quinn")
        .body(())?;

    stream.send_response(response).await?;
    if !body.is_empty() {
        stream.send_data(body).await?;
    }
    stream.finish().await?;
    Ok(())
}
