//! How corvid looks to Discord: exactly like the Discord web client running
//! in Chrome 156 on Linux (user decision 2026-12-18, account-flag risk
//! accepted).
//!
//! ## How these values were derived (2026-12-18, web build 698700)
//!
//! Unauthenticated GET of `https://discord.com/app` and the JS assets it
//! references (`/assets/web.<hash>.js`, `/assets/fast-connect.<hash>.js`):
//!
//! * `client_build_number`: `window.GLOBAL_ENV.BUILD_NUMBER` in the app HTML
//!   (`"BUILD_NUMBER":"698700"`); the web bundle reads it with
//!   `parseInt("698700",10)`. Fetched live at startup (same HTML scrape) and
//!   cached for 24 h in `<data_dir>/native/build.json`; [`FALLBACK_BUILD_NUMBER`]
//!   if both fail.
//! * Super properties (web.js `getSuperProperties`): the first object is
//!   `{os, browser, device, device_model_name:"", system_locale,
//!   has_client_mods}`, then `{browser_user_agent, browser_version,
//!   os_version}`, then `{referrer, referring_domain}` and the `_current`
//!   copies, then `extendSuperProperties({release_channel,
//!   client_build_number, client_event_source:null, has_client_mods,
//!   client_launch_id})`, later `launch_signature`, then
//!   `client_heartbeat_session_id` + `client_app_state`. JSON key order
//!   follows insertion order, which [`SuperProperties`] reproduces with
//!   field declaration order.
//! * `launch_signature`: the web build computes it in libdiscore (WASM)
//!   `generateLaunchSignature`. We can't run that, so it's a random UUID
//!   with the "client mod" marker bits cleared, as third-party clients
//!   do (see [`launch_signature`]). This is the least certain value here.
//! * Identify (web.js `_doIdentify`): `{token, capabilities: 1767421,
//!   properties: {...superProperties, client_app_state, is_fast_connect:
//!   false, gateway_connect_reasons}, presence, compress: false,
//!   client_state: {guild_versions: {}}, qos_token}`. `qos_token` is
//!   base64 of the protobuf `discord_protos.qos_token.v1.QosToken
//!   {client_provided: {is_active}}`.
//! * Gateway URL: `GLOBAL_ENV.GATEWAY_ENDPOINT + "/?encoding=json&v=9"` and
//!   `&compress=zlib-stream` (the browser path; the desktop app uses zstd).
//! * Headers: Chrome 156's same-origin `fetch()` headers to discord.com
//!   (sec-ch-ua with Chrome's GREASE brand for major 156, sec-fetch-*,
//!   Accept-Language, Referer; Origin only on non-GET), plus the web
//!   client's `X-Super-Properties`, `X-Discord-Locale`,
//!   `X-Discord-Timezone`, `X-Debug-Options: bugReporterEnabled`.
//!
//! Not reproducible: Chrome's TLS/HTTP2 fingerprint (rustls != BoringSSL)
//! and WebSocket permessage-deflate (tungstenite doesn't do it, and we must
//! not advertise what we can't decode).
//!
//! corvid never sends telemetry: no /science, /metrics or /track calls exist
//! anywhere in this crate.
// SPDX-License-Identifier: MIT

use base64::Engine;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const CHROME_MAJOR: u32 = 156;
pub const BROWSER_VERSION: &str = "156.0.0.0";
pub const USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/156.0.0.0 Safari/537.36";
/// Chrome's `Sec-CH-UA` for major 156: GREASE brand "Not:A-Brand" v8 first
/// (seed 156: chars[156%11]=':' chars[157%11]='-', versions[156%3]="8",
/// order[156%6]={0,1,2}).
pub const SEC_CH_UA: &str = r#""Not:A-Brand";v="8", "Chromium";v="156", "Google Chrome";v="156""#;
/// Web build seen on 2026-12-18.
pub const FALLBACK_BUILD_NUMBER: u32 = 698_700;
/// Gateway identify capabilities of the web build (web.js + fast-connect.js).
pub const CAPABILITIES: u64 = 1_767_421;
pub const API_BASE: &str = "https://discord.com/api/v9";
pub const GATEWAY_URL: &str = "wss://gateway.discord.gg/?encoding=json&v=9&compress=zlib-stream";
pub const REMOTE_AUTH_URL: &str = "wss://remote-auth-gateway.discord.gg/?v=2";
pub const ORIGIN: &str = "https://discord.com";
pub const REFERER: &str = "https://discord.com/channels/@me";
const BUILD_CACHE_TTL: Duration = Duration::from_secs(24 * 3600);

/// One per process launch, like the web client's `client_launch_id`.
pub fn launch_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

