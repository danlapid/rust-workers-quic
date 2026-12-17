//! Adapter turning a Cloudflare Workers inbound UDP `Socket` into a
//! `quinn::AsyncUdpSocket`.
//!
//! Workers delivers inbound UDP flows (from Spectrum UDP or local `wrangler dev`
//! `connect` triggers) with each `ReadableStream` chunk being one complete
//! `Uint8Array` datagram, and each `WritableStream` write emitting one reply
//! datagram back to the flow's peer.

use std::fmt;
use std::future::Future;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use anyhow::{anyhow, Result};
use js_sys::futures::JsFuture;
use js_sys::{Reflect, Uint8Array};
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, UdpPoller};
use tokio::sync::futures::OwnedNotified;
use tokio::sync::{mpsc, Notify};
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{ReadableStreamDefaultReader, WritableStreamDefaultWriter};
use worker::worker_sys;

const INBOUND_QUEUE_CAP: usize = 64;
const OUTBOUND_QUEUE_CAP: usize = 64;

pub struct WorkerUdpHandle {
    pub socket: Arc<WorkerUdpSocket>,
    pub peer_addr: SocketAddr,
    pub flow_closed: Arc<Notify>,
    raw_socket: worker_sys::Socket,
}

impl WorkerUdpHandle {
    pub async fn from_inbound(raw_socket: worker_sys::Socket) -> Result<Self> {
        let info = JsFuture::from(
            raw_socket
                .opened()
                .map_err(|e| anyhow!("socket.opened failed: {e:?}"))?,
        )
        .await
        .map_err(|e| anyhow!("socket.opened rejected: {e:?}"))?;

        let remote_str = Reflect::get(&info, &JsValue::from_str("remoteAddress"))
            .ok()
            .and_then(|v| v.as_string());
        let local_str = Reflect::get(&info, &JsValue::from_str("localAddress"))
            .ok()
            .and_then(|v| v.as_string());

        let peer_addr = remote_str
            .as_deref()
            .and_then(parse_socket_addr)
            .unwrap_or_else(|| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40000));
        let local_addr = local_str
            .as_deref()
            .and_then(parse_socket_addr)
            .unwrap_or_else(|| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 443));

        let reader: ReadableStreamDefaultReader = raw_socket
            .readable()
            .map_err(|e| anyhow!("socket.readable failed: {e:?}"))?
            .get_reader()
            .dyn_into()
            .map_err(|e| anyhow!("readable.getReader failed: {e:?}"))?;
        let writer: WritableStreamDefaultWriter = raw_socket
            .writable()
            .map_err(|e| anyhow!("socket.writable failed: {e:?}"))?
            .get_writer()
            .map_err(|e| anyhow!("writable.getWriter failed: {e:?}"))?;

        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(INBOUND_QUEUE_CAP);
        let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(OUTBOUND_QUEUE_CAP);
        let write_ready = Arc::new(Notify::new());
        let flow_closed = Arc::new(Notify::new());
        // Track whether this runtime frames UDP streams with `Datagram` objects
        // (older workerd) or raw `Uint8Array` chunks (workerd >= 2026-12-16).
        let use_datagram_wrapper = Arc::new(AtomicBool::new(false));

        // Pump inbound datagrams from the Workers ReadableStream.
        let flow_closed_reader = flow_closed.clone();
        let use_datagram_reader = use_datagram_wrapper.clone();
        tokio::task::spawn_local(async move {
            loop {
                match JsFuture::from(reader.read()).await {
                    Ok(chunk) => {
                        let done = Reflect::get(&chunk, &JsValue::from_str("done"))
                            .ok()
                            .and_then(|v| v.as_bool())
                            .unwrap_or(true);
                        if done {
                            break;
                        }
                        let Ok(val) = Reflect::get(&chunk, &JsValue::from_str("value")) else {
                            break;
                        };
                        let vec = if let Ok(bytes) = val.clone().dyn_into::<Uint8Array>() {
                            bytes.to_vec()
                        } else if let Ok(dg) = val.dyn_into::<worker_sys::Datagram>() {
                            use_datagram_reader.store(true, Ordering::Relaxed);
                            dg.data().to_vec()
                        } else {
                            worker::console_error!("udp reader: unsupported chunk type");
                            break;
                        };
                        if in_tx.send(vec).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        worker::console_error!("udp reader error: {e:?}");
                        break;
                    }
                }
            }
            reader.release_lock();
            drop(in_tx);
            flow_closed_reader.notify_waiters();
        });

        // Pump outbound datagrams from quinn to the Workers WritableStream.
        let write_ready_task = write_ready.clone();
        let use_datagram_writer = use_datagram_wrapper.clone();
        tokio::task::spawn_local(async move {
            while let Some(datagram) = out_rx.recv().await {
                write_ready_task.notify_waiters();
                let bytes = Uint8Array::from(datagram.as_slice());
                let chunk: JsValue = if use_datagram_writer.load(Ordering::Relaxed) {
                    worker_sys::Datagram::new(&bytes).into()
                } else {
                    bytes.into()
                };
                let promise = writer.write_with_chunk(&chunk);
                if let Err(e) = JsFuture::from(promise).await {
                    worker::console_error!("udp writer error: {e:?}");
                    break;
                }
            }
            writer.release_lock();
        });

        let socket = Arc::new(WorkerUdpSocket {
            local_addr,
            peer_addr,
            in_rx: Mutex::new(in_rx),
            out_tx,
            write_ready,
        });

        Ok(Self {
            socket,
            peer_addr,
            flow_closed,
            raw_socket,
        })
    }

    pub fn close(&self) {
        let _ = self.raw_socket.close();
    }
}

