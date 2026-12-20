//! The video threads of a connection: the encoder (frame slot -> ffmpeg ->
//! net task) and the decoder (net task -> ffmpeg -> frame board).
// SPDX-License-Identifier: MIT

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::decode::Decoder;
use super::encode::{Encoder, EncoderSettings, fit_size};
use super::source::FrameSlot;
use super::{EncodedFrame, FrameBoard, VIDEO_CLOCK, VideoCodec, VideoKey};
use crate::netvideo::{RxFrame, SendStats, codec_from_u8};
use crate::proto::VideoCodecDesc;

/// What we offer in select_protocol (probed once per process: opening
/// NVENC takes ~100 ms, so this runs on the net thread, never the UI).
pub fn offered_codecs() -> Vec<VideoCodecDesc> {
    static CODECS: OnceLock<Vec<VideoCodecDesc>> = OnceLock::new();
    CODECS
        .get_or_init(|| {
            super::encode::init();
            let av1_decode = ffmpeg_next::decoder::find_by_name("libdav1d").is_some() || ffmpeg_next::decoder::find_by_name("libaom-av1").is_some();
            vec![
                VideoCodecDesc { codec: VideoCodec::H264, encode: true, decode: true },
                VideoCodecDesc { codec: VideoCodec::Av1, encode: super::encode::can_encode(VideoCodec::Av1), decode: av1_decode },
            ]
        })
        .clone()
}

/// Encoding parameters chosen in the UI.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoOptions {
    pub fps: u32,
    /// Lines (720, 1080); None = source resolution.
    pub max_height: Option<u32>,
    /// bits/s; 0 = pick from size and fps.
    pub bitrate: u32,
    pub hardware: bool,
}

impl Default for VideoOptions {
    fn default() -> Self {
        Self { fps: 30, max_height: Some(720), bitrate: 0, hardware: true }
    }
}

impl VideoOptions {
    pub fn bitrate_for(&self, w: u32, h: u32) -> u32 {
        if self.bitrate > 0 {
            return self.bitrate;
        }
        // ~0.1 bit per pixel per frame for screen content, capped.
        let bpp = (w as u64 * h as u64 * self.fps as u64) / 10;
        bpp.clamp(1_500_000, 10_000_000) as u32
    }

    /// The `max_resolution` we announce before the first frame is known.
    pub fn nominal_size(&self) -> (u32, u32) {
        match self.max_height {
            Some(h) => (h * 16 / 9, h),
            None => (1920, 1080),
        }
    }
}

pub struct EncoderLink {
    pub tx: tokio::sync::mpsc::Sender<EncodedFrame>,
    pub keyframe: Arc<AtomicBool>,
    pub codec: Arc<AtomicU8>,
    pub stats: Arc<Mutex<SendStats>>,
}

