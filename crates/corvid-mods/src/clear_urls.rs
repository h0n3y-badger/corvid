//! ClearURLs: strip tracking parameters from links in messages you send or
//! edit. Built-in rules only (same list as js/plugins/clearUrls.js).
// SPDX-License-Identifier: MIT

use regex::Regex;
use std::sync::LazyLock;

/// Removed everywhere. Entries ending in `*` are prefixes.
const GLOBAL: &[&str] = &[
    "utm_*", "fbclid", "gclid", "gclsrc", "dclid", "gbraid", "wbraid", "msclkid", "yclid", "ysclid", "twclid", "ttclid",
    "li_fat_id", "mc_cid", "mc_eid", "_hsenc", "_hsmi", "__hssc", "__hstc", "__hsfp", "hsctatracking", "mkt_tok", "igshid",
    "igsh", "mibextid", "_ga", "_gl", "srsltid", "s_cid", "_openstat", "vero_id", "vero_conv", "oly_anon_id", "oly_enc_id",
    "rb_clickid", "wickedid", "ncid", "sc_cid", "cmpid", "trk_*", "spm", "scm", "_branch_match_id", "_branch_referrer",
    "__cft__*", "__tn__", "epik",
];

/// Host rule → extra params. `name.*` = any TLD chain; else host + subdomains.
const SITES: &[(&str, &[&str])] = &[
    ("youtube.com", &["si", "feature", "pp", "embeds_referring_euri", "source_ve_path"]),
    ("youtu.be", &["si", "feature"]),
    ("spotify.com", &["si", "nd", "dlsi"]),
    ("twitter.com", &["s", "t", "ref_src", "ref_url"]),
    ("x.com", &["s", "t", "ref_src", "ref_url"]),
    ("instagram.com", &["img_index", "ig_rid"]),
    ("facebook.com", &["ref", "refsrc", "hc_ref", "__xts__*", "rdid", "share_url"]),
    ("reddit.com", &["share_id", "ref", "ref_source", "ref_campaign", "rdt", "$deep_link", "correlation_id"]),
    (
        "tiktok.com",
        &["_r", "_t", "is_from_webapp", "sender_device", "is_copy_url", "share_*", "u_code", "preview_pb", "tt_from"],
    ),
    (
        "amazon.*",
        &[
            "ref", "ref_", "pd_rd_*", "pf_rd_*", "crid", "sprefix", "qid", "sr", "dib", "dib_tag", "_encoding", "content-id",
            "linkcode", "linkid", "spla",
        ],
    ),
    ("linkedin.com", &["trk", "trkinfo", "trackingid", "lipi", "rcm", "midtoken", "midsig", "otptoken"]),
    ("aliexpress.com", &["aff_*", "sk", "algo_*", "btsid", "ws_ab_test", "pdp_*", "gatewayadapt"]),
    ("ebay.*", &["_trkparms", "_trksid", "hash", "amdata", "mkcid", "mkevt", "mkrid", "campid", "toolid", "customid"]),
    ("twitch.tv", &["tt_medium", "tt_content"]),
    ("bing.com", &["form", "cvid", "pq", "sk", "sc", "qs", "sp", "ghc", "lq"]),
    (
        "google.*",
        &[
            "ved", "ei", "gs_lcp", "gs_lp", "sclient", "oq", "aqs", "uact", "bih", "biw", "sxsrf", "sca_esv", "sca_upv",
            "iflsig", "rlz", "gs_l",
        ],
    ),
    ("medium.com", &["source"]),
    ("pinterest.*", &["invite_code", "sender"]),
];

#[derive(Default)]
pub struct Matcher {
    exact: Vec<String>,
    prefixes: Vec<String>,
}

impl Matcher {
    pub fn new<S: AsRef<str>>(list: &[S]) -> Self {
        let mut m = Matcher::default();
        for k in list {
            let k = k.as_ref().trim().to_lowercase();
            if k.is_empty() {
                continue;
            }
            match k.strip_suffix('*') {
                Some(p) => m.prefixes.push(p.to_owned()),
                None => m.exact.push(k),
            }
        }
        m
    }
    /// From the user's "extra params" setting (comma separated).
    pub fn from_setting(s: &str) -> Self {
        Self::new(&s.split(',').collect::<Vec<_>>())
    }
    fn hit(&self, k: &str) -> bool {
        self.exact.iter().any(|e| e == k) || self.prefixes.iter().any(|p| k.starts_with(p.as_str()))
    }
}

