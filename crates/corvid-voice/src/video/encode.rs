//! Video encoding with the system ffmpeg libraries.
//!
//! Order tried: `h264_nvenc` / `av1_nvenc` (NVENC takes packed BGR0
//! straight from the capture and converts on the GPU), then `libx264`
//! (CPU, YUV 4:2:0 via swscale). Low-latency settings throughout: no
//! B-frames, no lookahead, CBR with a small VBV buffer, zero-latency
//! tuning, IDR on demand (PLI/FIR) and a 2 s periodic GOP as a fallback.
// SPDX-License-Identifier: MIT

use std::sync::Once;

use ffmpeg_next as ff;
use ff::codec::{self, Context};
use ff::format::Pixel;
use ff::software::scaling;
use ff::util::frame::video::Video as AvFrame;
use ff::{Dictionary, Rational, picture};

use super::VideoCodec;
use super::source::{PixFmt, RawFrame};

pub fn init() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if let Err(e) = ff::init() {
            log::warn!("ffmpeg init: {e}");
        }
        // Encoders/decoders are chatty at "info"; corvid logs its own errors.
        ff::util::log::set_level(ff::util::log::Level::Error);
    });
}

#[derive(Debug, Clone, PartialEq)]
pub struct EncoderSettings {
    pub codec: VideoCodec,
    /// Output size (even numbers).
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Target (and cap) bitrate, bits/s.
    pub bitrate: u32,
    /// Allow hardware encoders (NVENC).
    pub hardware: bool,
}

/// Encoder names in preference order for a codec.
pub fn candidates(codec: VideoCodec, hardware: bool) -> Vec<&'static str> {
    let mut v = vec![];
    match codec {
        VideoCodec::H264 => {
            if hardware {
                v.push("h264_nvenc");
            }
            v.push("libx264");
        }
        VideoCodec::Av1 => {
            if hardware {
                v.push("av1_nvenc");
            }
        }
    }
    v
}

/// Can we encode `codec` at all (an encoder exists and opens)?
pub fn can_encode(codec: VideoCodec) -> bool {
    init();
    candidates(codec, true).into_iter().any(|n| {
        ff::encoder::find_by_name(n).is_some()
            && Encoder::open_named(n, &EncoderSettings { codec, width: 256, height: 144, fps: 30, bitrate: 500_000, hardware: true }).is_ok()
    })
}

