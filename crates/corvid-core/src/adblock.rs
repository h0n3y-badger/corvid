//! Ad blocking: Brave's adblock-rust engine (MPL-2.0) running uBlock Origin's
//! filter lists plus EasyList/EasyPrivacy, with uBO's scriptlets.
//!
//! - Network: every request is checked on CEF's IO thread (`check`); matches
//!   are cancelled or answered with uBO's neutered stand-in (`$redirect`).
//! - Pages: framed third-party documents (YouTube embeds and the like) get
//!   uBO's scriptlets and element-hiding CSS injected ahead of their own
//!   scripts (`page_script`). YouTube's ads are removed this way, not by
//!   blocking requests.
//!
//! Lists are downloaded (through corvid's proxy) into the cache dir, refreshed
//! every [`REFRESH`], and compiled into an engine that is cached as
//! `engine.dat` so later starts load it in milliseconds. The scriptlets come
//! from `resources.json`, generated from uBO's source at install time
//! (scripts/ublock-resources.mjs). Nothing GPL is compiled into corvid: lists
//! and scriptlets are data read at runtime.

use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::{Duration, SystemTime},
};

use adblock::{
    Engine,
    lists::{FilterSet, ParseOptions},
    request::Request,
    resources::{PermissionMask, Resource},
};

use crate::{
    assets::{Route, route},
    util::write_atomic,
};

/// How often the lists are re-downloaded (uBO's quick fixes for YouTube
/// change every few days).
pub const REFRESH: Duration = Duration::from_secs(12 * 3600);
const MAX_LIST: u64 = 32 << 20;

/// Permission bit uBO's "trusted" scriptlets need (see ublock-resources.mjs).
const TRUSTED: PermissionMask = PermissionMask::from_bits(1);

/// (file name, URL, uBO's own list = may use trusted scriptlets)
const LISTS: &[(&str, &str, bool)] = &[
    ("ubo-filters.txt", "https://ublockorigin.github.io/uAssets/filters/filters.txt", true),
    ("ubo-badware.txt", "https://ublockorigin.github.io/uAssets/filters/badware.txt", true),
    ("ubo-privacy.txt", "https://ublockorigin.github.io/uAssets/filters/privacy.txt", true),
    ("ubo-quick-fixes.txt", "https://ublockorigin.github.io/uAssets/filters/quick-fixes.txt", true),
    ("ubo-unbreak.txt", "https://ublockorigin.github.io/uAssets/filters/unbreak.txt", true),
    ("easylist.txt", "https://easylist.to/easylist/easylist.txt", false),
    ("easyprivacy.txt", "https://easylist.to/easylist/easyprivacy.txt", false),
];

/// Hosts Discord's own app is served from. Requests from a Discord page to
/// these are never checked: the lists target ads on the web, and a stray
/// match must not break the client.
const DISCORD_DOMAINS: &[&str] = &["discord.com", "discordapp.com", "discordapp.net", "discord.gg", "discord.media"];

#[derive(Debug, PartialEq)]
pub enum Verdict {
    Allow,
    Block,
    /// Serve this instead (uBO's neutered stand-in, e.g. noop.js).
    Redirect { mime: String, body: Vec<u8> },
}

pub struct AdBlock {
    engine: RwLock<Option<Arc<Engine>>>,
    dir: PathBuf,
    resources: Option<PathBuf>,
    /// The user's own filters (uBO syntax, trusted): ~/.config/corvid/adblock-filters.txt.
    user_list: Option<PathBuf>,
    route: Route,
}

fn under(host: &str, base: &str) -> bool {
    host == base || (host.len() > base.len() && host.ends_with(base) && host.as_bytes()[host.len() - base.len() - 1] == b'.')
}

fn host_of(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    let h = u.host_str()?;
    Some(h.strip_suffix('.').unwrap_or(h).to_ascii_lowercase())
}

fn is_discord_host(host: &str) -> bool {
    DISCORD_DOMAINS.iter().any(|d| under(host, d))
}

/// Discord's own app: a Discord page loading from Discord.
pub fn first_party_discord(url: &str, source: &str) -> bool {
    match (host_of(url), host_of(source)) {
        (Some(u), Some(s)) => is_discord_host(&u) && is_discord_host(&s),
        _ => false,
    }
}

