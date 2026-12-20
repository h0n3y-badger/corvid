//! Image loading: Discord CDN / media proxy only, sized variants, memory LRU
//! of decoded frames + a disk cache of the fetched bytes
//! (`$XDG_CACHE_HOME/corvid/native-images`, 0700/0600). Decoding runs on the
//! background executor.
//!
//! Animated GIF/WebP/APNG are split into one single-frame `RenderImage` per
//! frame and animated here, not by GPUI's `img` (which only animates
//! elements with an id and then redraws the window every vsync): `frame()`
//! picks the frame for "now" on a shared clock and arms one redraw at the
//! next frame change, so only the frame rate the visible images need is
//! drawn and nothing runs when none is visible (or the window is unfocused).
//!
//! In demo mode nothing is fetched: images are synthesized from the URL so
//! the UI can be exercised without any network.
// SPDX-License-Identifier: MIT

use gpui::{App, AppContext, Context, Entity, RenderImage, SharedString};
use image::{Frame, ImageBuffer, Rgba};
use smallvec::SmallVec;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Decoded-image memory budget.
const MEMORY_BUDGET: usize = 160 * 1024 * 1024;
/// Largest download accepted.
const MAX_BYTES: u64 = 40 * 1024 * 1024;
/// Animated images: cap decoded frames so one huge GIF can't eat the budget.
const MAX_FRAMES: usize = 400;
const MAX_ANIM_BYTES: usize = 96 * 1024 * 1024;
const WORKERS: usize = 6;
pub const CHROME_UA: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/156.0.0.0 Safari/537.36";

#[derive(Clone)]
pub struct Loaded {
    /// The picture (first frame of an animated image).
    pub image: Arc<RenderImage>,
    /// Animated images: every frame. Draw with `Images::frame`.
    pub anim: Option<Arc<Anim>>,
    pub width: u32,
    pub height: u32,
}

/// Frames of an animated image plus their cumulative end times.
pub struct Anim {
    pub frames: Vec<Arc<RenderImage>>,
    /// End of frame i, ms from the loop start (strictly increasing).
    pub ends: Vec<u64>,
}

impl Anim {
    pub fn total_ms(&self) -> u64 {
        self.ends.last().copied().unwrap_or(1).max(1)
    }

    /// (frame index, ms until it changes) at `t` ms on the loop clock.
    pub fn at(&self, t: u64) -> (usize, u64) {
        let t = t % self.total_ms();
        let i = self.ends.partition_point(|&e| e <= t).min(self.frames.len() - 1);
        (i, self.ends[i].saturating_sub(t).max(1))
    }
}

/// Browsers' rule: GIF delays under 20 ms play at 100 ms.
fn frame_delay_ms(d: image::Delay) -> u64 {
    let (n, den) = d.numer_denom_ms();
    let ms = if den == 0 { 0 } else { (n / den) as u64 };
    if ms < 20 { 100 } else { ms.min(60_000) }
}

/// Fastest animation redraw (~60 fps).
const MIN_ANIM_INTERVAL: Duration = Duration::from_millis(16);

enum Slot {
    Loading,
    Ready(Loaded, usize),
    Failed,
}

struct Entry {
    slot: Slot,
    last_used: Cell<u64>,
}

pub struct Images {
    entries: HashMap<SharedString, Entry>,
    tick: Cell<u64>,
    bytes: usize,
    tx: async_channel::Sender<SharedString>,
    queued: RefCell<HashSet<SharedString>>,
    pub offline: bool,
    /// Shared HTTP agent (proxy-aware; None = no usable route). Used for
    /// attachment downloads too.
    pub agent: Arc<Option<ureq::Agent>>,
    /// corvid's proxy setting (the inline media player routes through it).
    pub proxy: String,
    /// Animation clock origin.
    epoch: Instant,
    /// Earliest frame change among animated images drawn since the last tick.
    anim_deadline: Cell<Option<Instant>>,
    anim_armed: Cell<bool>,
    anim_tx: async_channel::Sender<()>,
}

