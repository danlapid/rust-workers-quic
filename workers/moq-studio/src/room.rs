//! Global `MoqRoom` Durable Object for cross-isolate, cross-colo MoQ fan-out.
//!
//! Every `connect(udp)` Worker invocation connects one internal WebSocket to the
//! singleton `MoqRoom` DO (`get_by_name("global")`). The DO tracks active browser
//! broadcasts, live viewer counts, shared `SynthConfig`, and forwards:
//! - Text frames (`RoomMsg` JSON): `SYNC`, `ANNOUNCE`, `UNANNOUNCE`, `WATCH`,
//!   `SYNTH_PARAMS`, `DATAGRAM`, `STATS`.
//! - Binary frames: raw MoQ Group wire payloads (`[u16 hdr_len][GroupHeader][objects]`)
//!   routed only to sessions currently watching that broadcast (zero base64 overhead).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use worker::*;

use crate::protocol::BroadcastInfo;
use crate::relay::{SynthConfig, BUILTIN_BROADCAST};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RoomMsg {
    Sync {
        session_id: u64,
        viewers: usize,
        broadcasts: Vec<BroadcastInfo>,
        speed: f32,
        palette: u8,
        drop_pct: u8,
        audio_scale: u8,
    },
    Announce {
        broadcast: BroadcastInfo,
    },
    Unannounce {
        name: String,
    },
    Watch {
        broadcast: String,
    },
    SynthParams {
        #[serde(default)]
        speed: Option<f32>,
        #[serde(default)]
        palette: Option<u8>,
        #[serde(default)]
        drop_pct: Option<u8>,
        #[serde(default)]
        audio_scale: Option<u8>,
    },
    Datagram {
        raw: String,
    },
    Group {
        broadcast: String,
        wire_b64: String,
    },
    Stats {
        viewers: usize,
        broadcasts: usize,
        #[serde(default)]
        bin_in: u64,
        #[serde(default)]
        bin_sent: u64,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PeerAttachment {
    session_id: u64,
    watching: String,
    announced: Vec<String>,
}

struct RoomState {
    broadcasts: HashMap<String, (u64, BroadcastInfo)>,
    latest_groups: HashMap<String, String>, // broadcast -> latest base64-encoded MoqGroup wire
    synth: SynthConfig,
    bin_in: u64,
    bin_decoded: u64,
    bin_sent: u64,
}

#[durable_object]
pub struct MoqRoom {
    state: State,
    #[allow(dead_code)]
    env: Env,
    next_id: AtomicU64,
    inner: Mutex<RoomState>,
}

impl MoqRoom {
    fn all_broadcasts(&self) -> Vec<BroadcastInfo> {
        let inner = self.inner.lock().unwrap();
        let mut list: Vec<BroadcastInfo> = inner.broadcasts.values().map(|(_, b)| b.clone()).collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }

    fn broadcast_msg(&self, msg: &RoomMsg, exclude_session: Option<u64>) {
        let Ok(text) = serde_json::to_string(msg) else {
            return;
        };
        for ws in self.state.get_websockets() {
            if let Some(ex) = exclude_session {
                if let Ok(Some(att)) = ws.deserialize_attachment::<PeerAttachment>() {
                    if att.session_id == ex {
                        continue;
                    }
                }
            }
            let _ = ws.send_with_str(&text);
        }
    }

    fn send_stats(&self) {
        let viewers = self.state.get_websockets().len();
        let (broadcasts, bin_in, bin_sent) = {
            let inner = self.inner.lock().unwrap();
            (inner.broadcasts.len() + 1, inner.bin_in, inner.bin_sent)
        };
        self.broadcast_msg(
            &RoomMsg::Stats {
                viewers,
                broadcasts,
                bin_in,
                bin_sent,
            },
            None,
        );
    }

    fn cleanup_peer(&self, ws: &WebSocket) {
        let announced = ws
            .deserialize_attachment::<PeerAttachment>()
            .ok()
            .flatten()
            .map(|a| (a.session_id, a.announced));

        if let Some((sid, names)) = announced {
            let mut removed = Vec::new();
            {
                let mut inner = self.inner.lock().unwrap();
                for name in names {
                    if inner
                        .broadcasts
                        .get(&name)
                        .is_some_and(|(owner, _)| *owner == sid)
                    {
                        inner.broadcasts.remove(&name);
                        inner.latest_groups.remove(&name);
                        removed.push(name);
                    }
                }
            }
            for name in removed {
                self.broadcast_msg(&RoomMsg::Unannounce { name }, Some(sid));
            }
        }
        self.send_stats();
    }
}

impl DurableObject for MoqRoom {
    fn new(state: State, env: Env) -> Self {
        Self {
            state,
            env,
            next_id: AtomicU64::new(1),
            inner: Mutex::new(RoomState {
                broadcasts: HashMap::new(),
                latest_groups: HashMap::new(),
                synth: SynthConfig::default(),
                bin_in: 0,
                bin_decoded: 0,
                bin_sent: 0,
            }),
        }
    }

    async fn fetch(&self, req: Request) -> Result<Response> {
        let is_ws = req
            .headers()
            .get("Upgrade")?
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));

        if !is_ws {
            let peers: Vec<Option<PeerAttachment>> = self
                .state
                .get_websockets()
                .into_iter()
                .map(|w| w.deserialize_attachment::<PeerAttachment>().ok().flatten())
                .collect();
            let (bin_in, bin_decoded, bin_sent, cached) = {
                let inner = self.inner.lock().unwrap();
                (
                    inner.bin_in,
                    inner.bin_decoded,
                    inner.bin_sent,
                    inner.latest_groups.keys().cloned().collect::<Vec<_>>(),
                )
            };
            return Response::from_json(&serde_json::json!({
                "viewers": peers.len(),
                "peers": peers,
                "broadcasts": self.all_broadcasts(),
                "cached_groups": cached,
                "bin_in": bin_in,
                "bin_decoded": bin_decoded,
                "bin_sent": bin_sent,
            }));
        }

        let pair = WebSocketPair::new()?;
        let session_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let att = PeerAttachment {
            session_id,
            watching: BUILTIN_BROADCAST.to_string(),
            announced: Vec::new(),
        };
        // accept_web_socket MUST be called before serialize_attachment!
        self.state.accept_web_socket(&pair.server);
        let _ = pair.server.serialize_attachment(&att);

        let viewers = self.state.get_websockets().len();
        let (broadcasts, synth) = {
            let inner = self.inner.lock().unwrap();
            let mut list: Vec<BroadcastInfo> =
                inner.broadcasts.values().map(|(_, b)| b.clone()).collect();
            list.sort_by(|a, b| a.name.cmp(&b.name));
            (list, inner.synth.clone())
        };

        let sync = RoomMsg::Sync {
            session_id,
            viewers,
            broadcasts,
            speed: synth.speed,
            palette: synth.palette,
            drop_pct: synth.drop_pct,
            audio_scale: synth.audio_scale,
        };
        if let Ok(text) = serde_json::to_string(&sync) {
            let _ = pair.server.send_with_str(&text);
        }
        self.send_stats();

        Response::from_websocket(pair.client)
    }

    async fn websocket_message(
        &self,
        ws: WebSocket,
        message: WebSocketIncomingMessage,
    ) -> Result<()> {
        let mut att = ws
            .deserialize_attachment::<PeerAttachment>()
            .ok()
            .flatten()
            .unwrap_or(PeerAttachment {
                session_id: 0,
                watching: BUILTIN_BROADCAST.to_string(),
                announced: Vec::new(),
            });

        match message {
            WebSocketIncomingMessage::String(text) => {
                let Ok(msg) = serde_json::from_str::<RoomMsg>(&text) else {
                    return Ok(());
                };
                match msg {
                    RoomMsg::Announce { mut broadcast } => {
                        if broadcast.name == BUILTIN_BROADCAST || broadcast.name.is_empty() {
                            return Ok(());
                        }
                        broadcast.source = "browser".to_string();
                        if !att.announced.contains(&broadcast.name) {
                            att.announced.push(broadcast.name.clone());
                            let _ = ws.serialize_attachment(&att);
                        }
                        self.inner
                            .lock()
                            .unwrap()
                            .broadcasts
                            .insert(broadcast.name.clone(), (att.session_id, broadcast.clone()));
                        self.broadcast_msg(&RoomMsg::Announce { broadcast }, None);
                    }
                    RoomMsg::Unannounce { name } => {
                        att.announced.retain(|n| n != &name);
                        let _ = ws.serialize_attachment(&att);
                        {
                            let mut inner = self.inner.lock().unwrap();
                            inner.broadcasts.remove(&name);
                            inner.latest_groups.remove(&name);
                        }
                        self.broadcast_msg(&RoomMsg::Unannounce { name }, None);
                    }
                    RoomMsg::Watch { broadcast } => {
                        att.watching = broadcast.clone();
                        let _ = ws.serialize_attachment(&att);
                        // Immediately send the cached latest keyframe group for fast join!
                        let cached = self
                            .inner
                            .lock()
                            .unwrap()
                            .latest_groups
                            .get(&broadcast)
                            .cloned();
                        if let Some(wire_b64) = cached {
                            let msg = RoomMsg::Group {
                                broadcast,
                                wire_b64,
                            };
                            if let Ok(t) = serde_json::to_string(&msg) {
                                let _ = ws.send_with_str(&t);
                            }
                        }
                    }
                    RoomMsg::SynthParams {
                        speed,
                        palette,
                        drop_pct,
                        audio_scale,
                    } => {
                        {
                            let mut inner = self.inner.lock().unwrap();
                            if let Some(s) = speed {
                                inner.synth.speed = s.clamp(0.1, 4.0);
                            }
                            if let Some(p) = palette {
                                inner.synth.palette = p % 4;
                            }
                            if let Some(d) = drop_pct {
                                inner.synth.drop_pct = d.min(60);
                            }
                            if let Some(sc) = audio_scale {
                                inner.synth.audio_scale = sc % 3;
                            }
                        }
                        self.broadcast_msg(
                            &RoomMsg::SynthParams {
                                speed,
                                palette,
                                drop_pct,
                                audio_scale,
                            },
                            None,
                        );
                    }
                    RoomMsg::Datagram { raw } => {
                        self.broadcast_msg(&RoomMsg::Datagram { raw }, Some(att.session_id));
                    }
                    RoomMsg::Group {
                        broadcast,
                        wire_b64,
                    } => {
                        {
                            let mut inner = self.inner.lock().unwrap();
                            inner.bin_in += 1;
                            inner.bin_decoded += 1;
                            inner.latest_groups.insert(broadcast.clone(), wire_b64.clone());
                        }
                        let out_msg = RoomMsg::Group {
                            broadcast: broadcast.clone(),
                            wire_b64,
                        };
                        if let Ok(out_text) = serde_json::to_string(&out_msg) {
                            for peer in self.state.get_websockets() {
                                if let Ok(Some(peer_att)) =
                                    peer.deserialize_attachment::<PeerAttachment>()
                                {
                                    if peer_att.watching == broadcast
                                        && peer.send_with_str(&out_text).is_ok()
                                    {
                                        self.inner.lock().unwrap().bin_sent += 1;
                                    }
                                }
                            }
                        }
                    }
                    RoomMsg::Sync { .. } | RoomMsg::Stats { .. } => {}
                }
            }
            WebSocketIncomingMessage::Binary(_bytes) => {}
        }
        Ok(())
    }

    async fn websocket_close(
        &self,
        ws: WebSocket,
        _code: usize,
        _reason: String,
        _was_clean: bool,
    ) -> Result<()> {
        self.cleanup_peer(&ws);
        Ok(())
    }

    async fn websocket_error(&self, ws: WebSocket, _error: Error) -> Result<()> {
        self.cleanup_peer(&ws);
        Ok(())
    }
}
