//! Standard Rust HTTP/3 server (`quiche` + BoringSSL + `tokio::net::UdpSocket`).
//!
//! Runs natively (`cargo run`) or on Cloudflare Workers (`worker-build --emscripten`)
//! over `node:dgram` using the exact same `quiche` server loop.

mod tls;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Result;
use quiche::h3::NameValue;
use tokio::net::UdpSocket;

const MAX_DATAGRAM_SIZE: usize = 1200;
const LOCAL_CONN_ID_LEN: usize = 16;

struct Client {
    conn: quiche::Connection,
    h3: Option<quiche::h3::Connection>,
    peer: SocketAddr,
    requests: HashMap<u64, (String, String, Vec<u8>)>,
    responses: HashMap<u64, (Vec<u8>, usize)>,
}

async fn run_server(addr: SocketAddr, pem: Option<(String, String)>) -> Result<()> {
    let mut config = tls::server_config(pem.as_ref().map(|(c, k)| (c.as_str(), k.as_str())))?;
    let h3_config = quiche::h3::Config::new()?;
    let udp = UdpSocket::bind(addr).await?;
    let local = udp.local_addr()?;
    println!("quiche HTTP/3 server listening on {local}");

    let mut clients: HashMap<quiche::ConnectionId<'static>, Client> = HashMap::new();
    let mut buf = [0u8; 65535];
    let mut out = [0u8; MAX_DATAGRAM_SIZE];

    loop {
        let timeout = clients
            .values()
            .filter_map(|c| c.conn.timeout())
            .min()
            .unwrap_or(Duration::from_secs(30));

        tokio::select! {
            recv = udp.recv_from(&mut buf) => {
                let (len, from) = recv?;
                let pkt = &mut buf[..len];
                let Ok(hdr) = quiche::Header::from_slice(pkt, LOCAL_CONN_ID_LEN) else {
                    continue;
                };

                let client = match clients.get_mut(&hdr.dcid) {
                    Some(c) => c,
                    None if hdr.ty == quiche::Type::Initial => {
                        if !quiche::version_is_supported(hdr.version) {
                            if let Ok(n) = quiche::negotiate_version(&hdr.scid, &hdr.dcid, &mut out) {
                                let _ = udp.send_to(&out[..n], from).await;
                            }
                            continue;
                        }
                        let mut id = [0u8; LOCAL_CONN_ID_LEN];
                        getrandom::fill(&mut id).map_err(|e| anyhow::anyhow!("scid rng: {e}"))?;
                        let scid = quiche::ConnectionId::from_vec(id.to_vec());
                        let conn = quiche::accept(&scid, None, local, from, &mut config)?;
                        clients.entry(scid).or_insert(Client {
                            conn,
                            h3: None,
                            peer: from,
                            requests: HashMap::new(),
                            responses: HashMap::new(),
                        })
                    }
                    None => continue,
                };

                let _ = client.conn.recv(pkt, quiche::RecvInfo { from, to: local });
                drive_h3(client, &h3_config);
                flush(client, &udp, &mut out).await;
            }
            _ = tokio::time::sleep(timeout) => {
                for client in clients.values_mut() {
                    client.conn.on_timeout();
                    flush(client, &udp, &mut out).await;
                }
            }
        }

        clients.retain(|_, c| !c.conn.is_closed());
    }
}

fn drive_h3(client: &mut Client, h3_config: &quiche::h3::Config) {
    if (client.conn.is_established() || client.conn.is_in_early_data()) && client.h3.is_none() {
        client.h3 = quiche::h3::Connection::with_transport(&mut client.conn, h3_config).ok();
    }
    let Some(h3) = client.h3.as_mut() else { return };

    for id in client.conn.writable() {
        drain_body(&mut client.conn, h3, id, &mut client.responses);
    }

    loop {
        match h3.poll(&mut client.conn) {
            Ok((id, quiche::h3::Event::Headers { list, more_frames })) => {
                let mut method = String::new();
                let mut path = String::new();
                for h in list {
                    match h.name() {
                        b":method" => method = String::from_utf8_lossy(h.value()).into_owned(),
                        b":path" => path = String::from_utf8_lossy(h.value()).into_owned(),
                        _ => {}
                    }
                }
                if more_frames {
                    client.requests.insert(id, (method, path, Vec::new()));
                } else {
                    respond(&mut client.conn, h3, id, &method, &path, Vec::new(), client.peer, &mut client.responses);
                }
            }
            Ok((id, quiche::h3::Event::Data)) => {
                let mut tmp = [0u8; 4096];
                while let Ok(n) = h3.recv_body(&mut client.conn, id, &mut tmp) {
                    if let Some((_, _, body)) = client.requests.get_mut(&id) {
                        body.extend_from_slice(&tmp[..n]);
                    }
                }
            }
            Ok((id, quiche::h3::Event::Finished)) => {
                if let Some((method, path, body)) = client.requests.remove(&id) {
                    respond(&mut client.conn, h3, id, &method, &path, body, client.peer, &mut client.responses);
                }
            }
            Ok((id, quiche::h3::Event::Reset(_))) => {
                client.requests.remove(&id);
                client.responses.remove(&id);
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn respond(
    conn: &mut quiche::Connection,
    h3: &mut quiche::h3::Connection,
    stream_id: u64,
    method: &str,
    path: &str,
    req_body: Vec<u8>,
    peer: SocketAddr,
    responses: &mut HashMap<u64, (Vec<u8>, usize)>,
) {
    let (status, content_type, body) = match (method, path) {
        ("GET", "/") => (
            "200",
            "application/json",
            format!(r#"{{"ok":true,"stack":"quiche","protocol":"HTTP/3","peer":"{peer}","path":"/"}}"#).into_bytes(),
        ),
        ("GET", "/health") => (
            "200",
            "application/json",
            br#"{"ok":true,"stack":"quiche","protocol":"HTTP/3"}"#.to_vec(),
        ),
        ("POST", "/echo") => ("200", "application/octet-stream", req_body),
        _ => ("404", "application/json", br#"{"ok":false,"error":"not found"}"#.to_vec()),
    };

    let len = body.len().to_string();
    let headers = [
        quiche::h3::Header::new(b":status", status.as_bytes()),
        quiche::h3::Header::new(b"content-type", content_type.as_bytes()),
        quiche::h3::Header::new(b"content-length", len.as_bytes()),
    ];
    if h3.send_response(conn, stream_id, &headers, body.is_empty()).is_ok() && !body.is_empty() {
        responses.insert(stream_id, (body, 0));
        drain_body(conn, h3, stream_id, responses);
    }
}

fn drain_body(
    conn: &mut quiche::Connection,
    h3: &mut quiche::h3::Connection,
    stream_id: u64,
    responses: &mut HashMap<u64, (Vec<u8>, usize)>,
) {
    let Some((body, written)) = responses.get_mut(&stream_id) else { return };
    if let Ok(n) = h3.send_body(conn, stream_id, &body[*written..], true) {
        *written += n;
        if *written >= body.len() {
            responses.remove(&stream_id);
        }
    }
}

async fn flush(client: &mut Client, udp: &UdpSocket, out: &mut [u8; MAX_DATAGRAM_SIZE]) {
    while let Ok((n, info)) = client.conn.send(out) {
        if udp.send_to(&out[..n], info.to).await.is_err() {
            break;
        }
    }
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
        .unwrap_or(4434);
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
                eprintln!("quiche server error: {e:#}");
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
