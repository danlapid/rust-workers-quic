//! In-memory MoQ Broadcast Relay Hub + Per-Session Synchronized Rust Media Synth.
//!
//! - Built-in `worker/aurora` runs directly inside each subscriber's own async
//!   task (synchronized by wall-clock time + shared `SynthConfig`), so it never
//!   dies when an earlier `connect()` request's `EventLoop` tears down.
//! - Browser-published broadcasts store recent MoQ Groups in a ring buffer so
//!   cross-session subscribers within the same Worker isolate always see fresh
//!   groups even across independent per-request `EventLoop`s.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;

use crate::protocol::{BroadcastInfo, GroupHeader, MoqGroup, MoqObject, TrackMeta};

pub const BUILTIN_BROADCAST: &str = "worker/aurora";
pub const VIDEO_W: u32 = 160;
pub const VIDEO_H: u32 = 90;
pub const VIDEO_FPS: u32 = 20;
pub const FRAMES_PER_GROUP: u32 = 4; // 200ms MoQ Groups -> 5 independent QUIC uni-streams/sec!
pub const AUDIO_SR: u32 = 24_000;
pub const AUDIO_CHUNK_SAMPLES: usize = 1200; // 50ms chunks

const TRACK_HISTORY_LEN: usize = 16;
const BROADCAST_STALE_US: u64 = 12_000_000; // auto-prune abandoned browser broadcasts after 12s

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

struct TrackBuffer {
    latest_group_id: AtomicU64,
    groups: RwLock<VecDeque<Arc<MoqGroup>>>,
}

impl TrackBuffer {
    fn new() -> Self {
        Self {
            latest_group_id: AtomicU64::new(0),
            groups: RwLock::new(VecDeque::with_capacity(TRACK_HISTORY_LEN)),
        }
    }

    fn push(&self, group: Arc<MoqGroup>) {
        self.latest_group_id
            .store(group.header.group_id, Ordering::Relaxed);
        let mut q = self.groups.write().unwrap();
        if q.len() >= TRACK_HISTORY_LEN {
            q.pop_front();
        }
        q.push_back(group);
    }

    /// Return the newest group with `group_id > after_id` (live-edge catch-up!).
    fn next_after(&self, after_id: u64) -> Option<Arc<MoqGroup>> {
        let q = self.groups.read().unwrap();
        if after_id == 0 {
            return q.back().cloned();
        }
        // If we haven't fallen too far behind, deliver the next sequential group;
        // otherwise jump to the live edge (MoQ skip-stale-groups semantics).
        let newest = q.back()?;
        if newest.header.group_id <= after_id {
            return None;
        }
        if newest.header.group_id - after_id <= 3 {
            q.iter().find(|g| g.header.group_id > after_id).cloned()
        } else {
            Some(newest.clone())
        }
    }
}

struct BroadcastEntry {
    info: BroadcastInfo,
    owner_session: Option<u64>,
    last_activity_us: AtomicU64,
    tracks: HashMap<String, Arc<TrackBuffer>>,
}

struct DatagramEntry {
    seq: u64,
    from_session: u64,
    payload: Bytes,
}

pub struct MoqHub {
    broadcasts: RwLock<HashMap<String, BroadcastEntry>>,
    datagrams: RwLock<VecDeque<DatagramEntry>>,
    datagram_seq: AtomicU64,
    next_session_id: AtomicU64,
    active_sessions: AtomicUsize,
    pub groups_relayed: AtomicU64,
    pub bytes_relayed: AtomicU64,
    pub synth_cfg: RwLock<SynthConfig>,
}

/// RAII guard that guarantees session cleanup even if a Worker request future is
/// cancelled/dropped abruptly when a browser tab closes.
pub struct SessionGuard {
    hub: Arc<MoqHub>,
    pub session_id: u64,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.hub.remove_session(self.session_id);
    }
}

impl MoqHub {
    pub fn new() -> Arc<Self> {
        let hub = Arc::new(Self {
            broadcasts: RwLock::new(HashMap::new()),
            datagrams: RwLock::new(VecDeque::with_capacity(64)),
            datagram_seq: AtomicU64::new(1),
            next_session_id: AtomicU64::new(1),
            active_sessions: AtomicUsize::new(0),
            groups_relayed: AtomicU64::new(0),
            bytes_relayed: AtomicU64::new(0),
            synth_cfg: RwLock::new(SynthConfig::default()),
        });
        hub.register_builtin_broadcast();
        hub
    }

