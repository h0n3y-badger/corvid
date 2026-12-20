//! Logging in natively, and keeping the token safe.
//!
//! corvid is not a browser: the token never sits in a plaintext file.
//! Storage, in order of preference (`TokenStorage`):
//!   1. Secret Service (org.freedesktop.secrets: KWallet/ksecretd,
//!      KeePassXC, GNOME Keyring) — item labelled "corvid Discord token",
//!      attributes {application: "corvid", kind: "discord-token"}.
//!   2. Passphrase-encrypted file `<data_dir>/native/token.enc` (0600, dir
//!      0700): Argon2id (m=64 MiB, t=3, p=1, random 16-byte salt) →
//!      XChaCha20-Poly1305 (random nonce), versioned header. Wrong
//!      passphrase = AEAD failure, never a partial token.
//!   3. Session only: nothing stored.
//!
//! In memory the token is `Zeroizing<String>`; Debug is redacted; it goes
//! into HTTP as a sensitive header value and is never logged. The native
//! binary also calls `harden_process()` at startup.
//!
//! ## token.enc format (version 1)
//!
//! ```text
//! offset size
//!      0    8  magic "CRVDTOK\0"
//!      8    1  format version = 1
//!      9    1  kdf id = 1 (Argon2id v0x13)
//!     10    4  m_cost KiB (u32 LE)     = 65536
//!     14    4  t_cost (u32 LE)         = 3
//!     18    4  parallelism (u32 LE)    = 1
//!     22   16  salt (random)
//!     38   24  XChaCha20-Poly1305 nonce (random)
//!     62    …  ciphertext + 16-byte tag; AAD = bytes 0..62
//! ```
//! Reading refuses KDF parameters outside sane bounds (a tampered header
//! can't make us allocate gigabytes), symlinks, and anything shorter than
//! header + tag.
// SPDX-License-Identifier: MIT

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use zeroize::{Zeroize, Zeroizing};

/// A user token. Debug never prints it; the buffer is wiped on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct Token(pub Zeroizing<String>);
impl Token {
    pub fn new(s: String) -> Self {
        Token(Zeroizing::new(s))
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}
impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Token(<redacted>)")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum TokenStorage {
    Keyring,
    /// Encrypted file; the passphrase is used once and wiped.
    Passphrase(Zeroizing<String>),
    SessionOnly,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StoredToken {
    Found(Token),
    /// token.enc exists: ask for the passphrase, then `unlock_token`.
    NeedPassphrase,
    None,
}

const SECRETS_NAME: &str = "org.freedesktop.secrets";
const KEYRING_LABEL: &str = "corvid Discord token";
const KEYRING_ATTRS: [(&str, &str); 2] = [("application", "corvid"), ("kind", "discord-token")];
/// Activatable names of Secret Service providers that don't ship an
/// org.freedesktop.secrets activation file.
const SECRETS_PROVIDERS: &[&str] = &["org.kde.secretservicecompat"];
const KEYRING_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// Keyring operations may show an unlock prompt; give the user time.
const KEYRING_OP_TIMEOUT: Duration = Duration::from_secs(120);

fn native_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("native")
}

fn token_file(data_dir: &Path) -> PathBuf {
    native_dir(data_dir).join("token.enc")
}

// ---- secret service ---------------------------------------------------

async fn session_bus() -> Result<zbus::Connection, String> {
    if crate::offline::refuse("Secret Service (D-Bus)") {
        return Err(crate::offline::REFUSED.into());
    }
    zbus::connection::Builder::session()
                .method_timeout(KEYRING_PROBE_TIMEOUT)
        .build()
        .await
        .map_err(|e| format!("session bus: {e}"))
}

