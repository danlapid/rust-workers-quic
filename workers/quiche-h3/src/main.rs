//! Cloudflare Worker serving and dialing HTTP/3 (QUIC) over `node:dgram` using
//! Cloudflare's `quiche` + BoringSSL compiled to `wasm32-unknown-emscripten`.
//!
//! - `connect` routes inbound UDP flows (Spectrum UDP / `wrangler dev`) through
//!   `cloudflare:node`'s `handleAsNodeConnection` into a standard
//!   `tokio::net::UdpSocket` backed by Emscripten `-sNODERAWSOCKETS` (`node:dgram`).
//! - `fetch` serves HTTP status/health endpoints and `GET /client`, which dials an
//!   outbound HTTP/3 server directly from Workers via `tokio::net::UdpSocket` +
//!   `quiche::connect` over `node:dgram` (`udp_egress`).

mod tls;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use quiche::h3::NameValue;
use serde::Serialize;
use tokio::net::UdpSocket;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use worker::{
    console_debug, console_error, console_log, event, worker_sys, Context, Env, Request, Response,
    Socket,
};

const DEFAULT_UDP_PORT: u16 = 4434;
const MAX_DATAGRAM_SIZE: usize = 1200;
const LOCAL_CONN_ID_LEN: usize = 16;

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
    status: u16,
    server: String,
    body_bytes: usize,
    preview: String,
}

struct PendingRequest {
    method: String,
    path: String,
    body: Vec<u8>,
}

struct PartialResponse {
    body: Vec<u8>,
    written: usize,
}

struct ClientState {
    conn: quiche::Connection,
    h3: Option<quiche::h3::Connection>,
    peer: SocketAddr,
    requests: HashMap<u64, PendingRequest>,
    partial_responses: HashMap<u64, PartialResponse>,
    established_logged: bool,
}