    fn register_builtin_broadcast(&self) {
        let info = BroadcastInfo {
            name: BUILTIN_BROADCAST.to_string(),
            title: "Rust Wasm Aurora Synth (Live 3D + Audio)".to_string(),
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
        tracks.insert("video".to_string(), Arc::new(TrackBuffer::new()));
        tracks.insert("audio".to_string(), Arc::new(TrackBuffer::new()));
        self.broadcasts.write().unwrap().insert(
            BUILTIN_BROADCAST.to_string(),
            BroadcastEntry {
                info,
                owner_session: None,
                last_activity_us: AtomicU64::new(u64::MAX),
                tracks,
            },
        );
    }

    pub fn register_session(self: &Arc<Self>) -> SessionGuard {
        let session_id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        self.active_sessions.fetch_add(1, Ordering::Relaxed);
        SessionGuard {
            hub: self.clone(),
            session_id,
        }
    }

    fn remove_session(&self, session_id: u64) {
        self.active_sessions
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| Some(v.saturating_sub(1)))
            .ok();
        let mut map = self.broadcasts.write().unwrap();
        map.retain(|_, e| e.owner_session != Some(session_id));
    }

    pub fn prune_stale_broadcasts(&self) {
        let now = now_us();
        let mut map = self.broadcasts.write().unwrap();
        map.retain(|name, e| {
            if name == BUILTIN_BROADCAST {
                return true;
            }
            now.saturating_sub(e.last_activity_us.load(Ordering::Relaxed)) < BROADCAST_STALE_US
        });
    }

    pub fn active_sessions(&self) -> usize {
        self.active_sessions.load(Ordering::Relaxed)
    }

    pub fn list_broadcasts(&self) -> Vec<BroadcastInfo> {
        self.prune_stale_broadcasts();
        let map = self.broadcasts.read().unwrap();
        let mut list: Vec<BroadcastInfo> = map.values().map(|e| e.info.clone()).collect();
        list.sort_by(|a, b| {
            // Keep built-in broadcast first
            let a_bi = a.name == BUILTIN_BROADCAST;
            let b_bi = b.name == BUILTIN_BROADCAST;
            b_bi.cmp(&a_bi).then_with(|| a.name.cmp(&b.name))
        });
        list
    }

    pub fn announce(&self, session_id: u64, mut info: BroadcastInfo) {
        if info.name == BUILTIN_BROADCAST || info.name.is_empty() {
            return;
        }
        info.source = "browser".to_string();
        let mut tracks = HashMap::new();
        for t in &info.tracks {
            tracks.insert(t.name.clone(), Arc::new(TrackBuffer::new()));
        }
        self.broadcasts.write().unwrap().insert(
            info.name.clone(),
            BroadcastEntry {
                info,
                owner_session: Some(session_id),
                last_activity_us: AtomicU64::new(now_us()),
                tracks,
            },
        );
    }

    pub fn unannounce(&self, session_id: u64, name: &str) {
        let mut map = self.broadcasts.write().unwrap();
        if map
            .get(name)
            .is_some_and(|e| e.owner_session == Some(session_id))
        {
            map.remove(name);
        }
    }

    pub fn relay_datagram(&self, from_session: u64, payload: Bytes) {
        let seq = self.datagram_seq.fetch_add(1, Ordering::Relaxed);
        let mut q = self.datagrams.write().unwrap();
        if q.len() >= 64 {
            q.pop_front();
        }
        q.push_back(DatagramEntry {
            seq,
            from_session,
            payload,
        });
    }

    pub fn current_datagram_seq(&self) -> u64 {
        self.datagram_seq.load(Ordering::Relaxed).saturating_sub(1)
    }

    pub fn poll_datagrams(&self, after_seq: u64, exclude_session: u64) -> (u64, Vec<Bytes>) {
        let q = self.datagrams.read().unwrap();
        let mut max_seq = after_seq;
        let mut out = Vec::new();
        for entry in q.iter() {
            if entry.seq > after_seq {
                max_seq = max_seq.max(entry.seq);
                if entry.from_session != exclude_session {
                    out.push(entry.payload.clone());
                }
            }
        }
        (max_seq, out)
    }