async fn probe_keyring() -> bool {
    let Ok(conn) = session_bus().await else { return false };
    let Ok(dbus) = zbus::fdo::DBusProxy::new(&conn).await else { return false };
    let Ok(name) = zbus::names::WellKnownName::try_from(SECRETS_NAME) else { return false };
    if dbus.name_has_owner(name.clone().into()).await.unwrap_or(false) {
        return true;
    }
    // D-Bus activation: fails fast (ServiceUnknown) when nothing provides
    // org.freedesktop.secrets, or starts the provider when one is installed.
    if dbus.start_service_by_name(name.clone(), 0).await.is_ok() && dbus.name_has_owner(name.clone().into()).await.unwrap_or(false) {
        return true;
    }
    // Providers that claim org.freedesktop.secrets only once running but
    // are activatable under their own name (KWallet 6: ksecretd via
    // org.kde.secretservicecompat; no .service file for the standard name).
    let mut started = false;
    for provider in SECRETS_PROVIDERS {
        if let Ok(p) = zbus::names::WellKnownName::try_from(*provider) {
            started |= dbus.start_service_by_name(p, 0).await.is_ok();
        }
    }
    if !started {
        return false;
    }
    // The provider registers the standard name shortly after it starts.
    for _ in 0..20 {
        if dbus.name_has_owner(name.clone().into()).await.unwrap_or(false) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// Secret Service reachable right now (tries D-Bus activation first).
pub async fn keyring_available() -> bool {
    if crate::offline::refuse("probing the keyring") {
        return false;
    }
    crate::runtime::run(async { tokio::time::timeout(KEYRING_PROBE_TIMEOUT, probe_keyring()).await.unwrap_or(false) })
        .await
        .unwrap_or(false)
}

async fn keyring_collection() -> Result<oo7::dbus::Collection, String> {
    if crate::offline::refuse("Secret Service keyring") {
        return Err(crate::offline::REFUSED.into());
    }
    let conn = zbus::connection::Builder::session()
                .method_timeout(KEYRING_OP_TIMEOUT)
        .build()
        .await
        .map_err(|e| format!("session bus: {e}"))?;
    let svc = oo7::dbus::Service::new_with_connection(&conn).await.map_err(|e| format!("secret service: {e}"))?;
    let col = svc.default_collection().await.map_err(|e| format!("keyring collection: {e}"))?;
    if col.is_locked().await.unwrap_or(false) {
        col.unlock(None).await.map_err(|e| format!("keyring unlock: {e}"))?;
    }
    Ok(col)
}

async fn keyring_load() -> Result<Option<Token>, String> {
    let col = keyring_collection().await?;
    let items = col.search_items(&KEYRING_ATTRS).await.map_err(|e| format!("keyring search: {e}"))?;
    let Some(item) = items.into_iter().next() else { return Ok(None) };
    if item.is_locked().await.unwrap_or(false) {
        item.unlock(None).await.map_err(|e| format!("keyring unlock: {e}"))?;
    }
    let secret = item.secret().await.map_err(|e| format!("keyring read: {e}"))?;
    let bytes = Zeroizing::new(secret.as_bytes().to_vec());
    match std::str::from_utf8(&bytes) {
        Ok(s) if !s.is_empty() => Ok(Some(Token::new(s.to_owned()))),
        _ => Err("keyring item is not a token".into()),
    }
}

async fn keyring_save(token: &Token) -> Result<(), String> {
    let col = keyring_collection().await?;
    col.create_item(KEYRING_LABEL, &KEYRING_ATTRS, oo7::Secret::text(token.expose()), true, None)
        .await
        .map_err(|e| format!("keyring write: {e}"))?;
    Ok(())
}

async fn keyring_delete() -> Result<(), String> {
    let col = keyring_collection().await?;
    for item in col.search_items(&KEYRING_ATTRS).await.map_err(|e| format!("keyring search: {e}"))? {
        item.delete(None).await.map_err(|e| format!("keyring delete: {e}"))?;
    }
    Ok(())
}

// ---- encrypted file ---------------------------------------------------

const MAGIC: &[u8; 8] = b"CRVDTOK\0";
const VERSION: u8 = 1;
const KDF_ARGON2ID: u8 = 1;
const HEADER_LEN: usize = 8 + 1 + 1 + 4 + 4 + 4 + 16 + 24;
const TAG_LEN: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KdfParams {
    pub m_kib: u32,
    pub t: u32,
    pub p: u32,
}

pub const DEFAULT_KDF: KdfParams = KdfParams { m_kib: 64 * 1024, t: 3, p: 1 };

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileError {
    WrongPassphrase,
    Corrupt(&'static str),
    Io(String),
}

impl std::fmt::Display for FileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FileError::WrongPassphrase => f.write_str("wrong passphrase (or the token file was modified)"),
            FileError::Corrupt(why) => write!(f, "token file is damaged: {why}"),
            FileError::Io(e) => write!(f, "token file: {e}"),
        }
    }
}

