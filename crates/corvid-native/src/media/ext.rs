//! Third-party video embeds (YouTube, Twitch clips, Streamable, Vimeo):
//! played inline like Discord's own embed players, but natively. `yt-dlp`
//! turns the page into direct stream URLs on the player thread; nothing is
//! fetched until the user presses play.
//!
//! Hardening: the page URL handed to yt-dlp is rebuilt from a parsed video id
//! (never the message's URL as-is); yt-dlp runs without user config, with a
//! timeout; only plain https streams (no HLS/DASH manifests) are taken, and
//! every stream URL must be on that site's own media CDN before mpv sees it.
// SPDX-License-Identifier: MIT

use super::ProxyMode;
use serde_json::Value;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Site {
    YouTube,
    TwitchClip,
    Streamable,
    Vimeo,
}

impl Site {
    /// Hosts the site's streams may come from (exact or subdomain).
    fn stream_hosts(self) -> &'static [&'static str] {
        match self {
            Site::YouTube => &["googlevideo.com"],
            Site::TwitchClip => &["twitchcdn.net", "clips-media-assets2.twitch.tv"],
            Site::Streamable => &["streamable.com"],
            Site::Vimeo => &["vimeocdn.com", "akamaized.net"],
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Site::YouTube => "YouTube",
            Site::TwitchClip => "Twitch",
            Site::Streamable => "Streamable",
            Site::Vimeo => "Vimeo",
        }
    }
}

/// A recognised video page, in canonical form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub site: Site,
    pub url: String,
}

fn split_url(u: &str) -> Option<(String, &str, &str)> {
    let rest = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://"))?;
    let (authority, path_q) = match rest.find(['/', '?', '#']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if authority.contains(['@', ':']) {
        return None;
    }
    let (path, query) = match path_q.split_once('?') {
        Some((p, q)) => (p, q.split('#').next().unwrap_or("")),
        None => (path_q.split('#').next().unwrap_or(""), ""),
    };
    Some((authority.to_ascii_lowercase(), path, query))
}

fn query_param<'a>(q: &'a str, key: &str) -> Option<&'a str> {
    q.split('&').find_map(|kv| kv.split_once('=').filter(|(k, _)| *k == key).map(|(_, v)| v))
}

fn id_ok(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The canonical page for a supported embed URL, or None.
pub fn page(url: &str) -> Option<Page> {
    let (host, path, query) = split_url(url)?;
    let host = host.strip_prefix("www.").unwrap_or(&host).to_owned();
    let seg: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let yt = |id: &str| id_ok(id, 11, 11).then(|| Page { site: Site::YouTube, url: format!("https://www.youtube.com/watch?v={id}") });
    match host.as_str() {
        "youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtube-nocookie.com" => match seg.as_slice() {
            ["watch"] => yt(query_param(query, "v")?),
            ["embed" | "shorts" | "live" | "v", id, ..] => yt(id),
            _ => None,
        },
        "youtu.be" => yt(seg.first()?),
        "clips.twitch.tv" => match seg.as_slice() {
            ["embed"] => query_param(query, "clip").filter(|c| id_ok(c, 3, 100)).map(|c| Page { site: Site::TwitchClip, url: format!("https://clips.twitch.tv/{c}") }),
            [slug] if id_ok(slug, 3, 100) => Some(Page { site: Site::TwitchClip, url: format!("https://clips.twitch.tv/{slug}") }),
            _ => None,
        },
        "twitch.tv" | "m.twitch.tv" => match seg.as_slice() {
            [_, "clip", slug] if id_ok(slug, 3, 100) => Some(Page { site: Site::TwitchClip, url: format!("https://clips.twitch.tv/{slug}") }),
            _ => None,
        },
        "streamable.com" => match seg.as_slice() {
            ["e" | "o", id] | [id] if id_ok(id, 4, 16) => Some(Page { site: Site::Streamable, url: format!("https://streamable.com/{id}") }),
            _ => None,
        },
        "vimeo.com" | "player.vimeo.com" => {
            let id = seg.iter().rev().find(|s| !s.is_empty() && s.len() <= 12 && s.bytes().all(|b| b.is_ascii_digit()))?;
            Some(Page { site: Site::Vimeo, url: format!("https://vimeo.com/{id}") })
        }
        _ => None,
    }
}

/// A stream URL is acceptable for `site`: https, default port, no
/// credentials, on one of the site's media hosts.
pub fn stream_allowed(site: Site, u: &str) -> bool {
    let Some(rest) = u.strip_prefix("https://") else { return false };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains(['@', ':', '\\']) || u.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let host = authority.to_ascii_lowercase();
    site.stream_hosts().iter().any(|h| host == *h || host.ends_with(&format!(".{h}")))
}

/// Direct streams for a page.
#[derive(Clone, Debug, PartialEq)]
pub struct Streams {
    pub video: String,
    /// Separate audio track (YouTube serves them apart above 360p).
    pub audio: Option<String>,
    /// The User-Agent yt-dlp fetched the streams as (YouTube ties them to it).
    pub user_agent: Option<String>,
    /// Unix time the streams become valid: YouTube answers 403 before it
    /// (`available_at`, a few seconds after the lookup).
    pub available_at: Option<u64>,
}

impl Streams {
    /// How long to wait before opening the streams (capped).
    pub fn delay(&self) -> Duration {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        Duration::from_secs(self.available_at.map_or(0, |t| t.saturating_sub(now)).min(30))
    }
}

const FORMAT: &str = "bv*[protocol=https][height<=?1080]+ba[protocol=https]/b[protocol=https][height<=?1080]/b[protocol=https]";
const TIMEOUT: Duration = Duration::from_secs(40);

fn yt_dlp() -> Option<&'static str> {
    ["/usr/bin/yt-dlp", "/usr/local/bin/yt-dlp"].into_iter().find(|p| std::path::Path::new(p).is_file())
}