/// `client_heartbeat_session_id`: the analytics heartbeat session uuid; the
/// web client rotates it after 30 min idle, we keep one per launch.
pub fn heartbeat_session_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

/// A v4 UUID with the bits Discord uses to flag modified clients cleared.
/// (Mask as published by discord.py-self; the web build computes the
/// signature in WASM, which we can't verify.)
pub fn launch_signature() -> &'static str {
    static SIG: OnceLock<String> = OnceLock::new();
    SIG.get_or_init(|| {
        const MOD_BITS: u128 = 0b00000000_10000000_00010000_00010000_00001000_00010000_00000100_00000000_00010000_00000000_00000000_00000000_00000000_00000000_00000000_00000000;
        let v = uuid::Uuid::new_v4().as_u128() & !MOD_BITS;
        uuid::Uuid::from_u128(v).to_string()
    })
}

/// Field order == the web client's JSON key order. Don't reorder.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SuperProperties {
    pub os: &'static str,
    pub browser: &'static str,
    pub device: &'static str,
    pub device_model_name: &'static str,
    pub system_locale: String,
    pub has_client_mods: bool,
    pub browser_user_agent: &'static str,
    pub browser_version: &'static str,
    pub os_version: &'static str,
    pub referrer: &'static str,
    pub referring_domain: &'static str,
    pub referrer_current: &'static str,
    pub referring_domain_current: &'static str,
    pub release_channel: &'static str,
    pub client_build_number: u32,
    pub client_event_source: Option<()>,
    pub client_launch_id: String,
    pub launch_signature: String,
    pub client_heartbeat_session_id: String,
    pub client_app_state: &'static str,
}

/// Identify `properties`: super properties + the identify-only keys.
#[derive(Debug, Clone, Serialize)]
pub struct IdentifyProperties {
    #[serde(flatten)]
    pub base: SuperProperties,
    pub is_fast_connect: bool,
    pub gateway_connect_reasons: String,
}

/// Everything that identifies us; one per Client.
#[derive(Debug, Clone)]
pub struct Props {
    pub build_number: u32,
    /// "en-US".
    pub locale: String,
    /// IANA zone, e.g. "Europe/Berlin".
    pub timezone: String,
    pub super_props: SuperProperties,
    /// base64(JSON(super_props)), cached.
    pub super_b64: String,
}

impl Props {
    pub fn new(build_number: u32, locale: &str) -> Self {
        let locale = normalize_locale(locale);
        let super_props = SuperProperties {
            os: "Linux",
            browser: "Chrome",
            device: "",
            device_model_name: "",
            system_locale: locale.clone(),
            has_client_mods: false,
            browser_user_agent: USER_AGENT,
            browser_version: BROWSER_VERSION,
            os_version: "",
            referrer: "",
            referring_domain: "",
            referrer_current: "",
            referring_domain_current: "",
            release_channel: "stable",
            client_build_number: build_number,
            client_event_source: None,
            client_launch_id: launch_id().to_owned(),
            launch_signature: launch_signature().to_owned(),
            client_heartbeat_session_id: heartbeat_session_id().to_owned(),
            client_app_state: "focused",
        };
        let json = serde_json::to_vec(&super_props).unwrap_or_default();
        let super_b64 = base64::engine::general_purpose::STANDARD.encode(json);
        Props { build_number, locale, timezone: system_timezone(), super_props, super_b64 }
    }

    /// Chrome's Accept-Language for a single UI language.
    pub fn accept_language(&self) -> String {
        accept_language(&self.locale)
    }

    pub fn identify_properties(&self, first_connect: bool) -> IdentifyProperties {
        IdentifyProperties {
            base: self.super_props.clone(),
            is_fast_connect: false,
            gateway_connect_reasons: if first_connect { "COLD_START".into() } else { "NO_REASONS".into() },
        }
    }

    /// Headers for an XHR to discord.com/api, in Chrome's order (minus
    /// Authorization/Content-Type, which the caller adds). `with_origin`:
    /// Chrome sends Origin on same-origin requests other than GET/HEAD.
    pub fn api_headers(&self, with_origin: bool) -> Vec<(&'static str, String)> {
        let mut h = vec![
            ("accept", "*/*".to_owned()),
            ("accept-language", self.accept_language()),
        ];
        if with_origin {
            h.push(("origin", ORIGIN.to_owned()));
        }
        h.extend([
            ("priority", "u=1, i".to_owned()),
            ("referer", REFERER.to_owned()),
            ("sec-ch-ua", SEC_CH_UA.to_owned()),
            ("sec-ch-ua-mobile", "?0".to_owned()),
            ("sec-ch-ua-platform", "\"Linux\"".to_owned()),
            ("sec-fetch-dest", "empty".to_owned()),
            ("sec-fetch-mode", "cors".to_owned()),
            ("sec-fetch-site", "same-origin".to_owned()),
            ("x-debug-options", "bugReporterEnabled".to_owned()),
            ("x-discord-locale", self.locale.clone()),
            ("x-discord-timezone", self.timezone.clone()),
            ("x-super-properties", self.super_b64.clone()),
        ]);
        h
    }