fn derive_key(passphrase: &str, salt: &[u8], kdf: KdfParams) -> Result<Zeroizing<[u8; 32]>, FileError> {
    let params = argon2::Params::new(kdf.m_kib, kdf.t, kdf.p, Some(32)).map_err(|_| FileError::Corrupt("kdf params"))?;
    let a = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
    let mut key = Zeroizing::new([0u8; 32]);
    a.hash_password_into(passphrase.as_bytes(), salt, key.as_mut()).map_err(|_| FileError::Corrupt("kdf"))?;
    Ok(key)
}

fn random_bytes<const N: usize>() -> Result<[u8; N], FileError> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|_| FileError::Io("no randomness".into()))?;
    Ok(b)
}

/// Encrypt `token` under `passphrase` (file format above).
pub fn encrypt_token(token: &Token, passphrase: &str, kdf: KdfParams) -> Result<Vec<u8>, FileError> {
    use chacha20poly1305::aead::{Aead, KeyInit, Payload};
    let salt: [u8; 16] = random_bytes()?;
    let nonce: [u8; 24] = random_bytes()?;
    let mut header = Vec::with_capacity(HEADER_LEN);
    header.extend_from_slice(MAGIC);
    header.push(VERSION);
    header.push(KDF_ARGON2ID);
    header.extend_from_slice(&kdf.m_kib.to_le_bytes());
    header.extend_from_slice(&kdf.t.to_le_bytes());
    header.extend_from_slice(&kdf.p.to_le_bytes());
    header.extend_from_slice(&salt);
    header.extend_from_slice(&nonce);
    debug_assert_eq!(header.len(), HEADER_LEN);
    let key = derive_key(passphrase, &salt, kdf)?;
    let k: &[u8; 32] = &key;
    let cipher = chacha20poly1305::XChaCha20Poly1305::new(k.into());
    let ct = cipher
        .encrypt(&nonce.into(), Payload { msg: token.expose().as_bytes(), aad: &header })
        .map_err(|_| FileError::Corrupt("encrypt"))?;
    let mut out = header;
    out.extend_from_slice(&ct);
    Ok(out)
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// Decrypt a token.enc blob.
pub fn decrypt_token(data: &[u8], passphrase: &str) -> Result<Token, FileError> {
    use chacha20poly1305::aead::{Aead, KeyInit, Payload};
    if data.len() < HEADER_LEN + TAG_LEN {
        return Err(FileError::Corrupt("truncated"));
    }
    if &data[..8] != MAGIC {
        return Err(FileError::Corrupt("not a corvid token file"));
    }
    if data[8] != VERSION {
        return Err(FileError::Corrupt("unsupported version"));
    }
    if data[9] != KDF_ARGON2ID {
        return Err(FileError::Corrupt("unknown kdf"));
    }
    let kdf = KdfParams { m_kib: u32_at(data, 10), t: u32_at(data, 14), p: u32_at(data, 18) };
    if !(8 * 1024..=1024 * 1024).contains(&kdf.m_kib) || !(1..=16).contains(&kdf.t) || !(1..=8).contains(&kdf.p) {
        return Err(FileError::Corrupt("kdf parameters out of range"));
    }
    let salt = &data[22..38];
    let nonce: [u8; 24] = data[38..62].try_into().map_err(|_| FileError::Corrupt("nonce"))?;
    let key = derive_key(passphrase, salt, kdf)?;
    let k: &[u8; 32] = &key;
    let cipher = chacha20poly1305::XChaCha20Poly1305::new(k.into());
    let mut pt = cipher
        .decrypt(&nonce.into(), Payload { msg: &data[HEADER_LEN..], aad: &data[..HEADER_LEN] })
        .map_err(|_| FileError::WrongPassphrase)?;
    let tok = match std::str::from_utf8(&pt) {
        Ok(s) => Token::new(s.to_owned()),
        Err(_) => {
            pt.zeroize();
            return Err(FileError::Corrupt("not text"));
        }
    };
    pt.zeroize();
    Ok(tok)
}

/// Create `dir` (and parents) and force it to 0700.
pub(crate) fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    if !dir.exists() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(std::io::Error::other("not a directory"));
    }
    if meta.permissions().mode() & 0o777 != 0o700 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Write via a temp file in the same dir (O_EXCL, `mode`), fsync, rename,
