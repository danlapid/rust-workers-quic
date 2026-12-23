//! Media over QUIC (MoQ) Studio & Live Relay running 100% inside a Rust
//! Cloudflare Worker over WebTransport (`h3-webtransport` + `quinn` + `node:dgram`).
//!
//! Runs natively (`cargo run`) or on Cloudflare Workers (`worker-build --emscripten`)
//! with the exact same `quinn` + `h3-webtransport` server code.

mod protocol;
mod relay;
mod tls;
#[cfg(target_os = "emscripten")]
mod udp;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Result;
use bytes::{Buf, Bytes};
use h3::ext::Protocol;
use h3::webtransport::SessionId;
use h3_webtransport::server::{AcceptedBi, WebTransportSession};
use http::{Method, Request, Response, StatusCode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;

use crate::protocol::{ControlMsg, DatagramMsg, MoqGroup};
use crate::relay::{now_us, MoqHub};

const UI_HTML: &str = include_str!("ui.html");
const DEFAULT_UDP_PORT: u16 = 4435;

static HUB: OnceLock<Arc<MoqHub>> = OnceLock::new();

fn hub() -> Arc<MoqHub> {
    HUB.get_or_init(MoqHub::new).clone()
}

fn cert_hash_json(bundle: &tls::TlsBundle, udp_port: u16, wt_url: Option<&str>) -> String {
    let h = hub();
    serde_json::json!({
        "cert_hash_b64": bundle.cert_hash_b64,
        "cert_hash_hex": bundle.cert_hash_hex,
        "self_signed": bundle.self_signed,
        "udp_port": udp_port,
        "wt_url": wt_url,
        "viewers": h.active_sessions(),
        "broadcasts": h.list_broadcasts(),
    })
    .to_string()
}

/// Bind `quinn::Endpoint` synchronously for native CLI runs.
#[cfg(not(target_os = "emscripten"))]
fn bind_endpoint(addr: SocketAddr, bundle: &tls::TlsBundle) -> Result<quinn::Endpoint> {
    let endpoint = quinn::Endpoint::server(bundle.server_config.clone(), addr)?;
    println!("moq-studio WebTransport/HTTP3 listening on {}", endpoint.local_addr()?);
    Ok(endpoint)
}

#[cfg(not(target_os = "emscripten"))]
async fn run_quic_loop(endpoint: quinn::Endpoint, bundle: tls::TlsBundle, udp_port: u16) {
    let h = hub();
    while let Some(incoming) = endpoint.accept().await {
        let peer = incoming.remote_address();
        let hub = h.clone();
        let bundle = bundle.clone();
        tokio::spawn(async move {
            let conn = match incoming.await {
                Ok(c) => c,
                Err(e) => return eprintln!("QUIC handshake failed ({peer}): {e}"),
            };
            if let Err(e) = handle_quic_connection(conn, peer, hub, bundle, udp_port).await {
                let msg = format!("{e:#}");
                if !msg.contains("absence of any error")
                    && !msg.contains("H3_NO_ERROR")
                    && !msg.contains("ApplicationClose")
                {
                    eprintln!("QUIC session ended ({peer}): {msg}");
                }
            }
        });
    }
}

async fn handle_quic_connection(
    conn: quinn::Connection,
    peer: SocketAddr,
    hub: Arc<MoqHub>,
    bundle: tls::TlsBundle,
    udp_port: u16,
) -> Result<()> {
    let mut h3_conn = h3::server::builder()
        .enable_webtransport(true)
        .enable_extended_connect(true)
        .enable_datagram(true)
        .max_webtransport_sessions(1)
        .send_grease(true)
        .build(h3_quinn::Connection::new(conn))
        .await?;

    while let Some(resolver) = h3_conn.accept().await? {
        let (req, stream) = resolver.resolve_request().await?;
        let is_wt = req.method() == Method::CONNECT
            && req.extensions().get::<Protocol>() == Some(&Protocol::WEB_TRANSPORT);

        if is_wt {
            println!("WebTransport MoQ session accepted from {peer} ({})", req.uri());
            let session = WebTransportSession::accept(req, stream, h3_conn).await?;
            run_moq_session(Arc::new(session), hub, peer).await?;
            return Ok(());
        }

        // Regular HTTP/3 request on the same port (serves UI & /cert-hash directly over H3!)
        serve_h3_http(req, stream, &bundle, udp_port).await?;
    }
    Ok(())
}

async fn serve_h3_http(
    req: Request<()>,
    mut stream: h3::server::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>,
    bundle: &tls::TlsBundle,
    udp_port: u16,
) -> Result<()> {
    let (status, content_type, body) = match (req.method(), req.uri().path()) {
        (&Method::GET, "/") => (StatusCode::OK, "text/html; charset=utf-8", Bytes::from_static(UI_HTML.as_bytes())),
        (&Method::GET, "/cert-hash") | (&Method::GET, "/health") => (
            StatusCode::OK,
            "application/json",
            Bytes::from(cert_hash_json(bundle, udp_port, None)),
        ),
        _ => (StatusCode::NOT_FOUND, "text/plain", Bytes::from_static(b"not found")),
    };

    let resp = Response::builder()
        .status(status)
        .header("content-type", content_type)
        .header("access-control-allow-origin", "*")
        .body(())?;
    stream.send_response(resp).await?;
    stream.send_data(body).await?;
    stream.finish().await?;
    Ok(())
}

type WtSession = WebTransportSession<h3_quinn::Connection, Bytes>;

async fn run_moq_session(
    session: Arc<WtSession>,
    hub: Arc<MoqHub>,
    peer: SocketAddr,
) -> Result<()> {
    let session_id = hub.next_session_id();
    let wt_id: SessionId = session.session_id();
    hub.add_session();

    // Channel for sending MoQ control messages back to the browser on the bidi control stream.
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<ControlMsg>(64);
    let subscriptions: Arc<Mutex<HashMap<u64, JoinHandle<()>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    // 1. Forward live ANNOUNCE / UNANNOUNCE events to this client's control stream.
    let mut ann_rx = hub.subscribe_announcements();
    let ctrl_tx_ann = ctrl_tx.clone();
    let ann_task = tokio::spawn(async move {
        while let Ok(msg) = ann_rx.recv().await {
            if ctrl_tx_ann.send(msg).await.is_err() {
                break;
            }
        }
    });

    // 2. Periodic server stats heartbeat on the control stream.
    let hub_stats = hub.clone();
    let ctrl_tx_stats = ctrl_tx.clone();
    let stats_task = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        loop {
            tick.tick().await;
            let msg = ControlMsg::Stats {
                viewers: hub_stats.active_sessions(),
                broadcasts: hub_stats.list_broadcasts().len(),
                groups_relayed: hub_stats.groups_relayed.load(Ordering::Relaxed),
                bytes_relayed: hub_stats.bytes_relayed.load(Ordering::Relaxed),
            };
            if ctrl_tx_stats.send(msg).await.is_err() {
                break;
            }
        }
    });

    // 3. QUIC Datagram loop: RTT Ping/Pong + live multiplayer reactions & cursors!
    let mut dg_reader = session.datagram_reader();
    let mut dg_sender_rx = session.datagram_sender();
    let mut dg_sender_relay = session.datagram_sender();
    let hub_dg = hub.clone();
    let dg_in_task = tokio::spawn(async move {
        while let Ok(dgram) = dg_reader.read_datagram().await {
            let payload = dgram.into_payload();
            if let Ok(msg) = serde_json::from_slice::<DatagramMsg>(payload.chunk()) {
                match msg {
                    DatagramMsg::Ping { seq, client_ms } => {
                        let pong = DatagramMsg::Pong {
                            seq,
                            client_ms,
                            server_us: now_us(),
                        };
                        if let Ok(raw) = serde_json::to_vec(&pong) {
                            let _ = dg_sender_rx.send_datagram(Bytes::from(raw));
                        }
                    }
                    DatagramMsg::React { .. } | DatagramMsg::Cursor { .. } => {
                        let bytes = Bytes::copy_from_slice(payload.chunk());
                        hub_dg.relay_datagram(session_id, bytes);
                    }
                    DatagramMsg::Pong { .. } => {}
                }
            }
        }
    });

    let mut dg_broadcast_rx = hub.subscribe_datagrams();
    let dg_out_task = tokio::spawn(async move {
        while let Ok((from_id, raw)) = dg_broadcast_rx.recv().await {
            if from_id == session_id {
                continue;
            }
            if dg_sender_relay.send_datagram(raw).is_err() {
                break;
            }
        }
    });

    // 4. Incoming unidirectional streams from browser publishers (1 QUIC uni-stream = 1 MoQ Group!)
    let session_uni = session.clone();
    let hub_uni = hub.clone();
    let uni_task = tokio::spawn(async move {
        loop {
            match session_uni.accept_uni().await {
                Ok(Some((_sid, mut recv))) => {
                    let hub = hub_uni.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::with_capacity(16 * 1024);
                        if recv.read_to_end(&mut buf).await.is_ok() {
                            if let Some(group) = MoqGroup::decode_wire(&buf) {
                                hub.publish_group(group);
                            }
                        }
                    });
                }
                _ => break,
            }
        }
    });

    // 5. Bidirectional MoQ Control Stream loop
    let mut ctrl_writer_task: Option<JoinHandle<()>> = None;
    loop {
        match session.accept_bi().await {
            Ok(Some(resolver)) => match resolver.resolve().await {
                Ok(AcceptedBi::BidiStream(_sid, bi)) => {
                    let (mut recv, mut send) = tokio::io::split(bi);
                    // Send SERVER_SETUP immediately once control stream opens
                    let setup = ControlMsg::ServerSetup {
                        version: "moq-wt-demo/1".to_string(),
                        session_id,
                        broadcasts: hub.list_broadcasts(),
                    };
                    let _ = write_ctrl(&mut send, &setup).await;

                    if ctrl_writer_task.is_none() {
                        let mut rx = std::mem::replace(&mut ctrl_rx, mpsc::channel(1).1);
                        ctrl_writer_task = Some(tokio::spawn(async move {
                            while let Some(msg) = rx.recv().await {
                                if write_ctrl(&mut send, &msg).await.is_err() {
                                    break;
                                }
                            }
                        }));
                    }

                    // Read MoQ control messages until peer closes stream
                    while let Ok(Some(msg)) = read_ctrl(&mut recv).await {
                        handle_control_msg(
                            msg,
                            session_id,
                            wt_id,
                            &session,
                            &hub,
                            &ctrl_tx,
                            &subscriptions,
                        )
                        .await;
                    }
                    break;
                }
                Ok(AcceptedBi::Request(_req, _stream)) => {}
                Err(_) => break,
            },
            _ => break,
        }
    }

    // Teardown all session tasks & subscriptions cleanly.
    ann_task.abort();
    stats_task.abort();
    dg_in_task.abort();
    dg_out_task.abort();
    uni_task.abort();
    if let Some(t) = ctrl_writer_task {
        t.abort();
    }
    for (_, task) in subscriptions.lock().await.drain() {
        task.abort();
    }
    hub.remove_session(session_id);
    println!("WebTransport MoQ session #{session_id} closed ({peer})");
    Ok(())
}

