//! Speaker side: per-SSRC jitter buffers and Opus decoders, SSRC -> user
//! mapping, per-user volume, mixing with soft clipping, and speaking
//! detection from the audio itself. Pure; driven by the playback thread
//! once per 20 ms output tick.
// SPDX-License-Identifier: MIT

use std::collections::{HashMap, VecDeque};

use opus2::{Channels, Decoder};

use crate::crypto::{MAX_OPUS, OPUS_SILENCE};
use crate::dsp::{FRAME, SAMPLE_RATE, level_dbfs};

pub const CHANNELS: usize = 2;
pub const TICK_SAMPLES: usize = FRAME * CHANNELS;

/// A received, fully decrypted Opus frame (fixed size: no allocation on
/// the way to the audio thread).
#[derive(Clone, Copy)]
pub struct RxPacket {
    pub ssrc: u32,
    pub sequence: u16,
    pub len: u16,
    pub data: [u8; MAX_OPUS],
}

impl RxPacket {
    pub fn new(ssrc: u32, sequence: u16, payload: &[u8]) -> Option<Self> {
        if payload.len() > MAX_OPUS {
            return None;
        }
        let mut data = [0u8; MAX_OPUS];
        data[..payload.len()].copy_from_slice(payload);
        Some(Self {
            ssrc,
            sequence,
            len: payload.len() as u16,
            data,
        })
    }

    pub fn payload(&self) -> &[u8] {
        &self.data[..self.len as usize]
    }
}

/// Control messages to the playback side (non-blocking channel).
#[derive(Debug, Clone, PartialEq)]
pub enum RxCtl {
    /// op 5: `ssrc` belongs to `user`; `speaking` flags.
    Map {
        ssrc: u32,
        user: u64,
        speaking: u32,
    },
    /// op 13: user left; drop their streams.
    RemoveUser(u64),
    UserVolume(u64, f32),
    OutputVolume(f32),
    /// Switch output device (None = default).
    Device(Option<String>),
}

// ---------------------------------------------------------------- jitter

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pop<'a> {
    /// Not playing (no talk spurt, or still filling to target depth).
    Idle,
    Packet(&'a [u8]),
    /// The expected packet is missing; `next` is the one after it (for
    /// Opus in-band FEC) if it has already arrived.
    Lost {
        next: Option<&'a [u8]>,
    },
}

/// Per-SSRC jitter buffer keyed on RTP sequence numbers (wrap-safe).
/// Fills to `target` frames before playing, conceals single losses,
/// adapts depth on underruns, and drops old frames if it drifts too deep.
pub struct JitterBuffer {
    slots: VecDeque<Option<(usize, [u8; MAX_OPUS])>>,
    /// Sequence number of `slots[0]`.
    head: u16,
    started: bool,
    playing: bool,
    /// Last popped packet storage, so `Pop` can borrow it.
    last: (usize, [u8; MAX_OPUS]),
    pub target: usize,
    underruns_in_row: u32,
    ticks_since_underrun: u32,
}

pub const JITTER_MIN: usize = 2;
pub const JITTER_MAX: usize = 6;
const JITTER_CAP: usize = 32;
/// Empty ticks after which a talk spurt is considered over (100 ms).
const SPURT_END_TICKS: u32 = 5;

impl Default for JitterBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl JitterBuffer {
    pub fn new() -> Self {
        Self {
            slots: VecDeque::with_capacity(JITTER_CAP),
            head: 0,
            started: false,
            playing: false,
            last: (0, [0u8; MAX_OPUS]),
            target: JITTER_MIN,
            underruns_in_row: 0,
            ticks_since_underrun: 0,
        }
    }

    #[cfg(test)]
    pub fn depth(&self) -> usize {
        self.slots.len()
    }