static GLOBAL_M: LazyLock<Matcher> = LazyLock::new(|| Matcher::new(GLOBAL));
static SITE_M: LazyLock<Vec<(Regex, Matcher)>> = LazyLock::new(|| {
    SITES
        .iter()
        .map(|(host, list)| {
            let re = match host.strip_suffix(".*") {
                Some(base) => format!(r"(?:^|\.){}\.[a-z.]+$", regex::escape(base)),
                None => format!(r"(?:^|\.){}$", regex::escape(host)),
            };
            (Regex::new(&re).unwrap(), Matcher::new(list))
        })
        .collect()
});
static AMAZON: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|\.)amazon\.").unwrap());
static AMAZON_REF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/ref=[^/?#]*").unwrap());
static URL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"https?://[^\s<>]+").unwrap());
static CODE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)```.*?```|`[^`\n]*`").unwrap());
static TAIL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"[).,!?:;'"\]]+$"#).unwrap());

fn decode_key(k: &str) -> String {
    let k = k.replace('+', " ");
    let bytes = k.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(v) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or(k).to_lowercase()
}

/// Clean one URL. Returns it unchanged unless something was removed; the
/// remaining query keeps its exact encoding.
pub fn clean_url(raw: &str, extra: &Matcher) -> String {
    let Ok(url) = url::Url::parse(raw) else { return raw.to_owned() };
    if !matches!(url.scheme(), "http" | "https") {
        return raw.to_owned();
    }
    let host = url.host_str().unwrap_or("").to_lowercase();
    let site: Vec<&Matcher> = SITE_M.iter().filter(|(re, _)| re.is_match(&host)).map(|(_, m)| m).collect();
    let mut out = raw.to_owned();
    let mut changed = false;
    if let Some(qi) = raw.find('?') {
        let hi = raw[qi..].find('#').map(|h| h + qi);
        let query = &raw[qi + 1..hi.unwrap_or(raw.len())];
        let hash = hi.map(|h| &raw[h..]).unwrap_or("");
        let kept: Vec<&str> = query
            .split('&')
            .filter(|part| {
                if part.is_empty() {
                    changed = true;
                    return false;
                }
                let k = decode_key(part.split('=').next().unwrap_or(""));
                let drop = GLOBAL_M.hit(&k) || extra.hit(&k) || site.iter().any(|m| m.hit(&k));
                changed |= drop;
                !drop
            })
            .collect();
        if changed {
            out = format!("{}{}{}", &raw[..qi], if kept.is_empty() { String::new() } else { format!("?{}", kept.join("&")) }, hash);
        }
    }
    if AMAZON.is_match(&host) {
        let next = AMAZON_REF.replace(&out, "").into_owned();
        if next != out {
            out = next;
            changed = true;
        }
    }
    if changed { out } else { raw.to_owned() }
}

/// Clean every link in a message body, leaving code spans/blocks alone.
pub fn clean_text(text: &str, extra: &Matcher) -> String {
    if !text.contains("://") {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let clean_part = |s: &str, out: &mut String| {
        let mut l = 0;
        for m in URL_RE.find_iter(s) {
            out.push_str(&s[l..m.start()]);
            let u = m.as_str();
            let tail = TAIL_RE.find(u).map(|t| t.as_str()).unwrap_or("");
            let core = &u[..u.len() - tail.len()];
            out.push_str(&clean_url(core, extra));
            out.push_str(tail);
            l = m.end();
        }
        out.push_str(&s[l..]);
    };
    for c in CODE_RE.find_iter(text) {
        clean_part(&text[last..c.start()], &mut out);
        out.push_str(c.as_str());
        last = c.end();
    }
    clean_part(&text[last..], &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn c(s: &str) -> String {
        clean_text(s, &Matcher::default())
    }
    #[test]
    fn strips_global_and_site_params() {
        assert_eq!(c("https://a.com/x?utm_source=y&id=3"), "https://a.com/x?id=3");
        assert_eq!(c("https://youtu.be/abc?si=XYZ"), "https://youtu.be/abc");
        assert_eq!(c("https://www.youtube.com/watch?v=1&si=2&t=5"), "https://www.youtube.com/watch?v=1&t=5");
        assert_eq!(c("https://music.youtube.com/watch?v=1&feature=share"), "https://music.youtube.com/watch?v=1");
        assert_eq!(c("https://x.com/u/status/1?s=20&t=abc"), "https://x.com/u/status/1");
        // "s" is only stripped on x.com/twitter, not elsewhere.
        assert_eq!(c("https://example.com/?s=search"), "https://example.com/?s=search");
    }
    #[test]
    fn keeps_encoding_hash_and_punctuation() {
        assert_eq!(c("see https://a.com/p?q=a%20b&fbclid=1#frag."), "see https://a.com/p?q=a%20b#frag.");
        assert_eq!(c("(https://a.com/?gclid=x)"), "(https://a.com/)");
        assert_eq!(c("https://a.com/?UTM_Source=x"), "https://a.com/");
        assert_eq!(c("https://a.com/?utm%5Fsource=x"), "https://a.com/");
    }
    #[test]
    fn amazon_path_ref_and_tlds() {
        assert_eq!(c("https://www.amazon.co.uk/dp/B00/ref=sr_1_1?qid=1&k=v"), "https://www.amazon.co.uk/dp/B00?k=v");
    }
    #[test]
    fn code_is_untouched() {
        let s = "`https://a.com/?utm_x=1` and ```\nhttps://a.com/?fbclid=2\n``` but https://a.com/?fbclid=3";
        assert_eq!(c(s), "`https://a.com/?utm_x=1` and ```\nhttps://a.com/?fbclid=2\n``` but https://a.com/");
    }
    #[test]
    fn extra_params_and_unchanged() {
        let m = Matcher::from_setting("ref, track_*");
        assert_eq!(clean_text("https://a.com/?ref=1&track_me=2&ok=3", &m), "https://a.com/?ok=3");
        assert_eq!(c("no links here"), "no links here");
        assert_eq!(c("<https://a.com/?utm_a=1>"), "<https://a.com/>");
        assert_eq!(c("mailto://x?utm_a=1"), "mailto://x?utm_a=1");
    }
}
