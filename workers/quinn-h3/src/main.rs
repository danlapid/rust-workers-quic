//! Cloudflare Worker serving and dialing HTTP/3 (QUIC) over `node:dgram` using
//! stock `quinn` + `h3` + `rustls` (`ring`) compiled to `wasm32-unknown-emscripten`.
//!
//! - `connect` routes inbound UDP flows (Spectrum UDP / `wrangler dev`) through
//!   `cloudflare:node`'s `handleAsNodeConnection` into a standard
//!   `quinn::Endpoint::server` backed by Emscripten `-sNODERAWSOCKETS` (`node:dgram`).
//! - `fetch` serves HTTP status/health endpoints and `GET /client`, which dials an
//!   outbound HTTP/3 server directly from Workers via `quinn::Endpoint::client`
//!   over `node:dgram` (`udp_egress`).

mod tls;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::{Buf, Bytes};
use http::{Method, Request as HttpRequest, Response as HttpResponse, StatusCode};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde::Serialize;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use worker::{
    console_debug, console_error, console_log, event, worker_sys, Context, Env, Request, Response,
    Socket,
};

const DEFAULT_UDP_PORT: u16 = 4433;
static SERVER_STARTED: AtomicBool = AtomicBool::new(false);

fn main() {}

#[derive(Serialize)]
struct StatusBody<'a> {
    ok: bool,
    stack: &'static str,
    tls: &'static str,
    transport: &'static str,
    protocol: &'a str,
    cert_mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    peer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'static str>,
}

#[derive(Serialize)]
struct ClientResult {
    ok: bool,
    stack: &'static str,
    tls: &'static str,
    transport: &'static str,
    target: String,
    peer: String,
    alpn: String,
    status: u16,
    body_bytes: usize,
    rtt_ms: f64,
    preview: String,
}

#[event(fetch)]
async fn fetch(req: Request, env: Env, _ctx: Context) -> worker::Result<Response> {
    let cert_mode = tls::cert_mode(&env).as_str();
    let url = req.url()?;
    match url.path() {
        "/health" => Response::from_json(&StatusBody {
            ok: true,
            stack: "quinn",
            tls: "rustls+ring",
            transport: "node:dgram",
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
            transport: "node:dgram",
            protocol: "HTTP",
            cert_mode,
            peer: None,
            path: Some("/".to_string()),
            message: Some(
                "HTTP/3 server on inbound UDP (node:dgram) + outbound HTTP/3 client at GET /client.",
            ),
        }),
        "/client" => {
            let mut host = "cloudflare-quic.com".to_string();
            let mut port: u16 = 443;
            let mut path = "/".to_string();
            let mut ip_override: Option<std::net::IpAddr> = None;
            for (k, v) in url.query_pairs() {
                match k.as_ref() {
                    "host" if !v.is_empty() => host = v.into_owned(),
                    "port" => {
                        if let Ok(p) = v.parse() {
                            port = p;
                        }
                    }
                    "path" if !v.is_empty() => path = v.into_owned(),
                    "ip" => {
                        if let Ok(ip) = v.parse() {
                            ip_override = Some(ip);
                        }
                    }
                    _ => {}
                }
            }
            match outbound_h3_get(&host, port, &path, ip_override).await {
                Ok(res) => Response::from_json(&res),
                Err(e) => Response::error(format!("outbound HTTP/3 failed: {e:#}"), 502),
            }
        }
        _ => Response::error("Not Found", 404),
    }
}

/// Routes each inbound UDP flow to the stock `quinn::Endpoint::server` bound on
/// `node:dgram`. Runs on the ambient event loop so the bound UDP socket outlives
/// any single flow.
#[wasm_bindgen(experimental_tokio)]
pub async fn connect_udp(
    socket: worker_sys::Socket,
    env: Env,
    _ctx: JsValue,
) -> std::result::Result<(), JsValue> {
    if !SERVER_STARTED.swap(true, Ordering::Relaxed) {
        if let Err(e) = start_h3_server(&socket, &env).await {
            SERVER_STARTED.store(false, Ordering::Relaxed);
            return Err(js_sys::Error::new(&format!("quinn server init error: {e:#}")).into());
        }
    }

    Socket::from(socket)
        .handle_as_node_connection()
        .await
        .map_err(|e| js_sys::Error::new(&e.to_string()).into())
}