    fn buffered(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    pub fn push(&mut self, seq: u16, payload: &[u8]) {
        if payload.len() > MAX_OPUS {
            return;
        }
        if !self.started {
            self.started = true;
            self.head = seq;
        }
        let offset = seq.wrapping_sub(self.head) as i16;
        if offset < 0 {
            if self.playing || -offset as usize > JITTER_CAP {
                return; // late or ancient: drop
            }
            // Reordered before playout started: extend backwards.
            for _ in 0..(-offset) {
                self.slots.push_front(None);
            }
            self.head = seq;
        }
        let offset = seq.wrapping_sub(self.head) as usize;
        if offset >= JITTER_CAP {
            // Way ahead (sender restarted, long gap): resync on it.
            self.slots.clear();
            self.head = seq;
            self.playing = false;
            return self.push(seq, payload);
        }
        while self.slots.len() <= offset {
            self.slots.push_back(None);
        }
        let mut buf = [0u8; MAX_OPUS];
        buf[..payload.len()].copy_from_slice(payload);
        self.slots[offset] = Some((payload.len(), buf));
    }

    pub fn pop(&mut self) -> Pop<'_> {
        if !self.playing {
            if self.buffered() >= self.target {
                self.playing = true;
                // Skip leading holes from a resync.
                while matches!(self.slots.front(), Some(None)) {
                    self.slots.pop_front();
                    self.head = self.head.wrapping_add(1);
                }
            } else {
                return Pop::Idle;
            }
        }
        // Too deep (burst or clock drift): drop oldest down to target.
        while self.slots.len() > self.target + JITTER_MAX {
            self.slots.pop_front();
            self.head = self.head.wrapping_add(1);
        }
        self.ticks_since_underrun += 1;
        if self.ticks_since_underrun > 500 && self.target > JITTER_MIN {
            // 10 s clean: shrink back.
            self.target -= 1;
            self.ticks_since_underrun = 0;
        }
        match self.slots.pop_front() {
            Some(Some(pkt)) => {
                self.head = self.head.wrapping_add(1);
                self.underruns_in_row = 0;
                self.last = pkt;
                Pop::Packet(&self.last.1[..self.last.0])
            }
            Some(None) => {
                self.head = self.head.wrapping_add(1);
                self.underruns_in_row = 0;
                match self.slots.front() {
                    Some(Some(next)) => {
                        self.last = *next;
                        Pop::Lost {
                            next: Some(&self.last.1[..self.last.0]),
                        }
                    }
                    _ => Pop::Lost { next: None },
                }
            }
            None => {
                // Underrun.
                self.underruns_in_row += 1;
                if self.underruns_in_row == 1 {
                    self.ticks_since_underrun = 0;
                }
                if self.underruns_in_row >= SPURT_END_TICKS {
                    // Spurt over: re-prime on the next packet.
                    self.playing = false;
                    self.started = false;
                    self.underruns_in_row = 0;
                    Pop::Idle
                } else {
                    if self.underruns_in_row == 1 && self.target < JITTER_MAX {
                        self.target += 1;
                    }
                    self.head = self.head.wrapping_add(1);
                    Pop::Lost { next: None }
                }
            }
        }
    }
}

// ---------------------------------------------------------------- mixing

/// Smooth limiter: linear below 0.8, tanh knee above, never exceeds 1.0.
#[inline]
pub fn soft_clip(x: f32) -> f32 {
    const T: f32 = 0.8;
    let a = x.abs();
    if a <= T {
        x
    } else {
        x.signum() * (T + (1.0 - T) * ((a - T) / (1.0 - T)).tanh())
    }
}

/// Speaking state with debounce: on at the first active frame, off after
/// `OFF_TICKS` quiet frames.
#[derive(Debug, Default, Clone)]
pub struct SpeakingDetector {
    speaking: bool,
    quiet_ticks: u32,
}

const SPEAKING_OFF_TICKS: u32 = 10; // 200 ms
/// Decoded audio below this counts as silence for the indicator.
const SPEAKING_FLOOR_DB: f32 = -60.0;

impl SpeakingDetector {
    /// Returns Some(new state) on change.
    pub fn update(&mut self, active: bool) -> Option<bool> {
        if active {
            self.quiet_ticks = 0;
            if !self.speaking {
                self.speaking = true;
                return Some(true);
            }
        } else if self.speaking {
            self.quiet_ticks += 1;
            if self.quiet_ticks >= SPEAKING_OFF_TICKS {
                self.speaking = false;
                return Some(false);
            }
        }
        None
    }

    pub fn force_off(&mut self) -> Option<bool> {
        self.quiet_ticks = 0;
        if self.speaking {
            self.speaking = false;
            Some(false)
        } else {
            None
        }
    }
}

struct Stream {
    jitter: JitterBuffer,
    decoder: Decoder,
    speaking: SpeakingDetector,
    idle_ticks: u32,
}

