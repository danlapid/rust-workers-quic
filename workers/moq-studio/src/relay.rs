//! In-memory MoQ Broadcast Relay Hub + Built-in Live Rust Media Synthesizer.
//!
//! - Holds active broadcasts (both the built-in Rust procedural audio/video
//!   broadcast `worker/aurora` and any live browser-published webcam/canvas
//!   broadcasts).
//! - Fans out MoQ Groups (one QUIC unidirectional stream per Group) to all
//!   subscribers with live-edge skipping when a subscriber falls behind.
//! - Fans out unreliable QUIC Datagrams (reactions, live cursors) across viewers.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use tokio::sync::broadcast;

use crate::protocol::{BroadcastInfo, ControlMsg, GroupHeader, MoqGroup, MoqObject, TrackMeta};

pub const BUILTIN_BROADCAST: &str = "worker/aurora";
const VIDEO_W: u32 = 96;
const VIDEO_H: u32 = 54;
const VIDEO_FPS: u32 = 20;
const FRAMES_PER_GROUP: u32 = 10; // 0.5s MoQ Groups -> 2 new QUIC uni-streams/sec for video!
const AUDIO_SR: u32 = 24_000;
const AUDIO_CHUNK_SAMPLES: usize = 1200; // 50ms chunks (20/sec)

#[derive(Clone, Debug)]
pub struct SynthConfig {
    pub speed: f32,
    pub palette: u8,
    pub drop_pct: u8,
    pub audio_scale: u8,
}

impl Default for SynthConfig {
    fn default() -> Self {
        Self {
            speed: 1.0,
            palette: 0,
            drop_pct: 0,
            audio_scale: 0,
        }
    }
}

struct TrackHub {
    latest_group_id: AtomicU64,
    latest_group: RwLock<Option<Arc<MoqGroup>>>,
    tx: broadcast::Sender<Arc<MoqGroup>>,
}

impl TrackHub {
    fn new() -> Self {
        // Small bounded fan-out buffer: slow subscribers automatically skip
        // superseded groups (MoQ live-edge semantics!).
        let (tx, _) = broadcast::channel(16);
        Self {
            latest_group_id: AtomicU64::new(0),
            latest_group: RwLock::new(None),
            tx,
        }
    }

    fn publish(&self, group: Arc<MoqGroup>) {
        self.latest_group_id
            .store(group.header.group_id, Ordering::Relaxed);
        *self.latest_group.write().unwrap() = Some(group.clone());
        let _ = self.tx.send(group);
    }

    fn subscribe(&self) -> (u64, Option<Arc<MoqGroup>>, broadcast::Receiver<Arc<MoqGroup>>) {
        let id = self.latest_group_id.load(Ordering::Relaxed);
        let latest = self.latest_group.read().unwrap().clone();
        (id, latest, self.tx.subscribe())
    }
}

struct BroadcastEntry {
    info: BroadcastInfo,
    owner_session: Option<u64>,
    tracks: HashMap<String, Arc<TrackHub>>,
}

pub struct MoqHub {
    broadcasts: RwLock<HashMap<String, BroadcastEntry>>,
    announce_tx: broadcast::Sender<ControlMsg>,
    datagram_tx: broadcast::Sender<(u64, Bytes)>,
    next_session_id: AtomicU64,
    active_sessions: AtomicUsize,
    pub groups_relayed: AtomicU64,
    pub bytes_relayed: AtomicU64,
    pub synth_cfg: RwLock<SynthConfig>,
    synth_running: AtomicBool,
}

impl MoqHub {
    pub fn new() -> Arc<Self> {
        let (announce_tx, _) = broadcast::channel(64);
        let (datagram_tx, _) = broadcast::channel(128);
        let hub = Arc::new(Self {
            broadcasts: RwLock::new(HashMap::new()),
            announce_tx,
            datagram_tx,
            next_session_id: AtomicU64::new(1),
            active_sessions: AtomicUsize::new(0),
            groups_relayed: AtomicU64::new(0),
            bytes_relayed: AtomicU64::new(0),
            synth_cfg: RwLock::new(SynthConfig::default()),
            synth_running: AtomicBool::new(false),
        });
        hub.register_builtin_broadcast();
        hub
    }