pub fn available() -> bool {
    yt_dlp().is_some()
}

/// Run yt-dlp for `page` (blocking; call on the player thread).
pub fn resolve(page: &Page, proxy: &ProxyMode) -> Result<Streams, String> {
    // Only a canonical page we built ourselves goes on the command line.
    if self::page(&page.url).as_ref() != Some(page) {
        return Err("unsupported link".into());
    }
    let bin = yt_dlp().ok_or("yt-dlp is not installed")?;
    let mut cmd = Command::new(bin);
    cmd.args(["--ignore-config", "--no-playlist", "--no-warnings", "--no-cache-dir", "--no-check-formats", "--socket-timeout", "15", "-J", "-f", FORMAT]);
    match proxy {
        ProxyMode::Direct => {}
        ProxyMode::Http(p) => {
            cmd.args(["--proxy", p]);
        }
        ProxyMode::Unsupported(p) => return Err(format!("proxy {p} can't be used for inline media")),
    }
    cmd.arg("--").arg(&page.url).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("yt-dlp: {e}"))?;
    let mut out = child.stdout.take().ok_or("yt-dlp: no stdout")?;
    let mut err = child.stderr.take().ok_or("yt-dlp: no stderr")?;
    let reader = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = out.by_ref().take(16 << 20).read_to_end(&mut v);
        v
    });
    let err_reader = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = err.by_ref().take(64 << 10).read_to_end(&mut v);
        v
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if start.elapsed() > TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("yt-dlp timed out".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(format!("yt-dlp: {e}")),
        }
    };
    let stdout = reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    if !status.success() {
        let msg = String::from_utf8_lossy(&stderr);
        let line = msg.lines().rev().find(|l| l.contains("ERROR")).unwrap_or("yt-dlp failed").trim();
        return Err(line.trim_start_matches("ERROR: ").chars().take(160).collect());
    }
    let v: Value = serde_json::from_slice(&stdout).map_err(|e| format!("yt-dlp output: {e}"))?;
    streams_from_json(page.site, &v)
}