/// Mixes every remote stream into one stereo 20 ms buffer per tick.
pub struct RxEngine {
    streams: HashMap<u32, Stream>,
    ssrc_user: HashMap<u32, u64>,
    user_volume: HashMap<u64, f32>,
    pub output_volume: f32,
    pub deaf: bool,
    pcm: Vec<f32>,
    dead: Vec<u32>,
}

/// Streams with no packets for this long are freed (30 s).
const STREAM_GC_TICKS: u32 = 1500;

impl Default for RxEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl RxEngine {
    pub fn new() -> Self {
        Self {
            streams: HashMap::new(),
            ssrc_user: HashMap::new(),
            user_volume: HashMap::new(),
            output_volume: 1.0,
            deaf: false,
            pcm: vec![0.0; TICK_SAMPLES],
            dead: Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn user_of(&self, ssrc: u32) -> Option<u64> {
        self.ssrc_user.get(&ssrc).copied()
    }

    /// Apply a control message; returns speaking changes `(user, state)`.
    pub fn control(&mut self, ctl: RxCtl, events: &mut Vec<(u64, bool)>) {
        match ctl {
            RxCtl::Map {
                ssrc,
                user,
                speaking,
            } => {
                self.ssrc_user.insert(ssrc, user);
                if speaking == 0
                    && let Some(s) = self.streams.get_mut(&ssrc)
                    && let Some(st) = s.speaking.force_off()
                {
                    events.push((user, st));
                }
            }
            RxCtl::RemoveUser(user) => {
                let ssrcs: Vec<u32> = self
                    .ssrc_user
                    .iter()
                    .filter(|(_, u)| **u == user)
                    .map(|(s, _)| *s)
                    .collect();
                for ssrc in ssrcs {
                    self.ssrc_user.remove(&ssrc);
                    if let Some(mut s) = self.streams.remove(&ssrc)
                        && let Some(st) = s.speaking.force_off()
                    {
                        events.push((user, st));
                    }
                }
            }
            RxCtl::UserVolume(user, v) => {
                self.user_volume.insert(user, v.clamp(0.0, 2.0));
            }
            RxCtl::OutputVolume(v) => self.output_volume = v.clamp(0.0, 2.0),
            RxCtl::Device(_) => {}
        }
    }

    pub fn push(&mut self, pkt: &RxPacket) {
        let stream = match self.streams.entry(pkt.ssrc) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                match Decoder::new(SAMPLE_RATE, Channels::Stereo) {
                    Ok(decoder) => e.insert(Stream {
                        jitter: JitterBuffer::new(),
                        decoder,
                        speaking: SpeakingDetector::default(),
                        idle_ticks: 0,
                    }),
                    Err(_) => return,
                }
            }
        };
        stream.idle_ticks = 0;
        stream.jitter.push(pkt.sequence, pkt.payload());
    }