/// fsync the dir.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    let dir = path.parent().ok_or_else(|| std::io::Error::other("no parent dir"))?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = dir.join(format!(".{name}.{}.{:x}.tmp", std::process::id(), rand::random::<u64>()));
    let res = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)?;
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn read_token_file(path: &Path) -> Result<Zeroizing<Vec<u8>>, FileError> {
    if crate::offline::refuse("reading the token file") {
        return Err(FileError::Io(crate::offline::REFUSED.into()));
    }
    use std::io::Read;
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| FileError::Io(e.kind().to_string()))?;
    let meta = f.metadata().map_err(|e| FileError::Io(e.kind().to_string()))?;
    if meta.len() > 64 * 1024 {
        return Err(FileError::Corrupt("too large"));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        log::warn!("token.enc was readable by others; fixing permissions");
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    let mut buf = Zeroizing::new(Vec::with_capacity(meta.len() as usize));
    f.read_to_end(&mut buf).map_err(|e| FileError::Io(e.kind().to_string()))?;
    Ok(buf)
}

/// Write the encrypted token file (0600 in a 0700 dir).
pub fn save_token_file(data_dir: &Path, token: &Token, passphrase: &str, kdf: KdfParams) -> Result<(), FileError> {
    if crate::offline::refuse("writing the token file") {
        return Err(FileError::Io(crate::offline::REFUSED.into()));
    }
    let blob = encrypt_token(token, passphrase, kdf)?;
    ensure_private_dir(&native_dir(data_dir)).map_err(|e| FileError::Io(e.kind().to_string()))?;
    write_atomic(&token_file(data_dir), &blob, 0o600).map_err(|e| FileError::Io(e.kind().to_string()))
}

pub fn load_token_file(data_dir: &Path, passphrase: &str) -> Result<Token, FileError> {
    let data = read_token_file(&token_file(data_dir))?;
    decrypt_token(&data, passphrase)
}

/// Overwrite with zeros, fsync, unlink. Missing file = Ok.
fn shred_token_file(data_dir: &Path) -> std::io::Result<()> {
    let path = token_file(data_dir);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.is_file()
        && let Ok(mut f) = std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NOFOLLOW).open(&path)
    {
        let zeros = vec![0u8; meta.len() as usize];
        let _ = f.write_all(&zeros);
        let _ = f.sync_all();
    }
    std::fs::remove_file(&path)
}

// ---- public storage API -----------------------------------------------

/// Keyring first, then the encrypted file. Never fails loudly: errors are
/// logged (without secrets) and reported as None.
pub async fn load_token(data_dir: &Path) -> StoredToken {
    if crate::offline::refuse("loading the stored token") {
        return StoredToken::None;
    }
    let data_dir = data_dir.to_owned();
    crate::runtime::run(async move {
        if tokio::time::timeout(KEYRING_PROBE_TIMEOUT, probe_keyring()).await.unwrap_or(false) {
            match tokio::time::timeout(KEYRING_OP_TIMEOUT, keyring_load()).await {
                Ok(Ok(Some(t))) => return StoredToken::Found(t),
                Ok(Ok(None)) => {}
                Ok(Err(e)) => log::warn!("{e}"),
                Err(_) => log::warn!("keyring timed out"),
            }
        }
        if token_file(&data_dir).exists() { StoredToken::NeedPassphrase } else { StoredToken::None }
    })
    .await
    .unwrap_or(StoredToken::None)
}

pub async fn unlock_token(data_dir: &Path, passphrase: &str) -> Result<Token, String> {
    if crate::offline::refuse("unlocking the token file") {
        return Err(crate::offline::REFUSED.into());
    }
    let data_dir = data_dir.to_owned();
    let pass = Zeroizing::new(passphrase.to_owned());
    // Argon2 with 64 MiB takes a moment: keep it off the UI thread.
    crate::runtime::run(async move {
        tokio::task::spawn_blocking(move || load_token_file(&data_dir, &pass).map_err(|e| e.to_string()))
            .await
            .unwrap_or_else(|_| Err("unlock failed".into()))
    })
    .await
    .unwrap_or_else(|| Err("unlock failed".into()))
}