    fn register_builtin_broadcast(&self) {
        let info = BroadcastInfo {
            name: BUILTIN_BROADCAST.to_string(),
            title: "Rust Wasm Aurora Synth (Live Procedural A/V)".to_string(),
            source: "worker-synth".to_string(),
            tracks: vec![
                TrackMeta {
                    name: "video".to_string(),
                    kind: "video".to_string(),
                    codec: "plasma-rgb565".to_string(),
                    width: Some(VIDEO_W),
                    height: Some(VIDEO_H),
                    fps: Some(VIDEO_FPS),
                    sample_rate: None,
                },
                TrackMeta {
                    name: "audio".to_string(),
                    kind: "audio".to_string(),
                    codec: "pcm-i16".to_string(),
                    width: None,
                    height: None,
                    fps: None,
                    sample_rate: Some(AUDIO_SR),
                },
            ],
            viewers: 0,
        };
        let mut tracks = HashMap::new();
        tracks.insert("video".to_string(), Arc::new(TrackHub::new()));
        tracks.insert("audio".to_string(), Arc::new(TrackHub::new()));
        self.broadcasts.write().unwrap().insert(
            BUILTIN_BROADCAST.to_string(),
            BroadcastEntry {
                info,
                owner_session: None,
                tracks,
            },
        );
    }