/// `data:<mime>;base64,<data>` → (mime, bytes).
fn decode_data_url(s: &str) -> Option<(String, Vec<u8>)> {
    let rest = s.strip_prefix("data:")?;
    let (mime, b64) = rest.split_once(";base64,")?;
    Some((mime.to_owned(), base64_decode(b64)?))
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// Escape for a JS string literal inside an HTML <script> (no `</script>`).
fn js_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default().replace("</", "<\\/").replace("<!--", "<\\!--")
}

impl AdBlock {
    /// `dir`: list/engine cache. `resources`: uBO scriptlets (resources.json).
    /// Nothing is loaded here; [`AdBlock::start`] loads the engine and keeps
    /// the lists fresh in the background. `user_list`: the user's own
    /// filters; edits apply at the next start.
    pub fn new(dir: PathBuf, resources: Option<PathBuf>, user_list: Option<PathBuf>, proxy: &str) -> Arc<Self> {
        Arc::new(Self { engine: RwLock::new(None), dir, resources, user_list, route: route(proxy) })
    }

    /// Load the cached engine (8-34 ms: deserialize + uBO resources), or
    /// build one from cached lists.
    fn load(&self) {
        let t = std::time::Instant::now();
        let cached = if self.user_list_changed() { Err("own filters changed".into()) } else { self.load_cached() };
        match cached {
            Ok(e) => {
                self.install(e);
                log::info!("adblock: cached engine loaded in {} ms", t.elapsed().as_millis());
            }
            Err(e) => {
                log::info!("adblock: no cached engine ({e})");
                if self.lists_present() {
                    self.rebuild();
                }
            }
        }
    }

    /// Background thread: load the engine (off the startup path: until it's
    /// in, requests pass, and those are Discord's own, which are never
    /// filtered anyway), then refresh stale lists now and every [`REFRESH`].
    pub fn start(self: &Arc<Self>) {
        let me = self.clone();
        let _ = std::thread::Builder::new().name("corvid-adblock".into()).spawn(move || {
            me.load();
            loop {
                if me.stale() {
                    match me.fetch_lists() {
                        Ok(true) => me.rebuild(),
                        Ok(false) => {}
                        Err(e) => log::warn!("adblock: list update failed: {e}"),
                    }
                }
                std::thread::sleep(Duration::from_secs(1800));
            }
        });
    }

    pub fn engine(&self) -> Option<Arc<Engine>> {
        self.engine.read().ok()?.clone()
    }

    pub fn ready(&self) -> bool {
        self.engine().is_some()
    }

    fn install(&self, e: Engine) {
        if let Ok(mut g) = self.engine.write() {
            *g = Some(Arc::new(e));
        }
    }

    fn load_resources(&self, e: &mut Engine) {
        let Some(p) = &self.resources else {
            log::error!("adblock: no uBO resources.json; YouTube ads will NOT be removed");
            return;
        };
        match std::fs::read(p).map_err(|e| e.to_string()).and_then(|d| {
            serde_json::from_slice::<Vec<Resource>>(&d).map_err(|e| e.to_string())
        }) {
            Ok(r) => {
                log::debug!("adblock: {} resources from {}", r.len(), p.display());
                e.use_resources(r);
            }
            Err(err) => log::error!("adblock: {}: {err}; YouTube ads will NOT be removed", p.display()),
        }
    }

    fn engine_file(&self) -> PathBuf {
        self.dir.join("engine.dat")
    }

    fn load_cached(&self) -> Result<Engine, String> {
        let data = std::fs::read(self.engine_file()).map_err(|e| e.to_string())?;
        let mut e = Engine::default();
        e.deserialize(&data).map_err(|e| format!("{e:?}"))?;
        self.load_resources(&mut e);
        Ok(e)
    }

    /// The user's filter file is newer than the cached engine.
    fn user_list_changed(&self) -> bool {
        let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
        match (self.user_list.as_deref().and_then(mtime), mtime(&self.engine_file())) {
            (Some(u), Some(e)) => u > e,
            _ => false,
        }
    }

    fn lists_present(&self) -> bool {
        LISTS.iter().any(|(f, ..)| self.dir.join(f).exists()) || self.user_list.as_ref().is_some_and(|p| p.exists())
    }

