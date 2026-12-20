//! Lottie stickers (Discord's own, e.g. Wumpus): parsed by velato and
//! rasterized on the CPU by vello_cpu into ordinary animation frames, so they
//! play through the same path as GIF/APNG stickers.
//!
//! Input is only ever Discord's sticker CDN (the image loader's allowlist),
//! but it is still treated as untrusted: size, frame count, pixel budget and
//! render time are capped, and a panicking renderer is contained.
// SPDX-License-Identifier: MIT

use image::{Delay, Frame, RgbaImage};
use smallvec::SmallVec;
use std::time::{Duration, Instant};
use velato::{Composition, RenderSink, Renderer};
use vello_cpu::kurbo::{Affine, Shape};
use vello_cpu::peniko::{BlendMode, Brush};
use vello_cpu::{Pixmap, RenderContext, Resources};

/// Rendered size (px, square box): stickers show at 160 logical px.
const SIZE: u16 = 240;
const MAX_JSON: usize = 4 << 20;
const MAX_FRAMES: usize = 240;
const MAX_FPS: f64 = 30.;
const BUDGET: Duration = Duration::from_secs(3);

/// Looks like a Lottie document (JSON object with the Lottie keys).
pub fn sniff(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(512)];
    let t = head.iter().position(|b| !b.is_ascii_whitespace()).map(|i| &head[i..]).unwrap_or(&[]);
    t.first() == Some(&b'{') && head.windows(4).any(|w| w == b"\"fr\"") && head.windows(4).any(|w| w == b"\"op\"")
}

struct Sink<'a>(&'a mut RenderContext);

fn paint(b: &Brush) -> Option<vello_cpu::PaintType> {
    match b {
        Brush::Solid(c) => Some(vello_cpu::PaintType::Solid(*c)),
        Brush::Gradient(g) => Some(vello_cpu::PaintType::Gradient(g.clone())),
        Brush::Image(_) => None,
    }
}

impl RenderSink for Sink<'_> {
    fn push_layer(&mut self, blend: impl Into<BlendMode>, alpha: f32, transform: Affine, shape: &impl Shape) {
        self.0.set_transform(transform);
        let p = shape.to_path(0.1);
        self.0.push_layer(Some(&p), Some(blend.into()), Some(alpha), None, None);
    }

    fn push_clip_layer(&mut self, transform: Affine, shape: &impl Shape) {
        self.0.set_transform(transform);
        self.0.push_clip_layer(&shape.to_path(0.1));
    }

    fn pop_layer(&mut self) {
        self.0.pop_layer();
    }

    fn draw(&mut self, stroke: Option<&velato::model::fixed::Stroke>, transform: Affine, brush: &velato::model::fixed::Brush, shape: &impl Shape) {
        let Some(pt) = paint(brush) else { return };
        self.0.set_transform(transform);
        self.0.set_paint(pt);
        let path = shape.to_path(0.1);
        match stroke {
            Some(s) => {
                self.0.set_stroke(s.clone());
                self.0.stroke_path(&path);
            }
            None => self.0.fill_path(&path),
        }
    }

    // Embedded raster assets are not used by Discord's stickers.
    fn draw_image(&mut self, _: &velato::model::ImageAsset, _: Affine, _: f64) {}
}