    pub fn publish_group(&self, group: MoqGroup) {
        let approx_bytes: usize = group.objects.iter().map(|o| o.payload.len() + 17).sum();
        let track = {
            let map = self.broadcasts.read().unwrap();
            let Some(entry) = map.get(&group.header.broadcast) else {
                return;
            };
            entry.last_activity_us.store(now_us(), Ordering::Relaxed);
            entry.tracks.get(&group.header.track).cloned()
        };
        if let Some(track) = track {
            self.groups_relayed.fetch_add(1, Ordering::Relaxed);
            self.bytes_relayed
                .fetch_add(approx_bytes as u64, Ordering::Relaxed);
            track.push(Arc::new(group));
        }
    }

    pub fn poll_track_group(&self, broadcast: &str, track: &str, after_id: u64) -> Option<Arc<MoqGroup>> {
        let buf = {
            let map = self.broadcasts.read().unwrap();
            map.get(broadcast)?.tracks.get(track)?.clone()
        };
        buf.next_after(after_id)
    }

    pub fn track_exists(&self, broadcast: &str, track: &str) -> Option<u64> {
        let map = self.broadcasts.read().unwrap();
        let tr = map.get(broadcast)?.tracks.get(track)?;
        Some(tr.latest_group_id.load(Ordering::Relaxed))
    }

    pub fn update_synth(
        &self,
        speed: Option<f32>,
        palette: Option<u8>,
        drop_pct: Option<u8>,
        audio_scale: Option<u8>,
    ) {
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
}

pub fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

/// Produce one MoQ video Group (`FRAMES_PER_GROUP` = 4 crisp 160x90 frames = 200ms)
/// inside the subscriber's own session task. Returns `None` when simulated loss drops the GOP.
pub fn synthesize_video_group(
    hub: &MoqHub,
    group_id: u64,
    t: &mut f32,
    rng_state: &mut u64,
) -> Option<MoqGroup> {
    let cfg = hub.synth_cfg.read().unwrap().clone();
    *rng_state = rng_state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1);
    let roll = ((*rng_state >> 33) % 100) as u8;

    let mut objects = Vec::with_capacity(FRAMES_PER_GROUP as usize);
    let base_ts = now_us();
    for obj_id in 0..FRAMES_PER_GROUP {
        *t += 0.048 * cfg.speed;
        if roll < cfg.drop_pct {
            continue;
        }
        let frame = render_aurora_frame(*t, cfg.palette, group_id, obj_id);
        objects.push(MoqObject {
            object_id: obj_id,
            timestamp_us: base_ts + (obj_id as u64) * (1_000_000 / VIDEO_FPS as u64),
            flags: if obj_id == 0 { 1 } else { 0 },
            payload: Bytes::from(frame),
        });
    }
    if roll < cfg.drop_pct {
        return None;
    }

    hub.groups_relayed.fetch_add(1, Ordering::Relaxed);
    let approx: usize = objects.iter().map(|o| o.payload.len() + 17).sum();
    hub.bytes_relayed
        .fetch_add(approx as u64, Ordering::Relaxed);

    Some(MoqGroup {
        header: GroupHeader {
            broadcast: BUILTIN_BROADCAST.to_string(),
            track: "video".to_string(),
            group_id,
            priority: 2,
            codec: "plasma-rgb565".to_string(),
            width: Some(VIDEO_W),
            height: Some(VIDEO_H),
            sample_rate: None,
        },
        objects,
    })
}