/// Store with `how`, and remove the token from the other backend so only
/// one copy exists.
pub async fn save_token(data_dir: &Path, token: &Token, how: TokenStorage) -> Result<(), String> {
    if crate::offline::refuse("saving the token") {
        return Err(crate::offline::REFUSED.into());
    }
    let data_dir = data_dir.to_owned();
    let token = token.clone();
    crate::runtime::run(async move {
        let keyring = tokio::time::timeout(KEYRING_PROBE_TIMEOUT, probe_keyring()).await.unwrap_or(false);
        match how {
            TokenStorage::Keyring => {
                if !keyring {
                    return Err("no Secret Service keyring is available".to_owned());
                }
                tokio::time::timeout(KEYRING_OP_TIMEOUT, keyring_save(&token))
                    .await
                    .map_err(|_| "keyring timed out".to_owned())??;
                shred_token_file(&data_dir).map_err(|e| format!("removing old token file: {}", e.kind()))?;
                Ok(())
            }
            TokenStorage::Passphrase(pass) => {
                if pass.chars().count() < 8 {
                    return Err("passphrase must be at least 8 characters".to_owned());
                }
                let dd = data_dir.clone();
                tokio::task::spawn_blocking(move || save_token_file(&dd, &token, &pass, DEFAULT_KDF))
                    .await
                    .map_err(|_| "saving failed".to_owned())?
                    .map_err(|e| e.to_string())?;
                if keyring && let Err(e) = keyring_delete().await {
                    log::warn!("{e}");
                }
                Ok(())
            }
            TokenStorage::SessionOnly => {
                if keyring && let Err(e) = keyring_delete().await {
                    log::warn!("{e}");
                }
                shred_token_file(&data_dir).map_err(|e| format!("removing token file: {}", e.kind()))
            }
        }
    })
    .await
    .unwrap_or_else(|| Err("saving failed".into()))
}

/// Logout: delete from keyring and file (overwrite file before unlinking).
pub async fn delete_token(data_dir: &Path) -> Result<(), String> {
    if crate::offline::refuse("deleting the stored token") {
        return Err(crate::offline::REFUSED.into());
    }
    let data_dir = data_dir.to_owned();
    crate::runtime::run(async move {
        let mut errs = Vec::new();
        if tokio::time::timeout(KEYRING_PROBE_TIMEOUT, probe_keyring()).await.unwrap_or(false)
            && let Err(e) = keyring_delete().await
        {
            errs.push(e);
        }
        if let Err(e) = shred_token_file(&data_dir) {
            errs.push(format!("token file: {}", e.kind()));
        }
        if errs.is_empty() { Ok(()) } else { Err(errs.join("; ")) }
    })
    .await
    .unwrap_or_else(|| Err("delete failed".into()))
}

/// PR_SET_DUMPABLE 0 (no ptrace/process_vm_readv/proc mem by same-uid
/// processes, no core dumps) + RLIMIT_CORE 0. Call first thing in main.
pub fn harden_process() {
    // SAFETY: plain syscalls with constant arguments.
    unsafe {
        if libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) != 0 {
            log::warn!("prctl(PR_SET_DUMPABLE) failed");
        }
        let lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        if libc::setrlimit(libc::RLIMIT_CORE, &lim) != 0 {
            log::warn!("setrlimit(RLIMIT_CORE) failed");
        }
    }
}

static PORTAL_WINDOWS: std::sync::Mutex<usize> = std::sync::Mutex::new(0);

/// xdg-desktop-portal identifies a host app by opening `/proc/<pid>/root`,
/// which a non-dumpable process forbids ("Portal operation not allowed:
/// Unable to open /proc/N/root"). It does that once per D-Bus connection and
/// caches the answer, so hold this across the *first* request on a
/// connection only (e.g. ScreenCast.CreateSession) and drop it before any
/// dialog waits on the user. Dropping the last one restores non-dumpable.
pub struct PortalWindow(());

impl PortalWindow {
    pub fn open() -> Self {
        let mut n = PORTAL_WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
        if *n == 0 {
            // SAFETY: plain syscall with constant arguments.
            unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0) };
        }
        *n += 1;
        PortalWindow(())
    }
}

impl Drop for PortalWindow {
    fn drop(&mut self) {
        let mut n = PORTAL_WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
        *n -= 1;
        if *n == 0 {
            // SAFETY: plain syscall with constant arguments.
            unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
        }
    }
}

/// Whether the process is currently dumpable (tests / diagnostics).
pub fn is_dumpable() -> bool {
    // SAFETY: plain syscall with constant arguments.
    unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) == 1 }
}

// ---- login ------------------------------------------------------------

/// QR login (remote auth gateway, the flow the web client's QR code uses).
#[derive(Debug, Clone, PartialEq)]
pub enum QrEvent {
    /// Show this as a QR code: "https://discord.com/ra/<fingerprint>".
    Code(String),
    /// Phone scanned it; show who is confirming.
    Scanned { username: String, avatar_url: Option<String> },
    Done(Token),
    /// Code expired / cancelled on the phone / error: the UI may restart.
    Failed(String),
}