/// Is this a URL we may fetch? https on Discord's CDN / media proxy and the
/// embed image proxy only.
pub fn allowed(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else { return false };
    if u.scheme() != "https" || u.port().is_some() || !u.username().is_empty() {
        return false;
    }
    let Some(url::Host::Domain(h)) = u.host() else { return false };
    let h = h.to_ascii_lowercase();
    matches!(h.as_str(), "cdn.discordapp.com" | "media.discordapp.net" | "cdn.discord.com" | "media.discord.com")
        || (h.starts_with("images-ext-") && h.ends_with(".discordapp.net") && !h[11..h.len() - 15].contains('.'))
}

/// A media proxy URL resized to fit `w`×`h` device pixels (Discord's
/// `?width=&height=`). Animated GIFs keep their format; everything else asks
/// for WebP. Non-proxy URLs are returned unchanged.
pub fn sized(url: &str, w: u32, h: u32) -> String {
    let Ok(mut u) = url::Url::parse(url) else { return url.to_owned() };
    let host = u.host_str().unwrap_or("").to_owned();
    if host != "media.discordapp.net" && !host.starts_with("images-ext-") {
        return url.to_owned();
    }
    let is_gif = u.path().to_ascii_lowercase().ends_with(".gif");
    let keep: Vec<(String, String)> = u
        .query_pairs()
        .filter(|(k, _)| !matches!(k.as_ref(), "width" | "height" | "format" | "quality"))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    {
        let mut q = u.query_pairs_mut();
        q.clear();
        for (k, v) in &keep {
            q.append_pair(k, v);
        }
        if !is_gif {
            q.append_pair("format", "webp");
        }
        q.append_pair("width", &w.max(1).to_string());
        q.append_pair("height", &h.max(1).to_string());
    }
    u.to_string()
}

/// Fit (w, h) into (max_w, max_h) keeping aspect, never upscaling.
pub fn fit(w: u32, h: u32, max_w: f32, max_h: f32) -> (f32, f32) {
    if w == 0 || h == 0 {
        return (max_w.min(240.), max_h.min(160.));
    }
    let (w, h) = (w as f32, h as f32);
    let s = (max_w / w).min(max_h / h).min(1.0);
    ((w * s).round().max(1.), (h * s).round().max(1.))
}