#[event(fetch)]
async fn fetch(req: Request, env: Env, _ctx: Context) -> worker::Result<Response> {
    let cert_mode = tls::cert_mode(&env).as_str();
    let url = req.url()?;
    match url.path() {
        "/health" => Response::from_json(&StatusBody {
            ok: true,
            stack: "quiche",
            tls: "BoringSSL",
            transport: "node:dgram",
            protocol: "HTTP",
            cert_mode,
            peer: None,
            path: Some("/health".to_string()),
            message: None,
        }),
        "/" => Response::from_json(&StatusBody {
            ok: true,
            stack: "quiche",
            tls: "BoringSSL",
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

/// Routes each inbound UDP flow to the `tokio::net::UdpSocket` bound on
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
            return Err(js_sys::Error::new(&format!("quiche server init error: {e:#}")).into());
        }
    }

    Socket::from(socket)
        .handle_as_node_connection()
        .await
        .map_err(|e| js_sys::Error::new(&e.to_string()).into())
}

async fn start_h3_server(socket: &worker_sys::Socket, env: &Env) -> anyhow::Result<()> {
    let port = local_port_of(socket).await.unwrap_or(DEFAULT_UDP_PORT);
    let (config, cert_mode) = tls::build_quiche_config(env)?;
    let bind_addr = SocketAddr::from(([0, 0, 0, 0], port));
    let udp = UdpSocket::bind(bind_addr).await?;
    let local_addr = udp.local_addr().unwrap_or(bind_addr);
    console_log!("quiche HTTP/3 server bound on {local_addr} via node:dgram");
    tokio::spawn(serve_udp(udp, local_addr, config, cert_mode.as_str()));
    Ok(())
}

async fn local_port_of(socket: &worker_sys::Socket) -> Option<u16> {
    let info_val = JsFuture::from(socket.opened().ok()?).await.ok()?;
    let local_addr = js_sys::Reflect::get(&info_val, &JsValue::from_str("localAddress"))
        .ok()?
        .as_string()?;
    local_addr.rsplit_once(':')?.1.parse().ok()
}

async fn serve_udp(
    udp: UdpSocket,
    local: SocketAddr,
    mut config: quiche::Config,
    cert_mode: &'static str,
) {
    let h3_config = match quiche::h3::Config::new() {
        Ok(c) => c,
        Err(e) => {
            console_error!("quiche::h3::Config failed: {e}");
            return;
        }
    };

    let mut clients: HashMap<quiche::ConnectionId<'static>, ClientState> = HashMap::new();
    let mut buf = [0u8; 65535];
    let mut out = [0u8; MAX_DATAGRAM_SIZE];

    loop {
        let next_timeout = clients
            .values()
            .filter_map(|c| c.conn.timeout())
            .min()
            .unwrap_or(Duration::from_secs(30));

        tokio::select! {
            recv = udp.recv_from(&mut buf) => {
                let (len, from) = match recv {
                    Ok(v) => v,
                    Err(e) => {
                        console_error!("quiche UDP recv_from error: {e}");
                        continue;
                    }
                };
                let pkt = &mut buf[..len];
                let hdr = match quiche::Header::from_slice(pkt, LOCAL_CONN_ID_LEN) {
                    Ok(h) => h,
                    Err(e) => {
                        console_debug!("ignoring non-QUIC datagram from {from}: {e}");
                        continue;
                    }
                };

                let client = if let Some(c) = clients.get_mut(&hdr.dcid) {
                    c
                } else {
                    if hdr.ty != quiche::Type::Initial {
                        continue;
                    }
                    if !quiche::version_is_supported(hdr.version) {
                        if let Ok(written) = quiche::negotiate_version(&hdr.scid, &hdr.dcid, &mut out) {
                            let _ = udp.send_to(&out[..written], from).await;
                        }
                        continue;
                    }

                    let mut scid_bytes = [0u8; LOCAL_CONN_ID_LEN];
                    if let Err(e) = getrandom::fill(&mut scid_bytes) {
                        console_error!("random scid failed: {e}");
                        continue;
                    }
                    let scid = quiche::ConnectionId::from_vec(scid_bytes.to_vec());

                    let conn = match quiche::accept(&scid, None, local, from, &mut config) {
                        Ok(c) => c,
                        Err(e) => {
                            console_error!("quiche::accept failed ({from}): {e}");
                            continue;
                        }
                    };

                    clients.insert(
                        scid.clone(),
                        ClientState {
                            conn,
                            h3: None,
                            peer: from,
                            requests: HashMap::new(),
                            partial_responses: HashMap::new(),
                            established_logged: false,
                        },
                    );
                    clients.get_mut(&scid).expect("inserted client")
                };

                let recv_info = quiche::RecvInfo { from, to: local };
                if let Err(e) = client.conn.recv(pkt, recv_info) {
                    console_debug!("quiche recv error ({from}): {e}");
                }

                drive_h3(client, &h3_config, cert_mode);
                flush_client(client, &udp, &mut out).await;
            }
            _ = tokio::time::sleep(next_timeout) => {
                for client in clients.values_mut() {
                    client.conn.on_timeout();
                    flush_client(client, &udp, &mut out).await;
                }
            }
        }

        clients.retain(|_, c| !c.conn.is_closed());
    }
}

fn drive_h3(client: &mut ClientState, h3_config: &quiche::h3::Config, cert_mode: &'static str) {
    if (client.conn.is_established() || client.conn.is_in_early_data()) && client.h3.is_none() {
        match quiche::h3::Connection::with_transport(&mut client.conn, h3_config) {
            Ok(h3) => {
                client.h3 = Some(h3);
                if !client.established_logged {
                    client.established_logged = true;
                    console_log!("quiche QUIC connection established from {}", client.peer);
                }
            }
            Err(e) => {
                console_error!("quiche h3 init failed ({}): {e}", client.peer);
                return;
            }
        }
    }

    let Some(h3) = client.h3.as_mut() else {
        return;
    };

    for stream_id in client.conn.writable() {
        drain_partial_response(&mut client.conn, h3, stream_id, &mut client.partial_responses);
    }

    let peer_str = client.peer.to_string();
    loop {
        match h3.poll(&mut client.conn) {
            Ok((stream_id, quiche::h3::Event::Headers { list, more_frames })) => {
                let mut method = String::new();
                let mut path = String::new();
                for header in list {
                    match header.name() {
                        b":method" => {
                            method = String::from_utf8_lossy(header.value()).into_owned();
                        }
                        b":path" => {
                            path = String::from_utf8_lossy(header.value()).into_owned();
                        }
                        _ => {}
                    }
                }
                let req = PendingRequest {
                    method,
                    path,
                    body: Vec::new(),
                };
                if more_frames {
                    client.requests.insert(stream_id, req);
                } else {
                    respond(
                        &mut client.conn,
                        h3,
                        stream_id,
                        req,
                        &peer_str,
                        cert_mode,
                        &mut client.partial_responses,
                    );
                }
            }
            Ok((stream_id, quiche::h3::Event::Data)) => {
                let mut buf = [0u8; 4096];
                while let Ok(read) = h3.recv_body(&mut client.conn, stream_id, &mut buf) {
                    if let Some(req) = client.requests.get_mut(&stream_id) {
                        req.body.extend_from_slice(&buf[..read]);
                    }
                }
            }
            Ok((stream_id, quiche::h3::Event::Finished)) => {
                if let Some(req) = client.requests.remove(&stream_id) {
                    respond(
                        &mut client.conn,
                        h3,
                        stream_id,
                        req,
                        &peer_str,
                        cert_mode,
                        &mut client.partial_responses,
                    );
                }
            }
            Ok((stream_id, quiche::h3::Event::Reset(_))) => {
                client.requests.remove(&stream_id);
                client.partial_responses.remove(&stream_id);
            }
            Ok((_, quiche::h3::Event::PriorityUpdate)) | Ok((_, quiche::h3::Event::GoAway)) => {}
            Err(quiche::h3::Error::Done) => break,
            Err(e) => {
                console_debug!("quiche h3 poll ended ({peer_str}): {e}");
                break;
            }
        }
    }
}

fn respond(
    conn: &mut quiche::Connection,
    h3: &mut quiche::h3::Connection,
    stream_id: u64,
    req: PendingRequest,
    peer: &str,
    cert_mode: &'static str,
    partial_responses: &mut HashMap<u64, PartialResponse>,
) {
    let (status, content_type, body) = match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") => {
            let payload = serde_json::to_vec(&StatusBody {
                ok: true,
                stack: "quiche",
                tls: "BoringSSL",
                transport: "node:dgram",
                protocol: "HTTP/3",
                cert_mode,
                peer: Some(peer.to_string()),
                path: Some(req.path),
                message: Some(
                    "Hello from HTTP/3 on Cloudflare Workers (quiche + BoringSSL + node:dgram)!",
                ),
            })
            .unwrap_or_default();
            ("200", "application/json", payload)
        }
        ("GET", "/health") => {
            let payload = serde_json::to_vec(&StatusBody {
                ok: true,
                stack: "quiche",
                tls: "BoringSSL",
                transport: "node:dgram",
                protocol: "HTTP/3",
                cert_mode,
                peer: Some(peer.to_string()),
                path: Some(req.path),
                message: None,
            })
            .unwrap_or_default();
            ("200", "application/json", payload)
        }
        ("POST", "/echo") => ("200", "application/octet-stream", req.body),
        _ => {
            let payload = serde_json::to_vec(&serde_json::json!({
                "ok": false,
                "error": "not found",
                "path": req.path,
            }))
            .unwrap_or_default();
            ("404", "application/json", payload)
        }
    };

    let len_str = body.len().to_string();
    let headers = vec![
        quiche::h3::Header::new(b":status", status.as_bytes()),
        quiche::h3::Header::new(b"content-type", content_type.as_bytes()),
        quiche::h3::Header::new(b"content-length", len_str.as_bytes()),
        quiche::h3::Header::new(b"server", b"rust-workers-quic/quiche"),
    ];

    if let Err(e) = h3.send_response(conn, stream_id, &headers, body.is_empty()) {
        console_error!("quiche h3 send_response error: {e}");
        return;
    }

    if !body.is_empty() {
        partial_responses.insert(stream_id, PartialResponse { body, written: 0 });
        drain_partial_response(conn, h3, stream_id, partial_responses);
    }
}