    pub fn next_session_id(&self) -> u64 {
        self.next_session_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn add_session(&self) -> usize {
        self.active_sessions.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn remove_session(&self, session_id: u64) -> usize {
        let prev = self.active_sessions.fetch_sub(1, Ordering::Relaxed);
        // Clean up any broadcasts owned by this disconnecting publisher.
        let removed: Vec<String> = {
            let mut map = self.broadcasts.write().unwrap();
            let keys: Vec<String> = map
                .iter()
                .filter(|(_, e)| e.owner_session == Some(session_id))
                .map(|(k, _)| k.clone())
                .collect();
            for k in &keys {
                map.remove(k);
            }
            keys
        };
        for name in removed {
            let _ = self.announce_tx.send(ControlMsg::Unannounce { name });
        }
        prev.saturating_sub(1)
    }

    pub fn active_sessions(&self) -> usize {
        self.active_sessions.load(Ordering::Relaxed)
    }

    pub fn list_broadcasts(&self) -> Vec<BroadcastInfo> {
        let map = self.broadcasts.read().unwrap();
        let mut list: Vec<BroadcastInfo> = map
            .values()
            .map(|e| {
                let mut info = e.info.clone();
                info.viewers = e
                    .tracks
                    .values()
                    .map(|t| t.tx.receiver_count())
                    .max()
                    .unwrap_or(0);
                info
            })
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }

    pub fn announce(&self, session_id: u64, mut info: BroadcastInfo) {
        if info.name == BUILTIN_BROADCAST || info.name.is_empty() {
            return;
        }
        info.source = "browser".to_string();
        let mut tracks = HashMap::new();
        for t in &info.tracks {
            tracks.insert(t.name.clone(), Arc::new(TrackHub::new()));
        }
        self.broadcasts.write().unwrap().insert(
            info.name.clone(),
            BroadcastEntry {
                info: info.clone(),
                owner_session: Some(session_id),
                tracks,
            },
        );
        let _ = self
            .announce_tx
            .send(ControlMsg::Announce { broadcast: info });
    }

    pub fn unannounce(&self, session_id: u64, name: &str) {
        let removed = {
            let mut map = self.broadcasts.write().unwrap();
            if map
                .get(name)
                .is_some_and(|e| e.owner_session == Some(session_id))
            {
                map.remove(name);
                true
            } else {
                false
            }
        };
        if removed {
            let _ = self.announce_tx.send(ControlMsg::Unannounce {
                name: name.to_string(),
            });
        }
    }

    pub fn subscribe_announcements(&self) -> broadcast::Receiver<ControlMsg> {
        self.announce_tx.subscribe()
    }

    pub fn subscribe_datagrams(&self) -> broadcast::Receiver<(u64, Bytes)> {
        self.datagram_tx.subscribe()
    }

    pub fn relay_datagram(&self, sender_session: u64, payload: Bytes) {
        let _ = self.datagram_tx.send((sender_session, payload));
    }

    pub fn publish_group(&self, group: MoqGroup) {
        let approx_bytes: usize = group.objects.iter().map(|o| o.payload.len() + 17).sum();
        let track_hub = {
            let map = self.broadcasts.read().unwrap();
            map.get(&group.header.broadcast)
                .and_then(|b| b.tracks.get(&group.header.track))
                .cloned()
        };
        if let Some(track) = track_hub {
            self.groups_relayed.fetch_add(1, Ordering::Relaxed);
            self.bytes_relayed
                .fetch_add(approx_bytes as u64, Ordering::Relaxed);
            track.publish(Arc::new(group));
        }
    }

    pub fn subscribe_track(
        self: &Arc<Self>,
        broadcast: &str,
        track: &str,
    ) -> Option<(u64, Option<Arc<MoqGroup>>, broadcast::Receiver<Arc<MoqGroup>>)> {
        if broadcast == BUILTIN_BROADCAST {
            self.ensure_synth_running();
        }
        let track_hub = {
            let map = self.broadcasts.read().unwrap();
            map.get(broadcast)?.tracks.get(track)?.clone()
        };
        Some(track_hub.subscribe())
    }

    pub fn update_synth(&self, speed: Option<f32>, palette: Option<u8>, drop_pct: Option<u8>, audio_scale: Option<u8>) {
        let mut cfg = self.synth_cfg.write().unwrap();
        if let Some(s) = speed {
            cfg.speed = s.clamp(0.1, 4.0);
        }
        if let Some(p) = palette {
            cfg.palette = p % 4;
        }
        if let Some(d) = drop_pct {
            cfg.drop_pct = d.min(60);
        }
        if let Some(sc) = audio_scale {
            cfg.audio_scale = sc % 3;
        }
    }

    fn ensure_synth_running(self: &Arc<Self>) {
        if self.synth_running.swap(true, Ordering::Relaxed) {
            return;
        }
        let hub = self.clone();
        tokio::spawn(async move {
            run_aurora_synth(hub).await;
        });
    }
}

pub fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

/// Real-time procedural Audio + Video MoQ producer running 100% in Rust Wasm.
/// Automatically pauses when no subscribers are watching `worker/aurora`.
async fn run_aurora_synth(hub: Arc<MoqHub>) {
    let mut video_group_id: u64 = 1;
    let mut audio_group_id: u64 = 1;
    let mut t: f32 = 0.0;
    let mut audio_phase: f64 = 0.0;
    let mut lfo_phase: f64 = 0.0;
    let mut step_idx: usize = 0;
    let mut rng_state: u64 = 0x9e37_79b9_7f4a_7c15;

    let frame_interval = Duration::from_millis(1000 / VIDEO_FPS as u64);
    let mut ticker = tokio::time::interval(frame_interval);
    let mut pending_video: Vec<MoqObject> = Vec::with_capacity(FRAMES_PER_GROUP as usize);
    let mut pending_audio: Vec<MoqObject> = Vec::with_capacity(4);
    let mut idle_ticks: u32 = 0;

    loop {
        ticker.tick().await;

        let (has_video_subs, has_audio_subs) = {
            let map = hub.broadcasts.read().unwrap();
            let Some(b) = map.get(BUILTIN_BROADCAST) else {
                break;
            };
            let v = b.tracks.get("video").is_some_and(|tr| tr.tx.receiver_count() > 0);
            let a = b.tracks.get("audio").is_some_and(|tr| tr.tx.receiver_count() > 0);
            (v, a)
        };

        if !has_video_subs && !has_audio_subs {
            idle_ticks += 1;
            if idle_ticks > 40 {
                hub.synth_running.store(false, Ordering::Relaxed);
                return;
            }
            continue;
        }
        idle_ticks = 0;

        let cfg = hub.synth_cfg.read().unwrap().clone();
        let ts = now_us();
        t += 0.055 * cfg.speed;

        // 1. Synthesize 96x54 RGB565 plasma + orbiting neon wave frame
        if has_video_subs {
            let frame_bytes = render_aurora_rgb565(t, cfg.palette, video_group_id, pending_video.len() as u32);
            let obj_id = pending_video.len() as u32;
            pending_video.push(MoqObject {
                object_id: obj_id,
                timestamp_us: ts,
                flags: if obj_id == 0 { 1 } else { 0 },
                payload: Bytes::from(frame_bytes),
            });

            if pending_video.len() as u32 >= FRAMES_PER_GROUP {
                // Optional simulated packet/group drop to showcase MoQ zero-HoL recovery!
                rng_state = rng_state.wrapping_mul(6364136223846793005).wrapping_add(1);
                let roll = ((rng_state >> 33) % 100) as u8;
                let objs = std::mem::take(&mut pending_video);
                if roll >= cfg.drop_pct {
                    hub.publish_group(MoqGroup {
                        header: GroupHeader {
                            broadcast: BUILTIN_BROADCAST.to_string(),
                            track: "video".to_string(),
                            group_id: video_group_id,
                            priority: 2,
                            codec: "plasma-rgb565".to_string(),
                            width: Some(VIDEO_W),
                            height: Some(VIDEO_H),
                            sample_rate: None,
                        },
                        objects: objs,
                    });
                }
                video_group_id += 1;
            }
        } else {
            pending_video.clear();
        }

        // 2. Synthesize 50ms 24kHz PCM-16 ambient synth arpeggio chunk (higher MoQ priority!)
        if has_audio_subs {
            let pcm = synth_audio_chunk(&mut audio_phase, &mut lfo_phase, step_idx, cfg.audio_scale);
            step_idx = step_idx.wrapping_add(1);
            let obj_id = pending_audio.len() as u32;
            pending_audio.push(MoqObject {
                object_id: obj_id,
                timestamp_us: ts,
                flags: if obj_id == 0 { 1 } else { 0 },
                payload: Bytes::from(pcm),
            });

            if pending_audio.len() >= 4 {
                let objs = std::mem::take(&mut pending_audio);
                hub.publish_group(MoqGroup {
                    header: GroupHeader {
                        broadcast: BUILTIN_BROADCAST.to_string(),
                        track: "audio".to_string(),
                        group_id: audio_group_id,
                        priority: 1, // Audio prioritized ahead of video!
                        codec: "pcm-i16".to_string(),
                        width: None,
                        height: None,
                        sample_rate: Some(AUDIO_SR),
                    },
                    objects: objs,
                });
                audio_group_id += 1;
            }
        } else {
            pending_audio.clear();
        }
    }
    hub.synth_running.store(false, Ordering::Relaxed);
}

/// Fast pure-Rust procedural plasma + glowing orbital ring in RGB565 (10.3 KB/frame).
fn render_aurora_rgb565(t: f32, palette: u8, group_id: u64, frame_in_group: u32) -> Vec<u8> {
    let w = VIDEO_W as usize;
    let h = VIDEO_H as usize;
    let mut out = Vec::with_capacity(w * h * 2);

    let cx = 0.5 + 0.28 * (t * 0.7).sin();
    let cy = 0.5 + 0.25 * (t * 0.9).cos();
    let ring_r = 0.22 + 0.06 * (t * 2.1).sin();

    for y in 0..h {
        let ny = y as f32 / h as f32;
        let dy = ny - cy;
        for x in 0..w {
            let nx = x as f32 / w as f32;
            let dx = (nx - cx) * (w as f32 / h as f32);
            let dist = (dx * dx + dy * dy).sqrt();

            // Multi-octave plasma field
            let v1 = (nx * 5.0 + t).sin();
            let v2 = (ny * 4.5 - t * 0.8).cos();
            let v3 = ((nx * 3.5 + ny * 3.5) + t * 1.2).sin();
            let v4 = (dist * 10.0 - t * 2.6).sin();
            let v = (v1 + v2 + v3 + v4) * 0.25; // [-1, 1]

            // Glowing orbital ring + horizon scanline
            let ring = (1.0 - ((dist - ring_r).abs() * 18.0).min(1.0)).powi(2);
            let wave_y = 0.5 + 0.16 * (nx * 9.0 + t * 2.4).sin() * (nx * 3.14159).sin();
            let wave = (1.0 - ((ny - wave_y).abs() * 24.0).min(1.0)).powi(2);

            let (mut r, mut g, mut b) = match palette {
                // 0: Cloudflare Solar (obsidian -> ember orange -> cyan highlight)
                0 => (
                    (0.18 + 0.72 * (0.5 + 0.5 * (v * 3.14).sin()) + ring * 0.85).clamp(0.0, 1.0),
                    (0.08 + 0.42 * (0.5 + 0.5 * (v * 3.14 + 1.1).sin()) + wave * 0.75 + ring * 0.35).clamp(0.0, 1.0),
                    (0.22 + 0.55 * (0.5 + 0.5 * (v * 3.14 + 2.4).cos()) + wave * 0.95).clamp(0.0, 1.0),
                ),
                // 1: Cyber Emerald
                1 => (
                    (0.04 + 0.20 * (0.5 + 0.5 * v) + ring * 0.9).clamp(0.0, 1.0),
                    (0.20 + 0.72 * (0.5 + 0.5 * (v * 3.14).sin()) + wave * 0.6).clamp(0.0, 1.0),
                    (0.30 + 0.65 * (0.5 + 0.5 * (v * 3.14 + 1.5).cos()) + ring * 0.4).clamp(0.0, 1.0),
                ),
                // 2: Synthwave Magenta
                2 => (
                    (0.28 + 0.68 * (0.5 + 0.5 * (v * 3.14).cos()) + ring * 0.5).clamp(0.0, 1.0),
                    (0.05 + 0.25 * (0.5 + 0.5 * (v * 3.14 + 2.0).sin()) + wave * 0.85).clamp(0.0, 1.0),
                    (0.35 + 0.62 * (0.5 + 0.5 * (v * 3.14 + 0.8).sin()) + ring * 0.7).clamp(0.0, 1.0),
                ),
                // 3: Thermal Infrared
                _ => {
                    let heat = (0.5 + 0.5 * v + ring * 0.45 + wave * 0.35).clamp(0.0, 1.0);
                    (
                        (heat * 1.6).clamp(0.0, 1.0),
                        ((heat - 0.35) * 1.8).clamp(0.0, 1.0),
                        ((heat - 0.7) * 2.8 + (1.0 - heat) * 0.35).clamp(0.0, 1.0),
                    )
                }
            };

            // Keyframe pulse bar at top 2px so you can literally see every MoQ Group boundary!
            if y < 2 && frame_in_group == 0 {
                let bar = ((group_id % 8) as f32 + 1.0) / 8.0;
                if nx <= bar {
                    r = 1.0;
                    g = 0.65;
                    b = 0.15;
                }
            }

            let r5 = (r * 31.0) as u16;
            let g6 = (g * 63.0) as u16;
            let b5 = (b * 31.0) as u16;
            let px = (r5 << 11) | (g6 << 5) | b5;
            out.extend_from_slice(&px.to_le_bytes());
        }
    }
    out
}

/// Synthesize 50ms of warm pentatonic synthwave arpeggio (24kHz mono i16 LE PCM).
fn synth_audio_chunk(phase: &mut f64, lfo: &mut f64, step: usize, scale: u8) -> Vec<u8> {
    // Frequencies in Hz
    let notes: &[f64] = match scale {
        0 => &[220.0, 261.63, 329.63, 392.00, 440.00, 523.25, 440.00, 329.63], // A minor pentatonic
        1 => &[196.0, 246.94, 293.66, 369.99, 392.00, 493.88, 392.00, 293.66], // G major 7th
        _ => &[146.83, 174.61, 220.00, 261.63, 293.66, 349.23, 293.66, 220.00], // D Dorian
    };
    let note_idx = (step / 4) % notes.len(); // 200ms per arpeggio note
    let freq = notes[note_idx];
    let note_pos = ((step % 4) as f64) / 4.0;
    let sr = AUDIO_SR as f64;

    let mut out = Vec::with_capacity(AUDIO_CHUNK_SAMPLES * 2);
    for i in 0..AUDIO_CHUNK_SAMPLES {
        let local_pos = note_pos + (i as f64) / (4.0 * AUDIO_CHUNK_SAMPLES as f64);
        let env = if local_pos < 0.08 {
            local_pos / 0.08
        } else {
            (1.0 - (local_pos - 0.08) / 0.92).max(0.0).powf(1.4)
        };
        let vibrato = 1.0 + 0.004 * (*lfo).sin();
        *phase += 2.0 * std::f64::consts::PI * (freq * vibrato) / sr;
        *lfo += 2.0 * std::f64::consts::PI * 4.5 / sr;
        let sample = (0.55 * (*phase).sin()
            + 0.25 * (2.0 * *phase).sin()
            + 0.12 * (0.5 * *phase).sin())
            * env
            * 0.22;
        let s16 = (sample.clamp(-1.0, 1.0) * 32767.0) as i16;
        out.extend_from_slice(&s16.to_le_bytes());
    }
    out
}