/// Encode frames from `slot` until `stop` (or the source closes, which
/// `on_end` reports). Takes the newest frame at most `fps` times a second;
/// on a static screen it re-sends the last frame once a second (and at
/// once on a keyframe request) so new viewers get a picture.
pub fn spawn_encoder(
    slot: Arc<FrameSlot>,
    opts: VideoOptions,
    link: EncoderLink,
    board: Option<(Arc<FrameBoard>, VideoKey)>,
    stop: Arc<AtomicBool>,
    on_end: Box<dyn FnOnce(Option<String>) + Send>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("corvid-video-enc".into()).spawn(move || {
        let period = Duration::from_secs_f64(1.0 / opts.fps.clamp(1, 120) as f64);
        let start = Instant::now();
        let mut enc: Option<Encoder> = None;
        let mut enc_err: Option<String> = None;
        let mut generation = 0u64;
        let mut last: Option<super::source::RawFrame> = None;
        let mut next_due = Instant::now();
        let mut last_sent = Instant::now() - Duration::from_secs(10);
        // Self view on its own thread: never delays the encoder.
        let preview = board.and_then(|(b, k)| spawn_preview(slot.clone(), b, k, stop.clone()).ok());
        // What actually went out, every 10 s (the log is the only place to see it).
        let mut report_at = Instant::now();
        let mut encoded_since_report = 0u64;
        let mut report_base = link.stats.lock().map(|s| (s.frames, s.bytes, s.encode_time_sum)).unwrap_or_default();
        while !stop.load(Ordering::Relaxed) {
            // Pace: wait for the next slot time.
            let now = Instant::now();
            if next_due > now {
                std::thread::sleep((next_due - now).min(Duration::from_millis(50)));
                if Instant::now() < next_due {
                    continue;
                }
            }
            let want_key = link.keyframe.load(Ordering::Relaxed);
            let fresh = match slot.wait_newer(generation, if want_key { Duration::ZERO } else { Duration::from_millis(100) }) {
                Some((g, f)) => {
                    generation = g;
                    last = Some(f);
                    true
                }
                None => {
                    if slot.is_closed() {
                        break;
                    }
                    false
                }
            };
            let Some(frame) = last.clone() else { continue };
            if !fresh && !want_key && last_sent.elapsed() < Duration::from_secs(1) {
                continue;
            }
            let Some(codec) = codec_from_u8(link.codec.load(Ordering::Relaxed)) else {
                next_due = Instant::now() + period;
                continue; // not negotiated yet
            };
            let (w, h) = fit_size(frame.width, frame.height, opts.max_height);
            let reopen = enc.as_ref().is_none_or(|e| e.settings.codec != codec || e.settings.width != w || e.settings.height != h);
            if reopen {
                let s = EncoderSettings { codec, width: w, height: h, fps: opts.fps, bitrate: opts.bitrate_for(w, h), hardware: opts.hardware };
                match Encoder::new(&s) {
                    Ok(e) => {
                        if let Ok(mut st) = link.stats.lock() {
                            st.encoder = e.name().to_owned();
                            st.width = w;
                            st.height = h;
                        }
                        enc = Some(e);
                        enc_err = None;
                        link.keyframe.store(true, Ordering::Relaxed);
                    }
                    Err(e) => {
                        if enc_err.as_ref() != Some(&e) {
                            log::warn!("video encoder: {e}");
                            enc_err = Some(e);
                        }
                        enc = None;
                        std::thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                }
            }
            let Some(e) = enc.as_mut() else { continue };
            let key = link.keyframe.swap(false, Ordering::Relaxed);
            let pts = (frame.captured.saturating_duration_since(start).as_micros() as u64 * VIDEO_CLOCK as u64 / 1_000_000) as i64;
            let pts = if fresh { pts } else { (start.elapsed().as_micros() as u64 * VIDEO_CLOCK as u64 / 1_000_000) as i64 };
            let t = Instant::now();
            match e.encode(&frame, key, pts) {
                Ok(pkts) => {
                    if let Ok(mut st) = link.stats.lock() {
                        st.encode_time_sum += t.elapsed();
                    }
                    encoded_since_report += 1;
                    for p in pkts {
                        let ef = EncodedFrame { codec, data: p.data, keyframe: p.keyframe, rtp_ts: pts as u32, captured: if fresh { frame.captured } else { t } };
                        if link.tx.try_send(ef).is_err() {
                            // Net side backed up: the next frame must be a keyframe.
                            link.keyframe.store(true, Ordering::Relaxed);
                        }
                    }
                }
                Err(err) => {
                    log::warn!("video encode: {err}");
                    enc = None;
                }
            }
            if report_at.elapsed() >= Duration::from_secs(10)
                && let Ok(st) = link.stats.lock()
            {
                let secs = report_at.elapsed().as_secs_f64();
                let (f0, b0, e0) = report_base;
                let frames = st.frames - f0;
                let encoded = encoded_since_report;
                encoded_since_report = 0;
                log::info!(
                    "video send: {} {}x{} {:.1} fps, {:.0} kbit/s, encode avg {:.1} ms, capture->wire last {:?}, {} retransmits, {} keyframe requests; dropped (total): codec {}, transport {}, no E2EE key {}, no stream slot {}",
                    st.encoder,
                    st.width,
                    st.height,
                    frames as f64 / secs,
                    (st.bytes - b0) as f64 * 8.0 / secs / 1000.0,
                    st.encode_time_sum.saturating_sub(e0).as_secs_f64() * 1000.0 / encoded.max(1) as f64,
                    st.latency_last,
                    st.retransmits,
                    st.keyframe_requests,
                    st.drop_codec,
                    st.drop_transport,
                    st.drop_e2ee,
                    st.drop_no_slot,
                );
                report_base = (st.frames, st.bytes, st.encode_time_sum);
                report_at = Instant::now();
            }
            last_sent = Instant::now();
            next_due += period;
            if next_due < Instant::now() {
                next_due = Instant::now();
            }
        }
        if let Some(p) = preview {
            let _ = p.join();
        }
        let why = if stop.load(Ordering::Relaxed) { None } else { slot.error().or(Some("the shared screen went away".into())) };
        on_end(why);
    })
}

/// Decode received frames and publish them on `board` until the sender
/// side of `rx` is dropped. `key` maps a frame's user to its board key.
pub fn spawn_decoder(
    rx: std::sync::mpsc::Receiver<RxFrame>,
    need_key: tokio::sync::mpsc::UnboundedSender<u32>,
    board: Arc<FrameBoard>,
    key: Box<dyn Fn(Option<u64>) -> Option<VideoKey> + Send>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("corvid-video-dec".into()).spawn(move || {
        let mut decoders: HashMap<u32, Decoder> = HashMap::new();
        let mut failed: HashMap<u32, Instant> = HashMap::new();
        while let Ok(f) = rx.recv() {
            let Some(k) = key(f.user) else { continue };
            let fresh = decoders.get(&f.ssrc).is_none_or(|d| d.codec() != f.codec);
            if fresh {
                if failed.get(&f.ssrc).is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
                    continue;
                }
                match Decoder::new(f.codec, true, 1920) {
                    Ok(d) => {
                        log::info!("video decoder for ssrc {}: {}", f.ssrc, d.name);
                        decoders.insert(f.ssrc, d);
                    }
                    Err(e) => {
                        log::warn!("video decoder {:?}: {e}", f.codec);
                        failed.insert(f.ssrc, Instant::now());
                        continue;
                    }
                }
            }
            let d = decoders.get_mut(&f.ssrc).expect("decoder");
            match d.decode(&f.data) {
                Ok(pics) => {
                    for p in pics {
                        board.put(k, p.width, p.height, p.bgra);
                    }
                }
                Err(e) => {
                    log::debug!("video decode ssrc {}: {e}", f.ssrc);
                    let _ = need_key.send(f.ssrc);
                }
            }
        }
    })
}