pub struct WorkerUdpSocket {
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    in_rx: Mutex<mpsc::Receiver<Vec<u8>>>,
    out_tx: mpsc::Sender<Vec<u8>>,
    write_ready: Arc<Notify>,
}

impl fmt::Debug for WorkerUdpSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerUdpSocket")
            .field("local_addr", &self.local_addr)
            .field("peer_addr", &self.peer_addr)
            .finish()
    }
}

impl AsyncUdpSocket for WorkerUdpSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(WorkerUdpPoller {
            socket: self,
            notified: None,
        })
    }

    fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
        match self.out_tx.try_send(transmit.contents.to_vec()) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "UDP writer closed"))
            }
        }
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        if bufs.is_empty() || meta.is_empty() {
            return Poll::Ready(Ok(0));
        }

        let mut rx = self
            .in_rx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match rx.poll_recv(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(datagram)) => {
                let len = datagram.len().min(bufs[0].len());
                bufs[0][..len].copy_from_slice(&datagram[..len]);
                meta[0] = RecvMeta {
                    addr: self.peer_addr,
                    len,
                    stride: len,
                    ecn: None,
                    dst_ip: Some(self.local_addr.ip()),
                };
                Poll::Ready(Ok(1))
            }
            Poll::Ready(None) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "inbound UDP flow closed",
            ))),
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

struct WorkerUdpPoller {
    socket: Arc<WorkerUdpSocket>,
    notified: Option<Pin<Box<OwnedNotified>>>,
}

impl fmt::Debug for WorkerUdpPoller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerUdpPoller").finish()
    }
}

impl UdpPoller for WorkerUdpPoller {
    fn poll_writable(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            if self.socket.out_tx.is_closed() {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "UDP writer closed",
                )));
            }
            if self.socket.out_tx.capacity() > 0 {
                self.notified = None;
                return Poll::Ready(Ok(()));
            }
            if self.notified.is_none() {
                let mut fut = Box::pin(self.socket.write_ready.clone().notified_owned());
                // Register waiter before re-checking capacity to avoid lost wakeups.
                let _ = fut.as_mut().poll(cx);
                self.notified = Some(fut);
                if self.socket.out_tx.capacity() > 0 {
                    self.notified = None;
                    return Poll::Ready(Ok(()));
                }
                return Poll::Pending;
            }
            match self.notified.as_mut().unwrap().as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(()) => {
                    self.notified = None;
                }
            }
        }
    }
}

fn parse_socket_addr(raw: &str) -> Option<SocketAddr> {
    raw.parse::<SocketAddr>().ok()
}
