//! `quinn::AsyncUdpSocket` over Cloudflare Workers Inbound UDP (`worker_sys::Socket`).
//!
//! Runs on production GA `compatibility_date = "2026-12-16"` without requiring
//! experimental flags, while sharing the isolate's in-memory `MoqHub` across
//! concurrent WebTransport sessions.

use std::fmt;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use anyhow::{anyhow, Result};
use js_sys::{Reflect, Uint8Array};
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, UdpPoller};
use tokio::sync::{mpsc, Notify};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{ReadableStreamDefaultReader, WritableStreamDefaultWriter};
use worker::worker_sys;

#[derive(Clone, Copy)]
enum ChunkMode {
    RawBytes,
    DatagramObject,
}

pub struct WorkerUdpHandle {
    pub socket: Arc<WorkerUdpSocket>,
    pub peer_addr: SocketAddr,
    pub flow_closed: Arc<Notify>,
    raw_socket: worker_sys::Socket,
}

impl WorkerUdpHandle {
    pub async fn from_inbound(raw_socket: worker_sys::Socket) -> Result<Self> {
        let info_val = JsFuture::from(
            raw_socket
                .opened()
                .map_err(|e| anyhow!("socket.opened() failed: {e:?}"))?,
        )
        .await
        .map_err(|e| anyhow!("socket.opened promise rejected: {e:?}"))?;

        let local_addr = get_str_prop(&info_val, "localAddress")
            .and_then(|s| parse_sockaddr(&s))
            .unwrap_or_else(|| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 443));
        let peer_addr = get_str_prop(&info_val, "remoteAddress")
            .and_then(|s| parse_sockaddr(&s))
            .unwrap_or_else(|| SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 40000));

        let readable = raw_socket
            .readable()
            .map_err(|e| anyhow!("socket.readable() failed: {e:?}"))?;
        let writable = raw_socket
            .writable()
            .map_err(|e| anyhow!("socket.writable() failed: {e:?}"))?;

        let reader: ReadableStreamDefaultReader = readable
            .get_reader()
            .dyn_into()
            .map_err(|e| anyhow!("get_reader failed: {e:?}"))?;
        let writer: WritableStreamDefaultWriter = writable
            .get_writer()
            .map_err(|e| anyhow!("get_writer failed: {e:?}"))?;

        let (rx_tx, rx_rx) = mpsc::channel::<Vec<u8>>(128);
        let (tx_tx, mut tx_rx) = mpsc::channel::<Vec<u8>>(128);
        let flow_closed = Arc::new(Notify::new());
        let chunk_mode = Arc::new(Mutex::new(ChunkMode::RawBytes));

        // Inbound datagram reader pump
        let closed_r = flow_closed.clone();
        let mode_r = chunk_mode.clone();
        tokio::task::spawn_local(async move {
            loop {
                let res = match JsFuture::from(reader.read()).await {
                    Ok(v) => v,
                    Err(_) => break,
                };
                if Reflect::get(&res, &JsValue::from_str("done"))
                    .ok()
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true)
                {
                    break;
                }
                let Ok(val) = Reflect::get(&res, &JsValue::from_str("value")) else {
                    continue;
                };
                let bytes = if let Ok(arr) = val.clone().dyn_into::<Uint8Array>() {
                    arr.to_vec()
                } else if let Ok(dg) = val.dyn_into::<worker_sys::Datagram>() {
                    *mode_r.lock().unwrap() = ChunkMode::DatagramObject;
                    dg.data().to_vec()
                } else {
                    continue;
                };
                if rx_tx.send(bytes).await.is_err() {
                    break;
                }
            }
            closed_r.notify_waiters();
        });

        // Outbound datagram writer pump
        let mode_w = chunk_mode.clone();
        tokio::task::spawn_local(async move {
            while let Some(pkt) = tx_rx.recv().await {
                let arr = Uint8Array::from(pkt.as_slice());
                let chunk: JsValue = match *mode_w.lock().unwrap() {
                    ChunkMode::RawBytes => arr.into(),
                    ChunkMode::DatagramObject => worker_sys::Datagram::new(&arr).into(),
                };
                if JsFuture::from(writer.write_with_chunk(&chunk)).await.is_err() {
                    break;
                }
            }
            let _ = JsFuture::from(writer.close()).await;
        });

        Ok(Self {
            socket: Arc::new(WorkerUdpSocket {
                local_addr,
                peer_addr,
                rx: Mutex::new(rx_rx),
                tx: tx_tx,
            }),
            peer_addr,
            flow_closed,
            raw_socket,
        })
    }

    pub fn close(self) {
        if let Ok(p) = self.raw_socket.close() {
            tokio::task::spawn_local(async move {
                let _ = JsFuture::from(p).await;
            });
        }
    }
}

pub struct WorkerUdpSocket {
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    rx: Mutex<mpsc::Receiver<Vec<u8>>>,
    tx: mpsc::Sender<Vec<u8>>,
}

impl fmt::Debug for WorkerUdpSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerUdpSocket")
            .field("local_addr", &self.local_addr)
            .field("peer_addr", &self.peer_addr)
            .finish()
    }
}

#[derive(Debug)]
struct AlwaysWritable;

impl UdpPoller for AlwaysWritable {
    fn poll_writable(self: Pin<&mut Self>, _cx: &mut Context) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncUdpSocket for WorkerUdpSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(AlwaysWritable)
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        let data = transmit.contents;
        let seg = transmit.segment_size.unwrap_or(data.len()).max(1);
        for chunk in data.chunks(seg) {
            match self.tx.try_send(chunk.to_vec()) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, "tx full"));
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "tx closed"));
                }
            }
        }
        Ok(())
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut rx = self.rx.lock().unwrap();
        let mut count = 0;
        while count < bufs.len() && count < meta.len() {
            match rx.poll_recv(cx) {
                Poll::Ready(Some(pkt)) => {
                    let n = pkt.len().min(bufs[count].len());
                    bufs[count][..n].copy_from_slice(&pkt[..n]);
                    meta[count] = RecvMeta {
                        addr: self.peer_addr,
                        len: n,
                        stride: n,
                        ecn: None,
                        dst_ip: Some(self.local_addr.ip()),
                    };
                    count += 1;
                }
                Poll::Ready(None) => {
                    return if count > 0 {
                        Poll::Ready(Ok(count))
                    } else {
                        Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::ConnectionReset,
                            "UDP flow closed",
                        )))
                    };
                }
                Poll::Pending => break,
            }
        }
        if count > 0 {
            Poll::Ready(Ok(count))
        } else {
            Poll::Pending
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local_addr)
    }

    fn max_transmit_segments(&self) -> usize {
        1
    }

    fn max_receive_segments(&self) -> usize {
        1
    }

    fn may_fragment(&self) -> bool {
        false
    }
}

fn get_str_prop(obj: &JsValue, key: &str) -> Option<String> {
    Reflect::get(obj, &JsValue::from_str(key))
        .ok()
        .and_then(|v| v.as_string())
}

fn parse_sockaddr(s: &str) -> Option<SocketAddr> {
    s.parse().ok()
}