    fn stale(&self) -> bool {
        LISTS.iter().any(|(f, ..)| {
            std::fs::metadata(self.dir.join(f))
                .and_then(|m| m.modified())
                .map(|t| SystemTime::now().duration_since(t).unwrap_or_default() > REFRESH)
                .unwrap_or(true)
        })
    }

    /// Download every list. Ok(true) if any content changed.
    fn fetch_lists(&self) -> Result<bool, String> {
        let mut cfg = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(60)))
            .user_agent("Mozilla/5.0")
            .https_only(true)
            .max_redirects(3);
        match &self.route {
            Route::Default => {}
            Route::Proxy(p) => cfg = cfg.proxy(Some(p.clone())),
            Route::Blocked => return Err("proxy unusable; not fetching filter lists".into()),
        }
        let agent = cfg.build().new_agent();
        let mut changed = false;
        let mut errors = vec![];
        for (file, url, _) in LISTS {
            let fetched = agent.get(*url).call().map_err(|e| e.to_string()).and_then(|r| {
                let mut d = Vec::new();
                r.into_body().into_reader().take(MAX_LIST).read_to_end(&mut d).map_err(|e| e.to_string())?;
                // A captive portal or error page is not a filter list.
                let head = String::from_utf8_lossy(&d[..d.len().min(4096)]).to_ascii_lowercase();
                if d.len() < 1000 || head.contains("<html") {
                    return Err("not a filter list".into());
                }
                Ok(d)
            });
            let path = self.dir.join(file);
            match fetched {
                Ok(d) => {
                    if std::fs::read(&path).ok().as_deref() != Some(&d[..]) {
                        changed = true;
                    }
                    write_atomic(&path, &d).map_err(|e| format!("{}: {e}", path.display()))?;
                }
                // Keep the old copy; touching it would hide the failure for 12 h.
                Err(e) => errors.push(format!("{url}: {e}")),
            }
        }
        if !errors.is_empty() {
            log::warn!("adblock: {}", errors.join("; "));
        }
        if errors.len() == LISTS.len() {
            return Err("no list could be fetched".into());
        }
        Ok(changed || self.engine().is_none())
    }

    /// Compile the cached lists, swap the engine in and cache it.
    pub fn rebuild(&self) {
        self.rebuild_to(&self.engine_file());
    }

    fn rebuild_to(&self, cache: &Path) {
        let t = std::time::Instant::now();
        let e = build_engine(&self.dir, self.user_list.as_deref());
        let built = t.elapsed();
        let data = e.serialize();
        let mut fresh = Engine::default();
        // Use the round-tripped engine so a bad cache shows up now, not next start.
        match fresh.deserialize(&data) {
            Ok(()) => {
                if let Err(err) = write_atomic(cache, &data) {
                    log::warn!("adblock: caching engine: {err}");
                }
                self.load_resources(&mut fresh);
                self.install(fresh);
            }
            Err(err) => {
                log::warn!("adblock: engine round trip failed ({err:?}); using it uncached");
                let mut e = e;
                self.load_resources(&mut e);
                self.install(e);
            }
        }
        log::info!("adblock: engine built in {} ms ({} KB)", built.as_millis(), data.len() / 1024);
    }

    /// Check one request. `source` is the URL (or origin) of the page that
    /// makes it; `rtype` an adblock request type ("script", "subdocument", …).
    pub fn check(&self, url: &str, source: &str, rtype: &str) -> Verdict {
        let Some(e) = self.engine() else { return Verdict::Allow };
        if first_party_discord(url, source) {
            return Verdict::Allow;
        }
        let Ok(req) = Request::new(url, source, rtype, "GET") else { return Verdict::Allow };
        let r = e.check_network_request(&req);
        if !r.should_block() {
            return Verdict::Allow;
        }
        match r.redirect.as_deref().and_then(decode_data_url) {
            Some((mime, body)) => Verdict::Redirect { mime, body },
            None => Verdict::Block,
        }
    }

    /// JS to run in a document before its own scripts: uBO scriptlets and
    /// element hiding for `url`. None if there's nothing for this page.
    pub fn page_script(&self, url: &str) -> Option<String> {
        let e = self.engine()?;
        let host = host_of(url)?;
        if is_discord_host(&host) {
            return None;
        }
        let r = e.url_cosmetic_resources(url);
        let mut css = String::new();
        let mut sel: Vec<&String> = r.hide_selectors.iter().collect();
        sel.sort();
        for chunk in sel.chunks(500) {
            let list: Vec<&str> = chunk.iter().map(|s| s.as_str()).collect();
            css += &list.join(",\n");
            css += "\n{display:none !important}\n";
        }
        if r.injected_script.is_empty() && css.is_empty() {
            return None;
        }
        let mut js = String::from("(function corvidAdblock(){\n");
        if !r.injected_script.is_empty() {
            js += "(function(){const scriptletGlobals={};const $SCRIPTLET_GLOBALS$=scriptletGlobals;\n";
            js += &r.injected_script;
            js += "\n})();\n";
        }
        if !css.is_empty() {
            // A constructed sheet: not subject to the page's style-src CSP.
            js += "try{const s=new CSSStyleSheet();s.replaceSync(";
            js += &js_string(&css);
            js += ");const add=()=>{if(!document.adoptedStyleSheets.includes(s))document.adoptedStyleSheets=[...document.adoptedStyleSheets,s]};add();";
            js += "document.addEventListener('DOMContentLoaded',add,{once:true});}catch(e){}\n";
        }
        js += "})();";
        Some(js.replace("</script", "<\\/script"))
    }
}

