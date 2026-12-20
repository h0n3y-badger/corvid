//! Video: camera and Go Live screen share.
//!
//! Pipeline (send): capture (portal ScreenCast / camera -> PipeWire, or a
//! synthetic source) -> [`encode`] (ffmpeg: h264_nvenc, av1_nvenc, libx264
//! fallback) -> DAVE frame encryption (codec-aware, in `dave`) ->
//! packetizer ([`h264`] / [`av1`]) -> RTP with Discord's header extension,
//! transport encryption, a retransmission history for NACK/RTX ([`rtcp`]).
//!
//! Pipeline (receive): RTP (+RTX unwrap) -> [`assemble`] (per-SSRC frame
//! assembly, NACK on gaps, PLI when a frame is lost) -> depacketizer ->
//! DAVE decrypt -> [`decode`] (ffmpeg, NVDEC when available) -> BGRA
//! frames on a [`FrameBoard`] the UI polls.
// SPDX-License-Identifier: MIT

pub mod assemble;
pub mod av1;
pub mod capture;
pub mod decode;
pub mod encode;
pub mod h264;
pub mod pipeline;
pub mod rtcp;
pub mod source;
#[cfg(test)]
mod codec_tests;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// RTP clock rate for video.
pub const VIDEO_CLOCK: u32 = 90_000;
/// Largest RTP payload we put on the wire (header + extension + AEAD tag +
/// nonce stay well under a 1280-byte path MTU).
pub const MAX_PAYLOAD: usize = 1100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    H264,
    Av1,
}

impl VideoCodec {
    pub fn name(self) -> &'static str {
        match self {
            VideoCodec::H264 => "H264",
            VideoCodec::Av1 => "AV1",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "H264" => Some(VideoCodec::H264),
            "AV1" | "AV1X" => Some(VideoCodec::Av1),
            _ => None,
        }
    }

    /// Payload types we announce in select_protocol (docs.discord.food's
    /// example list: AV1 101/102, H264 103/104).
    pub fn payload_type(self) -> u8 {
        match self {
            VideoCodec::Av1 => 101,
            VideoCodec::H264 => 103,
        }
    }

    pub fn rtx_payload_type(self) -> u8 {
        self.payload_type() + 1
    }

    pub fn from_payload_type(pt: u8) -> Option<(Self, bool)> {
        [VideoCodec::H264, VideoCodec::Av1].into_iter().find_map(|c| {
            if pt == c.payload_type() {
                Some((c, false))
            } else if pt == c.rtx_payload_type() {
                Some((c, true))
            } else {
                None
            }
        })
    }

    pub fn dave(self) -> davey::Codec {
        match self {
            VideoCodec::H264 => davey::Codec::H264,
            VideoCodec::Av1 => davey::Codec::AV1,
        }
    }

    pub fn packetize(self, frame: &[u8], max: usize) -> Vec<Vec<u8>> {
        match self {
            VideoCodec::H264 => h264::packetize(frame, max),
            VideoCodec::Av1 => av1::packetize(frame, max),
        }
    }

    pub fn depacketize(self, payloads: &[Vec<u8>]) -> Option<Vec<u8>> {
        match self {
            VideoCodec::H264 => h264::depacketize(payloads),
            VideoCodec::Av1 => av1::depacketize(payloads),
        }
    }

    pub fn is_keyframe(self, frame: &[u8]) -> bool {
        match self {
            VideoCodec::H264 => h264::is_keyframe(frame),
            VideoCodec::Av1 => av1::is_keyframe(frame),
        }
    }
}

/// One encoded access unit (H264 Annex B / AV1 OBUs).
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub codec: VideoCodec,
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// 90 kHz RTP timestamp (from the capture clock).
    pub rtp_ts: u32,
    pub captured: Instant,
}

/// A decoded frame, BGRA 8-bit, tightly packed (stride = width * 4): the
/// layout GPUI's `RenderImage` takes.
#[derive(Clone)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Arc<Vec<u8>>,
    /// Increments per new frame for a given key.
    pub serial: u64,
}

impl std::fmt::Debug for VideoFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "VideoFrame({}x{} #{})", self.width, self.height, self.serial)
    }
}