/// Password login result.
#[derive(Debug, Clone, PartialEq)]
pub enum LoginResult {
    Done(Token),
    /// 2FA needed: ticket + which methods (totp, sms, backup, webauthn).
    Mfa { ticket: String, totp: bool, sms: bool, backup: bool },
    /// hCaptcha required: corvid can't solve it natively → use QR login or
    /// the web-view login.
    Captcha,
    Failed(String),
}

/// Start a QR login. Runs on the shared corvid-discord runtime; drop the
/// receiver to cancel.
pub fn qr_login(config: &crate::ClientConfig) -> async_channel::Receiver<QrEvent> {
    let (tx, rx) = async_channel::unbounded();
    if crate::offline::refuse("QR login") {
        let _ = tx.try_send(QrEvent::Failed(crate::offline::REFUSED.into()));
        return rx;
    }
    let config = config.clone();
    crate::runtime::runtime().spawn(async move {
        crate::remote_auth::run(config, tx).await;
    });
    rx
}

/// Unauthenticated HTTP for login, with the web client's headers and an
/// X-Fingerprint from /experiments as the web login page fetches.
pub(crate) async fn login_http(config: &crate::ClientConfig) -> Result<crate::rest::Http, String> {
    let client = crate::rest::build_client(&config.proxy)?;
    let build = crate::props::resolve_build_number(&client, &config.data_dir, &config.locale).await;
    let props = std::sync::Arc::new(crate::props::Props::new(build, &config.locale));
    let http = crate::rest::Http::new(client, props, None);
    if let Ok(v) = http.get("/experiments?with_guild_experiments=true").await
        && let Some(fp) = v.get("fingerprint").and_then(|f| f.as_str())
    {
        *http.fingerprint.lock() = Some(fp.to_owned());
    }
    Ok(http)
}

/// ticket -> login_instance_id from the password step, needed by the MFA step.
fn login_instances() -> &'static parking_lot::Mutex<std::collections::HashMap<String, String>> {
    static M: std::sync::OnceLock<parking_lot::Mutex<std::collections::HashMap<String, String>>> = std::sync::OnceLock::new();
    M.get_or_init(Default::default)
}

pub(crate) fn interpret_login(status: u16, body: &serde_json::Value) -> LoginResult {
    use serde_json::Value;
    if body.get("captcha_key").is_some() || body.get("captcha_sitekey").is_some() {
        return LoginResult::Captcha;
    }
    if (200..300).contains(&status) {
        if let Some(t) = body.get("token").and_then(Value::as_str).filter(|t| !t.is_empty()) {
            return LoginResult::Done(Token::new(t.to_owned()));
        }
        if body.get("mfa").and_then(Value::as_bool).unwrap_or(false)
            && let Some(ticket) = body.get("ticket").and_then(Value::as_str)
        {
            if let Some(li) = body.get("login_instance_id").and_then(Value::as_str) {
                let mut m = login_instances().lock();
                if m.len() > 16 {
                    m.clear();
                }
                m.insert(ticket.to_owned(), li.to_owned());
            }
            let flag = |k: &str| body.get(k).and_then(Value::as_bool).unwrap_or(false);
            return LoginResult::Mfa { ticket: ticket.to_owned(), totp: flag("totp"), sms: flag("sms"), backup: flag("backup") };
        }
        return LoginResult::Failed("unexpected login response".into());
    }
    // {"code":50035,"errors":{"login":{"_errors":[{"code":"INVALID_LOGIN","message":"Login or password is invalid."}]}}}
    let field_msg = body.get("errors").and_then(|e| {
        e.as_object()?.values().find_map(|f| f.get("_errors")?.get(0)?.get("message")?.as_str().map(str::to_owned))
    });
    let msg = field_msg
        .or_else(|| body.get("message").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| format!("login failed (HTTP {status})"));
    LoginResult::Failed(msg)
}

