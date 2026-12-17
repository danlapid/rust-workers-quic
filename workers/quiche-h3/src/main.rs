//! Production Cloudflare Worker serving HTTP/3 (QUIC) over inbound UDP using
//! Cloudflare's `quiche` + BoringSSL compiled to `wasm32-unknown-emscripten`.
//!
//! `quiche` is sans-I/O: `#[event(connect(udp))]` feeds incoming datagrams from
//! the Workers inbound UDP `Socket` directly into `quiche::Connection` and
//! `quiche::h3::Connection`, and writes outgoing QUIC datagrams straight back.

mod tls;
mod udp;

use std::collections::HashMap;
use std::time::Duration;

use quiche::h3::NameValue;
use serde::Serialize;
use worker::{
    console_debug, console_error, console_log, event, worker_sys, Context, Env, Error, Request,
    Response,
};

use crate::udp::InboundUdp;

const MAX_DATAGRAM_SIZE: usize = 1200;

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

struct PendingRequest {
    method: String,
    path: String,
    body: Vec<u8>,
}

struct PartialResponse {
    body: Vec<u8>,
    written: usize,
}

#[event(fetch)]
async fn fetch(req: Request, env: Env, _ctx: Context) -> worker::Result<Response> {
    let cert_mode = tls::cert_mode(&env).as_str();
    match req.path().as_str() {
        "/health" => Response::from_json(&StatusBody {
            ok: true,
            stack: "quiche",
            tls: "BoringSSL",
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
            "quiche-h3-worker expects UDP ingress, got {:?}",
            socket.protocol()
        )));
    }

    let (mut config, cert_mode) = tls::build_quiche_config(&env)
        .map_err(|e| Error::RustError(format!("TLS/quiche config error: {e:#}")))?;
    let mut udp = InboundUdp::from_inbound(socket)
        .await
        .map_err(|e| Error::RustError(format!("UDP init error: {e:#}")))?;

    let peer = udp.peer_addr;
    let local = udp.local_addr;

    let Some(mut first_pkt) = udp
        .recv()
        .await
        .map_err(|e| Error::RustError(format!("{e:#}")))?
    else {
        udp.close();
        return Ok(());
    };

    let hdr = match quiche::Header::from_slice(&mut first_pkt, quiche::MAX_CONN_ID_LEN) {
        Ok(hdr) => hdr,
        Err(e) => {
            console_debug!("ignoring non-QUIC datagram from {peer}: {e}");
            udp.close();
            return Ok(());
        }
    };

    let mut out = [0u8; MAX_DATAGRAM_SIZE];
    if !quiche::version_is_supported(hdr.version) {
        if let Ok(len) = quiche::negotiate_version(&hdr.scid, &hdr.dcid, &mut out) {
            let _ = udp.send(&out[..len]).await;
        }
        udp.close();
        return Ok(());
    }

    let mut scid_bytes = [0u8; 16];
    getrandom::fill(&mut scid_bytes)
        .map_err(|e| Error::RustError(format!("random scid failed: {e}")))?;
    let scid = quiche::ConnectionId::from_ref(&scid_bytes);

    let mut conn = quiche::accept(&scid, None, local, peer, &mut config)
        .map_err(|e| Error::RustError(format!("quiche::accept failed: {e}")))?;

    let recv_info = quiche::RecvInfo {
        from: peer,
        to: local,
    };
    if let Err(e) = conn.recv(&mut first_pkt, recv_info) {
        console_error!("quiche initial recv failed from {peer}: {e}");
        udp.close();
        return Ok(());
    }

    flush_egress(&mut conn, &mut udp, &mut out).await;

    let h3_config = quiche::h3::Config::new()
        .map_err(|e| Error::RustError(format!("quiche::h3::Config failed: {e}")))?;
    let mut h3_conn: Option<quiche::h3::Connection> = None;
    let mut requests: HashMap<u64, PendingRequest> = HashMap::new();
    let mut partial_responses: HashMap<u64, PartialResponse> = HashMap::new();
    let mut established_logged = false;

    loop {
        if conn.is_closed() {
            break;
        }

        let timeout = conn.timeout().unwrap_or(Duration::from_secs(30));
        tokio::select! {
            pkt = udp.recv() => {
                match pkt {
                    Ok(Some(mut data)) => {
                        if let Err(e) = conn.recv(&mut data, recv_info) {
                            console_debug!("quiche recv error ({peer}): {e}");
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        console_error!("UDP recv error ({peer}): {e:#}");
                        break;
                    }
                }
            }
            _ = tokio::time::sleep(timeout) => {
                conn.on_timeout();
            }
        }

        if (conn.is_established() || conn.is_in_early_data()) && h3_conn.is_none() {
            match quiche::h3::Connection::with_transport(&mut conn, &h3_config) {
                Ok(h3) => {
                    h3_conn = Some(h3);
                    if !established_logged {
                        established_logged = true;
                        console_log!("quiche QUIC connection established from {peer}");
                    }
                }
                Err(e) => {
                    console_error!("quiche h3 init failed ({peer}): {e}");
                    break;
                }
            }
        }

        if let Some(h3) = h3_conn.as_mut() {
            // Drain any writable streams with partial response bodies.
            for stream_id in conn.writable() {
                drain_partial_response(&mut conn, h3, stream_id, &mut partial_responses);
            }

            // Poll HTTP/3 events until Done.
            loop {
                match h3.poll(&mut conn) {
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
                            requests.insert(stream_id, req);
                        } else {
                            respond(
                                &mut conn,
                                h3,
                                stream_id,
                                req,
                                &peer.to_string(),
                                cert_mode.as_str(),
                                &mut partial_responses,
                            );
                        }
                    }
                    Ok((stream_id, quiche::h3::Event::Data)) => {
                        let mut buf = [0u8; 4096];
                        while let Ok(read) = h3.recv_body(&mut conn, stream_id, &mut buf) {
                            if let Some(req) = requests.get_mut(&stream_id) {
                                req.body.extend_from_slice(&buf[..read]);
                            }
                        }
                    }
                    Ok((stream_id, quiche::h3::Event::Finished)) => {
                        if let Some(req) = requests.remove(&stream_id) {
                            respond(
                                &mut conn,
                                h3,
                                stream_id,
                                req,
                                &peer.to_string(),
                                cert_mode.as_str(),
                                &mut partial_responses,
                            );
                        }
                    }
                    Ok((stream_id, quiche::h3::Event::Reset(_))) => {
                        requests.remove(&stream_id);
                        partial_responses.remove(&stream_id);
                    }
                    Ok((_, quiche::h3::Event::PriorityUpdate))
                    | Ok((_, quiche::h3::Event::GoAway)) => {}
                    Err(quiche::h3::Error::Done) => break,
                    Err(e) => {
                        console_debug!("quiche h3 poll ended ({peer}): {e}");
                        break;
                    }
                }
            }
        }

        flush_egress(&mut conn, &mut udp, &mut out).await;
    }

    flush_egress(&mut conn, &mut udp, &mut out).await;
    udp.close();
    Ok(())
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
                protocol: "HTTP/3",
                cert_mode,
                peer: Some(peer.to_string()),
                path: Some(req.path),
                message: Some("Hello from HTTP/3 on Cloudflare Workers (quiche + BoringSSL)!"),
            })
            .unwrap_or_default();
            ("200", "application/json", payload)
        }
        ("GET", "/health") => {
            let payload = serde_json::to_vec(&StatusBody {
                ok: true,
                stack: "quiche",
                tls: "BoringSSL",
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

async fn flush_egress(
    conn: &mut quiche::Connection,
    udp: &mut InboundUdp,
    out: &mut [u8; MAX_DATAGRAM_SIZE],
) {
    loop {
        match conn.send(out) {
            Ok((write, _send_info)) => {
                if let Err(e) = udp.send(&out[..write]).await {
                    console_error!("UDP send error: {e:#}");
                    break;
                }
            }
            Err(quiche::Error::Done) => break,
            Err(e) => {
                console_error!("quiche send error: {e}");
                conn.close(false, 0x1, b"fail").ok();
                break;
            }
        }
    }
}
