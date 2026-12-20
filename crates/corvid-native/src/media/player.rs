//! One inline player: a libmpv core + software render context on its own
//! worker thread. The UI never calls into mpv: it writes commands into the
//! shared state and the worker applies them, renders frames (BGRA, at the
//! requested display size) into `Arc<RenderImage>`s and pings the UI.
//!
//! Dropping a `Player` signals the worker, which tears mpv down on its own
//! thread (no UI stall).
// SPDX-License-Identifier: MIT

use super::mpv::{self, Lib};
use super::{Opts, PlayState, Playback, ProxyMode, Source};
use gpui::RenderImage;
use image::{Frame, ImageBuffer};
use parking_lot::{Condvar, Mutex};
use smallvec::SmallVec;
use std::ffi::{c_void, CStr};
use std::sync::Arc;

#[derive(Debug)]
enum Cmd {
    Pause(bool),
    Seek(f64),
    Volume(f64),
    Mute(bool),
    Speed(f64),
}

#[derive(Default)]
struct Sig {
    events: bool,
    update: bool,
    redraw: bool,
    quit: bool,
    cmds: Vec<Cmd>,
}

impl Sig {
    fn any(&self) -> bool {
        self.events || self.update || self.redraw || self.quit || !self.cmds.is_empty()
    }
}

struct Shared {
    state: Mutex<PlayState>,
    frame: Mutex<Option<Arc<RenderImage>>>,
    size: Mutex<(u32, u32)>,
    sig: Mutex<Sig>,
    cv: Condvar,
    wake: async_channel::Sender<()>,
}

impl Shared {
    fn signal(&self, f: impl FnOnce(&mut Sig)) {
        let mut g = self.sig.lock();
        f(&mut g);
        self.cv.notify_one();
    }
}

pub struct Player {
    shared: Arc<Shared>,
}

unsafe extern "C" fn on_wakeup(p: *mut c_void) {
    let s = unsafe { &*(p as *const Shared) };
    s.signal(|g| g.events = true);
}

unsafe extern "C" fn on_update(p: *mut c_void) {
    let s = unsafe { &*(p as *const Shared) };
    s.signal(|g| g.update = true);
}

impl Player {
    /// Starts the worker; mpv is created on it. Errors show up in
    /// `state().error`.
    pub fn open(src: Source, opts: Opts, wake: async_channel::Sender<()>) -> Result<Player, String> {
        let lib = mpv::lib().ok_or("libmpv unavailable")?;
        // Direct sources load as-is; external pages are resolved on the
        // worker (yt-dlp takes a second or two).
        let target = match src.external_page() {
            Some(p) => Target::External(p.clone()),
            None => Target::Direct(src.mpv_target().ok_or("source not allowed")?),
        };
        if let ProxyMode::Unsupported(p) = &opts.proxy {
            return Err(format!("proxy {p} can't be used for inline media"));
        }
        let shared = Arc::new(Shared {
            state: Mutex::new(PlayState { paused: opts.paused, volume: opts.volume, muted: opts.muted, speed: 1.0, ..Default::default() }),
            frame: Mutex::new(None),
            size: Mutex::new(opts.size),
            sig: Mutex::new(Sig::default()),
            cv: Condvar::new(),
            wake,
        });
        let s2 = shared.clone();
        std::thread::Builder::new()
            .name("corvid-mpv".into())
            .spawn(move || worker(lib, s2, target, opts))
            .map_err(|e| e.to_string())?;
        Ok(Player { shared })
    }
}

