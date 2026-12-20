//! Inline media: GIFs (Discord's MP4 "gifv"), videos, audio and voice
//! messages played inside the chat through libmpv's software renderer.
//!
//! - `mpv`: runtime-loaded libmpv bindings.
//! - `player`: one mpv core + render thread per playing item.
//! - `hub`: which items get a player (visible only, capped autoplay,
//!   paused/destroyed off-screen).
//! - `ui`: the GPUI pieces (gifv frame, video controls, audio/voice player,
//!   fullscreen theater).
//!
//! Privacy: mpv only ever gets an https URL on Discord's CDN / media proxy
//! (`images::allowed`), with ytdl off, no user config/scripts, an ffmpeg
//! protocol whitelist of https (+ the configured http proxy), and no
//! playlist/reference following. Demo mode plays synthetic lavfi sources
//! (no network at all). Everything else stays a poster + "open externally".
// SPDX-License-Identifier: MIT

pub mod ext;
pub mod hub;
pub mod mpv;
pub mod player;
pub mod ui;

use corvid_discord::model::Id;
use gpui::RenderImage;
use std::sync::Arc;

pub use hub::MediaHub;

/// Which item: (message, hash of the media URL).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MediaKey(pub Id, pub u64);

impl MediaKey {
    pub fn new(msg: Id, url: &str) -> Self {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        url.hash(&mut h);
        MediaKey(msg, h.finish())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Muted, looping, autoplays while visible (Tenor/Giphy/Klipy "gifv").
    Gifv,
    /// Poster first; click plays inline with sound.
    Video,
    /// Audio attachments and voice messages (no video output).
    Audio,
}

/// Where a player reads from. Only constructible through the checked
/// constructors.
#[derive(Clone, Debug, PartialEq)]
pub struct Source(SourceInner);

#[derive(Clone, Debug, PartialEq)]
enum SourceInner {
    /// https on Discord's CDN / media proxy.
    Url(String),
    /// A third-party video page (YouTube…), resolved by yt-dlp on the
    /// player thread.
    External(ext::Page),
    /// Demo mode: a lavfi generator graph we built (no network).
    Demo(String),
    /// Tests: a local file generated with ffmpeg.
    #[cfg(test)]
    File(std::path::PathBuf),
}

impl Source {
    /// A Discord CDN / media proxy URL, or None for anything else
    /// (third-party hosts, http, ports, userinfo…).
    pub fn url(u: &str) -> Option<Source> {
        crate::images::allowed(u).then(|| Source(SourceInner::Url(u.to_owned())))
    }

    /// A supported third-party video page (see `ext::page`), or None.
    pub fn external(u: &str) -> Option<Source> {
        ext::page(u).map(|p| Source(SourceInner::External(p)))
    }

    /// The page to resolve first, for external sources.
    pub(crate) fn external_page(&self) -> Option<&ext::Page> {
        match &self.0 {
            SourceInner::External(p) => Some(p),
            _ => None,
        }
    }

    /// Demo mode only: a synthetic source shaped like `kind`, varied by
    /// `seed`. `secs`: length (video/audio).
    pub fn demo(kind: Kind, seed: u64, w: u32, h: u32, secs: f64) -> Source {
        let (w, h) = (w.clamp(32, 1920) & !1, h.clamp(32, 1080) & !1);
        let secs = secs.clamp(1., 600.);
        let g = match kind {
            Kind::Gifv => match seed % 3 {
                0 => format!("mandelbrot=size={w}x{h}:rate=25:end_scale=0.05,format=yuv420p,trim=duration=4"),
                1 => format!("life=size={}x{}:rate=20:mold=10:life_color=#cba6f7:death_color=#1e1e2e,scale={w}:{h}:flags=neighbor,format=yuv420p,trim=duration=6", w / 4, h / 4),
                _ => format!("testsrc2=size={w}x{h}:rate=25:duration=4"),
            },
            Kind::Video => format!("testsrc2=size={w}x{h}:rate=30:duration={secs:.0}"),
            Kind::Audio => format!("sine=frequency={}:duration={secs:.1}", 220 + (seed % 5) * 55),
        };
        Source(SourceInner::Demo(g))
    }