/// Whose video a frame is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoKey {
    /// A user's camera (voice connection).
    Camera(u64),
    /// A user's Go Live stream (stream connection).
    Stream(u64),
    /// Our own camera / screen, for the self view.
    LocalCamera,
    LocalScreen,
}

/// Latest decoded frame per video, shared between decoder threads and the
/// UI. Writers replace frames; the UI takes what is there when it wakes
/// (frames it was too slow for are simply skipped).
pub struct FrameBoard {
    frames: Mutex<HashMap<VideoKey, VideoFrame>>,
    serial: std::sync::atomic::AtomicU64,
    wake_tx: async_channel::Sender<()>,
    wake_rx: async_channel::Receiver<()>,
}

impl Default for FrameBoard {
    fn default() -> Self {
        let (wake_tx, wake_rx) = async_channel::bounded(1);
        Self { frames: Mutex::default(), serial: Default::default(), wake_tx, wake_rx }
    }
}

impl FrameBoard {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn put(&self, key: VideoKey, width: u32, height: u32, bgra: Vec<u8>) {
        let serial = self.serial.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let f = VideoFrame { width, height, bgra: Arc::new(bgra), serial };
        if let Ok(mut m) = self.frames.lock() {
            m.insert(key, f);
        }
        let _ = self.wake_tx.try_send(());
    }

    pub fn remove(&self, key: VideoKey) {
        if let Ok(mut m) = self.frames.lock()
            && m.remove(&key).is_some()
        {
            let _ = self.wake_tx.try_send(());
        }
    }

    pub fn remove_where(&self, f: impl Fn(&VideoKey) -> bool) {
        if let Ok(mut m) = self.frames.lock() {
            m.retain(|k, _| !f(k));
        }
        let _ = self.wake_tx.try_send(());
    }

    pub fn get(&self, key: VideoKey) -> Option<VideoFrame> {
        self.frames.lock().ok()?.get(&key).cloned()
    }

    pub fn snapshot(&self) -> HashMap<VideoKey, VideoFrame> {
        self.frames.lock().map(|m| m.clone()).unwrap_or_default()
    }

    /// Resolves when a frame was put since the last wake.
    pub fn waker(&self) -> async_channel::Receiver<()> {
        self.wake_rx.clone()
    }
}

/// Wrap-aware "a is after b" for RTP sequence numbers.
pub fn seq_after(a: u16, b: u16) -> bool {
    a != b && a.wrapping_sub(b) < 0x8000
}

/// Signed distance a - b for sequence numbers.
pub fn seq_diff(a: u16, b: u16) -> i32 {
    a.wrapping_sub(b) as i16 as i32
}

/// Minimal LEB128 (AV1 sizes).
pub fn leb128_write(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

pub fn leb128_read(buf: &[u8]) -> Option<(u64, usize)> {
    let mut v = 0u64;
    for (i, b) in buf.iter().enumerate().take(8) {
        v |= u64::from(b & 0x7f) << (7 * i);
        if b & 0x80 == 0 {
            return Some((v, i + 1));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leb128_round_trip() {
        for v in [0u64, 1, 127, 128, 300, 16383, 16384, 1 << 30] {
            let mut b = vec![];
            leb128_write(v, &mut b);
            assert_eq!(leb128_read(&b), Some((v, b.len())));
        }
        assert_eq!(leb128_read(&[0x80, 0x80]), None);
    }

    #[test]
    fn seq_math() {
        assert!(seq_after(1, 0));
        assert!(seq_after(0, 65535));
        assert!(!seq_after(65535, 0));
        assert_eq!(seq_diff(2, 65534), 4);
        assert_eq!(seq_diff(65534, 2), -4);
    }

    #[test]
    fn codec_pts() {
        assert_eq!(VideoCodec::from_payload_type(103), Some((VideoCodec::H264, false)));
        assert_eq!(VideoCodec::from_payload_type(104), Some((VideoCodec::H264, true)));
        assert_eq!(VideoCodec::from_payload_type(101), Some((VideoCodec::Av1, false)));
        assert_eq!(VideoCodec::from_payload_type(120), None);
        assert_eq!(VideoCodec::parse("h264"), Some(VideoCodec::H264));
    }
}
