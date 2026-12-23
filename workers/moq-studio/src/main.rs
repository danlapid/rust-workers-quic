//! Media over QUIC (MoQ) Studio & Live Relay running 100% inside a Rust
//! Cloudflare Worker over WebTransport (`h3-webtransport` + `quinn`) + a global
//! `MoqRoom` Durable Object for cross-isolate, cross-colo live fan-out.
//!
//! Runs natively (`cargo run`) or on Cloudflare Workers (`worker-build --emscripten`).

mod protocol;
mod relay;
#[cfg(target_os = "emscripten")]
mod room;
mod tls;
#[cfg(target_os = "emscripten")]
mod udp;

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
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

use crate::protocol::{BroadcastInfo, ControlMsg, DatagramMsg, MoqGroup};
use crate::relay::{
    now_us, synthesize_audio_group, synthesize_video_group, MoqHub, BUILTIN_BROADCAST,
    FRAMES_PER_GROUP, VIDEO_FPS,
};

#[cfg(target_os = "emscripten")]
pub use crate::room::MoqRoom;

const UI_HTML: &str = include_str!("ui.html");
const DEFAULT_UDP_PORT: u16 = 4435;

static HUB: OnceLock<Arc<MoqHub>> = OnceLock::new();

fn hub() -> Arc<MoqHub> {
    HUB.get_or_init(MoqHub::new).clone()
}

/// Outbound messages from a QUIC WebTransport session to the global `MoqRoom` DO.
#[derive(Clone, Debug)]
enum RoomOut {
    Announce(BroadcastInfo),
    Unannounce(String),
    Watch(String),
    SynthParams {
        speed: Option<f32>,
        palette: Option<u8>,
        drop_pct: Option<u8>,
        audio_scale: Option<u8>,
    },
    Datagram(String),
    GroupWire(Vec<u8>),
}

/// Inbound events from the global `MoqRoom` DO into a QUIC WebTransport session.
enum RoomIn {
    Sync {
        viewers: usize,
        broadcasts: Vec<BroadcastInfo>,
        speed: f32,
        palette: u8,
        drop_pct: u8,
        audio_scale: u8,
    },
    Announce(BroadcastInfo),
    Unannounce(String),
    SynthParams {
        speed: Option<f32>,
        palette: Option<u8>,
        drop_pct: Option<u8>,
        audio_scale: Option<u8>,
    },
    Datagram(Bytes),
    Stats {
        viewers: usize,
        broadcasts: usize,
        bin_in: u64,
        bin_sent: u64,
    },
    GroupWire(Vec<u8>),
}