impl Images {
    pub fn new(offline: bool, proxy: String, cx: &mut Context<Self>) -> Self {
        let (tx, rx) = async_channel::unbounded::<SharedString>();
        let dir = cache_dir();
        if !offline {
            prepare_dir(&dir);
        }
        // Offline (sandbox): no HTTP agent at all, so nothing can be fetched.
        let agent = Arc::new(if offline { None } else { make_agent(&proxy) });
        // One redraw per armed deadline (see `frame`).
        let (anim_tx, anim_rx) = async_channel::bounded::<()>(1);
        cx.spawn(async move |this, cx| {
            while anim_rx.recv().await.is_ok() {
                let Ok(d) = this.update(cx, |this, _| this.anim_deadline.get()) else { break };
                let now = Instant::now();
                if let Some(d) = d
                    && d > now
                {
                    cx.background_executor().timer(d - now).await;
                }
                if this
                    .update(cx, |this, cx| {
                        this.anim_deadline.set(None);
                        this.anim_armed.set(false);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        for _ in 0..WORKERS {
            let rx = rx.clone();
            let dir = dir.clone();
            let agent = agent.clone();
            cx.spawn(async move |this, cx| {
                while let Ok(url) = rx.recv().await {
                    let u = url.clone();
                    let dir = dir.clone();
                    let agent = agent.clone();
                    let res = cx
                        .background_spawn(async move {
                            if offline { crate::sandbox::blobs::get(&u).map_or_else(|| synth(&u), |b| decode(&b)) } else { fetch_decode(&agent, &dir, &u) }
                        })
                        .await;
                    if this.update(cx, |this, cx| this.finish(url, res, cx)).is_err() {
                        break;
                    }
                }
            })
            .detach();
        }
        Images {
            entries: HashMap::new(),
            tick: Cell::new(0),
            bytes: 0,
            tx,
            queued: RefCell::new(HashSet::new()),
            offline,
            agent,
            proxy,
            epoch: Instant::now(),
            anim_deadline: Cell::new(None),
            anim_armed: Cell::new(false),
            anim_tx,
        }
    }

    /// The frame of `l` to draw now. Animated images advance only when
    /// `animate` (autoplay on and window focused, or hovered); drawing one
    /// arms a single redraw (this entity notifies) for its next frame.
    pub fn frame(&self, l: &Loaded, animate: bool) -> Arc<RenderImage> {
        let Some(a) = l.anim.as_ref().filter(|a| a.frames.len() > 1) else { return l.image.clone() };
        if !animate {
            return l.image.clone();
        }
        let now = Instant::now();
        let t = now.duration_since(self.epoch).as_millis() as u64;
        let (i, left) = a.at(t);
        let next = now + Duration::from_millis(left).max(MIN_ANIM_INTERVAL);
        if self.anim_deadline.get().is_none_or(|d| next < d) {
            self.anim_deadline.set(Some(next));
        }
        if !self.anim_armed.replace(true) {
            let _ = self.anim_tx.try_send(());
        }
        a.frames[i].clone()
    }

    /// Is a redraw armed for animation (tests).
    #[cfg(test)]
    pub fn anim_pending(&self) -> bool {
        self.anim_armed.get()
    }

    /// The image if it is ready; otherwise queue it (once) and return None.
    /// Callable from render (`images.read(cx).get(..)`).
    pub fn get(&self, url: &str) -> Option<Loaded> {
        let t = self.tick.get() + 1;
        self.tick.set(t);
        if let Some(e) = self.entries.get(url) {
            e.last_used.set(t);
            return match &e.slot {
                Slot::Ready(l, _) => Some(l.clone()),
                _ => None,
            };
        }
        if !self.offline && !allowed(url) {
            return None;
        }
        let key = SharedString::from(url.to_owned());
        if self.queued.borrow_mut().insert(key.clone()) {
            let _ = self.tx.try_send(key);
        }
        None
    }

    pub fn failed(&self, url: &str) -> bool {
        matches!(self.entries.get(url).map(|e| &e.slot), Some(Slot::Failed))
    }

    fn finish(&mut self, url: SharedString, res: Result<Loaded, String>, cx: &mut Context<Self>) {
        self.queued.borrow_mut().remove(&url);
        let t = self.tick.get();
        let slot = match res {
            Ok(l) => {
                let n = approx_bytes(&l);
                self.bytes += n;
                Slot::Ready(l, n)
            }
            Err(e) => {
                log::debug!("image {url}: {e}");
                Slot::Failed
            }
        };
        self.entries.insert(url, Entry { slot, last_used: Cell::new(t) });
        self.evict(cx);
        cx.notify();
    }

    fn evict(&mut self, cx: &mut App) {
        if self.bytes <= MEMORY_BUDGET {
            return;
        }
        let mut order: Vec<(u64, SharedString)> = self
            .entries
            .iter()
            .filter(|(_, e)| matches!(e.slot, Slot::Ready(..)))
            .map(|(k, e)| (e.last_used.get(), k.clone()))
            .collect();
        order.sort();
        let target = MEMORY_BUDGET * 3 / 4;
        for (_, k) in order {
            if self.bytes <= target {
                break;
            }
            if let Some(Entry { slot: Slot::Ready(l, n), .. }) = self.entries.remove(&k) {
                self.bytes -= n;
                match l.anim {
                    Some(a) => {
                        for f in &a.frames {
                            cx.drop_image(f.clone(), None);
                        }
                    }
                    None => cx.drop_image(l.image, None),
                }
            }
        }
    }

    pub fn memory_bytes(&self) -> usize {
        self.bytes
    }
}

fn approx_bytes(l: &Loaded) -> usize {
    let frames = l.anim.as_ref().map(|a| a.frames.len()).unwrap_or(1);
    (l.width as usize * l.height as usize * 4) * frames
}

fn cache_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("corvid").join("native-images")
}

fn prepare_dir(dir: &PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    // Keep the disk cache bounded (512 MiB): drop the oldest files.
    let dir = dir.clone();
    std::thread::spawn(move || {
        let Ok(rd) = std::fs::read_dir(&dir) else { return };
        let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = rd
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let m = e.metadata().ok()?;
                Some((m.accessed().or_else(|_| m.modified()).ok()?, m.len(), e.path()))
            })
            .collect();
        let mut total: u64 = files.iter().map(|f| f.1).sum();
        files.sort();
        for (_, len, p) in files {
            if total <= 512 * 1024 * 1024 {
                break;
            }
            if std::fs::remove_file(&p).is_ok() {
                total -= len;
            }
        }
    });
}

fn make_agent(proxy: &str) -> Option<ureq::Agent> {
    let mut cfg = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(25)))
        .user_agent(CHROME_UA)
        .https_only(true)
        .max_redirects(0)
        .http_status_as_error(false);
    let proxy = proxy.trim();
    if !proxy.is_empty() {
        let (scheme, rest) = proxy.split_once("://").unwrap_or(("http", proxy));
        let scheme = match scheme.to_ascii_lowercase().as_str() {
            "http" => "http",
            "https" => "https",
            "socks" | "socks5" | "socks5h" => "socks5h",
            "socks4" | "socks4a" => "socks4a",
            _ => "",
        };
        match ureq::Proxy::new(&format!("{scheme}://{rest}")) {
            Ok(p) if !scheme.is_empty() => cfg = cfg.proxy(Some(p)),
            // A proxy is configured but unusable: fetch nothing rather than
            // going around it.
            _ => {
                log::warn!("images: proxy {proxy} unusable; images disabled");
                return None;
            }
        }
    }
    Some(cfg.build().new_agent())
}