/// Produce one MoQ audio Group (4 x 50ms = 200ms of 24kHz PCM synth arpeggio).
pub fn synthesize_audio_group(
    hub: &MoqHub,
    group_id: u64,
    phase: &mut f64,
    lfo: &mut f64,
    step_idx: &mut usize,
) -> MoqGroup {
    let scale = hub.synth_cfg.read().unwrap().audio_scale;
    let base_ts = now_us();
    let mut objects = Vec::with_capacity(4);
    for obj_id in 0..4u32 {
        let pcm = synth_audio_chunk(phase, lfo, *step_idx, scale);
        *step_idx = step_idx.wrapping_add(1);
        objects.push(MoqObject {
            object_id: obj_id,
            timestamp_us: base_ts + (obj_id as u64) * 50_000,
            flags: if obj_id == 0 { 1 } else { 0 },
            payload: Bytes::from(pcm),
        });
    }

    hub.groups_relayed.fetch_add(1, Ordering::Relaxed);
    let approx: usize = objects.iter().map(|o| o.payload.len() + 17).sum();
    hub.bytes_relayed
        .fetch_add(approx as u64, Ordering::Relaxed);

    MoqGroup {
        header: GroupHeader {
            broadcast: BUILTIN_BROADCAST.to_string(),
            track: "audio".to_string(),
            group_id,
            priority: 1,
            codec: "pcm-i16".to_string(),
            width: None,
            height: None,
            sample_rate: Some(AUDIO_SR),
        },
        objects,
    }
}

/// Crisp 160x90 RGB565 live scene: deep-space perspective synth grid, flowing
/// dual-sine spectrum ribbon, and a real-time 3D rotating wireframe octahedron!
fn render_aurora_frame(t: f32, palette: u8, group_id: u64, frame_in_group: u32) -> Vec<u8> {
    let w = VIDEO_W as usize;
    let h = VIDEO_H as usize;
    let mut fb = vec![0u16; w * h];

    let (accent_r, accent_g, accent_b, sec_r, sec_g, sec_b) = match palette {
        // 0: Cloudflare Solar (orange + electric cyan)
        0 => (1.0f32, 0.51, 0.12, 0.13, 0.83, 0.93),
        // 1: Cyber Emerald (mint + violet)
        1 => (0.20, 0.88, 0.62, 0.65, 0.45, 1.0),
        // 2: Synthwave (hot magenta + cyan)
        2 => (0.98, 0.25, 0.68, 0.18, 0.88, 0.98),
        // 3: Thermal Gold (amber + crimson)
        _ => (1.0, 0.78, 0.16, 0.96, 0.22, 0.28),
    };

    // 1. Background aurora + perspective synthwave floor grid
    let horizon = h * 56 / 100;
    for y in 0..h {
        let ny = y as f32 / h as f32;
        for x in 0..w {
            let nx = x as f32 / w as f32;
            let mut r = 0.03f32;
            let mut g = 0.045f32;
            let mut b = 0.085f32;

            if y < horizon {
                // Soft upper sky aurora curtains
                let wave = (nx * 6.5 + t * 0.9).sin() * 0.5 + (nx * 11.0 - t * 1.4).cos() * 0.5;
                let band = (1.0 - ((ny - (0.26 + 0.10 * wave)).abs() * 5.5).min(1.0)).powi(2);
                let glow = (1.0 - ((ny - (horizon as f32 / h as f32)).abs() * 6.0).min(1.0)).powi(2);
                r += band * accent_r * 0.42 + glow * accent_r * 0.22;
                g += band * sec_g * 0.30 + glow * accent_g * 0.16;
                b += band * sec_b * 0.48 + glow * sec_b * 0.25;
            } else {
                // Perspective 3D ground grid scrolling toward viewer
                let py = (y - horizon + 1) as f32 / (h - horizon) as f32; // (0..1]
                let z = 1.0 / (py + 0.06);
                let gx = (nx - 0.5) * z * 1.35;
                let gz = z + t * 1.8;
                let fx = (gx.fract().abs() - 0.5).abs();
                let fz = (gz.fract().abs() - 0.5).abs();
                let line = if fx > 0.45 || fz > 0.45 {
                    (py * 1.4).min(1.0)
                } else {
                    0.0
                };
                r += line * sec_r * 0.48;
                g += line * sec_g * 0.42;
                b += line * sec_b * 0.65;
            }

            // Crisp live oscilloscope ribbon across the horizon
            let osc_y = (horizon as f32 / h as f32)
                + 0.11 * (nx * 12.0 + t * 3.1).sin() * (nx * std::f32::consts::PI).sin()
                + 0.04 * (nx * 25.0 - t * 5.0).cos();
            let d_osc = (ny - osc_y).abs() * h as f32;
            if d_osc < 2.2 {
                let s = (1.0 - d_osc / 2.2).powi(2);
                r += s * accent_r;
                g += s * accent_g;
                b += s * accent_b;
            }

            // Keyframe MoQ Group boundary pulse bar at top 2px
            if y < 2 && frame_in_group == 0 {
                let bar = ((group_id % 10) as f32 + 1.0) / 10.0;
                if nx <= bar {
                    r = 1.0;
                    g = 0.72;
                    b = 0.2;
                }
            }

            fb[y * w + x] = rgb_to_565(r, g, b);
        }
    }

    // 2. Crisp rotating 3D wireframe icosahedron/octahedron + inner cube projected onto 160x90
    let verts: [[f32; 3]; 6] = [
        [0.0, 1.15, 0.0],
        [0.0, -1.15, 0.0],
        [1.0, 0.0, 0.0],
        [-1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0],
        [0.0, 0.0, -1.0],
    ];
    let edges: [(usize, usize); 12] = [
        (0, 2), (0, 3), (0, 4), (0, 5),
        (1, 2), (1, 3), (1, 4), (1, 5),
        (2, 4), (4, 3), (3, 5), (5, 2),
    ];

    let ay = t * 1.15;
    let ax = 0.45 + 0.35 * (t * 0.7).sin();
    let (sy, cy) = ay.sin_cos();
    let (sx, cx) = ax.sin_cos();

    let project = |[x, y, z]: [f32; 3]| -> (i32, i32) {
        let rx = x * cy + z * sy;
        let rz = -x * sy + z * cy;
        let ry = y * cx - rz * sx;
        let rz2 = y * sx + rz * cx + 3.1;
        let scale = 68.0 / rz2.max(0.5);
        let px = (w as f32 * 0.5 + rx * scale) as i32;
        let py = (h as f32 * 0.46 - ry * scale) as i32;
        (px, py)
    };

    let pts: Vec<(i32, i32)> = verts.iter().map(|&v| project(v)).collect();
    let edge_col = rgb_to_565(
        (accent_r + 0.35).min(1.0),
        (accent_g + 0.35).min(1.0),
        (accent_b + 0.35).min(1.0),
    );
    let node_col = rgb_to_565(1.0, 1.0, 1.0);

    for (a, b) in edges {
        draw_line(&mut fb, w, h, pts[a], pts[b], edge_col);
    }
    for (px, py) in pts {
        for dy in -1..=1 {
            for dx in -1..=1 {
                let x = px + dx;
                let y = py + dy;
                if x >= 0 && y >= 0 && (x as usize) < w && (y as usize) < h {
                    fb[y as usize * w + x as usize] = node_col;
                }
            }
        }
    }

    let mut out = Vec::with_capacity(w * h * 2);
    for px in fb {
        out.extend_from_slice(&px.to_le_bytes());
    }
    out
}