/// Self-view frame rate cap and width. Native resolution up to 2560 wide
/// (wider sources halve), so the preview matches what viewers get instead
/// of a blocky thumbnail stretched over the big tile.
const PREVIEW_FPS: u32 = 30;
const PREVIEW_MAX_W: u32 = 2560;

/// Publish the newest captured frame on `board` at up to [`PREVIEW_FPS`]
/// until `stop` or the source closes; removes the tile on the way out.
fn spawn_preview(slot: Arc<FrameSlot>, board: Arc<FrameBoard>, key: VideoKey, stop: Arc<AtomicBool>) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("corvid-video-preview".into()).spawn(move || {
        let period = Duration::from_secs_f64(1.0 / PREVIEW_FPS as f64);
        let mut generation = 0u64;
        let mut next_due = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            let now = Instant::now();
            if next_due > now {
                std::thread::sleep(next_due - now);
            }
            match slot.wait_newer(generation, Duration::from_millis(200)) {
                Some((g, f)) => {
                    generation = g;
                    if let Some((w, h, px)) = f.to_bgra_preview(PREVIEW_MAX_W) {
                        board.put(key, w, h, px);
                    }
                    next_due = (next_due + period).max(Instant::now());
                }
                None if slot.is_closed() => break,
                None => {}
            }
        }
        board.remove(key);
    })
}