impl Playback for Player {
    fn state(&self) -> PlayState {
        self.shared.state.lock().clone()
    }
    fn frame(&self) -> Option<Arc<RenderImage>> {
        self.shared.frame.lock().clone()
    }
    fn set_paused(&self, p: bool) {
        {
            let mut st = self.shared.state.lock();
            st.paused = p;
            if !p && st.eof {
                // Replay from the start, like Discord's player.
                st.eof = false;
                st.pos = 0.;
                self.shared.signal(|g| g.cmds.push(Cmd::Seek(0.)));
            }
        }
        self.shared.signal(|g| g.cmds.push(Cmd::Pause(p)));
    }
    fn seek(&self, secs: f64) {
        {
            let mut st = self.shared.state.lock();
            st.pos = secs.max(0.);
            st.eof = false;
        }
        self.shared.signal(|g| g.cmds.push(Cmd::Seek(secs.max(0.))));
    }
    fn set_volume(&self, v: f64) {
        let v = v.clamp(0., 100.);
        self.shared.state.lock().volume = v;
        self.shared.signal(|g| g.cmds.push(Cmd::Volume(v)));
    }
    fn set_muted(&self, m: bool) {
        self.shared.state.lock().muted = m;
        self.shared.signal(|g| g.cmds.push(Cmd::Mute(m)));
    }
    fn set_speed(&self, s: f64) {
        self.shared.state.lock().speed = s;
        self.shared.signal(|g| g.cmds.push(Cmd::Speed(s)));
    }
    fn resize(&self, w: u32, h: u32) {
        let mut sz = self.shared.size.lock();
        if *sz != (w, h) {
            *sz = (w, h);
            drop(sz);
            self.shared.signal(|g| g.redraw = true);
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shared.signal(|g| g.quit = true);
    }
}

/// The CA bundle for TLS verification, if one is installed.
fn ca_file() -> Option<&'static str> {
    ["/etc/ssl/certs/ca-certificates.crt", "/etc/pki/tls/certs/ca-bundle.crt", "/etc/ssl/cert.pem"]
        .into_iter()
        .find(|p| std::path::Path::new(p).is_file())
}

/// Every mpv option we set, in order. Pure, so the hardening is testable.
pub(crate) fn mpv_options(opts: &Opts) -> Vec<(&'static str, String)> {
    let mut o: Vec<(&'static str, String)> = vec![
        // Nothing from the user's mpv setup: no config, scripts, ytdl.
        ("config", "no".into()),
        ("load-scripts", "no".into()),
        ("ytdl", "no".into()),
        ("osc", "no".into()),
        ("terminal", "no".into()),
        ("input-default-bindings", "no".into()),
        ("input-vo-keyboard", "no".into()),
        ("input-cursor", "no".into()),
        ("idle", "yes".into()),
        ("osd-level", "0".into()),
        ("sid", "no".into()),
        ("sub-auto", "no".into()),
        ("audio-file-auto", "no".into()),
        ("cover-art-auto", "no".into()),
        ("audio-display", "no".into()),
        // Network: https on the allowlisted host only (checked before
        // loadfile); ffmpeg may open nothing but https (through an http
        // proxy when one is configured), no playlists / references to
        // other files.
        // No redirects (the allowlist only checks the first URL) and only
        // plain media containers: a DASH/HLS manifest served as ".mp4" would
        // otherwise make ffmpeg fetch arbitrary URLs (SSRF; the CEF build hit
        // exactly this).
        ("stream-lavf-o", "protocol_whitelist=[https,tls,tcp,httpproxy],max_redirects=0".into()),
        (
            "demuxer-lavf-o",
            "protocol_whitelist=[https,tls,tcp,httpproxy],max_redirects=0,format_whitelist=[mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,mp3,ogg,wav,flac,aac,gif]".into(),
        ),
        ("access-references", "no".into()),
        ("load-unsafe-playlists", "no".into()),
        ("tls-verify", "yes".into()),
        ("user-agent", crate::images::CHROME_UA.into()),
        ("network-timeout", "20".into()),
        ("cache", "yes".into()),
        ("demuxer-max-bytes", "48MiB".into()),
        ("demuxer-max-back-bytes", "16MiB".into()),
        ("force-seekable", "yes".into()),
        ("audio-client-name", "corvid".into()),
        // Autoplay gifvs are small and many: a hw decoder costs ~140 MB RSS
        // each (CUDA context) for no CPU win, so they decode in software.
        ("hwdec", if opts.looped { "no" } else { "auto-copy" }.into()),
        ("sws-scaler", "bilinear".into()),
        ("sws-fast", "yes".into()),
        ("keep-open", if opts.looped { "no" } else { "yes" }.into()),
        ("loop-file", if opts.looped { "inf" } else { "no" }.into()),
        ("pause", if opts.paused { "yes" } else { "no" }.into()),
        ("volume", format!("{:.0}", opts.volume.clamp(0., 100.))),
        ("mute", if opts.muted { "yes" } else { "no" }.into()),
    ];
    if let Some(ca) = ca_file() {
        o.push(("tls-ca-file", ca.into()));
    }
    if let ProxyMode::Http(p) = &opts.proxy {
        o.push(("http-proxy", p.clone()));
    }
    if opts.video {
        o.push(("vo", "libmpv".into()));
    } else {
        o.push(("vid", "no".into()));
    }
    if !opts.audio {
        // Muted autoplay: don't even decode or open audio.
        o.push(("aid", "no".into()));
        o.push(("vd-lavc-threads", "2".into()));
    }
    o
}