/// RGBA (straight alpha) frames with delays.
pub fn render(json: &[u8]) -> Result<Vec<(RgbaImage, Delay)>, String> {
    if json.len() > MAX_JSON {
        return Err("lottie too large".into());
    }
    let comp = Composition::from_slice(json).map_err(|e| format!("lottie: {e}"))?;
    if comp.width == 0 || comp.height == 0 || !(comp.frame_rate > 0. && comp.frame_rate <= 240.) {
        return Err("lottie: bad header".into());
    }
    let len = comp.frames.end - comp.frames.start;
    if !(len.is_finite() && len > 0.) {
        return Err("lottie: no frames".into());
    }
    let scale = SIZE as f64 / comp.width.max(comp.height) as f64;
    let (w, h) = (((comp.width as f64 * scale).round() as u16).max(1), ((comp.height as f64 * scale).round() as u16).max(1));
    let step = (comp.frame_rate / MAX_FPS).ceil().max(1.);
    let n = ((len / step).ceil() as usize).clamp(1, MAX_FRAMES);
    let delay_ms = (step / comp.frame_rate * 1000.).round().max(10.) as u32;
    let mut renderer = Renderer::new();
    let mut res = Resources::new();
    let start = Instant::now();
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let frame = comp.frames.start + i as f64 * step;
        let mut ctx = RenderContext::new(w, h);
        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            renderer.try_append(&comp, frame, Affine::scale(scale), 1.0, &mut Sink(&mut ctx)).is_ok()
        }))
        .unwrap_or(false);
        if !ok {
            break;
        }
        ctx.flush();
        let mut pm = Pixmap::new(w, h);
        ctx.render(&mut pm, &mut res);
        let px: Vec<u8> = pm.take_rgba8(vello_cpu::peniko::ImageAlphaType::Alpha);
        let Some(img) = RgbaImage::from_raw(w as u32, h as u32, px) else { break };
        out.push((img, Delay::from_numer_denom_ms(delay_ms, 1)));
        if start.elapsed() > BUDGET {
            log::debug!("lottie: render budget hit after {} of {n} frames", out.len());
            break;
        }
    }
    if out.is_empty() {
        return Err("lottie: render failed".into());
    }
    Ok(out)
}

/// Frames for the image loader (`to_bgra` converts the byte order).
pub fn frames(json: &[u8], to_bgra: impl Fn(RgbaImage) -> RgbaImage) -> Result<SmallVec<[Frame; 1]>, String> {
    Ok(render(json)?.into_iter().map(|(img, d)| Frame::from_parts(to_bgra(img), 0, 0, d)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny two-keyframe Lottie: a square sliding across.
    const SLIDE: &str = r#"{"v":"5.6.2","fr":60,"ip":0,"op":60,"w":100,"h":100,"nm":"t","ddd":0,"assets":[],
      "layers":[{"ddd":0,"ind":1,"ty":4,"nm":"sq","sr":1,"ks":{"o":{"a":0,"k":100},"r":{"a":0,"k":0},
      "p":{"a":1,"k":[{"t":0,"s":[20,50,0],"i":{"x":[1],"y":[1]},"o":{"x":[0],"y":[0]}},{"t":60,"s":[80,50,0]}]},
      "a":{"a":0,"k":[0,0,0]},"s":{"a":0,"k":[100,100,100]}},"ao":0,
      "shapes":[{"ty":"rc","d":1,"s":{"a":0,"k":[30,30]},"p":{"a":0,"k":[0,0]},"r":{"a":0,"k":0},"nm":"r"},
      {"ty":"fl","c":{"a":0,"k":[1,0,0,1]},"o":{"a":0,"k":100},"r":1,"nm":"f"}],"ip":0,"op":60,"st":0,"bm":0}]}"#;

    #[test]
    fn renders_animated_frames() {
        assert!(sniff(SLIDE.as_bytes()));
        let f = render(SLIDE.as_bytes()).unwrap();
        // 60 fps capped to 30: 30 frames of ~33 ms.
        assert_eq!(f.len(), 30);
        assert_eq!(f[0].1, Delay::from_numer_denom_ms(33, 1));
        let red_x = |img: &RgbaImage| (0..img.width()).find(|&x| img.get_pixel(x, img.height() / 2)[0] > 200).unwrap();
        assert!(red_x(&f[0].0) < red_x(&f[29].0), "square moves right");
    }

    #[test]
    fn rejects_garbage() {
        assert!(!sniff(b"\x89PNG"));
        assert!(render(b"{\"fr\":0,\"op\":1}").is_err());
        assert!(render(b"not json").is_err());
    }
}

#[cfg(test)]
mod real {
    /// `CORVID_LOTTIE=<sticker.json> cargo test -- --ignored lottie_file`
    #[test]
    #[ignore]
    fn lottie_file() {
        let p = std::env::var("CORVID_LOTTIE").expect("CORVID_LOTTIE");
        let bytes = std::fs::read(p).unwrap();
        let t = std::time::Instant::now();
        let l = crate::images::decode(&bytes).unwrap();
        let n = l.anim.as_ref().map_or(1, |a| a.frames.len());
        eprintln!("{}x{}, {n} frames, decoded in {:?}", l.width, l.height, t.elapsed());
        assert!(n > 10);
    }
}