fn drain_partial_response(
    conn: &mut quiche::Connection,
    h3: &mut quiche::h3::Connection,
    stream_id: u64,
    partial_responses: &mut HashMap<u64, PartialResponse>,
) {
    let Some(resp) = partial_responses.get_mut(&stream_id) else {
        return;
    };
    let remaining = &resp.body[resp.written..];
    match h3.send_body(conn, stream_id, remaining, true) {
        Ok(written) => {
            resp.written += written;
            if resp.written >= resp.body.len() {
                partial_responses.remove(&stream_id);
            }
        }
        Err(quiche::h3::Error::Done) => {}
        Err(e) => {
            console_error!("quiche h3 send_body error: {e}");
            partial_responses.remove(&stream_id);
        }
    }
}

async fn flush_client(
    client: &mut ClientState,
    udp: &UdpSocket,
    out: &mut [u8; MAX_DATAGRAM_SIZE],
) {
    loop {
        match client.conn.send(out) {
            Ok((write, send_info)) => {
                if let Err(e) = udp.send_to(&out[..write], send_info.to).await {
                    console_debug!("UDP send_to({}) error: {e}", send_info.to);
                    break;
                }
            }
            Err(quiche::Error::Done) => break,
            Err(e) => {
                console_error!("quiche send error: {e}");
                client.conn.close(false, 0x1, b"fail").ok();
                break;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Outbound HTTP/3 client (GET /client) over Workers node:dgram (udp_egress)
// ---------------------------------------------------------------------------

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

    let bind_addr = if peer.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(bind_addr).await?;
    let local = socket.local_addr()?;
    socket.connect(peer).await?;

    let mut config = quiche::Config::new(quiche::PROTOCOL_VERSION)?;
    config.verify_peer(false);
    config.set_application_protos(quiche::h3::APPLICATION_PROTOCOL)?;
    config.set_max_idle_timeout(10_000);
    config.set_max_recv_udp_payload_size(MAX_DATAGRAM_SIZE);
    config.set_max_send_udp_payload_size(MAX_DATAGRAM_SIZE);
    config.set_initial_max_data(10_000_000);
    config.set_initial_max_stream_data_bidi_local(1_000_000);
    config.set_initial_max_stream_data_bidi_remote(1_000_000);
    config.set_initial_max_stream_data_uni(1_000_000);
    config.set_initial_max_streams_bidi(100);
    config.set_initial_max_streams_uni(100);
    config.discover_pmtu(false);

    let mut scid_bytes = [0u8; 16];
    getrandom::fill(&mut scid_bytes)
        .map_err(|e| anyhow::anyhow!("failed to generate scid: {e}"))?;
    let scid = quiche::ConnectionId::from_ref(&scid_bytes);

    let mut conn = quiche::connect(Some(host), &scid, local, peer, &mut config)?;

    let mut out = [0u8; MAX_DATAGRAM_SIZE];
    let mut buf = [0u8; 65535];
    flush_connected(&mut conn, &socket, &mut out).await?;

    let h3_config = quiche::h3::Config::new()?;
    let mut h3_conn: Option<quiche::h3::Connection> = None;
    let mut req_sent = false;
    let mut status: u16 = 0;
    let mut server = String::new();
    let mut body_len = 0usize;
    let mut first_bytes = Vec::new();

    let authority = if port == 443 {
        host.to_string()
    } else {
        format!("{host}:{port}")
    };

    let result = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if conn.is_closed() {
                return Err(anyhow::anyhow!("QUIC connection closed before response"));
            }

            let timeout = conn.timeout().unwrap_or(Duration::from_secs(5));
            tokio::select! {
                recv = socket.recv(&mut buf) => {
                    let len = recv?;
                    let recv_info = quiche::RecvInfo { from: peer, to: local };
                    conn.recv(&mut buf[..len], recv_info)?;
                }
                _ = tokio::time::sleep(timeout) => {
                    conn.on_timeout();
                }
            }

            if conn.is_established() && h3_conn.is_none() {
                h3_conn = Some(quiche::h3::Connection::with_transport(&mut conn, &h3_config)?);
            }

            if let Some(h3) = h3_conn.as_mut() {
                if !req_sent {
                    let req = vec![
                        quiche::h3::Header::new(b":method", b"GET"),
                        quiche::h3::Header::new(b":scheme", b"https"),
                        quiche::h3::Header::new(b":authority", authority.as_bytes()),
                        quiche::h3::Header::new(b":path", path.as_bytes()),
                        quiche::h3::Header::new(b"user-agent", b"rust-workers-quic/quiche"),
                    ];
                    h3.send_request(&mut conn, &req, true)?;
                    req_sent = true;
                }

                loop {
                    match h3.poll(&mut conn) {
                        Ok((_stream_id, quiche::h3::Event::Headers { list, .. })) => {
                            for header in list {
                                match header.name() {
                                    b":status" => {
                                        status = std::str::from_utf8(header.value())
                                            .ok()
                                            .and_then(|v| v.parse().ok())
                                            .unwrap_or(0);
                                    }
                                    b"server" => {
                                        server =
                                            String::from_utf8_lossy(header.value()).into_owned();
                                    }
                                    _ => {}
                                }
                            }
                        }
                        Ok((stream_id, quiche::h3::Event::Data)) => {
                            while let Ok(read) = h3.recv_body(&mut conn, stream_id, &mut buf) {
                                body_len += read;
                                if first_bytes.len() < 120 {
                                    let take = (120 - first_bytes.len()).min(read);
                                    first_bytes.extend_from_slice(&buf[..take]);
                                }
                            }
                        }
                        Ok((_stream_id, quiche::h3::Event::Finished)) => {
                            let _ = conn.close(true, 0x0, b"done");
                            flush_connected(&mut conn, &socket, &mut out).await?;
                            return Ok::<_, anyhow::Error>(());
                        }
                        Ok(_) => {}
                        Err(quiche::h3::Error::Done) => break,
                        Err(e) => return Err(anyhow::anyhow!("HTTP/3 error: {e}")),
                    }
                }
            }

            flush_connected(&mut conn, &socket, &mut out).await?;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("HTTP/3 request timed out"))?;
    result?;

    if status == 0 {
        return Err(anyhow::anyhow!("response did not include an HTTP status"));
    }

    let preview = String::from_utf8_lossy(&first_bytes)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();

    Ok(ClientResult {
        ok: true,
        stack: "quiche",
        tls: "BoringSSL",
        transport: "node:dgram",
        target: format!("https://{authority}{path}"),
        peer: peer.to_string(),
        status,
        server,
        body_bytes: body_len,
        preview,
    })
}

async fn flush_connected(
    conn: &mut quiche::Connection,
    socket: &UdpSocket,
    out: &mut [u8; MAX_DATAGRAM_SIZE],
) -> anyhow::Result<()> {
    loop {
        match conn.send(out) {
            Ok((write, _)) => {
                socket.send(&out[..write]).await?;
            }
            Err(quiche::Error::Done) => break,
            Err(e) => return Err(anyhow::anyhow!("quiche send failed: {e}")),
        }
    }
    Ok(())
}