/// Compile every cached list in `dir` into an engine (no resources yet).
fn build_engine(dir: &Path, user_list: Option<&Path>) -> Engine {
    let mut set = FilterSet::new(false);
    if let Some(text) = user_list.and_then(|p| std::fs::read_to_string(p).ok()) {
        set.add_filter_list(text, ParseOptions { permissions: TRUSTED, ..Default::default() });
    }
    for (file, _, trusted) in LISTS {
        let Ok(text) = std::fs::read_to_string(dir.join(file)) else { continue };
        let opts = ParseOptions { permissions: if *trusted { TRUSTED } else { PermissionMask::default() }, ..Default::default() };
        set.add_filter_list(text, opts);
    }
    Engine::new_with_filter_set(set)
}

/// Insert `script` at the start of an HTML document, ahead of every script
/// of the page's own. Streaming, and nothing waits for later input: CEF
/// gives a response filter no end-of-body signal, so held-back bytes could
/// be lost. The insertion point is found in the document's first bytes:
/// after `<head …>` (or before an earlier `<script`), else after
/// `<!doctype …>` / `<html …>`, else at the very start. Only a tag cut in
/// half by a chunk boundary is held, up to [`MAX_HOLD`] bytes.
pub struct Injector {
    script: Option<String>,
    nonce: Option<String>,
    held: Vec<u8>,
}

const MAX_HOLD: usize = 1024;

fn find_ci(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w.eq_ignore_ascii_case(needle))
}

/// First `<name` start tag (not `<header` for `<head`): (start, index just
/// past its `>`, None while the tag is still incomplete).
fn find_open(b: &[u8], name: &[u8]) -> Option<(usize, Option<usize>)> {
    let mut from = 0;
    while let Some(i) = find_ci(&b[from..], name).map(|i| i + from) {
        match b.get(i + name.len()) {
            Some(c) if c.is_ascii_whitespace() || *c == b'>' || *c == b'/' => {
                return Some((i, b[i..].iter().position(|&c| c == b'>').map(|e| i + e + 1)));
            }
            None => return Some((i, None)),
            _ => from = i + 1,
        }
    }
    None
}

enum Point {
    At(usize, Option<String>),
    NeedMore,
}

fn insertion_point(b: &[u8]) -> Point {
    let script = find_open(b, b"<script");
    let head = find_open(b, b"<head");
    match (head, script) {
        (Some((h, end)), s) if s.is_none_or(|(s, _)| h < s) => match end {
            Some(e) => return Point::At(e, None),
            None => return Point::NeedMore,
        },
        (_, Some((s, end))) => match end {
            // reuse the page's own nonce if the header had none (meta CSP)
            Some(e) => return Point::At(s, nonce_of(&String::from_utf8_lossy(&b[s..e]))),
            None => return Point::NeedMore,
        },
        _ => {}
    }
    // No <head>/<script> yet: after the doctype or <html> tag if complete.
    let after = [find_open(b, b"<!doctype"), find_open(b, b"<html")]
        .into_iter()
        .flatten()
        .map(|(_, e)| e)
        .collect::<Vec<_>>();
    if after.contains(&None) {
        return Point::NeedMore;
    }
    if let Some(e) = after.into_iter().flatten().max() {
        return Point::At(e, None);
    }
    // A tag-less start (body fragment, quirks document) goes first; a lone
    // "<!DOCTY" cut by the chunk boundary waits for the rest.
    if b.contains(&b'>') { Point::At(0, None) } else { Point::NeedMore }
}

