//! Raw frames between a capture source and the encoder: a latest-frame
//! slot (the encoder takes the newest frame at its own pace; older ones
//! are dropped) and a synthetic test-pattern source for tests and demos.
// SPDX-License-Identifier: MIT

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixFmt {
    /// 4 bytes per pixel, memory order B G R X.
    Bgrx,
    Bgra,
    Rgbx,
    Rgba,
    Xbgr,
    Xrgb,
    /// Packed 4:2:2 (cameras).
    Yuy2,
    Nv12,
    I420,
}

impl PixFmt {
    pub fn av(self) -> ffmpeg_next::format::Pixel {
        use ffmpeg_next::format::Pixel;
        match self {
            PixFmt::Bgrx => Pixel::BGRZ,
            PixFmt::Bgra => Pixel::BGRA,
            PixFmt::Rgbx => Pixel::RGBZ,
            PixFmt::Rgba => Pixel::RGBA,
            PixFmt::Xbgr => Pixel::ZBGR,
            PixFmt::Xrgb => Pixel::ZRGB,
            PixFmt::Yuy2 => Pixel::YUYV422,
            PixFmt::Nv12 => Pixel::NV12,
            PixFmt::I420 => Pixel::YUV420P,
        }
    }

    pub fn packed_bpp(self) -> Option<usize> {
        match self {
            PixFmt::Bgrx | PixFmt::Bgra | PixFmt::Rgbx | PixFmt::Rgba | PixFmt::Xbgr | PixFmt::Xrgb => Some(4),
            PixFmt::Yuy2 => Some(2),
            _ => None,
        }
    }
}

/// One captured frame. Packed formats use `stride` per row; planar ones
/// (NV12/I420) are tightly packed planes one after another.
#[derive(Clone)]
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub format: PixFmt,
    pub data: Vec<u8>,
    pub captured: Instant,
}

impl std::fmt::Debug for RawFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RawFrame({}x{} {:?})", self.width, self.height, self.format)
    }
}

impl RawFrame {
    /// BGRA copy scaled to fit `max_w` (nearest neighbour; for previews).
    pub fn to_bgra_preview(&self, max_w: u32) -> Option<(u32, u32, Vec<u8>)> {
        let bpp = self.format.packed_bpp().filter(|b| *b == 4)?;
        let step = self.width.div_ceil(max_w.max(1)).max(1);
        let (w, h) = (self.width / step, self.height / step);
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        // Native size, BGR order (the usual screen capture): row copies.
        if step == 1 && matches!(self.format, PixFmt::Bgrx | PixFmt::Bgra) {
            for y in 0..h as usize {
                out.extend_from_slice(&self.data[y * self.stride..][..w as usize * 4]);
            }
            for a in out.iter_mut().skip(3).step_by(4) {
                *a = 255;
            }
            return Some((w, h, out));
        }
        for y in 0..h {
            let row = &self.data[(y * step) as usize * self.stride..];
            for x in 0..w {
                let p = &row[(x * step) as usize * bpp..][..4];
                let (b, g, r) = match self.format {
                    PixFmt::Bgrx | PixFmt::Bgra => (p[0], p[1], p[2]),
                    PixFmt::Rgbx | PixFmt::Rgba => (p[2], p[1], p[0]),
                    PixFmt::Xbgr => (p[1], p[2], p[3]),
                    _ => (p[3], p[2], p[1]),
                };
                out.extend_from_slice(&[b, g, r, 255]);
            }
        }
        Some((w, h, out))
    }
}

/// Newest-frame slot shared by a capture thread (writer) and the encoder.
#[derive(Default)]
pub struct FrameSlot {
    inner: Mutex<SlotInner>,
    cv: Condvar,
    closed: AtomicBool,
}

#[derive(Default)]
struct SlotInner {
    frame: Option<RawFrame>,
    generation: u64,
    error: Option<String>,
}

impl FrameSlot {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn put(&self, f: RawFrame) {
        if let Ok(mut g) = self.inner.lock() {
            g.frame = Some(f);
            g.generation += 1;
        }
        self.cv.notify_all();
    }