fn streams_from_json(site: Site, v: &Value) -> Result<Streams, String> {
    let url_of = |f: &Value| f.get("url").and_then(Value::as_str).map(str::to_owned);
    let has_video = |f: &Value| f.get("vcodec").and_then(Value::as_str).is_some_and(|c| c != "none");
    let (video, audio) = match v.get("requested_formats").and_then(Value::as_array) {
        Some(fs) if !fs.is_empty() => {
            let vid = fs.iter().find(|f| has_video(f)).or(fs.first()).and_then(url_of);
            let aud = fs.iter().find(|f| !has_video(f)).and_then(url_of);
            (vid, aud)
        }
        _ => (url_of(v), None),
    };
    let video = video.ok_or("no playable stream")?;
    let fs: Vec<&Value> = match v.get("requested_formats").and_then(Value::as_array) {
        Some(a) if !a.is_empty() => a.iter().collect(),
        _ => vec![v],
    };
    let available_at = fs.iter().filter_map(|f| f.get("available_at").and_then(Value::as_u64)).max();
    // Printable ASCII only: it becomes an HTTP header.
    let user_agent = fs
        .iter()
        .find_map(|f| f.pointer("/http_headers/User-Agent").and_then(Value::as_str))
        .filter(|u| !u.is_empty() && u.len() < 400 && u.bytes().all(|b| (0x20..0x7f).contains(&b)))
        .map(str::to_owned);
    if !stream_allowed(site, &video) || audio.as_deref().is_some_and(|a| !stream_allowed(site, a)) {
        return Err(format!("{} stream from an unexpected host", site.name()));
    }
    Ok(Streams { video, audio, user_agent, available_at })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pages_are_canonical() {
        let yt = Some(Page { site: Site::YouTube, url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into() });
        for u in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com/watch?feature=share&v=dQw4w9WgXcQ&t=30",
            "https://youtu.be/dQw4w9WgXcQ?si=abc",
            "https://www.youtube.com/embed/dQw4w9WgXcQ",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "https://m.youtube.com/watch?v=dQw4w9WgXcQ",
        ] {
            assert_eq!(page(u), yt, "{u}");
        }
        assert_eq!(page("https://clips.twitch.tv/embed?clip=FunnyClip-abc_123&parent=x").map(|p| p.url), Some("https://clips.twitch.tv/FunnyClip-abc_123".into()));
        assert_eq!(page("https://www.twitch.tv/someone/clip/Slug-1").map(|p| p.site), Some(Site::TwitchClip));
        assert_eq!(page("https://streamable.com/e/abc12").map(|p| p.url), Some("https://streamable.com/abc12".into()));
        assert_eq!(page("https://player.vimeo.com/video/123456789").map(|p| p.url), Some("https://vimeo.com/123456789".into()));
        for bad in [
            "https://www.youtube.com/watch?v=short",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ--extra",
            "https://evil.example/watch?v=dQw4w9WgXcQ",
            "https://youtube.com.evil.example/watch?v=dQw4w9WgXcQ",
            "https://user@youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com:8443/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=--exec=xx",
            "https://www.youtube.com/playlist?list=PL123",
            "file:///etc/passwd",
        ] {
            assert_eq!(page(bad), None, "{bad}");
        }
    }

    #[test]
    fn stream_hosts_are_checked() {
        assert!(stream_allowed(Site::YouTube, "https://rr3---sn-abc.googlevideo.com/videoplayback?x=1,2"));
        assert!(!stream_allowed(Site::YouTube, "https://googlevideo.com.evil.example/v"));
        assert!(!stream_allowed(Site::YouTube, "http://rr3.googlevideo.com/v"));
        assert!(!stream_allowed(Site::YouTube, "https://rr3.googlevideo.com:444/v"));
        assert!(!stream_allowed(Site::YouTube, "https://127.0.0.1/v"));
        assert!(!stream_allowed(Site::YouTube, "https://manifest.googlevideo.com.x/v"));
        assert!(!stream_allowed(Site::Streamable, "https://rr3.googlevideo.com/v"));
    }

    #[test]
    fn json_streams() {
        let v = json!({"requested_formats": [
            {"url": "https://a.googlevideo.com/v", "vcodec": "avc1"},
            {"url": "https://b.googlevideo.com/a", "vcodec": "none"}
        ]});
        let s = streams_from_json(Site::YouTube, &v).unwrap();
        assert_eq!((s.video.as_str(), s.audio.as_deref()), ("https://a.googlevideo.com/v", Some("https://b.googlevideo.com/a")));
        let v = json!({"url": "https://a.googlevideo.com/v", "available_at": 5, "http_headers": {"User-Agent": "UA\r\nX: y"}});
        let s = streams_from_json(Site::YouTube, &v).unwrap();
        assert_eq!((s.available_at, s.user_agent), (Some(5), None));
        let v = json!({"url": "https://cdn-cf-east.streamable.com/video/mp4/x.mp4"});
        assert!(streams_from_json(Site::Streamable, &v).is_ok());
        let v = json!({"requested_formats": [{"url": "https://a.googlevideo.com/v", "vcodec": "avc1"}, {"url": "https://169.254.169.254/a", "vcodec": "none"}]});
        assert!(streams_from_json(Site::YouTube, &v).is_err());
    }

    /// Real network: resolves a 19 s public video. `cargo test -- --ignored yt_live`.
    #[test]
    #[ignore]
    fn yt_live() {
        let p = page("https://www.youtube.com/watch?v=jNQXAC9IVRw").unwrap();
        let s = resolve(&p, &ProxyMode::Direct).expect("resolve");
        assert!(stream_allowed(Site::YouTube, &s.video));
        eprintln!("video host ok, separate audio: {}", s.audio.is_some());
    }
}