impl Injector {
    /// `nonce`: the page's CSP script nonce (see [`csp_nonce`]), if any.
    pub fn new(script: String, nonce: Option<String>) -> Self {
        Self { script: Some(script), nonce, held: Vec::new() }
    }

    pub fn done(&self) -> bool {
        self.script.is_none()
    }

    fn tag(&mut self, nonce: Option<&str>) -> Vec<u8> {
        let script = self.script.take().unwrap_or_default();
        let attr = nonce.map(|n| format!(" nonce=\"{n}\"")).unwrap_or_default();
        format!("<script{attr}>{script}</script>").into_bytes()
    }

    /// Feed input; returns the output for it.
    pub fn push(&mut self, data: &[u8]) -> Vec<u8> {
        if self.done() {
            return data.to_vec();
        }
        self.held.extend_from_slice(data);
        let buf = std::mem::take(&mut self.held);
        let (at, tag_nonce) = match insertion_point(&buf) {
            Point::At(at, n) => (at, n),
            Point::NeedMore if buf.len() < MAX_HOLD => {
                self.held = buf;
                return Vec::new();
            }
            Point::NeedMore => (0, None),
        };
        let nonce = self.nonce.clone().or(tag_nonce);
        let mut out = Vec::with_capacity(buf.len() + 256);
        out.extend_from_slice(&buf[..at]);
        out.extend(self.tag(nonce.as_deref()));
        out.extend_from_slice(&buf[at..]);
        out
    }

    /// End of input, if the caller knows it: whatever is still held.
    pub fn finish(&mut self) -> Vec<u8> {
        let mut out = std::mem::take(&mut self.held);
        if !self.done() && !out.is_empty() {
            let nonce = self.nonce.clone();
            let mut t = self.tag(nonce.as_deref());
            t.extend(out);
            out = t;
        }
        out
    }
}

/// The script nonce a Content-Security-Policy header allows ('nonce-…' in
/// script-src-elem, script-src or default-src, in that order).
pub fn csp_nonce(header: &str) -> Option<String> {
    let directives: Vec<(String, &str)> = header
        .split([',', ';'])
        .filter_map(|d| {
            let d = d.trim();
            let (name, rest) = d.split_once(char::is_whitespace)?;
            Some((name.to_ascii_lowercase(), rest))
        })
        .collect();
    ["script-src-elem", "script-src", "default-src"].iter().find_map(|want| {
        directives.iter().filter(|(n, _)| n == want).find_map(|(_, v)| {
            v.split_whitespace().find_map(|t| {
                let n = t.strip_prefix("'nonce-")?.strip_suffix('\'')?;
                (!n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || "+/=_-".contains(c))).then(|| n.to_owned())
            })
        })
    })
}