pub struct EncodedPacket {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

pub struct Encoder {
    enc: ff::encoder::Video,
    name: &'static str,
    pub settings: EncoderSettings,
    input_fmt: Pixel,
    staging: Option<AvFrame>,
    scaler: Option<(Pixel, u32, u32, scaling::Context)>,
    out_frame: AvFrame,
    frames: u64,
}

// The encoder is moved into its own thread and used from there only.
unsafe impl Send for Encoder {}

impl Encoder {
    /// Open the first encoder that works for these settings.
    pub fn new(s: &EncoderSettings) -> Result<Encoder, String> {
        init();
        let mut errs = vec![];
        for name in candidates(s.codec, s.hardware) {
            match Self::open_named(name, s) {
                Ok(e) => {
                    log::info!("video encoder: {name} {}x{}@{} {} kbit/s", s.width, s.height, s.fps, s.bitrate / 1000);
                    return Ok(e);
                }
                Err(e) => errs.push(format!("{name}: {e}")),
            }
        }
        Err(format!("no usable {} encoder ({})", s.codec.name(), errs.join("; ")))
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    fn open_named(name: &'static str, s: &EncoderSettings) -> Result<Encoder, String> {
        let codec = ff::encoder::find_by_name(name).ok_or("not built into this ffmpeg")?;
        let nvenc = name.ends_with("_nvenc");
        let input_fmt = if nvenc { Pixel::BGRZ } else { Pixel::YUV420P };
        let mut ctx = Context::new_with_codec(codec).encoder().video().map_err(|e| e.to_string())?;
        let (w, h) = (s.width & !1, s.height & !1);
        ctx.set_width(w);
        ctx.set_height(h);
        ctx.set_format(input_fmt);
        ctx.set_time_base(Rational::new(1, super::VIDEO_CLOCK as i32));
        ctx.set_frame_rate(Some(Rational::new(s.fps as i32, 1)));
        ctx.set_bit_rate(s.bitrate as usize);
        ctx.set_max_bit_rate(s.bitrate as usize);
        ctx.set_max_b_frames(0);
        // A periodic keyframe every 2 s: viewers recover from a lost
        // keyframe (or one sealed with a superseded E2EE key) on their own.
        ctx.set_gop(s.fps * 2);
        ctx.set_flags(codec::Flags::LOW_DELAY);
        unsafe {
            let p = ctx.as_mut_ptr();
            (*p).rc_buffer_size = (s.bitrate / 4) as i32;
            (*p).thread_count = if nvenc { 1 } else { 0 };
        }
        let mut opts = Dictionary::new();
        if nvenc {
            opts.set("preset", "p3");
            opts.set("tune", "ull");
            opts.set("rc", "cbr");
            opts.set("zerolatency", "1");
            opts.set("delay", "0");
            opts.set("rc-lookahead", "0");
            opts.set("forced-idr", "1");
            opts.set("no-scenecut", "1");
            if s.codec == VideoCodec::H264 {
                // Constrained baseline decodes everywhere (WebRTC peers too).
                opts.set("profile", "baseline");
            }
        } else {
            opts.set("preset", if s.width * s.height * s.fps > 1280 * 720 * 30 { "superfast" } else { "veryfast" });
            opts.set("tune", "zerolatency");
            opts.set("profile", "baseline");
            opts.set("forced-idr", "1");
            opts.set("x264-params", "scenecut=0:rc-lookahead=0:sync-lookahead=0");
        }
        let enc = ctx.open_as_with(codec, opts).map_err(|e| e.to_string())?;
        Ok(Encoder {
            enc,
            name,
            settings: s.clone(),
            input_fmt,
            staging: None,
            scaler: None,
            out_frame: AvFrame::new(input_fmt, w, h),
            frames: 0,
        })
    }

    /// Encode one frame (scaled/converted as needed). `pts` is 90 kHz.
    pub fn encode(&mut self, raw: &RawFrame, keyframe: bool, pts: i64) -> Result<Vec<EncodedPacket>, String> {
        let (w, h) = (self.out_frame.width(), self.out_frame.height());
        let src_fmt = raw.format.av();
        let direct = src_fmt == self.input_fmt && raw.width == w && raw.height == h;
        if direct {
            copy_packed(raw, &mut self.out_frame);
        } else {
            let staging = match &mut self.staging {
                Some(f) if f.format() == src_fmt && f.width() == raw.width && f.height() == raw.height => f,
                slot => slot.insert(AvFrame::new(src_fmt, raw.width, raw.height)),
            };
            fill(raw, staging)?;
            let need_new = !matches!(&self.scaler, Some((f, sw, sh, _)) if *f == src_fmt && *sw == raw.width && *sh == raw.height);
            if need_new {
                let ctx = scaling::Context::get(src_fmt, raw.width, raw.height, self.input_fmt, w, h, scaling::Flags::BILINEAR).map_err(|e| e.to_string())?;
                self.scaler = Some((src_fmt, raw.width, raw.height, ctx));
            }
            let (_, _, _, sc) = self.scaler.as_mut().expect("scaler");
            sc.run(staging, &mut self.out_frame).map_err(|e| e.to_string())?;
        }
        self.out_frame.set_pts(Some(pts));
        let force = keyframe || self.frames == 0;
        self.out_frame.set_kind(if force { picture::Type::I } else { picture::Type::None });
        self.frames += 1;
        self.enc.send_frame(&self.out_frame).map_err(|e| e.to_string())?;
        let mut out = vec![];
        let mut pkt = ff::Packet::empty();
        while self.enc.receive_packet(&mut pkt).is_ok() {
            if let Some(d) = pkt.data() {
                out.push(EncodedPacket { data: d.to_vec(), keyframe: pkt.is_key() });
            }
        }
        Ok(out)
    }
}

/// Copy a packed frame row by row (strides differ).
fn copy_packed(raw: &RawFrame, f: &mut AvFrame) {
    let bpp = raw.format.packed_bpp().unwrap_or(4);
    let row = raw.width as usize * bpp;
    let stride = f.stride(0);
    let dst = f.data_mut(0);
    for y in 0..raw.height as usize {
        let s = &raw.data[y * raw.stride..y * raw.stride + row];
        dst[y * stride..y * stride + row].copy_from_slice(s);
    }
}

/// Fill an ffmpeg frame of the raw frame's own format.
pub fn fill(raw: &RawFrame, f: &mut AvFrame) -> Result<(), String> {
    if raw.format.packed_bpp().is_some() {
        if raw.data.len() < raw.stride * raw.height as usize {
            return Err("short frame".into());
        }
        copy_packed(raw, f);
        return Ok(());
    }
    let (w, h) = (raw.width as usize, raw.height as usize);
    let planes: Vec<(usize, usize)> = match raw.format {
        PixFmt::Nv12 => vec![(w, h), (w.div_ceil(2) * 2, h.div_ceil(2))],
        PixFmt::I420 => vec![(w, h), (w.div_ceil(2), h.div_ceil(2)), (w.div_ceil(2), h.div_ceil(2))],
        _ => return Err("unsupported format".into()),
    };
    let mut off = 0;
    for (i, (pw, ph)) in planes.into_iter().enumerate() {
        let stride = f.stride(i);
        let dst = f.data_mut(i);
        for y in 0..ph {
            let s = raw.data.get(off + y * pw..off + (y + 1) * pw).ok_or("short frame")?;
            dst[y * stride..y * stride + pw].copy_from_slice(s);
        }
        off += pw * ph;
    }
    Ok(())
}

/// Output size for a capture of `src` at a resolution choice: fits within
/// `max_h` lines (keeping aspect), even dimensions; None = source size.
pub fn fit_size(src_w: u32, src_h: u32, max_h: Option<u32>) -> (u32, u32) {
    let (w, h) = match max_h {
        Some(mh) if src_h > mh => {
            let w = (src_w as u64 * mh as u64 / src_h.max(1) as u64) as u32;
            (w, mh)
        }
        _ => (src_w, src_h),
    };
    // NVENC's limit is 4096 wide for H264 on most GPUs.
    let (w, h) = if w > 4096 { (4096, (h as u64 * 4096 / w as u64) as u32) } else { (w, h) };
    ((w & !1).max(2), (h & !1).max(2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit() {
        assert_eq!(fit_size(2560, 1440, Some(1080)), (1920, 1080));
        assert_eq!(fit_size(1280, 720, Some(1080)), (1280, 720));
        assert_eq!(fit_size(3441, 1441, None), (3440, 1440));
        assert_eq!(fit_size(1001, 721, Some(720)), (998, 720));
    }
}
