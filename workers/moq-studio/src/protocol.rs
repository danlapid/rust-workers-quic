//! MoQ-over-WebTransport wire framing.
//!
//! - Bidirectional control stream: length-prefixed JSON frames (`[u32 len][json]`)
//!   carrying MoQ session messages (`SETUP`, `ANNOUNCE`, `UNANNOUNCE`,
//!   `SUBSCRIBE`, `SUBSCRIBE_OK`, `UNSUBSCRIBE`).
//! - Unidirectional media streams: one independent QUIC uni-stream per MoQ Group
//!   (`[u16 hdr_len][json GroupHeader]` followed by `[u32 obj_id][u64 ts_us][u8 flags][u32 len][bytes]*`).
//!   Using one QUIC stream per Group eliminates cross-GOP head-of-line blocking.
//! - QUIC Datagrams: unreliable low-latency JSON frames for RTT pings, live
//!   viewer reactions, and shared multiplayer cursors.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrackMeta {
    pub name: String,
    pub kind: String,  // "video" | "audio"
    pub codec: String, // "plasma-rgb565" | "pcm-i16" | "vp8" | "webp" | "jpeg"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BroadcastInfo {
    pub name: String,
    pub title: String,
    pub source: String, // "worker-synth" | "browser"
    pub tracks: Vec<TrackMeta>,
    pub viewers: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ControlMsg {
    ClientSetup {
        #[serde(default)]
        client_name: String,
    },
    ServerSetup {
        version: String,
        session_id: u64,
        broadcasts: Vec<BroadcastInfo>,
    },
    Announce {
        broadcast: BroadcastInfo,
    },
    Unannounce {
        name: String,
    },
    Subscribe {
        subscribe_id: u64,
        broadcast: String,
        track: String,
    },
    SubscribeOk {
        subscribe_id: u64,
        broadcast: String,
        track: String,
        latest_group: u64,
    },
    SubscribeError {
        subscribe_id: u64,
        reason: String,
    },
    Unsubscribe {
        subscribe_id: u64,
    },
    /// Server-side live synth parameters (interactive controls from any viewer!)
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
    Stats {
        viewers: usize,
        broadcasts: usize,
        groups_relayed: u64,
        bytes_relayed: u64,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GroupHeader {
    pub broadcast: String,
    pub track: String,
    pub group_id: u64,
    pub priority: u8,
    pub codec: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct MoqObject {
    pub object_id: u32,
    pub timestamp_us: u64,
    pub flags: u8, // bit 0 = keyframe
    pub payload: bytes::Bytes,
}

#[derive(Clone, Debug)]
pub struct MoqGroup {
    pub header: GroupHeader,
    pub objects: Vec<MoqObject>,
}

impl MoqGroup {
    /// Serialize the entire group for streaming over one QUIC unidirectional stream.
    pub fn encode_wire(&self) -> Vec<u8> {
        let hdr_json = serde_json::to_vec(&self.header).unwrap_or_default();
        let body_len: usize = self.objects.iter().map(|o| 17 + o.payload.len()).sum();
        let mut out = Vec::with_capacity(2 + hdr_json.len() + body_len);
        out.extend_from_slice(&(hdr_json.len() as u16).to_be_bytes());
        out.extend_from_slice(&hdr_json);
        for obj in &self.objects {
            out.extend_from_slice(&obj.object_id.to_be_bytes());
            out.extend_from_slice(&obj.timestamp_us.to_be_bytes());
            out.push(obj.flags);
            out.extend_from_slice(&(obj.payload.len() as u32).to_be_bytes());
            out.extend_from_slice(&obj.payload);
        }
        out
    }

    pub fn decode_wire(mut data: &[u8]) -> Option<Self> {
        if data.len() < 2 {
            return None;
        }
        let hdr_len = u16::from_be_bytes([data[0], data[1]]) as usize;
        data = &data[2..];
        if data.len() < hdr_len {
            return None;
        }
        let header: GroupHeader = serde_json::from_slice(&data[..hdr_len]).ok()?;
        data = &data[hdr_len..];

        let mut objects = Vec::new();
        while data.len() >= 17 {
            let object_id = u32::from_be_bytes(data[0..4].try_into().ok()?);
            let timestamp_us = u64::from_be_bytes(data[4..12].try_into().ok()?);
            let flags = data[12];
            let payload_len = u32::from_be_bytes(data[13..17].try_into().ok()?) as usize;
            data = &data[17..];
            if data.len() < payload_len {
                break;
            }
            let payload = bytes::Bytes::copy_from_slice(&data[..payload_len]);
            data = &data[payload_len..];
            objects.push(MoqObject {
                object_id,
                timestamp_us,
                flags,
                payload,
            });
        }
        Some(MoqGroup { header, objects })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum DatagramMsg {
    Ping { seq: u32, client_ms: f64 },
    Pong { seq: u32, client_ms: f64, server_us: u64 },
    React { broadcast: String, emoji: String, x: f32, y: f32, sender: String },
    Cursor { broadcast: String, x: f32, y: f32, color: String, sender: String },
    Stroke { broadcast: String, x0: f32, y0: f32, x1: f32, y1: f32, color: String },
    ClearPad { broadcast: String },
}