fn nonce_of(tag: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let i = lower.find("nonce=")? + 6;
    let rest = &tag[i..];
    let (q, rest) = match rest.as_bytes().first()? {
        b'"' => ('"', &rest[1..]),
        b'\'' => ('\'', &rest[1..]),
        _ => (' ', rest),
    };
    let v: String = rest.chars().take_while(|&c| c != q && c != '>' && !c.is_whitespace()).collect();
    (!v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || "+/=_-".contains(c))).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine_with(rules: &str) -> AdBlock {
        let me = AdBlock { engine: RwLock::new(None), dir: PathBuf::new(), resources: None, user_list: None, route: Route::Default };
        let mut set = FilterSet::new(false);
        set.add_filter_list(rules.to_owned(), ParseOptions { permissions: TRUSTED, ..Default::default() });
        let mut e = Engine::new_with_filter_set(set);
        e.use_resources([Resource {
            name: "set-constant.js".into(),
            aliases: vec!["set.js".into()],
            kind: adblock::resources::ResourceType::Mime(adblock::resources::MimeType::ApplicationJavascript),
            content: crate::assets::base64(b"function setConstant(a, b) { window.__set = [a, b]; }"),
            dependencies: vec![],
            permission: Default::default(),
        }]);
        me.install(e);
        me
    }

    #[test]
    fn network() {
        let a = engine_with("||doubleclick.net^\n||ads.example^$script\n@@||ads.example/ok.js\n||discord.com/promo^");
        assert_eq!(a.check("https://ad.doubleclick.net/x.js", "https://www.youtube.com/embed/x", "script"), Verdict::Block);
        assert_eq!(a.check("https://ads.example/a.js", "https://site.example/", "script"), Verdict::Block);
        assert_eq!(a.check("https://ads.example/ok.js", "https://site.example/", "script"), Verdict::Allow);
        assert_eq!(a.check("https://ads.example/a.png", "https://site.example/", "image"), Verdict::Allow);
        // Discord's own requests are never touched
        assert_eq!(a.check("https://discord.com/promo/x", "https://discord.com/channels/@me", "xhr"), Verdict::Allow);
        assert_eq!(a.check("https://discord.com/promo/x", "https://evil.example/", "xhr"), Verdict::Block);
    }

    #[test]
    fn scriptlets_and_css() {
        let a = engine_with("youtube.com##+js(set, ytInitialPlayerResponse.playerAds, undefined)\nyoutube.com##.ad-slot");
        let js = a.page_script("https://www.youtube.com/embed/abc").unwrap();
        assert!(js.contains("setConstant(\"ytInitialPlayerResponse.playerAds\", \"undefined\")"), "{js}");
        assert!(js.contains(".ad-slot"), "{js}");
        assert!(a.page_script("https://example.org/").is_none());
        assert!(a.page_script("https://discord.com/channels/@me").is_none());
    }

    fn inject(chunks: &[&str], nonce: Option<&str>) -> String {
        let mut i = Injector::new("X()".into(), nonce.map(str::to_owned));
        let mut out = vec![];
        for c in chunks {
            out.extend(i.push(c.as_bytes()));
        }
        // CEF may never tell us the body ended: everything must be out already
        assert!(i.done(), "still holding after {chunks:?}");
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn injection_points() {
        // after <head>, with the header's nonce
        assert_eq!(
            inject(&["<!DOCTYPE html><html><head><title>t</title><script nonce=n src=a.js></script>"], Some("n")),
            "<!DOCTYPE html><html><head><script nonce=\"n\">X()</script><title>t</title><script nonce=n src=a.js></script>"
        );
        // a <script> before any <head>: before it, reusing its nonce
        assert_eq!(
            inject(&["<!doctype html><script nonce='m1'>a()</script><head>"], None),
            "<!doctype html><script nonce=\"m1\">X()</script><script nonce='m1'>a()</script><head>"
        );
        // ...unless the chunk ends mid-tag: then right after the doctype (no
        // header nonce means at most a <meta> CSP, which only covers what
        // comes after it)
        assert_eq!(
            inject(&["<!doctype html><scr", "ipt nonce='m1'>a()</script>"], None),
            "<!doctype html><script>X()</script><script nonce='m1'>a()</script>"
        );
        // <header> is not <head>; no head at all: after <html …>
        assert_eq!(
            inject(&["<!DOCTYPE html><html lang=en><body><header>h</header>", "<p>rest</p>"], None),
            "<!DOCTYPE html><html lang=en><script>X()</script><body><header>h</header><p>rest</p>"
        );
        // no tags we know: at the very start, nothing lost
        assert_eq!(inject(&["<p>hi</p>"], None), "<script>X()</script><p>hi</p>");
        // a doctype cut by the chunk boundary is held only until it completes
        assert_eq!(inject(&["<!DOCTY", "PE html><p>x</p>"], None), "<!DOCTYPE html><script>X()</script><p>x</p>");
        // after injection, data passes straight through
        let mut i = Injector::new("Z".into(), None);
        let _ = i.push(b"<head>");
        assert_eq!(i.push(b"rest"), b"rest");
        // a huge tag-less start doesn't hold forever
        let big = "x".repeat(MAX_HOLD + 1);
        assert!(inject(&[&big], None).starts_with("<script>X()</script>xxx"));
    }

    #[test]
    fn csp_nonces() {
        assert_eq!(csp_nonce("script-src 'nonce-abc+/=' 'strict-dynamic'; object-src 'none'").as_deref(), Some("abc+/="));
        assert_eq!(csp_nonce("default-src 'self' 'nonce-d1'; Script-Src 'nonce-s1'").as_deref(), Some("s1"));
        assert_eq!(csp_nonce("require-trusted-types-for 'script', script-src-elem 'nonce-e1'").as_deref(), Some("e1"));
        assert_eq!(csp_nonce("style-src 'nonce-x'").as_deref(), None);
        assert_eq!(csp_nonce("script-src 'nonce-a\"b'").as_deref(), None);
    }

    #[test]
    fn nonce_parsing() {
        assert_eq!(nonce_of("<script nonce='q1'").as_deref(), Some("q1"));
        assert_eq!(nonce_of("<script NONCE=q2 src=x").as_deref(), Some("q2"));
        assert_eq!(nonce_of("<script nonce=\"a\"onload=x\"").as_deref(), Some("a"));
        assert_eq!(nonce_of("<script nonce=\"a<b\"").as_deref(), None);
        assert_eq!(nonce_of("<script src=x").as_deref(), None);
    }

    #[test]
    fn data_urls() {
        assert_eq!(decode_data_url("data:application/javascript;base64,KGZ1bmN0aW9uKCl7fSkoKTs="),
            Some(("application/javascript".into(), b"(function(){})();".to_vec())));
        assert_eq!(js_string("a</script>"), "\"a<\\/script>\"");
    }
}