async fn handle_control_msg(
    msg: ControlMsg,
    session_id: u64,
    wt_id: SessionId,
    session: &Arc<WtSession>,
    hub: &Arc<MoqHub>,
    ctrl_tx: &mpsc::Sender<ControlMsg>,
    subscriptions: &Arc<Mutex<HashMap<u64, JoinHandle<()>>>>,
) {
    match msg {
        ControlMsg::ClientSetup { .. } => {}
        ControlMsg::Announce { broadcast } => {
            println!("MoQ ANNOUNCE '{}' from session #{session_id}", broadcast.name);
            hub.announce(session_id, broadcast);
        }
        ControlMsg::Unannounce { name } => {
            hub.unannounce(session_id, &name);
        }
        ControlMsg::SynthParams {
            speed,
            palette,
            drop_pct,
            audio_scale,
        } => {
            hub.update_synth(speed, palette, drop_pct, audio_scale);
        }
        ControlMsg::Subscribe {
            subscribe_id,
            broadcast,
            track,
        } => {
            let Some((latest_group, initial, mut rx)) = hub.subscribe_track(&broadcast, &track) else {
                let _ = ctrl_tx
                    .send(ControlMsg::SubscribeError {
                        subscribe_id,
                        reason: format!("unknown track {broadcast}/{track}"),
                    })
                    .await;
                return;
            };

            let _ = ctrl_tx
                .send(ControlMsg::SubscribeOk {
                    subscribe_id,
                    broadcast: broadcast.clone(),
                    track: track.clone(),
                    latest_group,
                })
                .await;

            // Cancel any previous task using this subscribe_id
            if let Some(old) = subscriptions.lock().await.remove(&subscribe_id) {
                old.abort();
            }

            let sess = session.clone();
            let task = tokio::spawn(async move {
                // Deliver cached latest keyframe group immediately if present
                if let Some(group) = initial {
                    let _ = send_group_uni(&sess, wt_id, &group).await;
                }
                loop {
                    match rx.recv().await {
                        Ok(group) => {
                            // Spawn each MoQ Group on its own QUIC unidirectional stream so
                            // slow/lost groups never block newer groups (true MoQ!).
                            let s = sess.clone();
                            tokio::spawn(async move {
                                let _ = send_group_uni(&s, wt_id, &group).await;
                            });
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            // Live-edge catch-up: skipped stale groups automatically!
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
            subscriptions.lock().await.insert(subscribe_id, task);
        }
        ControlMsg::Unsubscribe { subscribe_id } => {
            if let Some(old) = subscriptions.lock().await.remove(&subscribe_id) {
                old.abort();
            }
        }
        _ => {}
    }
}

async fn send_group_uni(session: &WtSession, wt_id: SessionId, group: &MoqGroup) -> Result<()> {
    let wire = group.encode_wire();
    let mut uni = session.open_uni(wt_id).await?;
    uni.write_all(&wire).await?;
    uni.shutdown().await?;
    Ok(())
}

async fn write_ctrl<W: tokio::io::AsyncWrite + Unpin>(w: &mut W, msg: &ControlMsg) -> Result<()> {
    let raw = serde_json::to_vec(msg)?;
    w.write_all(&(raw.len() as u32).to_be_bytes()).await?;
    w.write_all(&raw).await?;
    w.flush().await?;
    Ok(())
}

async fn read_ctrl<R: tokio::io::AsyncRead + Unpin>(r: &mut R) -> Result<Option<ControlMsg>> {
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > 256 * 1024 {
        anyhow::bail!("control frame too large: {len}");
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    Ok(Some(serde_json::from_slice(&buf)?))
}

use std::sync::atomic::Ordering;

// ---------------------------------------------------------------------------
// Entrypoint: native CLI (`cargo run`) or Cloudflare Workers (`fetch` + `connect_udp`)
// ---------------------------------------------------------------------------

#[cfg(not(target_os = "emscripten"))]
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let udp_port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(DEFAULT_UDP_PORT);
    let http_port: u16 = std::env::var("HTTP_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8789);
    let pem = std::env::var("TLS_CERT_PEM")
        .ok()
        .zip(std::env::var("TLS_KEY_PEM").ok());
    let bundle = tls::get_or_init(pem.as_ref().map(|(c, k)| (c.as_str(), k.as_str())))?;
    let endpoint = bind_endpoint(SocketAddr::from(([0, 0, 0, 0], udp_port)), &bundle)?;

    // Minimal local HTTP server to serve the MoQ Studio UI + /cert-hash natively.
    let http_bundle = bundle.clone();
    tokio::spawn(async move {
        if let Ok(listener) = tokio::net::TcpListener::bind(("127.0.0.1", http_port)).await {
            println!("moq-studio UI available at http://127.0.0.1:{http_port}/");
            while let Ok((mut stream, _)) = listener.accept().await {
                let b = http_bundle.clone();
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 2048];
                    let n = stream.read(&mut req_buf).await.unwrap_or(0);
                    let req_line = std::str::from_utf8(&req_buf[..n]).unwrap_or("");
                    let (ct, body) = if req_line.starts_with("GET /cert-hash")
                        || req_line.starts_with("GET /health")
                    {
                        ("application/json", cert_hash_json(&b, udp_port, None))
                    } else {
                        ("text/html; charset=utf-8", UI_HTML.to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        }
    });

    run_quic_loop(endpoint, bundle, udp_port).await;
    Ok(())
}

#[cfg(target_os = "emscripten")]
fn main() {}

#[cfg(target_os = "emscripten")]
fn load_env_pem(env: &worker::Env) -> Option<(String, String)> {
    env.secret("TLS_CERT_PEM")
        .ok()
        .zip(env.secret("TLS_KEY_PEM").ok())
        .map(|(c, k)| (c.to_string(), k.to_string()))
}

#[cfg(target_os = "emscripten")]
fn load_udp_port(env: &worker::Env) -> u16 {
    env.var("UDP_PORT")
        .ok()
        .and_then(|v| v.to_string().parse().ok())
        .unwrap_or(DEFAULT_UDP_PORT)
}

#[cfg(target_os = "emscripten")]
#[worker::event(fetch)]
async fn fetch(
    req: worker::Request,
    env: worker::Env,
    _ctx: worker::Context,
) -> worker::Result<worker::Response> {
    let pem = load_env_pem(&env);
    let bundle = tls::get_or_init(pem.as_ref().map(|(c, k)| (c.as_str(), k.as_str())))
        .map_err(|e| worker::Error::RustError(format!("{e:#}")))?;
    let udp_port = load_udp_port(&env);
    let wt_url = env.var("WT_URL").ok().map(|v| v.to_string());

    match req.path().as_str() {
        "/" => worker::Response::from_html(UI_HTML),
        "/cert-hash" | "/health" => {
            let headers = worker::Headers::new();
            headers.set("content-type", "application/json")?;
            headers.set("access-control-allow-origin", "*")?;
            Ok(worker::Response::ok(cert_hash_json(&bundle, udp_port, wt_url.as_deref()))?
                .with_headers(headers))
        }
        _ => worker::Response::error("Not Found", 404),
    }
}

#[cfg(target_os = "emscripten")]
#[worker::event(connect(udp))]
async fn connect(
    socket: worker::worker_sys::Socket,
    env: worker::Env,
    _ctx: worker::Context,
) -> worker::Result<()> {
    let pem = load_env_pem(&env);
    let bundle = tls::get_or_init(pem.as_ref().map(|(c, k)| (c.as_str(), k.as_str())))
        .map_err(|e| worker::Error::RustError(format!("TLS error: {e:#}")))?;
    let handle = udp::WorkerUdpHandle::from_inbound(socket)
        .await
        .map_err(|e| worker::Error::RustError(format!("UDP init error: {e:#}")))?;

    let peer = handle.peer_addr;
    let flow_closed = handle.flow_closed.clone();
    let udp_port = load_udp_port(&env);

    let endpoint = quinn::Endpoint::new_with_abstract_socket(
        quinn::EndpointConfig::default(),
        Some(bundle.server_config.clone()),
        handle.socket.clone(),
        Arc::new(quinn::TokioRuntime),
    )
    .map_err(|e| worker::Error::RustError(format!("quinn endpoint error: {e}")))?;

    let closed_fut = flow_closed.notified();
    tokio::pin!(closed_fut);
    let h = hub();

    loop {
        let incoming = tokio::select! {
            _ = &mut closed_fut => break,
            inc = endpoint.accept() => match inc {
                Some(inc) => inc,
                None => break,
            },
        };
        let conn = tokio::select! {
            _ = &mut closed_fut => break,
            c = incoming => match c {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("QUIC handshake failed ({peer}): {e}");
                    continue;
                }
            },
        };
        tokio::select! {
            _ = &mut closed_fut => break,
            res = handle_quic_connection(conn, peer, h.clone(), bundle.clone(), udp_port) => {
                if let Err(e) = res {
                    let msg = format!("{e:#}");
                    if !msg.contains("absence of any error")
                        && !msg.contains("H3_NO_ERROR")
                        && !msg.contains("ApplicationClose")
                    {
                        eprintln!("QUIC session ended ({peer}): {msg}");
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        break;
    }

    endpoint.close(0u32.into(), b"done");
    tokio::time::sleep(Duration::from_millis(10)).await;
    handle.close();
    Ok(())
}