enum Target {
    Direct(String),
    External(super::ext::Page),
}

fn worker(lib: &'static Lib, shared: Arc<Shared>, target: Target, opts: Opts) {
    let (url, mut audio, ua) = match target {
        Target::Direct(u) => (u, None, None),
        Target::External(p) => match super::ext::resolve(&p, &opts.proxy) {
            Ok(s) => {
                std::thread::sleep(s.delay());
                (s.video, s.audio, s.user_agent)
            }
            Err(e) => {
                fail(&shared, e);
                return;
            }
        },
    };
    mpv::fix_numeric_locale();
    let h = unsafe { (lib.create)() };
    if h.is_null() {
        fail(&shared, "mpv_create failed".into());
        return;
    }
    let mut ok = true;
    for (k, v) in mpv_options(&opts) {
        if let Err(e) = lib.opt(h, k, &v) {
            log::debug!("mpv: {e}");
            // Hardening options must apply; cosmetic ones may be missing
            // on other mpv versions.
            if matches!(k, "config" | "load-scripts" | "ytdl" | "stream-lavf-o" | "demuxer-lavf-o" | "access-references" | "tls-verify" | "http-proxy") {
                fail(&shared, e);
                ok = false;
                break;
            }
        }
    }
    if ok && let Some(ua) = &ua {
        let _ = lib.opt(h, "user-agent", ua);
    }
    let r = if ok { unsafe { (lib.initialize)(h) } } else { -1 };
    if ok && r < 0 {
        fail(&shared, format!("mpv_initialize: {}", lib.err(r)));
    }
    if !ok || r < 0 {
        unsafe { (lib.terminate_destroy)(h) };
        return;
    }
    let sp = Arc::as_ptr(&shared) as *mut c_void;
    unsafe { (lib.set_wakeup_callback)(h, Some(on_wakeup), sp) };
    for (i, (name, fmt)) in [
        ("time-pos", mpv::FORMAT_DOUBLE),
        ("duration", mpv::FORMAT_DOUBLE),
        ("pause", mpv::FORMAT_FLAG),
        ("eof-reached", mpv::FORMAT_FLAG),
        ("paused-for-cache", mpv::FORMAT_FLAG),
        ("seeking", mpv::FORMAT_FLAG),
        ("dwidth", mpv::FORMAT_INT64),
        ("dheight", mpv::FORMAT_INT64),
        ("current-tracks/audio/id", mpv::FORMAT_INT64),
    ]
    .into_iter()
    .enumerate()
    {
        let n = mpv::cstr(name);
        unsafe { (lib.observe_property)(h, i as u64 + 1, n.as_ptr(), fmt) };
    }
    let mut rctx: *mut c_void = std::ptr::null_mut();
    if opts.video {
        let api = mpv::cstr("sw");
        let mut params = [
            mpv::mpv_render_param { kind: mpv::RENDER_PARAM_API_TYPE, data: api.as_ptr() as *mut c_void },
            mpv::mpv_render_param { kind: mpv::RENDER_PARAM_INVALID, data: std::ptr::null_mut() },
        ];
        let r = unsafe { (lib.render_context_create)(&mut rctx, h, params.as_mut_ptr()) };
        if r < 0 {
            fail(&shared, format!("render context: {}", lib.err(r)));
            unsafe {
                (lib.set_wakeup_callback)(h, None, std::ptr::null_mut());
                (lib.terminate_destroy)(h);
            }
            return;
        }
        unsafe { (lib.render_context_set_update_callback)(rctx, Some(on_update), sp) };
    }
    lib.command(h, &["loadfile", &url]);
    drop(url);

    let mut buf = Aligned::default();
    let mut last_pos_pushed = -1.0f64;
    loop {
        let sig = {
            let mut g = shared.sig.lock();
            while !g.any() {
                shared.cv.wait(&mut g);
            }
            std::mem::take(&mut *g)
        };
        if sig.quit {
            break;
        }
        let mut changed = false;
        for c in sig.cmds {
            match c {
                Cmd::Pause(p) => lib.command(h, &["set", "pause", if p { "yes" } else { "no" }]),
                Cmd::Seek(s) => lib.command(h, &["seek", &format!("{s:.3}"), "absolute"]),
                Cmd::Volume(v) => lib.command(h, &["set", "volume", &format!("{v:.0}")]),
                Cmd::Mute(m) => lib.command(h, &["set", "mute", if m { "yes" } else { "no" }]),
                Cmd::Speed(s) => lib.command(h, &["set", "speed", &format!("{s:.2}")]),
            }
        }
        if sig.events && drain_events(lib, h, &shared, &mut last_pos_pushed, &mut audio) {
            changed = true;
        }
        if !rctx.is_null() && (sig.update || sig.redraw) {
            let flags = unsafe { (lib.render_context_update)(rctx) };
            let have = shared.state.lock().frames > 0;
            if flags & mpv::RENDER_UPDATE_FRAME != 0 || (sig.redraw && have) {
                let (w, h) = *shared.size.lock();
                if let Some(img) = render(lib, rctx, w, h, &mut buf) {
                    *shared.frame.lock() = Some(img);
                    shared.state.lock().frames += 1;
                    changed = true;
                }
            }
        }
        if changed {
            let _ = shared.wake.try_send(());
        }
    }
    unsafe {
        if !rctx.is_null() {
            (lib.render_context_set_update_callback)(rctx, None, std::ptr::null_mut());
            (lib.render_context_free)(rctx);
        }
        (lib.set_wakeup_callback)(h, None, std::ptr::null_mut());
        (lib.terminate_destroy)(h);
    }
}