    /// Headers of Chrome's WebSocket handshake from a discord.com page.
    pub fn websocket_headers(&self) -> Vec<(&'static str, String)> {
        vec![
            ("origin", ORIGIN.to_owned()),
            ("user-agent", USER_AGENT.to_owned()),
            ("accept-language", self.accept_language()),
            ("cache-control", "no-cache".to_owned()),
            ("pragma", "no-cache".to_owned()),
        ]
    }
}

/// "en_US.UTF-8" / "en-us" / "" -> "en-US".
pub fn normalize_locale(s: &str) -> String {
    let s = s.split(['.', '@']).next().unwrap_or("").replace('_', "-");
    let mut parts = s.split('-').filter(|p| !p.is_empty());
    let Some(lang) = parts.next().filter(|l| l.chars().all(|c| c.is_ascii_alphabetic()) && l.len() <= 3) else {
        return "en-US".into();
    };
    if lang.eq_ignore_ascii_case("c") || lang.eq_ignore_ascii_case("posix") {
        return "en-US".into();
    }
    match parts.next() {
        Some(region) => format!("{}-{}", lang.to_ascii_lowercase(), region.to_ascii_uppercase()),
        None => lang.to_ascii_lowercase(),
    }
}

/// Chrome: "en-US,en;q=0.9"; a bare language is sent alone.
pub fn accept_language(locale: &str) -> String {
    match locale.split_once('-') {
        Some((lang, _)) => format!("{locale},{lang};q=0.9"),
        None => locale.to_owned(),
    }
}

/// IANA time zone of this machine (what Chrome's Intl API reports).
pub fn system_timezone() -> String {
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim_start_matches(':');
        if let Some(z) = zone_from_path(tz) {
            return z;
        }
        if !tz.is_empty() && !tz.starts_with('/') && tz.contains('/') {
            return tz.to_owned();
        }
    }
    if let Ok(target) = std::fs::read_link("/etc/localtime")
        && let Some(z) = zone_from_path(&target.to_string_lossy())
    {
        return z;
    }
    if let Ok(s) = std::fs::read_to_string("/etc/timezone") {
        let s = s.trim();
        if !s.is_empty() {
            return s.to_owned();
        }
    }
    "UTC".into()
}

fn zone_from_path(p: &str) -> Option<String> {
    let i = p.find("zoneinfo/")?;
    let z = &p[i + "zoneinfo/".len()..];
    let z = z.strip_prefix("posix/").or_else(|| z.strip_prefix("right/")).unwrap_or(z);
    (!z.is_empty()).then(|| z.to_owned())
}