/// Real lists: CORVID_ADBLOCK_TEST_DIR holds the LISTS files + resources.json.
/// `cargo test -p corvid-core --release real_lists -- --ignored --nocapture`
#[cfg(test)]
mod real {
    use super::*;

    #[test]
    #[ignore]
    fn real_lists() {
        let dir = PathBuf::from(std::env::var("CORVID_ADBLOCK_TEST_DIR").expect("CORVID_ADBLOCK_TEST_DIR"));
        let a = AdBlock { engine: RwLock::new(None), dir: dir.clone(), resources: Some(dir.join("resources.json")), user_list: None, route: Route::Default };
        let t = std::time::Instant::now();
        a.rebuild_to(&dir.join("engine-test.dat"));
        println!("build {:?}", t.elapsed());
        let t = std::time::Instant::now();
        let js = a.page_script("https://www.youtube.com/embed/dQw4w9WgXcQ?autoplay=1").unwrap();
        println!("page_script {:?}, {} KB", t.elapsed(), js.len() / 1024);
        for s in ["jsonPrune", "jsonPruneFetchResponse", "replaceNodeText", "trustedEditInboundObject"] {
            println!("{s}: {}", js.contains(s));
        }
        let t = std::time::Instant::now();
        for _ in 0..1000 {
            a.check("https://www.youtube.com/pagead/viewthroughconversion/1/", "https://www.youtube.com/embed/x", "xhr");
        }
        println!("check x1000 {:?}", t.elapsed());
        for (u, s, ty) in [
            ("https://googleads.g.doubleclick.net/pagead/id", "https://www.youtube.com/embed/x", "xhr"),
            ("https://www.youtube.com/api/stats/ads?x=1", "https://www.youtube.com/embed/x", "xhr"),
            ("https://www.youtube.com/pagead/adview?x", "https://www.youtube.com/embed/x", "image"),
            ("https://static.doubleclick.net/instream/ad_status.js", "https://www.youtube.com/embed/x", "script"),
            ("https://www.youtube.com/s/player/abc/player_ias.vflset/en_US/base.js", "https://www.youtube.com/embed/x", "script"),
            ("https://www.youtube.com/embed/x", "https://discord.com/channels/1/2", "subdocument"),
            ("https://cdn.discordapp.com/attachments/1/2/a.png", "https://discord.com/channels/1/2", "image"),
        ] {
            println!("{:?} {u}", a.check(u, s, ty));
        }
        std::fs::write(dir.join("yt-embed.js"), js).unwrap();
    }
}