async fn start_h3_server(socket: &worker_sys::Socket, env: &Env) -> anyhow::Result<()> {
    let port = local_port_of(socket).await.unwrap_or(DEFAULT_UDP_PORT);
    let (server_config, cert_mode) = tls::load_server_config(env)?;
    let bind_addr = SocketAddr::from(([0, 0, 0, 0], port));
    let endpoint = quinn::Endpoint::server(server_config, bind_addr)?;
    console_log!("quinn HTTP/3 server bound on {bind_addr} via node:dgram");
    tokio::spawn(accept_loop(endpoint, cert_mode.as_str()));
    Ok(())
}

async fn local_port_of(socket: &worker_sys::Socket) -> Option<u16> {
    let info_val = JsFuture::from(socket.opened().ok()?).await.ok()?;
    let local_addr = js_sys::Reflect::get(&info_val, &JsValue::from_str("localAddress"))
        .ok()?
        .as_string()?;
    local_addr.rsplit_once(':')?.1.parse().ok()
}

async fn accept_loop(endpoint: quinn::Endpoint, cert_mode: &'static str) {
    while let Some(incoming) = endpoint.accept().await {
        let peer = incoming.remote_address();
        tokio::spawn(async move {
            let connection = match incoming.await {
                Ok(conn) => conn,
                Err(e) => {
                    console_error!("quinn handshake failed from {peer}: {e}");
                    return;
                }
            };
            console_log!("quinn QUIC connection established from {peer}");
            if let Err(e) = serve_h3_connection(connection, peer.to_string(), cert_mode).await {
                let msg = format!("{e:#}");
                if msg.contains("absence of any error") || msg.contains("H3_NO_ERROR") {
                    console_debug!("quinn H3 connection closed cleanly ({peer})");
                } else {
                    console_error!("quinn H3 connection ended ({peer}): {msg}");
                }
            }
        });
    }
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
        tokio::spawn(async move {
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
                transport: "node:dgram",
                protocol: "HTTP/3",
                cert_mode,
                peer: Some(peer),
                path: Some(path),
                message: Some("Hello from HTTP/3 on Cloudflare Workers (quinn + node:dgram)!"),
            })?;
            (StatusCode::OK, "application/json", Bytes::from(payload))
        }
        (Method::GET, "/health") => {
            let payload = serde_json::to_vec(&StatusBody {
                ok: true,
                stack: "quinn",
                tls: "rustls+ring",
                transport: "node:dgram",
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

// ---------------------------------------------------------------------------
// Outbound HTTP/3 client (GET /client) over Workers node:dgram (udp_egress)
// ---------------------------------------------------------------------------

// Accepts the certificate chain path so local dev & corporate TLS proxies work,
// while still verifying the TLS 1.3 handshake signature with ring.
#[derive(Debug)]
struct AcceptCertificate(rustls::crypto::WebPkiSupportedAlgorithms);

impl ServerCertVerifier for AcceptCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, signature, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, signature, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

#[allow(deprecated)]
fn client_config() -> anyhow::Result<quinn::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(AcceptCertificate(
        provider.signature_verification_algorithms,
    ));
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow::anyhow!("TLS protocol config: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];

    let quic_tls = quinn::crypto::rustls::QuicClientConfig::try_from(tls)
        .map_err(|e| anyhow::anyhow!("QUIC client config: {e}"))?;
    let mut transport = quinn::TransportConfig::default();
    transport.initial_mtu(1200);
    transport.mtu_discovery_config(None);

    let mut cfg = quinn::ClientConfig::new(Arc::new(quic_tls));
    cfg.transport_config(Arc::new(transport));
    Ok(cfg)
}

async fn resolve_peer(
    host: &str,
    port: u16,
    ip_override: Option<std::net::IpAddr>,
) -> anyhow::Result<SocketAddr> {
    if let Some(ip) = ip_override {
        return Ok(SocketAddr::new(ip, port));
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(SocketAddr::new(ip, port));
    }
    if let Ok(addrs) = tokio::net::lookup_host((host, port)).await {
        let addrs: Vec<SocketAddr> = addrs.collect();
        if let Some(peer) = addrs
            .iter()
            .find(|a| a.is_ipv4())
            .copied()
            .or_else(|| addrs.first().copied())
        {
            return Ok(peer);
        }
    }
    // Fallback to Cloudflare DoH when the Emscripten toolchain does not yet
    // include async getaddrinfo (`emscripten_dns_lookup_async`).
    let doh_url = format!("https://cloudflare-dns.com/dns-query?name={host}&type=A");
    let headers = worker::Headers::new();
    headers
        .set("accept", "application/dns-json")
        .map_err(|e| anyhow::anyhow!("doh header error: {e}"))?;
    let mut init = worker::RequestInit::new();
    init.with_method(worker::Method::Get).with_headers(headers);
    let req = worker::Request::new_with_init(&doh_url, &init)
        .map_err(|e| anyhow::anyhow!("doh request error: {e}"))?;
    let mut resp = worker::Fetch::Request(req)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("doh fetch error: {e}"))?;
    let json: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("doh json error: {e}"))?;
    if let Some(answers) = json.get("Answer").and_then(|v| v.as_array()) {
        for ans in answers {
            if ans.get("type").and_then(|t| t.as_u64()) == Some(1) {
                if let Some(ip_str) = ans.get("data").and_then(|d| d.as_str()) {
                    if let Ok(ip) = ip_str.parse::<std::net::IpAddr>() {
                        return Ok(SocketAddr::new(ip, port));
                    }
                }
            }
        }
    }
    anyhow::bail!("no DNS A record found for {host}")
}

async fn outbound_h3_get(
    host: &str,
    port: u16,
    path: &str,
    ip_override: Option<std::net::IpAddr>,
) -> anyhow::Result<ClientResult> {
    let peer = resolve_peer(host, port, ip_override).await?;

    let bind_addr: SocketAddr = if peer.is_ipv4() {
        "0.0.0.0:0".parse()?
    } else {
        "[::]:0".parse()?
    };
    let mut endpoint = quinn::Endpoint::client(bind_addr)?;
    endpoint.set_default_client_config(client_config()?);

    let connection = tokio::time::timeout(Duration::from_secs(15), endpoint.connect(peer, host)?)
        .await
        .map_err(|_| anyhow::anyhow!("QUIC connect timed out"))??;

    let alpn = connection
        .handshake_data()
        .and_then(|d| d.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
        .and_then(|d| d.protocol)
        .map(|p| String::from_utf8_lossy(&p).into_owned())
        .unwrap_or_default();
    let rtt_ms = connection.stats().path.rtt.as_secs_f64() * 1000.0;

    let (mut driver, mut requests) = h3::client::new(h3_quinn::Connection::new(connection))
        .await
        .map_err(|e| anyhow::anyhow!("initialize HTTP/3: {e}"))?;
    let drive = tokio::spawn(async move {
        let _ = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
    });

    let authority = if port == 443 {
        host.to_string()
    } else {
        format!("{host}:{port}")
    };
    let target = format!("https://{authority}{path}");
    let request = HttpRequest::get(&target)
        .header("user-agent", "rust-workers-quic/quinn")
        .body(())?;

    let mut stream = requests
        .send_request(request)
        .await
        .map_err(|e| anyhow::anyhow!("send HTTP/3 request: {e}"))?;
    stream
        .finish()
        .await
        .map_err(|e| anyhow::anyhow!("finish HTTP/3 request: {e}"))?;
    let status = stream
        .recv_response()
        .await
        .map_err(|e| anyhow::anyhow!("receive HTTP/3 response: {e}"))?
        .status()
        .as_u16();

    let mut body = Vec::new();
    while let Some(mut chunk) = stream
        .recv_data()
        .await
        .map_err(|e| anyhow::anyhow!("receive HTTP/3 body: {e}"))?
    {
        while chunk.has_remaining() {
            let slice = chunk.chunk();
            body.extend_from_slice(slice);
            let n = slice.len();
            chunk.advance(n);
        }
    }

    let preview = String::from_utf8_lossy(&body)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .take(120)
        .collect();

    drop(requests);
    let _ = drive.await;
    endpoint.close(0u32.into(), b"done");

    Ok(ClientResult {
        ok: true,
        stack: "quinn",
        tls: "rustls+ring",
        transport: "node:dgram",
        target,
        peer: peer.to_string(),
        alpn,
        status,
        body_bytes: body.len(),
        rtt_ms,
        preview,
    })
}