/// `qos_token` for identify: base64(QosToken{client_provided{is_active}}).
pub fn qos_token(is_active: bool) -> String {
    let bytes: &[u8] = if is_active { &[0x0a, 0x02, 0x08, 0x01] } else { &[0x0a, 0x00] };
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[derive(Debug, Serialize, Deserialize)]
struct BuildCache {
    build_number: u32,
    fetched_at_ms: u64,
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn read_cache(data_dir: &Path) -> Option<BuildCache> {
    let s = std::fs::read_to_string(data_dir.join("native").join("build.json")).ok()?;
    serde_json::from_str(&s).ok()
}

fn write_cache(data_dir: &Path, build_number: u32) {
    let dir = data_dir.join("native");
    if let Err(e) = crate::auth::ensure_private_dir(&dir) {
        log::warn!("build cache dir: {e}");
        return;
    }
    let c = BuildCache { build_number, fetched_at_ms: now_ms() };
    if let Ok(json) = serde_json::to_vec(&c)
        && let Err(e) = crate::auth::write_atomic(&dir.join("build.json"), &json, 0o600)
    {
        log::warn!("build cache write: {e}");
    }
}

/// `"BUILD_NUMBER":"698700"` from the app HTML.
pub fn parse_build_number(html: &str) -> Option<u32> {
    let key = "\"BUILD_NUMBER\":\"";
    let i = html.find(key)? + key.len();
    let rest = &html[i..];
    let end = rest.find('"')?;
    rest[..end].parse().ok().filter(|n| *n > 100_000)
}

/// Unauthenticated GET of the web app's HTML, as Chrome navigating to it.
pub async fn fetch_build_number(http: &reqwest::Client, locale: &str) -> Option<u32> {
    let req = http
        .get("https://discord.com/app")
        .header("accept", "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7")
        .header("accept-language", accept_language(locale))
        .header("sec-ch-ua", SEC_CH_UA)
        .header("sec-ch-ua-mobile", "?0")
        .header("sec-ch-ua-platform", "\"Linux\"")
        .header("sec-fetch-dest", "document")
        .header("sec-fetch-mode", "navigate")
        .header("sec-fetch-site", "none")
        .header("sec-fetch-user", "?1")
        .header("upgrade-insecure-requests", "1")
        .timeout(Duration::from_secs(8));
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let html = resp.text().await.ok()?;
    parse_build_number(&html)
}

/// The cached build number, however old (sync; for the first requests
/// before the async refresh).
pub fn cached_build_number(data_dir: &Path) -> Option<u32> {
    read_cache(data_dir).map(|c| c.build_number)
}

/// Cached (24 h) live build number, else a fresh fetch, else the stale
/// cache, else the hardcoded fallback.
pub async fn resolve_build_number(http: &reqwest::Client, data_dir: &Path, locale: &str) -> u32 {
    let cached = read_cache(data_dir);
    if let Some(c) = &cached
        && now_ms().saturating_sub(c.fetched_at_ms) < BUILD_CACHE_TTL.as_millis() as u64
    {
        return c.build_number;
    }
    match fetch_build_number(http, locale).await {
        Some(n) => {
            write_cache(data_dir, n);
            n
        }
        None => {
            log::warn!("couldn't fetch the web build number; using cached/fallback");
            cached.map(|c| c.build_number).unwrap_or(FALLBACK_BUILD_NUMBER)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn super_props_key_order() {
        let p = Props::new(698_700, "en-US");
        let json = serde_json::to_string(&p.super_props).unwrap();
        let keys = [
            "os", "browser", "device", "device_model_name", "system_locale", "has_client_mods",
            "browser_user_agent", "browser_version", "os_version", "referrer", "referring_domain",
            "referrer_current", "referring_domain_current", "release_channel", "client_build_number",
            "client_event_source", "client_launch_id", "launch_signature", "client_heartbeat_session_id",
            "client_app_state",
        ];
        let mut last = 0;
        for k in keys {
            let i = json.find(&format!("\"{k}\":")).unwrap_or_else(|| panic!("missing {k}"));
            assert!(i >= last, "{k} out of order");
            last = i;
        }
        assert!(json.contains("\"client_event_source\":null"));
        assert!(json.contains("\"client_build_number\":698700"));
        assert!(json.contains("\"has_client_mods\":false"));
        let decoded = base64::engine::general_purpose::STANDARD.decode(&p.super_b64).unwrap();
        assert_eq!(decoded, json.as_bytes());
    }

    #[test]
    fn identify_props_flatten() {
        let p = Props::new(1, "de_DE.UTF-8");
        let v = serde_json::to_value(p.identify_properties(true)).unwrap();
        assert_eq!(v["system_locale"], "de-DE");
        assert_eq!(v["gateway_connect_reasons"], "COLD_START");
        assert_eq!(v["is_fast_connect"], false);
    }

    #[test]
    fn locales() {
        assert_eq!(normalize_locale("en_US.UTF-8"), "en-US");
        assert_eq!(normalize_locale("C"), "en-US");
        assert_eq!(normalize_locale(""), "en-US");
        assert_eq!(normalize_locale("pt-br"), "pt-BR");
        assert_eq!(normalize_locale("fr"), "fr");
        assert_eq!(accept_language("en-US"), "en-US,en;q=0.9");
        assert_eq!(accept_language("fr"), "fr");
    }

    #[test]
    fn build_number_parse() {
        let html = r#"window.GLOBAL_ENV = {"NODE_ENV":"production","BUILD_NUMBER":"698700","X":1}"#;
        assert_eq!(parse_build_number(html), Some(698_700));
        assert_eq!(parse_build_number("nothing"), None);
    }

    #[test]
    fn launch_signature_masks_bits() {
        let s = launch_signature();
        let v = uuid::Uuid::parse_str(s).unwrap().as_u128();
        assert_eq!(v & (1u128 << 119), 0);
    }

    #[test]
    fn qos() {
        assert_eq!(qos_token(true), "CgIIAQ==");
    }

    #[test]
    fn zone_paths() {
        assert_eq!(zone_from_path("/usr/share/zoneinfo/Europe/Berlin").as_deref(), Some("Europe/Berlin"));
        assert_eq!(zone_from_path("../usr/share/zoneinfo/posix/America/New_York").as_deref(), Some("America/New_York"));
    }
}