fn cache_key(url: &str) -> String {
    use sha2::Digest;
    let d = sha2::Sha256::digest(url.as_bytes());
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn fetch_decode(agent: &Option<ureq::Agent>, dir: &PathBuf, url: &str) -> Result<Loaded, String> {
    let path = dir.join(cache_key(url));
    let bytes = match std::fs::read(&path) {
        Ok(b) if !b.is_empty() => b,
        _ => {
            let agent = agent.as_ref().ok_or("no network route")?;
            let b = fetch(agent, url)?;
            write_private(&path, &b);
            b
        }
    };
    decode(&bytes)
}

fn fetch(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, String> {
    let mut u = url.to_owned();
    for _ in 0..3 {
        if !allowed(&u) {
            return Err(format!("refusing {u}"));
        }
        let resp = agent.get(&u).call().map_err(|e| e.to_string())?;
        let status = resp.status();
        if status.is_redirection() {
            let loc = resp.headers().get("location").and_then(|v| v.to_str().ok()).ok_or("bad redirect")?;
            let base = url::Url::parse(&u).map_err(|e| e.to_string())?;
            u = base.join(loc).map_err(|e| e.to_string())?.to_string();
            continue;
        }
        if !status.is_success() {
            return Err(format!("HTTP {status}"));
        }
        let mut body = Vec::new();
        resp.into_body().into_reader().take(MAX_BYTES + 1).read_to_end(&mut body).map_err(|e| e.to_string())?;
        if body.len() as u64 > MAX_BYTES {
            return Err("too large".into());
        }
        return Ok(body);
    }
    Err("too many redirects".into())
}

fn write_private(path: &PathBuf, bytes: &[u8]) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let ok = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(bytes))
        .is_ok();
    if ok {
        let _ = std::fs::rename(&tmp, path);
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn to_bgra(mut buf: ImageBuffer<Rgba<u8>, Vec<u8>>) -> ImageBuffer<Rgba<u8>, Vec<u8>> {
    for p in buf.chunks_exact_mut(4) {
        p.swap(0, 2);
    }
    buf
}

/// Decode bytes into BGRA frames (GPUI's RenderImage format).
pub fn decode(bytes: &[u8]) -> Result<Loaded, String> {
    use image::{AnimationDecoder, ImageFormat};
    use std::io::Cursor;
    if crate::lottie::sniff(bytes) {
        let frames = crate::lottie::frames(bytes, to_bgra)?;
        return Ok(from_frames(frames));
    }
    let format = image::guess_format(bytes).map_err(|e| e.to_string())?;
    let mut frames: SmallVec<[Frame; 1]> = SmallVec::new();
    let collect = |iter: image::Frames, frames: &mut SmallVec<[Frame; 1]>| {
        let mut total = 0usize;
        for f in iter.take(MAX_FRAMES) {
            let Ok(f) = f else { continue };
            let (l, t, d) = (f.left(), f.top(), f.delay());
            let buf = to_bgra(f.into_buffer());
            total += buf.len();
            frames.push(Frame::from_parts(buf, l, t, d));
            if total > MAX_ANIM_BYTES {
                break;
            }
        }
    };
    match format {
        ImageFormat::Gif => {
            let d = image::codecs::gif::GifDecoder::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
            collect(d.into_frames(), &mut frames);
        }
        ImageFormat::WebP => {
            let mut d = image::codecs::webp::WebPDecoder::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
            if d.has_animation() {
                let _ = d.set_background_color(Rgba([0, 0, 0, 0]));
                collect(d.into_frames(), &mut frames);
            } else {
                let img = image::DynamicImage::from_decoder(d).map_err(|e| e.to_string())?;
                frames.push(Frame::new(to_bgra(img.into_rgba8())));
            }
        }
        ImageFormat::Png => {
            // Animated PNG (APNG stickers) → frames; plain PNG → one.
            let d = image::codecs::png::PngDecoder::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
            if d.is_apng().unwrap_or(false) {
                let a = d.apng().map_err(|e| e.to_string())?;
                collect(a.into_frames(), &mut frames);
            }
            if frames.is_empty() {
                let img = image::load_from_memory_with_format(bytes, ImageFormat::Png).map_err(|e| e.to_string())?;
                frames.push(Frame::new(to_bgra(img.into_rgba8())));
            }
        }
        f => {
            let img = image::load_from_memory_with_format(bytes, f).map_err(|e| e.to_string())?;
            frames.push(Frame::new(to_bgra(img.into_rgba8())));
        }
    }
    if frames.is_empty() {
        return Err("no frames".into());
    }
    Ok(from_frames(frames))
}

fn from_frames(frames: SmallVec<[Frame; 1]>) -> Loaded {
    let (width, height) = frames[0].buffer().dimensions();
    if frames.len() == 1 {
        return Loaded { image: Arc::new(RenderImage::new(frames)), anim: None, width, height };
    }
    let mut ends = Vec::with_capacity(frames.len());
    let mut t = 0u64;
    let mut out = Vec::with_capacity(frames.len());
    for f in frames {
        t += frame_delay_ms(f.delay());
        ends.push(t);
        out.push(Arc::new(RenderImage::new(SmallVec::from_elem(f, 1))));
    }
    let first = out[0].clone();
    Loaded { image: first, anim: Some(Arc::new(Anim { frames: out, ends })), width, height }
}

/// Demo mode: a deterministic picture for any URL, sized from its
/// `width/height/size` query (default 128). `.gif` URLs animate.
pub fn synth(url: &str) -> Result<Loaded, String> {
    let u = url::Url::parse(url).map_err(|e| e.to_string())?;
    let q: HashMap<String, String> = u.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    let num = |k: &str| q.get(k).and_then(|v| v.parse::<u32>().ok());
    let size = num("size").unwrap_or(128).clamp(16, 1024);
    let w = num("width").unwrap_or(size).clamp(16, 2048);
    let h = num("height").unwrap_or(size).clamp(16, 2048);
    let seed = url.bytes().fold(0xcbf29ce484222325u64, |a, b| (a ^ b as u64).wrapping_mul(0x100000001b3));
    let path = u.path();
    let round = path.contains("avatars") || path.contains("icons") || path.contains("emojis");
    let frames_n = if path.ends_with(".gif") { 12 } else { 1 };
    // Catppuccin accents.
    const C: [[u8; 3]; 8] = [
        [0xcb, 0xa6, 0xf7],
        [0x89, 0xb4, 0xfa],
        [0xa6, 0xe3, 0xa1],
        [0xf9, 0xe2, 0xaf],
        [0xfa, 0xb3, 0x87],
        [0xf3, 0x8b, 0xa8],
        [0x94, 0xe2, 0xd5],
        [0xf5, 0xc2, 0xe7],
    ];
    let a = C[(seed % 8) as usize];
    let b = C[((seed >> 8) % 8) as usize];
    let mut frames: SmallVec<[Frame; 1]> = SmallVec::new();
    for f in 0..frames_n {
        let phase = f as f32 / frames_n as f32;
        let img = ImageBuffer::from_fn(w, h, |x, y| {
            let fx = x as f32 / w as f32;
            let fy = y as f32 / h as f32;
            let t = ((fx + fy) / 2. + phase).fract();
            let mix = |i: usize| (a[i] as f32 * (1. - t) + b[i] as f32 * t) as u8;
            let mut px = [mix(2), mix(1), mix(0), 255]; // BGRA
            if round {
                let (dx, dy) = (fx - 0.5, fy - 0.5);
                if dx * dx + dy * dy > 0.25 {
                    px[3] = 0;
                }
                // a simple "face" so avatars read as avatars
                let eye = |cx: f32| ((fx - cx).powi(2) + (fy - 0.4).powi(2)) < 0.004;
                if eye(0.37) || eye(0.63) || ((fy - 0.62).abs() < 0.03 && (fx - 0.5).abs() < 0.15) {
                    px = [0x2e, 0x1e, 0x1e, px[3]];
                }
            } else {
                // a few stripes for media
                if ((fx * 6. + fy * 3. + phase * 6.) as u32) % 2 == 0 {
                    for c in px.iter_mut().take(3) {
                        *c = (*c as f32 * 0.85) as u8;
                    }
                }
            }
            Rgba(px)
        });
        let delay = image::Delay::from_numer_denom_ms(80, 1);
        frames.push(Frame::from_parts(img, 0, 0, delay));
    }
    Ok(from_frames(frames))
}

/// Shared handle used by views.
pub type ImagesHandle = Entity<Images>;

pub fn create(offline: bool, proxy: String, cx: &mut App) -> ImagesHandle {
    cx.new(|cx| Images::new(offline, proxy, cx))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn allowlist() {
        assert!(allowed("https://cdn.discordapp.com/avatars/1/a.webp?size=64"));
        assert!(allowed("https://media.discordapp.net/attachments/1/2/x.png"));
        assert!(allowed("https://images-ext-1.discordapp.net/external/abc/https/x.png"));
        assert!(!allowed("http://cdn.discordapp.com/x.png"));
        assert!(!allowed("https://evil.com/x.png"));
        assert!(!allowed("https://cdn.discordapp.com.evil.com/x.png"));
        assert!(!allowed("https://images-ext-1.evil.discordapp.net/x.png"));
        assert!(!allowed("https://cdn.discordapp.com:8443/x.png"));
        assert!(!allowed("https://user@cdn.discordapp.com/x.png"));
        assert!(!allowed("file:///etc/passwd"));
    }
    #[test]
    fn sizing() {
        let s = sized("https://media.discordapp.net/attachments/1/2/x.png?ex=1&width=10", 400, 300);
        assert!(s.contains("ex=1") && s.contains("format=webp") && s.contains("width=400") && s.contains("height=300"));
        assert!(!s.contains("width=10&"));
        let g = sized("https://media.discordapp.net/attachments/1/2/x.gif", 100, 100);
        assert!(!g.contains("format=webp"));
        let c = "https://cdn.discordapp.com/avatars/1/a.webp?size=64";
        assert_eq!(sized(c, 1, 1), c);
        assert_eq!(fit(1100, 700, 550., 350.), (550., 350.));
        assert_eq!(fit(100, 50, 550., 350.), (100., 50.));
    }
    #[test]
    fn synth_and_decode() {
        let l = synth("https://cdn.discordapp.com/avatars/1/a_x.gif?size=64").unwrap();
        assert!(l.anim.is_some());
        assert_eq!(l.width, 64);
        let l = synth("https://media.discordapp.net/attachments/1/2/x.png?width=300&height=200").unwrap();
        assert!(l.anim.is_none());
        assert_eq!((l.width, l.height), (300, 200));
        // PNG round trip through the real decoder.
        let img = image::RgbaImage::from_pixel(3, 2, Rgba([10, 20, 30, 255]));
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        let d = decode(&png).unwrap();
        assert_eq!((d.width, d.height), (3, 2));
        assert_eq!(&d.image.as_bytes(0).unwrap()[..4], &[30, 20, 10, 255]);
        assert!(d.anim.is_none());
    }

    /// A real animated GIF decodes into per-frame images with browser-style
    /// delays, and the frame clock walks through them.
    #[test]
    fn animated_gif_frames_and_clock() {
        use image::codecs::gif::{GifEncoder, Repeat};
        let mut gif = Vec::new();
        {
            let mut enc = GifEncoder::new(&mut gif);
            enc.set_repeat(Repeat::Infinite).unwrap();
            for (i, ms) in [(0u8, 50u32), (1, 0), (2, 200)] {
                let img = image::RgbaImage::from_pixel(4, 4, Rgba([i * 100, 0, 0, 255]));
                enc.encode_frame(Frame::from_parts(img, 0, 0, image::Delay::from_numer_denom_ms(ms, 1))).unwrap();
            }
        }
        let l = decode(&gif).unwrap();
        let a = l.anim.as_ref().expect("animated");
        assert_eq!(a.frames.len(), 3);
        // 50 ms, 0 ms → 100 ms (browser rule), 200 ms.
        assert_eq!(a.ends, vec![50, 150, 350]);
        assert_eq!(a.at(0), (0, 50));
        assert_eq!(a.at(60), (1, 90));
        assert_eq!(a.at(349), (2, 1));
        assert_eq!(a.at(350), (0, 50), "loops");
        assert!(Arc::ptr_eq(&l.image, &a.frames[0]));
        assert!(l.anim.is_some());
        // Each frame is a single-frame image (drawn without GPUI's own animation).
        assert!(a.frames.iter().all(|f| f.frame_count() == 1));
    }

    /// APNG stickers animate: an APNG made by ffmpeg decodes into frames.
    #[test]
    fn apng_is_animated() {
        let dir = std::env::temp_dir().join(format!("corvid-apng-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("a.png");
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=duration=0.4:size=16x16:rate=10", "-plays", "0", "-f", "apng"])
            .arg(&out)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("ffmpeg unavailable; skipping");
            return;
        }
        let l = decode(&std::fs::read(&out).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let a = l.anim.expect("APNG decodes as animated");
        assert!(a.frames.len() >= 3, "{} frames", a.frames.len());
    }
}

/// Save a CDN attachment to the downloads folder (XDG_DOWNLOAD_DIR or
/// ~/Downloads). Never overwrites: "name (1).ext" etc. Blocking.
pub fn download(agent: &Option<ureq::Agent>, url: &str, filename: &str) -> Result<PathBuf, String> {
    use std::io::Write;
    let agent = agent.as_ref().ok_or("no network route (proxy unusable?)")?;
    let mut u = url.to_owned();
    let resp = loop {
        if !allowed(&u) {
            return Err("not a Discord CDN URL".into());
        }
        let resp = agent.get(&u).call().map_err(|e| e.to_string())?;
        if resp.status().is_redirection() {
            let loc = resp.headers().get("location").and_then(|v| v.to_str().ok()).ok_or("bad redirect")?;
            let next = url::Url::parse(&u).map_err(|e| e.to_string())?.join(loc).map_err(|e| e.to_string())?.to_string();
            if next == u {
                return Err("redirect loop".into());
            }
            u = next;
            continue;
        }
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        break resp;
    };
    let dir = downloads_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let target = unique_path(&dir, &sanitize_filename(filename));
    let part = target.with_extension("corvid-part");
    let mut f = std::fs::File::create(&part).map_err(|e| e.to_string())?;
    let mut r = resp.into_body().into_with_config().limit(8 << 30).reader();
    let res = std::io::copy(&mut r, &mut f).and_then(|_| f.flush());
    if let Err(e) = res {
        let _ = std::fs::remove_file(&part);
        return Err(e.to_string());
    }
    std::fs::rename(&part, &target).map_err(|e| e.to_string())?;
    Ok(target)
}

fn downloads_dir() -> PathBuf {
    if let Ok(d) = std::env::var("XDG_DOWNLOAD_DIR")
        && !d.is_empty()
    {
        return PathBuf::from(d);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join("Downloads")
}

/// No path separators, no leading dots, no control characters.
pub fn sanitize_filename(name: &str) -> String {
    let s: String = name.chars().map(|c| if c == '/' || c == '\\' || c.is_control() { '_' } else { c }).collect();
    let s = s.trim_start_matches('.').trim();
    if s.is_empty() { "download".into() } else { s.chars().take(200).collect() }
}

fn unique_path(dir: &std::path::Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    if !p.exists() {
        return p;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    (1..10_000).map(|n| dir.join(format!("{stem} ({n}){ext}"))).find(|p| !p.exists()).unwrap_or(p)
}

#[cfg(test)]
mod download_tests {
    #[test]
    fn filenames_are_sanitized() {
        assert_eq!(super::sanitize_filename("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(super::sanitize_filename(".bashrc"), "bashrc");
        assert_eq!(super::sanitize_filename(""), "download");
        assert_eq!(super::sanitize_filename("a/b.png"), "a_b.png");
    }
}