    /// The source ended (stream closed, portal revoked); `why` is shown.
    pub fn close(&self, why: Option<String>) {
        if let Ok(mut g) = self.inner.lock()
            && g.error.is_none()
        {
            g.error = why;
        }
        self.closed.store(true, Ordering::Relaxed);
        self.cv.notify_all();
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    pub fn error(&self) -> Option<String> {
        self.inner.lock().ok()?.error.clone()
    }

    pub fn generation(&self) -> u64 {
        self.inner.lock().map(|g| g.generation).unwrap_or(0)
    }

    pub fn latest(&self) -> Option<RawFrame> {
        self.inner.lock().ok()?.frame.clone()
    }

    /// Wait for a frame newer than `after` (or timeout / close).
    pub fn wait_newer(&self, after: u64, timeout: Duration) -> Option<(u64, RawFrame)> {
        let deadline = Instant::now() + timeout;
        let mut g = self.inner.lock().ok()?;
        loop {
            if g.generation > after
                && let Some(f) = &g.frame
            {
                return Some((g.generation, f.clone()));
            }
            if self.is_closed() {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            g = self.cv.wait_timeout(g, deadline - now).ok()?.0;
        }
    }
}

/// Moving colour bars + a frame counter block, BGRx, at `fps` until the
/// slot is closed or `stop` is set. Stands in for capture in tests/demo.
pub fn spawn_test_pattern(slot: Arc<FrameSlot>, width: u32, height: u32, fps: u32, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("corvid-video-testsrc".into())
        .spawn(move || {
            let period = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
            let mut next = Instant::now();
            let mut n = 0u32;
            while !stop.load(Ordering::Relaxed) && !slot.is_closed() {
                slot.put(test_pattern(width, height, n));
                n += 1;
                next += period;
                let now = Instant::now();
                if next > now {
                    std::thread::sleep(next - now);
                } else {
                    next = now;
                }
            }
        })
        .expect("spawn test source")
}

pub fn test_pattern(width: u32, height: u32, n: u32) -> RawFrame {
    const BARS: [[u8; 3]; 8] = [[235, 235, 235], [16, 235, 235], [235, 235, 16], [16, 235, 16], [235, 16, 235], [16, 16, 235], [235, 16, 16], [16, 16, 16]];
    let stride = width as usize * 4;
    let mut data = vec![0u8; stride * height as usize];
    let shift = (n * 4) % width.max(1);
    for y in 0..height as usize {
        let row = &mut data[y * stride..(y + 1) * stride];
        for x in 0..width as usize {
            let bar = (((x as u32 + shift) % width) * 8 / width.max(1)) as usize;
            let [b, g, r] = BARS[bar.min(7)];
            row[x * 4..x * 4 + 4].copy_from_slice(&[b, g, r, 255]);
        }
    }
    // Counter: a white block moving down.
    let bs = (height / 8).max(4) as usize;
    let by = ((n as usize * 3) % (height as usize - bs).max(1)) as usize;
    for y in by..by + bs {
        for x in 0..bs.min(width as usize) {
            data[y * stride + x * 4..y * stride + x * 4 + 4].copy_from_slice(&[255, 255, 255, 255]);
        }
    }
    RawFrame { width, height, stride, format: PixFmt::Bgrx, data, captured: Instant::now() }
}

#[cfg(test)]
mod preview_tests {
    use super::*;

    fn frame(w: u32, h: u32, format: PixFmt) -> RawFrame {
        // Padded stride, distinct bytes per pixel, alpha/padding byte 7.
        let stride = w as usize * 4 + 16;
        let mut data = vec![0u8; stride * h as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let p = &mut data[y * stride + x * 4..][..4];
                p.copy_from_slice(&[(x % 251) as u8, (y % 251) as u8, ((x + y) % 251) as u8, 7]);
            }
        }
        RawFrame { width: w, height: h, stride, format, data, captured: Instant::now() }
    }

    /// The native-size fast path gives the same pixels as the general path
    /// (opaque, padding stripped) and keeps full resolution.
    #[test]
    fn native_preview_matches_general_path() {
        let f = frame(64, 9, PixFmt::Bgrx);
        let (w, h, fast) = f.to_bgra_preview(2560).unwrap();
        assert_eq!((w, h), (64, 9));
        let mut slow = Vec::new();
        for y in 0..9usize {
            for x in 0..64usize {
                slow.extend_from_slice(&[(x % 251) as u8, (y % 251) as u8, ((x + y) % 251) as u8, 255]);
            }
        }
        assert_eq!(fast, slow);
        // Wider than the cap: halved, still exact pixels from the source.
        let (w, h, px) = frame(5120, 4, PixFmt::Bgrx).to_bgra_preview(2560).unwrap();
        assert_eq!((w, h, px.len()), (2560, 2, 2560 * 2 * 4));
        assert_eq!(&px[4..8], &[2, 0, 2, 255]);
        // RGB order goes through the swizzle.
        let (_, _, px) = frame(4, 1, PixFmt::Rgbx).to_bgra_preview(2560).unwrap();
        assert_eq!(&px[4..8], &[1, 0, 1, 255]);
    }
}
