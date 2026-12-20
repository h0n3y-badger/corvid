//! Files "uploaded" in the sandbox: kept by attachment path so the image
//! loader shows the real picture instead of a synthesized one (and saved in
//! the sandbox dir so they survive a restart).
// SPDX-License-Identifier: MIT

use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

static BLOBS: OnceLock<Mutex<HashMap<String, Arc<Vec<u8>>>>> = OnceLock::new();
static DIR: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

fn blobs() -> &'static Mutex<HashMap<String, Arc<Vec<u8>>>> {
    BLOBS.get_or_init(Default::default)
}

/// Where blobs are written (`<sandbox dir>/blobs`); None = memory only.
pub fn set_dir(dir: Option<PathBuf>) {
    *DIR.get_or_init(Default::default).lock() = dir;
}

fn dir() -> Option<PathBuf> {
    DIR.get().and_then(|d| d.lock().clone())
}

/// `/attachments/<channel>/<id>/<name>` of a CDN or media-proxy URL.
pub fn key(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    let p = u.path();
    p.starts_with("/attachments/").then(|| p.to_owned())
}

fn file_for(key: &str) -> Option<PathBuf> {
    let h = Sha256::digest(key.as_bytes());
    let name: String = h.iter().take(16).map(|b| format!("{b:02x}")).collect();
    Some(dir()?.join(name))
}

pub fn put(url: &str, bytes: Vec<u8>) {
    let Some(k) = key(url) else { return };
    if let Some(f) = file_for(&k) {
        if let Some(d) = f.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(&f, &bytes);
    }
    blobs().lock().insert(k, Arc::new(bytes));
}

pub fn get(url: &str) -> Option<Arc<Vec<u8>>> {
    let k = key(url)?;
    if let Some(b) = blobs().lock().get(&k) {
        return Some(b.clone());
    }
    let bytes = std::fs::read(file_for(&k)?).ok()?;
    let b = Arc::new(bytes);
    blobs().lock().insert(k, b.clone());
    Some(b)
}

pub fn clear() {
    blobs().lock().clear();
    // Only the blob files we name (32 hex chars), never anything else.
    let Some(d) = dir() else { return };
    let Ok(rd) = std::fs::read_dir(&d) else { return };
    for e in rd.flatten() {
        let n = e.file_name();
        let n = n.to_string_lossy();
        if n.len() == 32 && n.bytes().all(|b| b.is_ascii_hexdigit()) && e.file_type().is_ok_and(|t| t.is_file()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}