fn fail(shared: &Shared, e: String) {
    log::debug!("inline media: {e}");
    shared.state.lock().error = Some(e);
    let _ = shared.wake.try_send(());
}

/// Apply queued mpv events to the state. True when the UI should redraw
/// (position changes are coalesced to ~5 Hz; frames drive video redraws).
fn drain_events(lib: &Lib, h: *mut c_void, shared: &Shared, last_pos: &mut f64, audio: &mut Option<String>) -> bool {
    let mut changed = false;
    loop {
        let e = unsafe { (lib.wait_event)(h, 0.0) };
        if e.is_null() {
            break;
        }
        let e = unsafe { &*e };
        match e.event_id {
            mpv::EVENT_NONE => break,
            mpv::EVENT_PROPERTY_CHANGE if !e.data.is_null() => {
                let p = unsafe { &*(e.data as *const mpv::mpv_event_property) };
                let name = unsafe { CStr::from_ptr(p.name) }.to_bytes();
                let mut st = shared.state.lock();
                let dbl = || (p.format == mpv::FORMAT_DOUBLE && !p.data.is_null()).then(|| unsafe { *(p.data as *const f64) });
                let flag = || p.format == mpv::FORMAT_FLAG && !p.data.is_null() && unsafe { *(p.data as *const i32) } != 0;
                let int = || (p.format == mpv::FORMAT_INT64 && !p.data.is_null()).then(|| unsafe { *(p.data as *const i64) });
                match name {
                    b"current-tracks/audio/id" => st.has_audio = int().is_some_and(|n| n > 0),
                    b"time-pos" => {
                        if let Some(v) = dbl() {
                            st.pos = v;
                            if (v - *last_pos).abs() >= 0.2 || v < *last_pos {
                                *last_pos = v;
                                changed = true;
                            }
                        }
                    }
                    b"duration" => {
                        st.duration = dbl();
                        changed = true;
                    }
                    b"pause" => {
                        st.paused = flag();
                        changed = true;
                    }
                    b"eof-reached" => {
                        st.eof = flag();
                        changed = true;
                    }
                    b"paused-for-cache" | b"seeking" => {
                        st.buffering = flag();
                        changed = true;
                    }
                    b"dwidth" => st.video_size.0 = int().unwrap_or(0).max(0) as u32,
                    b"dheight" => st.video_size.1 = int().unwrap_or(0).max(0) as u32,
                    _ => {}
                }
            }
            mpv::EVENT_COMMAND_REPLY if e.error < 0 => log::warn!("mpv command failed: {}", lib.err(e.error)),
            mpv::EVENT_FILE_LOADED => {
                // Separate audio track (YouTube): added once the video is in.
                if let Some(a) = audio.take() {
                    lib.command(h, &["audio-add", &a, "select"]);
                }
                shared.state.lock().loaded = true;
                changed = true;
            }
            mpv::EVENT_END_FILE if !e.data.is_null() => {
                let ef = unsafe { &*(e.data as *const mpv::mpv_event_end_file) };
                if ef.reason == mpv::END_FILE_REASON_ERROR {
                    shared.state.lock().error = Some(lib.err(ef.error));
                    changed = true;
                }
            }
            mpv::EVENT_SHUTDOWN => {
                shared.signal(|g| g.quit = true);
                break;
            }
            _ => {}
        }
    }
    changed
}

