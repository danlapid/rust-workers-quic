//! Cancel-safe inbound UDP datagram stream wrapper over `worker_sys::Socket`.
//!
//! Handles both raw `Uint8Array` chunks (workerd >= 2026-12-16) and `Datagram`
//! wrapper objects (older workerd builds) transparently.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use anyhow::{anyhow, Result};
use js_sys::futures::JsFuture;
use js_sys::{Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{ReadableStreamDefaultReader, WritableStreamDefaultWriter};
use worker::worker_sys;

pub struct InboundUdp {
    raw_socket: worker_sys::Socket,
    reader: ReadableStreamDefaultReader,
    writer: WritableStreamDefaultWriter,
    pending_read: Option<JsFuture>,
    use_datagram_wrapper: bool,
    pub peer_addr: SocketAddr,
    pub local_addr: SocketAddr,
}

impl InboundUdp {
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
            .and_then(|s| s.parse::<SocketAddr>().ok())
            .unwrap_or_else(|| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40000));
        let local_addr = local_str
            .as_deref()
            .and_then(|s| s.parse::<SocketAddr>().ok())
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

        Ok(Self {
            raw_socket,
            reader,
            writer,
            pending_read: None,
            use_datagram_wrapper: false,
            peer_addr,
            local_addr,
        })
    }

    /// Receives one complete UDP datagram, or `Ok(None)` when the flow ends.
    /// Cancel-safe across `tokio::select!` branches.
    pub async fn recv(&mut self) -> Result<Option<Vec<u8>>> {
        if self.pending_read.is_none() {
            self.pending_read = Some(JsFuture::from(self.reader.read()));
        }
        let chunk = self
            .pending_read
            .as_mut()
            .unwrap()
            .await
            .map_err(|e| anyhow!("UDP read failed: {e:?}"))?;
        self.pending_read = None;

        let done = Reflect::get(&chunk, &JsValue::from_str("done"))
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if done {
            return Ok(None);
        }

        let val = Reflect::get(&chunk, &JsValue::from_str("value"))
            .map_err(|e| anyhow!("UDP chunk missing value: {e:?}"))?;
        if let Ok(bytes) = val.clone().dyn_into::<Uint8Array>() {
            Ok(Some(bytes.to_vec()))
        } else if let Ok(dg) = val.dyn_into::<worker_sys::Datagram>() {
            self.use_datagram_wrapper = true;
            Ok(Some(dg.data().to_vec()))
        } else {
            Err(anyhow!("UDP stream returned unsupported chunk type"))
        }
    }

    /// Sends one complete UDP datagram back to the peer.
    pub async fn send(&mut self, data: &[u8]) -> Result<()> {
        let bytes = Uint8Array::from(data);
        let chunk: JsValue = if self.use_datagram_wrapper {
            worker_sys::Datagram::new(&bytes).into()
        } else {
            bytes.into()
        };
        JsFuture::from(self.writer.write_with_chunk(&chunk))
            .await
            .map_err(|e| anyhow!("UDP write failed: {e:?}"))?;
        Ok(())
    }

    pub fn close(self) {
        self.reader.release_lock();
        self.writer.release_lock();
        let _ = self.raw_socket.close();
    }
}
