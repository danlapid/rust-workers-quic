//! A real HTTP/3 GET from Rust compiled to `wasm32-unknown-emscripten`, running
//! on Node.js, using Cloudflare's `quiche` + BoringSSL over `tokio::net::UdpSocket`.
//!
//! Certificate verification is disabled (`verify_peer(false)`) so this transport
//! PoC also works behind a TLS-inspecting proxy. Not for production.

use std::net::SocketAddr;
use std::time::Duration;

use quiche::h3::NameValue;
use tokio::net::UdpSocket;
use wasm_bindgen::prelude::*;

const MAX_DATAGRAM_SIZE: usize = 1350;

fn main() {}

#[wasm_bindgen(experimental_tokio)]
pub async fn quiche_demo() -> Result<String, JsError> {
    run().await.map_err(|e| JsError::new(&format!("{e:#}")))
}

async fn run() -> anyhow::Result<String> {
    let host = "cloudflare-quic.com";
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, 443)).await?.collect();
    println!("resolved {host} -> {addrs:?}");
    let peer = addrs
        .iter()
        .find(|addr| addr.is_ipv4())
        .copied()
        .or_else(|| addrs.first().copied())
        .ok_or_else(|| anyhow::anyhow!("no address for {host}"))?;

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

    let mut scid_bytes = [0u8; 16];
    getrandom::fill(&mut scid_bytes)
        .map_err(|e| anyhow::anyhow!("failed to generate scid: {e}"))?;
    let scid = quiche::ConnectionId::from_ref(&scid_bytes);

    println!("dialing QUIC {host} at {peer} (ALPN h3)...");
    let mut conn = quiche::connect(Some(host), &scid, local, peer, &mut config)?;

    let mut out = [0u8; MAX_DATAGRAM_SIZE];
    let mut buf = [0u8; 65535];
    flush(&mut conn, &socket, &mut out).await?;

    let h3_config = quiche::h3::Config::new()?;
    let mut h3_conn: Option<quiche::h3::Connection> = None;
    let mut req_sent = false;
    let mut status: u16 = 0;
    let mut server = String::new();
    let mut body_len = 0usize;
    let mut first_bytes = Vec::new();

    let result = tokio::time::timeout(Duration::from_secs(30), async {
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
                println!("QUIC handshake and HTTP/3 connection established");
                h3_conn = Some(quiche::h3::Connection::with_transport(&mut conn, &h3_config)?);
            }

            if let Some(h3) = h3_conn.as_mut() {
                if !req_sent {
                    let req = vec![
                        quiche::h3::Header::new(b":method", b"GET"),
                        quiche::h3::Header::new(b":scheme", b"https"),
                        quiche::h3::Header::new(b":authority", host.as_bytes()),
                        quiche::h3::Header::new(b":path", b"/"),
                        quiche::h3::Header::new(b"user-agent", b"rust-workers-quic/0.2"),
                    ];
                    h3.send_request(&mut conn, &req, true)?;
                    req_sent = true;
                    println!("sent HTTP/3 GET https://{host}/");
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
                            let _ = conn.close(true, 0x0, b"kthxbye");
                            flush(&mut conn, &socket, &mut out).await?;
                            return Ok::<_, anyhow::Error>(());
                        }
                        Ok(_) => {}
                        Err(quiche::h3::Error::Done) => break,
                        Err(e) => return Err(anyhow::anyhow!("HTTP/3 error: {e}")),
                    }
                }
            }

            flush(&mut conn, &socket, &mut out).await?;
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

    let output = format!(
        "HTTP/3 GET OK (quiche): {host} ({peer}) status={status} server={server:?} \
         body={body_len}B first_line={preview:?}"
    );
    println!("{output}");
    println!("QUIC-H3-QUICHE-ON-EMSCRIPTEN-OK");
    Ok(output)
}

async fn flush(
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