/// A 64-byte aligned scratch surface (mpv's SIMD paths want it).
#[derive(Default)]
struct Aligned {
    raw: Vec<u8>,
}

impl Aligned {
    fn surface(&mut self, len: usize) -> *mut u8 {
        if self.raw.len() < len + 64 {
            self.raw = vec![0; len + 64];
        }
        let p = self.raw.as_mut_ptr();
        let off = p.align_offset(64);
        unsafe { p.add(off) }
    }
}

/// Render the current frame at w×h into a fresh BGRA RenderImage.
fn render(lib: &Lib, rctx: *mut c_void, w: u32, h: u32, buf: &mut Aligned) -> Option<Arc<RenderImage>> {
    if w == 0 || h == 0 || w > 8192 || h > 8192 {
        return None;
    }
    let stride = (w as usize * 4).div_ceil(64) * 64;
    let surface = buf.surface(stride * h as usize);
    let mut size = [w as i32, h as i32];
    let fmt = mpv::cstr("bgr0");
    let mut stride_v: usize = stride;
    let mut params = [
        mpv::mpv_render_param { kind: mpv::RENDER_PARAM_SW_SIZE, data: size.as_mut_ptr() as *mut c_void },
        mpv::mpv_render_param { kind: mpv::RENDER_PARAM_SW_FORMAT, data: fmt.as_ptr() as *mut c_void },
        mpv::mpv_render_param { kind: mpv::RENDER_PARAM_SW_STRIDE, data: &mut stride_v as *mut usize as *mut c_void },
        mpv::mpv_render_param { kind: mpv::RENDER_PARAM_SW_POINTER, data: surface as *mut c_void },
        mpv::mpv_render_param { kind: mpv::RENDER_PARAM_INVALID, data: std::ptr::null_mut() },
    ];
    let r = unsafe { (lib.render_context_render)(rctx, params.as_mut_ptr()) };
    if r < 0 {
        log::debug!("mpv render: {}", lib.err(r));
        return None;
    }
    // Tight BGRA copy with opaque alpha ("bgr0" leaves byte 3 undefined).
    let row = w as usize * 4;
    let mut out = vec![0u8; row * h as usize];
    let src = unsafe { std::slice::from_raw_parts(surface, stride * h as usize) };
    for (y, dst) in out.chunks_exact_mut(row).enumerate() {
        dst.copy_from_slice(&src[y * stride..y * stride + row]);
        for px in dst.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }
    let img = ImageBuffer::from_raw(w, h, out)?;
    Some(Arc::new(RenderImage::new(SmallVec::from_elem(Frame::new(img), 1))))
}

