//! AnonymiseFileNames: upload files under another name, extension kept.
// SPDX-License-Identifier: MIT

use rand::Rng;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Method {
    /// Random [A-Za-z0-9] of this length (1..=64).
    Random(usize),
    /// Unix milliseconds of the upload.
    Timestamp,
    Fixed(String),
}

const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// Compound archive extensions survive; otherwise the last (≤10 alnum chars).
pub fn extension(name: &str) -> &str {
    let lower = name.to_ascii_lowercase();
    for c in [".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst"] {
        if lower.ends_with(c) {
            return &name[name.len() - c.len()..];
        }
    }
    match name.rfind('.') {
        Some(i) => {
            let ext = &name[i + 1..];
            if (1..=10).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_alphanumeric()) { &name[i..] } else { "" }
        }
        _ => "",
    }
}

pub fn rename(name: &str, method: &Method, now_ms: u64) -> String {
    // Discord's spoiler marker is part of the name and must stay.
    let (prefix, rest) = name.strip_prefix("SPOILER_").map(|r| ("SPOILER_", r)).unwrap_or(("", name));
    let stem = match method {
        Method::Random(n) => {
            let n = (*n).clamp(1, 64);
            let mut rng = rand::rng();
            (0..n).map(|_| CHARS[rng.random_range(0..CHARS.len())] as char).collect()
        }
        Method::Timestamp => now_ms.to_string(),
        Method::Fixed(s) => {
            let s: String = s.chars().filter(|c| !matches!(c, '/' | '\\' | '\0')).collect();
            if s.trim().is_empty() { "file".into() } else { s }
        }
    };
    format!("{prefix}{stem}{}", extension(rest))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extensions() {
        assert_eq!(extension("a.tar.gz"), ".tar.gz");
        assert_eq!(extension("photo.JPG"), ".JPG");
        assert_eq!(extension("noext"), "");
        assert_eq!(extension("weird.ext-with-dash"), "");
        assert_eq!(extension(".bashrc"), ".bashrc");
    }
    #[test]
    fn renames_keep_extension_and_spoiler() {
        let r = rename("SPOILER_secret.png", &Method::Random(8), 0);
        assert!(r.starts_with("SPOILER_") && r.ends_with(".png") && r.len() == 8 + 8 + 4, "{r}");
        assert_eq!(rename("x.mp4", &Method::Timestamp, 123), "123.mp4");
        assert_eq!(rename("x.mp4", &Method::Fixed("../evil".into()), 0), "..evil.mp4");
        assert_eq!(rename("x", &Method::Fixed(" ".into()), 0), "file");
    }
}