/// Email/phone + password login (executor-agnostic future).
pub async fn password_login(config: &crate::ClientConfig, login: &str, password: &str) -> LoginResult {
    if crate::offline::refuse("password login") {
        return LoginResult::Failed(crate::offline::REFUSED.into());
    }
    let config = config.clone();
    let login = login.to_owned();
    let password = Zeroizing::new(password.to_owned());
    crate::runtime::run(async move {
        let http = match login_http(&config).await {
            Ok(h) => h,
            Err(e) => return LoginResult::Failed(e),
        };
        let body = serde_json::json!({
            "login": login,
            "password": &*password,
            "undelete": false,
            "login_source": null,
            "gift_code_sku_id": null,
        });
        match http.raw(reqwest::Method::POST, "/auth/login", crate::rest::Body::Json(body)).await {
            Ok(r) => interpret_login(r.status, &r.body),
            Err(e) => LoginResult::Failed(e.to_string()),
        }
    })
    .await
    .unwrap_or_else(|| LoginResult::Failed("login task failed".into()))
}

/// Finish a password login with a TOTP or backup code.
pub async fn mfa_code(config: &crate::ClientConfig, ticket: &str, code: &str, backup: bool) -> LoginResult {
    if crate::offline::refuse("MFA login") {
        return LoginResult::Failed(crate::offline::REFUSED.into());
    }
    let config = config.clone();
    let ticket = ticket.to_owned();
    let code = Zeroizing::new(code.trim().replace([' ', '-'], ""));
    crate::runtime::run(async move {
        let http = match login_http(&config).await {
            Ok(h) => h,
            Err(e) => return LoginResult::Failed(e),
        };
        let li = login_instances().lock().get(&ticket).cloned();
        let mut body = serde_json::json!({
            "code": &*code,
            "ticket": ticket,
            "login_source": null,
            "gift_code_sku_id": null,
        });
        if let Some(li) = li {
            body["login_instance_id"] = serde_json::Value::String(li);
        }
        let path = if backup { "/auth/mfa/backup" } else { "/auth/mfa/totp" };
        match http.raw(reqwest::Method::POST, path, crate::rest::Body::Json(body)).await {
            Ok(r) => {
                let res = interpret_login(r.status, &r.body);
                if matches!(res, LoginResult::Done(_)) {
                    login_instances().lock().remove(&ticket);
                }
                res
            }
            Err(e) => LoginResult::Failed(e.to_string()),
        }
    })
    .await
    .unwrap_or_else(|| LoginResult::Failed("login task failed".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Small KDF params keep the tests fast; the format and code path are
    /// the same as with DEFAULT_KDF.
    const FAST: KdfParams = KdfParams { m_kib: 8 * 1024, t: 1, p: 1 };

    #[test]
    fn roundtrip_file() {
        let dir = tempfile::tempdir().unwrap();
        let tok = Token::new("mfa.abc.def-token".into());
        save_token_file(dir.path(), &tok, "correct horse", FAST).unwrap();
        let path = token_file(dir.path());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dmode = std::fs::metadata(native_dir(dir.path())).unwrap().permissions().mode() & 0o777;
        assert_eq!(dmode, 0o700);
        let raw = std::fs::read(&path).unwrap();
        assert!(!raw.windows(tok.expose().len()).any(|w| w == tok.expose().as_bytes()), "plaintext on disk");
        assert_eq!(load_token_file(dir.path(), "correct horse").unwrap(), tok);
        // no temp files left behind
        let n = std::fs::read_dir(native_dir(dir.path())).unwrap().count();
        assert_eq!(n, 1);
    }

    #[test]
    fn default_kdf_roundtrip() {
        let tok = Token::new("t".into());
        let blob = encrypt_token(&tok, "passphrase!", DEFAULT_KDF).unwrap();
        assert_eq!(u32_at(&blob, 10), 65536);
        assert_eq!(u32_at(&blob, 14), 3);
        assert_eq!(u32_at(&blob, 18), 1);
        assert_eq!(decrypt_token(&blob, "passphrase!").unwrap(), tok);
    }

    #[test]
    fn wrong_passphrase() {
        let blob = encrypt_token(&Token::new("secret".into()), "right one", FAST).unwrap();
        assert_eq!(decrypt_token(&blob, "wrong one"), Err(FileError::WrongPassphrase));
    }

    #[test]
    fn corrupted() {
        let mut blob = encrypt_token(&Token::new("secret".into()), "pw pw pw pw", FAST).unwrap();
        // flip a ciphertext bit -> AEAD failure
        let last = blob.len() - 1;
        blob[last] ^= 1;
        assert_eq!(decrypt_token(&blob, "pw pw pw pw"), Err(FileError::WrongPassphrase));
        blob[last] ^= 1;
        // header tampering is authenticated too (salt byte)
        blob[25] ^= 0x80;
        assert_eq!(decrypt_token(&blob, "pw pw pw pw"), Err(FileError::WrongPassphrase));
        blob[25] ^= 0x80;
        // bad magic / version / absurd kdf params
        let mut b2 = blob.clone();
        b2[0] = b'X';
        assert!(matches!(decrypt_token(&b2, "pw pw pw pw"), Err(FileError::Corrupt(_))));
        let mut b3 = blob.clone();
        b3[8] = 9;
        assert!(matches!(decrypt_token(&b3, "pw pw pw pw"), Err(FileError::Corrupt(_))));
        let mut b4 = blob.clone();
        b4[10..14].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(decrypt_token(&b4, "pw pw pw pw"), Err(FileError::Corrupt(_))));
        assert_eq!(decrypt_token(&blob, "pw pw pw pw").unwrap().expose(), "secret");
    }

    #[test]
    fn truncated() {
        let blob = encrypt_token(&Token::new("secret".into()), "pw pw pw pw", FAST).unwrap();
        for n in [0, 7, 30, HEADER_LEN, HEADER_LEN + TAG_LEN - 1] {
            assert!(matches!(decrypt_token(&blob[..n], "pw pw pw pw"), Err(FileError::Corrupt(_))), "len {n}");
        }
        // cut inside the ciphertext: authenticated failure, not a partial token
        assert_eq!(decrypt_token(&blob[..blob.len() - 1], "pw pw pw pw"), Err(FileError::WrongPassphrase));
    }

    #[test]
    fn shred_and_symlink_refusal() {
        let dir = tempfile::tempdir().unwrap();
        save_token_file(dir.path(), &Token::new("x".into()), "abcdefgh", FAST).unwrap();
        shred_token_file(dir.path()).unwrap();
        assert!(!token_file(dir.path()).exists());
        shred_token_file(dir.path()).unwrap(); // idempotent
        // a symlinked token.enc is refused when reading
        let target = dir.path().join("elsewhere");
        std::fs::write(&target, b"junk").unwrap();
        std::os::unix::fs::symlink(&target, token_file(dir.path())).unwrap();
        assert!(matches!(load_token_file(dir.path(), "abcdefgh"), Err(FileError::Io(_))));
    }

    #[test]
    fn token_debug_redacted() {
        let t = Token::new("very-secret".into());
        assert_eq!(format!("{t:?}"), "Token(<redacted>)");
        let s = StoredToken::Found(t);
        assert!(!format!("{s:?}").contains("very-secret"));
    }

    #[test]
    fn login_responses() {
        use serde_json::json;
        assert_eq!(interpret_login(200, &json!({"token": "abc", "user_id": "1"})), LoginResult::Done(Token::new("abc".into())));
        assert_eq!(
            interpret_login(200, &json!({"token": null, "mfa": true, "ticket": "T", "totp": true, "sms": false, "backup": true, "login_instance_id": "L"})),
            LoginResult::Mfa { ticket: "T".into(), totp: true, sms: false, backup: true }
        );
        assert_eq!(login_instances().lock().get("T").map(String::as_str), Some("L"));
        assert_eq!(interpret_login(400, &json!({"captcha_key": ["captcha-required"], "captcha_sitekey": "x"})), LoginResult::Captcha);
        assert_eq!(
            interpret_login(400, &json!({"code": 50035, "errors": {"login": {"_errors": [{"code": "INVALID_LOGIN", "message": "Login or password is invalid."}]}}, "message": "Invalid Form Body"})),
            LoginResult::Failed("Login or password is invalid.".into())
        );
    }

    #[test]
    fn keyring_probe_is_fast() {
        // On a machine without a running Secret Service this must give up
        // within the 1.5 s budget (activation of an absent name fails fast).
        let t = std::time::Instant::now();
        let _ = crate::util::block_on(keyring_available());
        assert!(t.elapsed() < Duration::from_millis(2500));
    }
}

#[cfg(test)]
mod keyring_live {
    /// Live: is a Secret Service reachable on this session bus? Only checks
    /// name ownership (may start the provider); reads no secrets.
    /// `cargo test -p corvid-discord keyring_probe_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn keyring_probe_live() {
        let t = std::time::Instant::now();
        let ok = futures_lite_block(super::keyring_available());
        println!("keyring_available = {ok} in {:?}", t.elapsed());
    }
    fn futures_lite_block<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(f)
    }
}