    #[cfg(test)]
    pub fn file(p: impl Into<std::path::PathBuf>) -> Source {
        Source(SourceInner::File(p.into()))
    }

    /// The string handed to mpv's loadfile, re-checked.
    pub(crate) fn mpv_target(&self) -> Option<String> {
        match &self.0 {
            SourceInner::Url(u) if crate::images::allowed(u) => Some(u.clone()),
            SourceInner::Url(_) => None,
            SourceInner::External(_) => None,
            SourceInner::Demo(g) => Some(format!("av://lavfi:{g}")),
            #[cfg(test)]
            SourceInner::File(p) => Some(p.to_string_lossy().into_owned()),
        }
    }
}

/// How mpv reaches the network, from corvid's proxy setting.
#[derive(Clone, Debug, PartialEq)]
pub enum ProxyMode {
    Direct,
    /// `http://host:port` (ffmpeg tunnels https through it with CONNECT).
    Http(String),
    /// Configured but not usable by ffmpeg (SOCKS, https proxies): inline
    /// playback is refused rather than going around the proxy.
    Unsupported(String),
}

pub fn proxy_mode(proxy: &str) -> ProxyMode {
    let p = proxy.trim();
    if p.is_empty() {
        return ProxyMode::Direct;
    }
    let (scheme, rest) = p.split_once("://").unwrap_or(("http", p));
    let rest = rest.trim_end_matches('/');
    if scheme.eq_ignore_ascii_case("http") && !rest.is_empty() && !rest.contains(['/', ' ', ',', '[', ']']) {
        ProxyMode::Http(format!("http://{rest}"))
    } else {
        ProxyMode::Unsupported(format!("{scheme}://…"))
    }
}

/// What the UI shows for a player.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlayState {
    pub pos: f64,
    pub duration: Option<f64>,
    pub paused: bool,
    pub eof: bool,
    pub buffering: bool,
    pub loaded: bool,
    pub error: Option<String>,
    pub volume: f64,
    pub muted: bool,
    pub speed: f64,
    /// Frames rendered so far.
    pub frames: u64,
    /// Display size of the source video.
    pub video_size: (u32, u32),
    /// An audio track is playing (also an added separate one).
    pub has_audio: bool,
}

pub struct Opts {
    pub video: bool,
    pub audio: bool,
    pub looped: bool,
    pub paused: bool,
    pub muted: bool,
    /// 0..=100.
    pub volume: f64,
    /// Render size, device pixels.
    pub size: (u32, u32),
    pub proxy: ProxyMode,
}

/// A running player (the mpv one, or a fake in tests).
pub trait Playback {
    fn state(&self) -> PlayState;
    fn frame(&self) -> Option<Arc<RenderImage>>;
    fn set_paused(&self, p: bool);
    fn seek(&self, secs: f64);
    fn set_volume(&self, v: f64);
    fn set_muted(&self, m: bool);
    fn set_speed(&self, s: f64);
    fn resize(&self, w: u32, h: u32);
}