struct RoomChannel {
    tx: mpsc::Sender<RoomOut>,
    rx: mpsc::Receiver<RoomIn>,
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
            if let Err(e) = handle_quic_connection(conn, peer, hub, bundle, udp_port, None).await {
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
    room: Option<RoomChannel>,
) -> Result<()> {
    let mut h3_conn = h3::server::builder()
        .enable_webtransport(true)
        .enable_extended_connect(true)
        .enable_datagram(true)
        .max_webtransport_sessions(1)
        .send_grease(true)
        .build(h3_quinn::Connection::new(conn))
        .await?;

    let mut room = room;
    while let Some(resolver) = h3_conn.accept().await? {
        let (req, stream) = resolver.resolve_request().await?;
        let is_wt = req.method() == Method::CONNECT
            && req.extensions().get::<Protocol>() == Some(&Protocol::WEB_TRANSPORT);

        if is_wt {
            println!("WebTransport MoQ session accepted from {peer} ({})", req.uri());
            let session = WebTransportSession::accept(req, stream, h3_conn).await?;
            run_moq_session(Arc::new(session), hub, peer, room.take()).await?;
            return Ok(());
        }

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
        (&Method::GET, "/") => (
            StatusCode::OK,
            "text/html; charset=utf-8",
            Bytes::from_static(UI_HTML.as_bytes()),
        ),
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
    room: Option<RoomChannel>,
) -> Result<()> {
    let guard = hub.register_session();
    let session_id = guard.session_id;
    let wt_id: SessionId = session.session_id();

    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<ControlMsg>(64);
    let subscriptions: Arc<Mutex<HashMap<u64, JoinHandle<()>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let (room_tx, room_rx) = match room {
        Some(ch) => (Some(ch.tx), Some(ch.rx)),
        None => (None, None),
    };

    // 1. Sync task: either driven by the global `MoqRoom` Durable Object (prod/Workers)
    //    or polling local `MoqHub` (native `cargo run`).
    let mut dg_sender_relay = session.datagram_sender();
    let sync_task = if let Some(mut rx) = room_rx {
        let sess = session.clone();
        let h = hub.clone();
        let ctx = ctrl_tx.clone();
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                match ev {
                    RoomIn::Sync {
                        viewers,
                        broadcasts,
                        speed,
                        palette,
                        drop_pct,
                        audio_scale,
                    } => {
                        h.update_synth(Some(speed), Some(palette), Some(drop_pct), Some(audio_scale));
                        for b in broadcasts {
                            let _ = ctx.send(ControlMsg::Announce { broadcast: b }).await;
                        }
                        let _ = ctx
                            .send(ControlMsg::Stats {
                                viewers,
                                broadcasts: h.list_broadcasts().len(),
                                groups_relayed: h.groups_relayed.load(Ordering::Relaxed),
                                bytes_relayed: h.bytes_relayed.load(Ordering::Relaxed),
                            })
                            .await;
                    }
                    RoomIn::Announce(broadcast) => {
                        let _ = ctx.send(ControlMsg::Announce { broadcast }).await;
                    }
                    RoomIn::Unannounce(name) => {
                        let _ = ctx.send(ControlMsg::Unannounce { name }).await;
                    }
                    RoomIn::SynthParams {
                        speed,
                        palette,
                        drop_pct,
                        audio_scale,
                    } => {
                        h.update_synth(speed, palette, drop_pct, audio_scale);
                    }
                    RoomIn::Datagram(raw) => {
                        let _ = dg_sender_relay.send_datagram(raw);
                    }
                    RoomIn::Stats {
                        viewers,
                        broadcasts,
                        bin_in,
                        bin_sent,
                    } => {
                        let _ = ctx
                            .send(ControlMsg::Stats {
                                viewers,
                                broadcasts,
                                groups_relayed: bin_in,
                                bytes_relayed: bin_sent,
                            })
                            .await;
                    }
                    RoomIn::GroupWire(wire) => {
                        // Fan out relayed browser MoQ Group immediately over a fresh QUIC uni-stream!
                        let s = sess.clone();
                        tokio::spawn(async move {
                            let _ = send_wire_uni(&s, wt_id, &wire).await;
                        });
                    }
                }
            }
        })
    } else {
        let hub_sync = hub.clone();
        let ctrl_tx_sync = ctrl_tx.clone();
        tokio::spawn(async move {
            let mut known: HashSet<String> = hub_sync
                .list_broadcasts()
                .into_iter()
                .map(|b| b.name)
                .collect();
            let mut dg_cursor = hub_sync.current_datagram_seq();
            let mut tick = tokio::time::interval(Duration::from_millis(40));
            let mut tick_n: u64 = 0;
            loop {
                tick.tick().await;
                tick_n += 1;

                let (next_seq, msgs) = hub_sync.poll_datagrams(dg_cursor, session_id);
                dg_cursor = next_seq;
                for raw in msgs {
                    if dg_sender_relay.send_datagram(raw).is_err() {
                        return;
                    }
                }

                if tick_n % 15 == 0 {
                    let current = hub_sync.list_broadcasts();
                    let current_names: HashSet<String> =
                        current.iter().map(|b| b.name.clone()).collect();
                    for b in &current {
                        if !known.contains(&b.name) {
                            let _ = ctrl_tx_sync
                                .send(ControlMsg::Announce {
                                    broadcast: b.clone(),
                                })
                                .await;
                        }
                    }
                    for old in &known {
                        if !current_names.contains(old) {
                            let _ = ctrl_tx_sync
                                .send(ControlMsg::Unannounce { name: old.clone() })
                                .await;
                        }
                    }
                    known = current_names;
                }

                if tick_n % 45 == 0 {
                    let _ = ctrl_tx_sync
                        .send(ControlMsg::Stats {
                            viewers: hub_sync.active_sessions(),
                            broadcasts: known.len(),
                            groups_relayed: hub_sync.groups_relayed.load(Ordering::Relaxed),
                            bytes_relayed: hub_sync.bytes_relayed.load(Ordering::Relaxed),
                        })
                        .await;
                }
            }
        })
    };

    // 2. Incoming QUIC Datagrams from browser: RTT Ping/Pong + reactions/cursors
    let mut dg_reader = session.datagram_reader();
    let mut dg_sender_rx = session.datagram_sender();
    let hub_dg = hub.clone();
    let rtx_dg = room_tx.clone();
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
                    DatagramMsg::React { .. }
                    | DatagramMsg::Cursor { .. }
                    | DatagramMsg::Stroke { .. }
                    | DatagramMsg::ClearPad { .. } => {
                        if let Some(ref rtx) = rtx_dg {
                            if let Ok(s) = std::str::from_utf8(payload.chunk()) {
                                let _ = rtx.try_send(RoomOut::Datagram(s.to_string()));
                            }
                        } else {
                            hub_dg.relay_datagram(session_id, Bytes::copy_from_slice(payload.chunk()));
                        }
                    }
                    DatagramMsg::Pong { .. } => {}
                }
            }
        }
    });

    // 3. Accept the browser's bidirectional MoQ Control Stream FIRST, BEFORE starting
    //    `accept_uni()`, because `h3::server::Connection::poll_accept_request_stream`
    //    internally polls `poll_accept_recv` and would otherwise overwrite `accept_uni`'s
    //    waker on Quinn!
    let ctrl_bi = loop {
        match session.accept_bi().await {
            Ok(Some(resolver)) => match resolver.resolve().await {
                Ok(AcceptedBi::BidiStream(_sid, bi)) => break Some(bi),
                Ok(AcceptedBi::Request(_req, _stream)) => continue,
                Err(_) => break None,
            },
            _ => break None,
        }
    };

    // 4. Now start `accept_uni()` as the sole poller of incoming QUIC uni-streams
    //    (1 QUIC uni-stream = 1 published MoQ Group from a browser publisher).
    let session_uni = session.clone();
    let hub_uni = hub.clone();
    let rtx_uni = room_tx.clone();
    let uni_task = tokio::spawn(async move {
        loop {
            match session_uni.accept_uni().await {
                Ok(Some((_sid, mut recv))) => {
                    let hub = hub_uni.clone();
                    let rtx = rtx_uni.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::with_capacity(24 * 1024);
                        if recv.read_to_end(&mut buf).await.is_ok() && !buf.is_empty() {
                            if let Some(rtx) = rtx {
                                let _ = rtx.send(RoomOut::GroupWire(buf)).await;
                            } else if let Some(group) = MoqGroup::decode_wire(&buf) {
                                hub.publish_group(group);
                            }
                        }
                    });
                }
                _ => break,
            }
        }
    });

    let mut ctrl_writer_task: Option<JoinHandle<()>> = None;
    if let Some(bi) = ctrl_bi {
        let (mut recv, mut send) = tokio::io::split(bi);
        let setup = ControlMsg::ServerSetup {
            version: "moq-wt-demo/1".to_string(),
            session_id,
            broadcasts: hub.list_broadcasts(),
        };
        let _ = write_ctrl(&mut send, &setup).await;

        let mut rx = std::mem::replace(&mut ctrl_rx, mpsc::channel(1).1);
        ctrl_writer_task = Some(tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if write_ctrl(&mut send, &msg).await.is_err() {
                    break;
                }
            }
        }));

        while let Ok(Some(msg)) = read_ctrl(&mut recv).await {
            handle_control_msg(
                msg,
                session_id,
                wt_id,
                &session,
                &hub,
                &ctrl_tx,
                &room_tx,
                &subscriptions,
            )
            .await;
        }
    }

    sync_task.abort();
    dg_in_task.abort();
    uni_task.abort();
    if let Some(t) = ctrl_writer_task {
        t.abort();
    }
    for (_, task) in subscriptions.lock().await.drain() {
        task.abort();
    }
    drop(guard);
    println!("WebTransport MoQ session #{session_id} closed ({peer})");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_control_msg(
    msg: ControlMsg,
    session_id: u64,
    wt_id: SessionId,
    session: &Arc<WtSession>,
    hub: &Arc<MoqHub>,
    ctrl_tx: &mpsc::Sender<ControlMsg>,
    room_tx: &Option<mpsc::Sender<RoomOut>>,
    subscriptions: &Arc<Mutex<HashMap<u64, JoinHandle<()>>>>,
) {
    match msg {
        ControlMsg::ClientSetup { .. } => {}
        ControlMsg::Announce { broadcast } => {
            println!("MoQ ANNOUNCE '{}' from session #{session_id}", broadcast.name);
            if let Some(rtx) = room_tx {
                let _ = rtx.send(RoomOut::Announce(broadcast)).await;
            } else {
                hub.announce(session_id, broadcast);
            }
        }
        ControlMsg::Unannounce { name } => {
            if let Some(rtx) = room_tx {
                let _ = rtx.send(RoomOut::Unannounce(name)).await;
            } else {
                hub.unannounce(session_id, &name);
            }
        }
        ControlMsg::SynthParams {
            speed,
            palette,
            drop_pct,
            audio_scale,
        } => {
            hub.update_synth(speed, palette, drop_pct, audio_scale);
            if let Some(rtx) = room_tx {
                let _ = rtx
                    .send(RoomOut::SynthParams {
                        speed,
                        palette,
                        drop_pct,
                        audio_scale,
                    })
                    .await;
            }
        }
        ControlMsg::Subscribe {
            subscribe_id,
            broadcast,
            track,
        } => {
            if let Some(old) = subscriptions.lock().await.remove(&subscribe_id) {
                old.abort();
            }

            if broadcast == BUILTIN_BROADCAST {
                if let Some(rtx) = room_tx {
                    let _ = rtx.send(RoomOut::Watch(BUILTIN_BROADCAST.to_string())).await;
                }
                let _ = ctrl_tx
                    .send(ControlMsg::SubscribeOk {
                        subscribe_id,
                        broadcast: broadcast.clone(),
                        track: track.clone(),
                        latest_group: 0,
                    })
                    .await;

                let sess = session.clone();
                let h = hub.clone();
                let task = tokio::spawn(async move {
                    let group_ms = (FRAMES_PER_GROUP as u64 * 1000) / VIDEO_FPS as u64;
                    let mut tick = tokio::time::interval(Duration::from_millis(group_ms));
                    let mut group_id: u64 = 1;
                    let mut t: f32 = ((now_us() / 1_000_000) % 600) as f32 * 0.5;
                    let mut rng: u64 = now_us() ^ 0x9e37_79b9_7f4a_7c15;
                    let mut audio_phase: f64 = 0.0;
                    let mut lfo_phase: f64 = 0.0;
                    let mut step_idx: usize = ((now_us() / 50_000) % 32) as usize;

                    loop {
                        tick.tick().await;
                        let maybe_group = if track == "video" {
                            synthesize_video_group(&h, group_id, &mut t, &mut rng)
                        } else {
                            Some(synthesize_audio_group(
                                &h,
                                group_id,
                                &mut audio_phase,
                                &mut lfo_phase,
                                &mut step_idx,
                            ))
                        };
                        group_id += 1;
                        if let Some(group) = maybe_group {
                            let s = sess.clone();
                            tokio::spawn(async move {
                                let _ = send_group_uni(&s, wt_id, &group).await;
                            });
                        }
                    }
                });
                subscriptions.lock().await.insert(subscribe_id, task);
            } else if let Some(rtx) = room_tx {
                // Global Durable Object relay: tell MoqRoom which broadcast we're watching!
                // MoqRoom immediately sends the cached latest group + streams every new group
                // as binary frames to our sync_task -> QUIC uni-streams.
                let _ = rtx.send(RoomOut::Watch(broadcast.clone())).await;
                let _ = ctrl_tx
                    .send(ControlMsg::SubscribeOk {
                        subscribe_id,
                        broadcast,
                        track,
                        latest_group: 0,
                    })
                    .await;
            } else {
                // Native local fallback (no Durable Object)
                let Some(latest_group) = hub.track_exists(&broadcast, &track) else {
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
                let sess = session.clone();
                let h = hub.clone();
                let task = tokio::spawn(async move {
                    let mut last_id = 0u64;
                    let mut tick = tokio::time::interval(Duration::from_millis(30));
                    loop {
                        tick.tick().await;
                        if let Some(group) = h.poll_track_group(&broadcast, &track, last_id) {
                            last_id = group.header.group_id;
                            let s = sess.clone();
                            tokio::spawn(async move {
                                let _ = send_group_uni(&s, wt_id, &group).await;
                            });
                        }
                    }
                });
                subscriptions.lock().await.insert(subscribe_id, task);
            }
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
    send_wire_uni(session, wt_id, &wire).await
}

async fn send_wire_uni(session: &WtSession, wt_id: SessionId, wire: &[u8]) -> Result<()> {
    let mut uni = session.open_uni(wt_id).await?;
    uni.write_all(wire).await?;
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

// ---------------------------------------------------------------------------
// Entrypoint: native CLI (`cargo run`) or Cloudflare Workers (`fetch` + `connect(udp)`)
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
async fn connect_room_do(env: &worker::Env) -> Option<RoomChannel> {
    use crate::room::RoomMsg;
    use futures_util::StreamExt;

    let ns = env.durable_object("MOQ_ROOM").ok()?;
    let stub = ns.get_by_name("global").ok()?;
    let headers = worker::Headers::new();
    headers.set("Upgrade", "websocket").ok()?;
    let mut init = worker::RequestInit::new();
    init.with_method(worker::Method::Get).with_headers(headers);
    let req = worker::Request::new_with_init("https://moq-room/ws", &init).ok()?;
    let resp = stub.fetch_with_request(req).await.ok()?;
    let ws = resp.websocket()?;
    ws.accept().ok()?;

    let (out_tx, mut out_rx) = mpsc::channel::<RoomOut>(64);
    let (in_tx, in_rx) = mpsc::channel::<RoomIn>(64);

    // Bridge DO WebSocket <-> mpsc channels inside this connect() invocation's LocalSet.
    tokio::task::spawn_local(async move {
        let Ok(mut events) = ws.events() else {
            return;
        };
        loop {
            tokio::select! {
                out = out_rx.recv() => {
                    let Some(msg) = out else {
                        let _ = ws.close(Some(1000), Some("session closed"));
                        break;
                    };
                    match msg {
                        RoomOut::GroupWire(bytes) => {
                            use base64::Engine;
                            if let Some(group) = MoqGroup::decode_wire(&bytes) {
                                let wire = RoomMsg::Group {
                                    broadcast: group.header.broadcast,
                                    wire_b64: base64::engine::general_purpose::STANDARD.encode(&bytes),
                                };
                                if let Ok(text) = serde_json::to_string(&wire) {
                                    let _ = ws.send_with_str(&text);
                                }
                            }
                        }
                        other => {
                            let wire = match other {
                                RoomOut::Announce(broadcast) => RoomMsg::Announce { broadcast },
                                RoomOut::Unannounce(name) => RoomMsg::Unannounce { name },
                                RoomOut::Watch(broadcast) => RoomMsg::Watch { broadcast },
                                RoomOut::SynthParams { speed, palette, drop_pct, audio_scale } => {
                                    RoomMsg::SynthParams { speed, palette, drop_pct, audio_scale }
                                }
                                RoomOut::Datagram(raw) => RoomMsg::Datagram { raw },
                                RoomOut::GroupWire(_) => unreachable!(),
                            };
                            if let Ok(text) = serde_json::to_string(&wire) {
                                let _ = ws.send_with_str(&text);
                            }
                        }
                    }
                }
                ev = events.next() => {
                    match ev {
                        Some(Ok(worker::WebsocketEvent::Message(m))) => {
                            if let Some(bytes) = m.bytes() {
                                if in_tx.send(RoomIn::GroupWire(bytes)).await.is_err() {
                                    break;
                                }
                            } else if let Some(text) = m.text() {
                                if let Ok(rm) = serde_json::from_str::<RoomMsg>(&text) {
                                    let mapped = match rm {
                                        RoomMsg::Sync { viewers, broadcasts, speed, palette, drop_pct, audio_scale, .. } => {
                                            RoomIn::Sync { viewers, broadcasts, speed, palette, drop_pct, audio_scale }
                                        }
                                        RoomMsg::Announce { broadcast } => RoomIn::Announce(broadcast),
                                        RoomMsg::Unannounce { name } => RoomIn::Unannounce(name),
                                        RoomMsg::SynthParams { speed, palette, drop_pct, audio_scale } => {
                                            RoomIn::SynthParams { speed, palette, drop_pct, audio_scale }
                                        }
                                        RoomMsg::Datagram { raw } => RoomIn::Datagram(Bytes::from(raw)),
                                        RoomMsg::Group { wire_b64, .. } => {
                                            use base64::Engine;
                                            let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&wire_b64) else {
                                                continue;
                                            };
                                            RoomIn::GroupWire(bytes)
                                        }
                                        RoomMsg::Stats { viewers, broadcasts, bin_in, bin_sent } => RoomIn::Stats { viewers, broadcasts, bin_in, bin_sent },
                                        RoomMsg::Watch { .. } => continue,
                                    };
                                    if in_tx.send(mapped).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                        Some(Ok(worker::WebsocketEvent::Close(_))) | Some(Err(_)) | None => break,
                    }
                }
            }
        }
    });

    Some(RoomChannel {
        tx: out_tx,
        rx: in_rx,
    })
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
        "/room-debug" => {
            if let Ok(ns) = env.durable_object("MOQ_ROOM") {
                if let Ok(stub) = ns.get_by_name("global") {
                    if let Ok(resp) = stub.fetch_with_str("https://moq-room/debug").await {
                        return Ok(resp);
                    }
                }
            }
            worker::Response::error("no room", 500)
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

    // Connect to the global MoqRoom Durable Object so all tabs/colos share live broadcasts!
    let room = connect_room_do(&env).await;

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
    let mut room = room;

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
            res = handle_quic_connection(conn, peer, h.clone(), bundle.clone(), udp_port, room.take()) => {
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
