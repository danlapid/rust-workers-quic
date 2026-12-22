//! Standard Rust HTTP/3 server (`quinn` + `h3` + `rustls`/`ring`).
//!
//! Runs natively (`cargo run`) or on Cloudflare Workers (`worker-build --emscripten`)
//! over `node:dgram` using the exact same `quinn::Endpoint::server` code.

mod tls;

use std::net::SocketAddr;

use anyhow::Result;
use bytes::{Buf, Bytes};
use http::{Method, Request, Response, StatusCode};

async fn run_server(addr: SocketAddr, pem: Option<(String, String)>) -> Result<()> {
    let cfg = tls::server_config(pem.as_ref().map(|(c, k)| (c.as_str(), k.as_str())))?;
    let endpoint = quinn::Endpoint::server(cfg, addr)?;
    println!("quinn HTTP/3 server listening on {}", endpoint.local_addr()?);

    while let Some(incoming) = endpoint.accept().await {
        let peer = incoming.remote_address();
        tokio::spawn(async move {
            let conn = match incoming.await {
                Ok(c) => c,
                Err(e) => return eprintln!("handshake failed ({peer}): {e}"),
            };
            if let Err(e) = serve_connection(conn, peer).await {
                let msg = format!("{e:#}");
                if !msg.contains("absence of any error") && !msg.contains("H3_NO_ERROR") {
                    eprintln!("connection ended ({peer}): {msg}");
                }
            }
        });
    }
    Ok(())
}

async fn serve_connection(conn: quinn::Connection, peer: SocketAddr) -> Result<()> {
    let mut h3 = h3::server::Connection::new(h3_quinn::Connection::new(conn)).await?;
    while let Some(resolver) = h3.accept().await? {
        let (req, stream) = resolver.resolve_request().await?;
        tokio::spawn(async move {
            if let Err(e) = handle_request(req, stream, peer).await {
                eprintln!("request error ({peer}): {e:#}");
            }
        });
    }
    Ok(())
}

async fn handle_request(
    req: Request<()>,
    mut stream: h3::server::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>,
    peer: SocketAddr,
) -> Result<()> {
    let (status, content_type, body) = match (req.method(), req.uri().path()) {
        (&Method::GET, "/") => (
            StatusCode::OK,
            "application/json",
            Bytes::from(format!(
                r#"{{"ok":true,"stack":"quinn","protocol":"HTTP/3","peer":"{peer}","path":"/"}}"#
            )),
        ),
        (&Method::GET, "/health") => (
            StatusCode::OK,
            "application/json",
            Bytes::from(r#"{"ok":true,"stack":"quinn","protocol":"HTTP/3"}"#),
        ),
        (&Method::POST, "/echo") => {
            let mut echoed = Vec::new();
            while let Some(mut chunk) = stream.recv_data().await? {
                while chunk.has_remaining() {
                    let s = chunk.chunk();
                    echoed.extend_from_slice(s);
                    let n = s.len();
                    chunk.advance(n);
                }
            }
            (StatusCode::OK, "application/octet-stream", Bytes::from(echoed))
        }
        _ => (
            StatusCode::NOT_FOUND,
            "application/json",
            Bytes::from(r#"{"ok":false,"error":"not found"}"#),
        ),
    };

    let resp = Response::builder()
        .status(status)
        .header("content-type", content_type)
        .body(())?;
    stream.send_response(resp).await?;
    if !body.is_empty() {
        stream.send_data(body).await?;
    }
    stream.finish().await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Entrypoint: native CLI (`cargo run`) or Cloudflare Workers (`connect_udp`)
// ---------------------------------------------------------------------------

#[cfg(not(target_os = "emscripten"))]
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(4433);
    let pem = std::env::var("TLS_CERT_PEM")
        .ok()
        .zip(std::env::var("TLS_KEY_PEM").ok());
    run_server(SocketAddr::from(([0, 0, 0, 0], port)), pem).await
}

#[cfg(target_os = "emscripten")]
fn main() {}

#[cfg(target_os = "emscripten")]
#[wasm_bindgen::prelude::wasm_bindgen(experimental_tokio)]
pub async fn connect_udp(
    socket: worker::worker_sys::Socket,
    env: worker::Env,
    _ctx: wasm_bindgen::JsValue,
) -> std::result::Result<(), wasm_bindgen::JsValue> {
    use std::sync::atomic::{AtomicBool, Ordering};

    static STARTED: AtomicBool = AtomicBool::new(false);
    if !STARTED.swap(true, Ordering::Relaxed) {
        let port: u16 = env
            .var("PORT")
            .ok()
            .and_then(|v| v.to_string().parse().ok())
            .unwrap_or(0); // 0 claims the declared UDP listener port via node:dgram
        let pem = env
            .secret("TLS_CERT_PEM")
            .ok()
            .zip(env.secret("TLS_KEY_PEM").ok())
            .map(|(c, k)| (c.to_string(), k.to_string()));
        let addr = SocketAddr::from(([0, 0, 0, 0], port));
        tokio::spawn(async move {
            if let Err(e) = run_server(addr, pem).await {
                eprintln!("quinn server error: {e:#}");
            }
        });
        // Let the server bind before routing the first inbound flow.
        tokio::task::yield_now().await;
    }

    worker::Socket::from(socket)
        .handle_as_node_connection()
        .await
        .map_err(|e| wasm_bindgen::JsValue::from_str(&e.to_string()))
}