fn draw_line(fb: &mut [u16], w: usize, h: usize, (mut x0, mut y0): (i32, i32), (x1, y1): (i32, i32), col: u16) {
    let dx = (x1 - x0).abs();
    let dy = -(y1 - y0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    loop {
        if x0 >= 0 && y0 >= 0 && (x0 as usize) < w && (y0 as usize) < h {
            fb[y0 as usize * w + x0 as usize] = col;
        }
        if x0 == x1 && y0 == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x0 += sx;
        }
        if e2 <= dx {
            err += dx;
            y0 += sy;
        }
    }
}

#[inline]
fn rgb_to_565(r: f32, g: f32, b: f32) -> u16 {
    let r5 = (r.clamp(0.0, 1.0) * 31.0) as u16;
    let g6 = (g.clamp(0.0, 1.0) * 63.0) as u16;
    let b5 = (b.clamp(0.0, 1.0) * 31.0) as u16;
    (r5 << 11) | (g6 << 5) | b5
}

/// Synthesize 50ms of warm pentatonic synthwave arpeggio (24kHz mono i16 LE PCM).
fn synth_audio_chunk(phase: &mut f64, lfo: &mut f64, step: usize, scale: u8) -> Vec<u8> {
    let notes: &[f64] = match scale {
        0 => &[220.0, 261.63, 329.63, 392.00, 440.00, 523.25, 440.00, 329.63],
        1 => &[196.0, 246.94, 293.66, 369.99, 392.00, 493.88, 392.00, 293.66],
        _ => &[146.83, 174.61, 220.00, 261.63, 293.66, 349.23, 293.66, 220.00],
    };
    let note_idx = (step / 4) % notes.len();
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
