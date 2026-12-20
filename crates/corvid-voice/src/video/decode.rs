//! Video decoding: libavcodec (H264 native decoder, AV1 via libdav1d), with
//! NVDEC (CUDA hwaccel) tried first; frames are converted to BGRA with
//! swscale, scaled down to at most `max_width` for display.
// SPDX-License-Identifier: MIT

use ffmpeg_next as ff;
use ff::codec::{self, Context};
use ff::format::Pixel;
use ff::software::scaling;
use ff::sys;
use ff::util::frame::video::Video as AvFrame;

use super::VideoCodec;
use super::encode::init;

pub struct Decoder {
    dec: ff::decoder::Video,
    codec: VideoCodec,
    hw: bool,
    max_width: u32,
    frame: AvFrame,
    sw_frame: AvFrame,
    scaler: Option<(Pixel, u32, u32, u32, u32, scaling::Context)>,
    pub frames: u64,
    pub name: String,
}

unsafe impl Send for Decoder {}

/// A decoded picture, BGRA tightly packed.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl Decoder {
    pub fn new(codec: VideoCodec, hardware: bool, max_width: u32) -> Result<Decoder, String> {
        init();
        if hardware {
            match Self::open(codec, true, max_width) {
                Ok(d) => return Ok(d),
                Err(e) => log::info!("video decode: no NVDEC ({e}); using software"),
            }
        }
        Self::open(codec, false, max_width)
    }

    fn open(codec: VideoCodec, hw: bool, max_width: u32) -> Result<Decoder, String> {
        let dec_codec = match codec {
            VideoCodec::H264 => ff::decoder::find(codec::Id::H264),
            // The native "av1" decoder is hwaccel-only; dav1d does software.
            VideoCodec::Av1 if hw => ff::decoder::find_by_name("av1"),
            VideoCodec::Av1 => ff::decoder::find_by_name("libdav1d").or_else(|| ff::decoder::find_by_name("libaom-av1")),
        }
        .ok_or("decoder not available")?;
        let name = dec_codec.name().to_owned();
        let mut ctx = Context::new_with_codec(dec_codec);
        ctx.set_flags(codec::Flags::LOW_DELAY);
        unsafe {
            let p = ctx.as_mut_ptr();
            // Slice threads only: frame threads add a frame of latency each.
            (*p).thread_type = sys::FF_THREAD_SLICE as i32;
            (*p).thread_count = 0;
            (*p).flags2 |= sys::AV_CODEC_FLAG2_FAST as i32;
            if hw {
                let mut dev: *mut sys::AVBufferRef = std::ptr::null_mut();
                let r = sys::av_hwdevice_ctx_create(&mut dev, sys::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA, std::ptr::null(), std::ptr::null_mut(), 0);
                if r < 0 || dev.is_null() {
                    return Err(format!("CUDA device: {}", ff::Error::from(r)));
                }
                (*p).hw_device_ctx = dev; // context takes our reference
            }
        }
        let dec = ctx.decoder().video().map_err(|e| e.to_string())?;
        Ok(Decoder {
            dec,
            codec,
            hw,
            max_width,
            frame: AvFrame::empty(),
            sw_frame: AvFrame::empty(),
            scaler: None,
            frames: 0,
            name: if hw { format!("{name} (NVDEC)") } else { name },
        })
    }

    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    pub fn is_hw(&self) -> bool {
        self.hw
    }

    /// Decode one access unit; returns 0 or more pictures (normally 1).
    pub fn decode(&mut self, data: &[u8]) -> Result<Vec<Picture>, String> {
        let pkt = ff::Packet::copy(data);
        self.dec.send_packet(&pkt).map_err(|e| e.to_string())?;
        let mut out = vec![];
        loop {
            match self.dec.receive_frame(&mut self.frame) {
                Ok(()) => {}
                Err(ff::Error::Other { errno }) if errno == libc::EAGAIN => break,
                Err(ff::Error::Eof) => break,
                Err(e) => return Err(e.to_string()),
            }
            self.frames += 1;
            out.push(self.convert()?);
        }
        Ok(out)
    }

    fn convert(&mut self) -> Result<Picture, String> {
        let src: &AvFrame = if self.frame.format() == Pixel::CUDA {
            unsafe {
                sys::av_frame_unref(self.sw_frame.as_mut_ptr());
                let r = sys::av_hwframe_transfer_data(self.sw_frame.as_mut_ptr(), self.frame.as_ptr(), 0);
                if r < 0 {
                    return Err(format!("NVDEC transfer: {}", ff::Error::from(r)));
                }
            }
            &self.sw_frame
        } else {
            &self.frame
        };
        let (sw, sh, fmt) = (src.width(), src.height(), src.format());
        let (dw, dh) = if sw > self.max_width {
            (self.max_width & !1, ((sh as u64 * self.max_width as u64 / sw as u64) as u32) & !1)
        } else {
            (sw, sh)
        };
        let fresh = !matches!(&self.scaler, Some((f, a, b, c, d, _)) if *f == fmt && *a == sw && *b == sh && *c == dw && *d == dh);
        if fresh {
            let ctx = scaling::Context::get(fmt, sw, sh, Pixel::BGRA, dw, dh, scaling::Flags::BILINEAR).map_err(|e| e.to_string())?;
            self.scaler = Some((fmt, sw, sh, dw, dh, ctx));
        }
        let mut bgra = AvFrame::new(Pixel::BGRA, dw, dh);
        let (_, _, _, _, _, sc) = self.scaler.as_mut().expect("scaler");
        sc.run(src, &mut bgra).map_err(|e| e.to_string())?;
        let stride = bgra.stride(0);
        let row = dw as usize * 4;
        let data = bgra.data(0);
        let mut out = Vec::with_capacity(row * dh as usize);
        for y in 0..dh as usize {
            out.extend_from_slice(&data[y * stride..y * stride + row]);
        }
        Ok(Picture { width: dw, height: dh, bgra: out })
    }
}