    /// Produce one 20 ms stereo tick into `out` (len TICK_SAMPLES) and
    /// collect speaking changes.
    pub fn tick(&mut self, out: &mut [f32], events: &mut Vec<(u64, bool)>) {
        debug_assert_eq!(out.len(), TICK_SAMPLES);
        out.fill(0.0);
        let master = if self.deaf { 0.0 } else { self.output_volume };
        for (&ssrc, s) in self.streams.iter_mut() {
            s.idle_ticks += 1;
            let user = self.ssrc_user.get(&ssrc).copied();
            let (decoded, real) = match s.jitter.pop() {
                Pop::Idle => (0, false),
                Pop::Packet(p) => {
                    let real = p != OPUS_SILENCE;
                    (
                        s.decoder.decode_float(p, &mut self.pcm, false).unwrap_or(0),
                        real,
                    )
                }
                Pop::Lost { next: Some(n) } => (
                    s.decoder.decode_float(n, &mut self.pcm, true).unwrap_or(0),
                    false,
                ),
                Pop::Lost { next: None } => (
                    s.decoder
                        .decode_float(&[], &mut self.pcm, false)
                        .unwrap_or(0),
                    false,
                ),
            };
            let active = real
                && decoded > 0
                && level_dbfs(&self.pcm[..decoded * CHANNELS]) > SPEAKING_FLOOR_DB;
            if decoded > 0 && master > 0.0 {
                let vol = master
                    * user
                        .and_then(|u| self.user_volume.get(&u).copied())
                        .unwrap_or(1.0);
                for (o, x) in out
                    .iter_mut()
                    .zip(&self.pcm[..decoded.min(FRAME) * CHANNELS])
                {
                    *o += x * vol;
                }
            }
            if let (Some(change), Some(u)) = (s.speaking.update(active), user) {
                events.push((u, change));
            }
            if s.idle_ticks > STREAM_GC_TICKS {
                self.dead.push(ssrc);
            }
        }
        for ssrc in self.dead.drain(..) {
            self.streams.remove(&ssrc);
        }
        for o in out.iter_mut() {
            *o = soft_clip(*o);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opus2::{Application, Encoder};

    #[test]
    fn jitter_in_order_with_priming() {
        let mut j = JitterBuffer::new();
        assert_eq!(j.pop(), Pop::Idle);
        j.push(100, b"a");
        assert_eq!(j.pop(), Pop::Idle); // target 2
        j.push(101, b"b");
        assert_eq!(j.pop(), Pop::Packet(b"a"));
        j.push(102, b"c");
        assert_eq!(j.pop(), Pop::Packet(b"b"));
        assert_eq!(j.pop(), Pop::Packet(b"c"));
    }

    #[test]
    fn jitter_reorder_loss_and_fec() {
        let mut j = JitterBuffer::new();
        j.push(10, b"p10");
        j.push(12, b"p12"); // 11 missing
        j.push(13, b"p13");
        assert_eq!(j.pop(), Pop::Packet(b"p10"));
        // 11 is lost but 12 is here: FEC from 12.
        assert_eq!(j.pop(), Pop::Lost { next: Some(b"p12") });
        assert_eq!(j.pop(), Pop::Packet(b"p12"));
        // Late 11 arrives after its slot: dropped.
        j.push(11, b"late");
        assert_eq!(j.pop(), Pop::Packet(b"p13"));

        // Reorder before playout: 21 before 20.
        let mut j = JitterBuffer::new();
        j.push(21, b"21");
        j.push(20, b"20");
        assert_eq!(j.pop(), Pop::Packet(b"20"));
        assert_eq!(j.pop(), Pop::Packet(b"21"));
    }

    #[test]
    fn jitter_wraps_sequence() {
        let mut j = JitterBuffer::new();
        j.push(65534, b"x");
        j.push(65535, b"y");
        j.push(0, b"z");
        j.push(1, b"w");
        for want in [b"x", b"y", b"z", b"w"] {
            assert_eq!(j.pop(), Pop::Packet(want));
        }
    }

    #[test]
    fn jitter_underrun_adapts_and_spurt_ends() {
        let mut j = JitterBuffer::new();
        j.push(1, b"1");
        j.push(2, b"2");
        assert_eq!(j.pop(), Pop::Packet(b"1"));
        assert_eq!(j.pop(), Pop::Packet(b"2"));
        // Underrun: concealment, target grows.
        assert_eq!(j.pop(), Pop::Lost { next: None });
        assert_eq!(j.target, 3);
        for _ in 0..3 {
            assert_eq!(j.pop(), Pop::Lost { next: None });
        }
        // 5th empty tick: spurt over.
        assert_eq!(j.pop(), Pop::Idle);
        // New spurt with a different base sequence primes again (target 3).
        j.push(500, b"a");
        j.push(501, b"b");
        assert_eq!(j.pop(), Pop::Idle);
        j.push(502, b"c");
        assert_eq!(j.pop(), Pop::Packet(b"a"));
    }

    #[test]
    fn jitter_drops_when_too_deep() {
        let mut j = JitterBuffer::new();
        for s in 0..20u16 {
            j.push(s, &[s as u8]);
        }
        // Burst of 20: playout skips to keep depth <= target + JITTER_MAX.
        let Pop::Packet(p) = j.pop() else { panic!() };
        assert_eq!(p[0], 20 - (JITTER_MIN + JITTER_MAX) as u8);
        assert!(j.depth() <= JITTER_MIN + JITTER_MAX);
    }

    #[test]
    fn soft_clip_is_bounded_monotonic_and_transparent() {
        assert_eq!(soft_clip(0.5), 0.5);
        assert_eq!(soft_clip(-0.8), -0.8);
        let mut prev = -10.0f32;
        for i in -400..=400 {
            let y = soft_clip(i as f32 / 40.0);
            assert!(y.abs() <= 1.0);
            assert!(y >= prev);
            prev = y;
        }
    }

    fn enc_tone(enc: &mut Encoder, freq: f32, amp: f32, frame_idx: usize) -> Vec<u8> {
        let pcm: Vec<f32> = (0..FRAME)
            .flat_map(|i| {
                let t = (frame_idx * FRAME + i) as f32 / SAMPLE_RATE as f32;
                let v = amp * (2.0 * std::f32::consts::PI * freq * t).sin();
                [v, v]
            })
            .collect();
        let mut buf = [0u8; MAX_OPUS];
        let n = enc.encode_float(&pcm, &mut buf).unwrap();
        buf[..n].to_vec()
    }

    #[test]
    fn mixer_volume_mapping_speaking() {
        let mut eng = RxEngine::new();
        let mut ev = vec![];
        eng.control(
            RxCtl::Map {
                ssrc: 1,
                user: 111,
                speaking: 1,
            },
            &mut ev,
        );
        eng.control(
            RxCtl::Map {
                ssrc: 2,
                user: 222,
                speaking: 1,
            },
            &mut ev,
        );
        eng.control(RxCtl::UserVolume(222, 0.0), &mut ev);
        let mut e1 = Encoder::new(SAMPLE_RATE, Channels::Stereo, Application::Voip).unwrap();
        let mut e2 = Encoder::new(SAMPLE_RATE, Channels::Stereo, Application::Voip).unwrap();
        let mut out = vec![0f32; TICK_SAMPLES];
        let mut levels = vec![];
        for f in 0..30usize {
            let p1 = enc_tone(&mut e1, 440.0, 0.3, f);
            let p2 = enc_tone(&mut e2, 660.0, 0.3, f);
            eng.push(&RxPacket::new(1, f as u16, &p1).unwrap());
            eng.push(&RxPacket::new(2, 9000 + f as u16, &p2).unwrap());
            eng.tick(&mut out, &mut ev);
            levels.push(level_dbfs(&out));
        }
        // Both users speak (indicator is independent of volume).
        assert!(
            ev.contains(&(111, true)) && ev.contains(&(222, true)),
            "{ev:?}"
        );
        // Output is user 111 only (222 at volume 0): one 0.3 tone ~ -13.5 dB.
        let lvl = levels[10..].iter().sum::<f32>() / 20.0;
        assert!((lvl + 13.5).abs() < 1.5, "level {lvl}");
        // Zero crossings ~ 440 Hz, not a 440+660 mix.
        let zc = out
            .chunks(2)
            .map(|c| c[0])
            .collect::<Vec<_>>()
            .windows(2)
            .filter(|w| w[0] < 0.0 && w[1] >= 0.0)
            .count();
        assert!((7..=10).contains(&zc), "zc {zc}");

        // Deaf: silence out, speaking still tracked.
        eng.deaf = true;
        let p1 = enc_tone(&mut e1, 440.0, 0.3, 30);
        eng.push(&RxPacket::new(1, 30, &p1).unwrap());
        eng.tick(&mut out, &mut ev);
        assert!(out.iter().all(|x| *x == 0.0));

        // User stops: speaking goes false after debounce.
        ev.clear();
        eng.deaf = false;
        for _ in 0..20 {
            eng.tick(&mut out, &mut ev);
        }
        assert!(ev.contains(&(111, false)), "{ev:?}");
        // Leaving user: stream dropped, state cleared.
        eng.control(RxCtl::RemoveUser(222), &mut ev);
        assert_eq!(eng.user_of(2), None);
    }

    #[test]
    fn mixer_soft_clips_hot_sum() {
        let mut eng = RxEngine::new();
        let mut ev = vec![];
        let mut encs: Vec<_> = (0..4)
            .map(|_| Encoder::new(SAMPLE_RATE, Channels::Stereo, Application::Audio).unwrap())
            .collect();
        let mut out = vec![0f32; TICK_SAMPLES];
        for f in 0..10usize {
            for (i, e) in encs.iter_mut().enumerate() {
                let p = enc_tone(e, 200.0, 0.9, f);
                eng.push(&RxPacket::new(i as u32, f as u16, &p).unwrap());
            }
            eng.tick(&mut out, &mut ev);
            assert!(out.iter().all(|x| x.abs() <= 1.0));
        }
        assert!(out.iter().any(|x| x.abs() > 0.9));
    }
}