/// Voice message waveform: Discord's base64 of up to 256 amplitude bytes.
pub fn decode_waveform(b64: &str) -> Vec<u8> {
    fn val(c: u8) -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        } as u32)
    }
    let mut out = Vec::with_capacity(b64.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in b64.bytes() {
        let Some(v) = val(c) else { continue };
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out.truncate(4096);
    out
}

/// Resample a waveform to `n` bars (max of each bucket), 0..=1.
pub fn bars(wave: &[u8], n: usize) -> Vec<f32> {
    if wave.is_empty() || n == 0 {
        return vec![0.15; n];
    }
    (0..n)
        .map(|i| {
            let a = i * wave.len() / n;
            let b = ((i + 1) * wave.len() / n).max(a + 1).min(wave.len());
            wave[a..b].iter().copied().max().unwrap_or(0) as f32 / 255.
        })
        .collect()
}

pub fn fmt_time(secs: f64) -> String {
    let s = if secs.is_finite() { secs.max(0.) as u64 } else { 0 };
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_discord_cdn_urls_reach_mpv() {
        for ok in [
            "https://cdn.discordapp.com/attachments/1/2/clip.mp4?ex=1&hm=2",
            "https://media.discordapp.net/attachments/1/2/clip.mp4",
            "https://images-ext-1.discordapp.net/external/abc/https/media.tenor.com/x.mp4",
        ] {
            let s = Source::url(ok).expect(ok);
            assert_eq!(s.mpv_target().as_deref(), Some(ok));
        }
        for bad in [
            "https://media.tenor.com/x.mp4",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "http://cdn.discordapp.com/x.mp4",
            "https://cdn.discordapp.com:444/x.mp4",
            "https://user@cdn.discordapp.com/x.mp4",
            "https://cdn.discordapp.com.evil.example/x.mp4",
            "https://images-ext-1.evil.discordapp.net/x.mp4",
            "file:///etc/passwd",
            "av://lavfi:sine",
            "ytdl://dQw4w9WgXcQ",
            "edl://x",
        ] {
            assert!(Source::url(bad).is_none(), "{bad} must be refused");
        }
    }

    #[test]
    fn demo_sources_are_lavfi_only() {
        let s = Source::demo(Kind::Gifv, 1, 300, 220, 4.);
        assert!(s.mpv_target().unwrap().starts_with("av://lavfi:"));

    }

    #[test]
    fn proxy_translation() {
        assert_eq!(proxy_mode(""), ProxyMode::Direct);
        assert_eq!(proxy_mode("127.0.0.1:8080"), ProxyMode::Http("http://127.0.0.1:8080".into()));
        assert_eq!(proxy_mode("http://proxy:3128/"), ProxyMode::Http("http://proxy:3128".into()));
        assert!(matches!(proxy_mode("socks5://127.0.0.1:9050"), ProxyMode::Unsupported(_)));
        assert!(matches!(proxy_mode("https://proxy:443"), ProxyMode::Unsupported(_)));
        // No way to smuggle extra mpv/ffmpeg option syntax through.
        assert!(matches!(proxy_mode("http://a:1,b=[c]"), ProxyMode::Unsupported(_)));
    }

    #[test]
    fn hardened_mpv_options() {
        let o = player::mpv_options(&Opts {
            video: true,
            audio: false,
            looped: true,
            paused: false,
            muted: true,
            volume: 100.,
            size: (100, 100),
            proxy: ProxyMode::Http("http://p:1".into()),
        });
        let get = |k: &str| o.iter().find(|(x, _)| *x == k).map(|(_, v)| v.as_str());
        assert_eq!(get("ytdl"), Some("no"));
        assert_eq!(get("config"), Some("no"));
        assert_eq!(get("load-scripts"), Some("no"));
        assert_eq!(get("access-references"), Some("no"));
        assert_eq!(get("tls-verify"), Some("yes"));
        assert_eq!(get("hwdec"), Some("no"), "gifvs decode in software");
        assert_eq!(get("stream-lavf-o"), Some("protocol_whitelist=[https,tls,tcp,httpproxy],max_redirects=0"));
        assert_eq!(get("http-proxy"), Some("http://p:1"));
        assert_eq!(get("aid"), Some("no"), "muted gifv: no audio at all");
        assert_eq!(get("loop-file"), Some("inf"));
        let v = player::mpv_options(&Opts { video: true, audio: true, looped: false, paused: true, muted: false, volume: 80., size: (640, 360), proxy: ProxyMode::Direct });
        assert!(v.iter().any(|(k, v)| *k == "hwdec" && v == "auto-copy"), "user video asks for hw decoding");
    }

    #[test]
    fn waveform_decode_and_bars() {
        // "AAEC/w==" = [0, 1, 2, 255]
        assert_eq!(decode_waveform("AAEC/w=="), vec![0, 1, 2, 255]);
        let b = bars(&[0, 255, 0, 128], 2);
        assert_eq!(b.len(), 2);
        assert!((b[0] - 1.0).abs() < 1e-6 && (b[1] - 128. / 255.).abs() < 1e-6);
        assert_eq!(bars(&[], 3).len(), 3);
        assert_eq!(fmt_time(65.4), "1:05");
        assert_eq!(fmt_time(3725.), "1:02:05");
    }
}