/// Real playback through libmpv on local files made with ffmpeg (the
/// test-only `Source::file` bypasses the CDN allowlist). Skipped when
/// libmpv or ffmpeg is missing.
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    pub fn media_dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("corvid-media-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// `ffmpeg -f lavfi -i <graph> <extra…> <out>`; None when unavailable.
    pub fn ffgen(dir: &Path, name: &str, graph: &str, extra: &[&str]) -> Option<PathBuf> {
        let out = dir.join(name);
        if out.is_file() {
            return Some(out);
        }
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", graph])
            .args(extra)
            .arg(&out)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        ok.then_some(out)
    }

    pub fn opts(video: bool, size: (u32, u32)) -> Opts {
        Opts { video, audio: !video, looped: video, paused: false, muted: true, volume: 0., size, proxy: ProxyMode::Direct }
    }

    /// Real network: a 19 s public YouTube video, resolved and played muted
    /// with its separate audio track. `cargo test -- --ignored youtube_live`.
    #[test]
    #[ignore]
    fn youtube_live() {
        if mpv::lib().is_none() || !super::super::ext::available() {
            return;
        }
        let (tx, rx) = async_channel::bounded(64);
        std::thread::spawn(move || while rx.recv_blocking().is_ok() {});
        let id = std::env::var("CORVID_YT").unwrap_or_else(|_| "jNQXAC9IVRw".into());
        let src = Source::external(&format!("https://youtu.be/{id}")).unwrap();
        let o = Opts { video: true, audio: true, looped: false, paused: false, muted: true, volume: 0., size: (480, 360), proxy: ProxyMode::Direct };
        let p = Player::open(src, o, tx).unwrap();
        let ok = wait(&p, 45, |s| s.frames > 30 || s.error.is_some());
        let st = p.state();
        eprintln!("frames {}, pos {:.1}s, size {:?}, error {:?}", st.frames, st.pos, st.video_size, st.error);
        assert!(ok && st.error.is_none(), "{:?}", st.error);
        assert!(wait(&p, 10, |s| s.has_audio), "separate audio track not attached");
    }

    fn wait(p: &Player, secs: u64, f: impl Fn(&PlayState) -> bool) -> bool {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(secs) {
            if f(&p.state()) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn size_of(p: &Player) -> Option<(u32, u32)> {
        p.frame().map(|f| {
            let s = f.size(0);
            (s.width.0 as u32, s.height.0 as u32)
        })
    }

    #[test]
    fn plays_local_video_at_display_size_and_pauses() {
        if mpv::lib().is_none() {
            eprintln!("libmpv unavailable; skipping");
            return;
        }
        let dir = media_dir();
        let Some(f) = ffgen(&dir, "clip.mp4", "testsrc2=size=640x360:rate=25:duration=2", &["-c:v", "libx264", "-pix_fmt", "yuv420p"]) else {
            eprintln!("ffmpeg unavailable; skipping");
            return;
        };
        let (tx, rx) = async_channel::bounded(1);
        let p = Player::open(Source::file(&f), opts(true, (160, 90)), tx).unwrap();
        assert!(wait(&p, 15, |s| s.frames >= 5 || s.error.is_some()), "no frames: {:?}", p.state());
        assert_eq!(p.state().error, None);
        assert!(rx.try_recv().is_ok(), "UI was pinged");
        // Frames come at the display size, not the 640×360 source.
        assert_eq!(size_of(&p), Some((160, 90)));
        assert_eq!(p.state().video_size, (640, 360));
        // Opaque BGRA.
        let fr = p.frame().unwrap();
        assert!(fr.as_bytes(0).unwrap().chunks_exact(4).all(|px| px[3] == 255));
        // Resize: the next frames follow.
        p.resize(80, 45);
        let t = Instant::now();
        while size_of(&p) != Some((80, 45)) && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(size_of(&p), Some((80, 45)));
        // Paused: no more frames.
        p.set_paused(true);
        assert!(wait(&p, 5, |s| s.paused));
        std::thread::sleep(Duration::from_millis(300));
        let n = p.state().frames;
        std::thread::sleep(Duration::from_millis(600));
        assert!(p.state().frames <= n + 1, "frames kept coming while paused: {n} → {}", p.state().frames);
        // It loops (gifv): position wraps after the 2 s clip.
        p.set_paused(false);
        let t = Instant::now();
        let mut wrapped = false;
        let mut last = p.state().pos;
        while t.elapsed() < Duration::from_secs(6) {
            let pos = p.state().pos;
            if pos + 0.5 < last {
                wrapped = true;
                break;
            }
            last = pos;
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(wrapped, "loop-file=inf should wrap");
        drop(p);
    }

    #[test]
    fn audio_only_has_duration_seek_speed_and_eof() {
        if mpv::lib().is_none() {
            return;
        }
        let dir = media_dir();
        let Some(f) = ffgen(&dir, "voice.ogg", "sine=frequency=330:duration=1.5", &["-c:a", "libopus"]) else { return };
        let (tx, _rx) = async_channel::bounded(1);
        let p = Player::open(Source::file(&f), opts(false, (0, 0)), tx).unwrap();
        assert!(wait(&p, 10, |s| s.duration.is_some() || s.error.is_some()), "{:?}", p.state());
        let d = p.state().duration.unwrap();
        assert!((d - 1.5).abs() < 0.1, "duration {d}");
        assert!(p.frame().is_none(), "audio-only: no video frames");
        p.set_speed(2.0);
        p.seek(1.0);
        assert!(wait(&p, 10, |s| s.eof), "reaches the end: {:?}", p.state());
        assert_eq!(p.state().speed, 2.0);
        // Play again after the end restarts from 0.
        p.set_paused(false);
        assert!(wait(&p, 5, |s| !s.eof && s.pos < 1.0));
    }

    #[test]
    fn bad_source_reports_an_error() {
        if mpv::lib().is_none() {
            return;
        }
        let (tx, _rx) = async_channel::bounded(1);
        let p = Player::open(Source::file("/nonexistent/corvid.mp4"), opts(true, (64, 64)), tx).unwrap();
        assert!(wait(&p, 10, |s| s.error.is_some()), "{:?}", p.state());
    }

    /// CPU and memory of four 480×270 H.264 gifvs rendered at 400×225 for
    /// 10 s vs. idle. Prints numbers; `--ignored`.
    #[test]
    #[ignore = "perf numbers"]
    fn four_gifvs_cpu() {
        if mpv::lib().is_none() {
            return;
        }
        let dir = media_dir();
        let files: Vec<PathBuf> = (0..4)
            .filter_map(|i| ffgen(&dir, &format!("g{i}.mp4"), &format!("testsrc2=size=480x270:rate=30:duration=6,hue=h={}", i * 90), &["-c:v", "libx264", "-pix_fmt", "yuv420p", "-preset", "veryfast"]))
            .collect();
        assert_eq!(files.len(), 4);
        fn cpu() -> f64 {
            let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
            unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
            ru.ru_utime.tv_sec as f64 + ru.ru_utime.tv_usec as f64 / 1e6 + ru.ru_stime.tv_sec as f64 + ru.ru_stime.tv_usec as f64 / 1e6
        }
        fn rss_kb() -> u64 {
            std::fs::read_to_string("/proc/self/status").ok().and_then(|s| s.lines().find(|l| l.starts_with("VmRSS:")).and_then(|l| l.split_whitespace().nth(1)?.parse().ok())).unwrap_or(0)
        }
        let (c0, r0, t0) = (cpu(), rss_kb(), Instant::now());
        std::thread::sleep(Duration::from_secs(3));
        let idle = (cpu() - c0) / t0.elapsed().as_secs_f64() * 100.;
        let (tx, rx) = async_channel::bounded(1);
        let players: Vec<Player> = files.iter().map(|f| Player::open(Source::file(f), opts(true, (400, 225)), tx.clone()).unwrap()).collect();
        // Drain pings like the UI would.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s2 = stop.clone();
        let drain = std::thread::spawn(move || {
            let mut n = 0u64;
            while !s2.load(std::sync::atomic::Ordering::Relaxed) {
                if rx.try_recv().is_ok() {
                    n += 1;
                }
                std::thread::sleep(Duration::from_millis(4));
            }
            n
        });
        std::thread::sleep(Duration::from_secs(2));
        let (c1, t1) = (cpu(), Instant::now());
        std::thread::sleep(Duration::from_secs(10));
        let busy = (cpu() - c1) / t1.elapsed().as_secs_f64() * 100.;
        let frames: u64 = players.iter().map(|p| p.state().frames).sum();
        let r1 = rss_kb();
        let hw = players.iter().map(|p| p.state().error.clone()).collect::<Vec<_>>();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let pings = drain.join().unwrap();
        drop(players);
        std::thread::sleep(Duration::from_secs(2));
        let r2 = rss_kb();
        eprintln!("idle: {idle:.1}% CPU; 4 gifvs: {busy:.1}% CPU (of one core), {frames} frames in 12 s, {pings} UI pings; RSS {} MB idle → {} MB playing → {} MB after drop; errors {hw:?}", r0 / 1024, r1 / 1024, r2 / 1024);
    }
}
