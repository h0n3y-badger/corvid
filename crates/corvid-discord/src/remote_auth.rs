//! QR login via the remote auth gateway (wss://remote-auth-gateway.discord.gg/?v=2),
//! the flow behind the web login page's QR code:
//!
//! ```text
//! S hello {heartbeat_interval, timeout_ms}
//! C init {encoded_public_key: base64(SPKI DER of a fresh RSA-2048 key)}
//! S nonce_proof {encrypted_nonce}            (RSA-OAEP-SHA256)
//! C nonce_proof {nonce: base64url_nopad(decrypted nonce)}
//! S pending_remote_init {fingerprint}       == base64url_nopad(sha256(SPKI)); QR = https://discord.com/ra/<fp>
//! S pending_ticket {encrypted_user_payload} "id:discriminator:avatar:username"
//! S pending_login {ticket}                  -> POST /users/@me/remote-auth/login {ticket}
//!                                              -> {encrypted_token} -> decrypt -> token
//! S cancel                                   phone cancelled
//! C heartbeat / S heartbeat_ack
//! ```
//! Close codes: 4000 bad version, 4001 decode error (e.g. failed nonce
//! proof), 4002 handshake failure, 4003 timed out.
// SPDX-License-Identifier: MIT

use crate::auth::{QrEvent, Token};
use crate::client::ClientConfig;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use rsa::pkcs8::EncodePublicKey;
use serde_json::{Value, json};
use sha2::Digest;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;
use zeroize::Zeroizing;

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
const B64URL: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;

pub(crate) struct Keys {
    private: rsa::PrivateKey,
    spki_der: Vec<u8>,
}

impl Keys {
    pub fn generate() -> Result<Keys, String> {
        let private = rsa::PrivateKey::new(&mut getrandom::SysRng, 2048).map_err(|e| format!("rsa: {e}"))?;
        let spki_der = private.to_public_key().to_public_key_der().map_err(|e| format!("rsa: {e}"))?.as_bytes().to_vec();
        Ok(Keys { private, spki_der })
    }
    pub fn encoded_public_key(&self) -> String {
        B64.encode(&self.spki_der)
    }
    pub fn fingerprint(&self) -> String {
        B64URL.encode(sha2::Sha256::digest(&self.spki_der))
    }
    pub fn decrypt_b64(&self, b64: &str) -> Result<Zeroizing<Vec<u8>>, String> {
        let ct = B64.decode(b64.trim()).map_err(|_| "bad base64 from remote auth".to_owned())?;
        self.private
            .oaep_decrypt::<sha2::Sha256>(&ct)
            .map(Zeroizing::new)
            .map_err(|_| "remote auth decryption failed".to_owned())
    }
    #[cfg(test)]
    pub fn encrypt_for_test(&self, pt: &[u8]) -> String {
        B64.encode(self.private.to_public_key().oaep_encrypt::<sha2::Sha256>(pt).unwrap())
    }
}

/// "id:discriminator:avatar:username" -> (username, avatar url).
pub(crate) fn parse_user_payload(s: &str) -> Option<(String, Option<String>)> {
    let mut it = s.splitn(4, ':');
    let id = it.next()?;
    let discrim = it.next()?;
    let avatar = it.next()?;
    let username = it.next()?.to_owned();
    let avatar_url = (avatar != "0" && !avatar.is_empty()).then(|| {
        let ext = if avatar.starts_with("a_") { "gif" } else { "webp" };
        format!("https://cdn.discordapp.com/avatars/{id}/{avatar}.{ext}?size=128")
    });
    let shown = if discrim != "0" && !discrim.is_empty() { format!("{username}#{discrim}") } else { username };
    Some((shown, avatar_url))
}

fn close_reason(code: u16) -> String {
    match code {
        4000 => "remote auth: unsupported protocol version".into(),
        4001 => "remote auth: handshake rejected".into(),
        4002 => "remote auth: handshake failed".into(),
        4003 => "QR code expired".into(),
        1000 => "QR session ended".into(),
        c => format!("remote auth closed ({c})"),
    }
}

pub(crate) async fn run(config: ClientConfig, tx: async_channel::Sender<QrEvent>) {
    if let Err(e) = session(&config, &tx).await {
        let _ = tx.send(QrEvent::Failed(e)).await;
    }
}

async fn session(config: &ClientConfig, tx: &async_channel::Sender<QrEvent>) -> Result<(), String> {
    let http = crate::auth::login_http(config).await?;
    let props = http.props().clone();
    let keys = tokio::task::spawn_blocking(Keys::generate).await.map_err(|_| "keygen failed".to_owned())??;
    let mut ws = crate::ws::connect(crate::props::REMOTE_AUTH_URL, &props, &config.proxy).await?;

    let mut hb: Option<tokio::time::Interval> = None;
    let mut acked = true;
    let mut deadline = tokio::time::Instant::now() + Duration::from_secs(180);
    loop {
        let next_hb = async {
            match hb.as_mut() {
                Some(i) => {
                    i.tick().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        let msg = tokio::select! {
            m = ws.next() => m,
            _ = next_hb => {
                if !acked {
                    return Err("remote auth: connection lost".into());
                }
                acked = false;
                ws.send(Message::text(r#"{"op":"heartbeat"}"#)).await.map_err(|_| "remote auth: send failed".to_owned())?;
                continue;
            }
            _ = tokio::time::sleep_until(deadline) => return Err("QR code expired".into()),
            _ = closed(tx) => {
                let _ = ws.close(None).await;
                return Ok(());
            }
        };
        let msg = match msg {
            Some(Ok(m)) => m,
            Some(Err(_)) | None => return Err("remote auth: connection lost".into()),
        };
        let text = match msg {
            Message::Text(t) => t.as_str().to_owned(),
            Message::Close(f) => return Err(close_reason(f.map(|f| u16::from(f.code)).unwrap_or(1006))),
            _ => continue,
        };
        let v: Value = serde_json::from_str(&text).map_err(|_| "remote auth: bad message".to_owned())?;
        match v.get("op").and_then(Value::as_str).unwrap_or("") {
            "hello" => {
                let iv = v.get("heartbeat_interval").and_then(Value::as_u64).unwrap_or(41_250).max(1000);
                if let Some(t) = v.get("timeout_ms").and_then(Value::as_u64) {
                    deadline = tokio::time::Instant::now() + Duration::from_millis(t);
                }
                let first = tokio::time::Instant::now() + Duration::from_millis(rand::random_range(0..iv));
                let mut i = tokio::time::interval_at(first, Duration::from_millis(iv));
                i.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                hb = Some(i);
                let init = json!({"op": "init", "encoded_public_key": keys.encoded_public_key()});
                ws.send(Message::text(init.to_string())).await.map_err(|_| "remote auth: send failed".to_owned())?;
            }
            "heartbeat_ack" => acked = true,
            "nonce_proof" => {
                let enc = v.get("encrypted_nonce").and_then(Value::as_str).ok_or("remote auth: no nonce")?;
                let nonce = keys.decrypt_b64(enc)?;
                let proof = json!({"op": "nonce_proof", "nonce": B64URL.encode(&*nonce)});
                ws.send(Message::text(proof.to_string())).await.map_err(|_| "remote auth: send failed".to_owned())?;
            }
            "pending_remote_init" => {
                let fp = v.get("fingerprint").and_then(Value::as_str).unwrap_or("");
                if fp != keys.fingerprint() {
                    return Err("remote auth: fingerprint mismatch".into());
                }
                let _ = tx.send(QrEvent::Code(format!("https://discord.com/ra/{fp}"))).await;
            }
            "pending_ticket" => {
                let enc = v.get("encrypted_user_payload").and_then(Value::as_str).ok_or("remote auth: no user")?;
                let pt = keys.decrypt_b64(enc)?;
                let s = String::from_utf8_lossy(&pt);
                if let Some((username, avatar_url)) = parse_user_payload(&s) {
                    let _ = tx.send(QrEvent::Scanned { username, avatar_url }).await;
                }
            }
            "pending_login" => {
                let ticket = v.get("ticket").and_then(Value::as_str).ok_or("remote auth: no ticket")?;
                let r = http
                    .raw(reqwest::Method::POST, "/users/@me/remote-auth/login", crate::rest::Body::Json(json!({"ticket": ticket})))
                    .await
                    .map_err(|e| e.to_string())?;
                if r.body.get("captcha_key").is_some() {
                    return Err("Discord wants a captcha for this login; try again later".into());
                }
                let enc = r
                    .body
                    .get("encrypted_token")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("remote auth login failed (HTTP {})", r.status))?;
                let pt = keys.decrypt_b64(enc)?;
                let tok = std::str::from_utf8(&pt).map_err(|_| "remote auth: bad token".to_owned())?;
                let _ = tx.send(QrEvent::Done(Token::new(tok.to_owned()))).await;
                let _ = ws.close(None).await;
                return Ok(());
            }
            "cancel" => return Err("Login cancelled on the phone".into()),
            _ => {}
        }
    }
}

/// Resolves when the UI dropped the receiver.
async fn closed(tx: &async_channel::Sender<QrEvent>) {
    while !tx.is_closed() {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_roundtrip_and_fingerprint() {
        let k = Keys::generate().unwrap();
        let spki = B64.decode(k.encoded_public_key()).unwrap();
        assert_eq!(spki, k.spki_der);
        // SPKI of RSA-2048 is 294 bytes
        assert_eq!(spki.len(), 294);
        let fp = k.fingerprint();
        assert_eq!(fp.len(), 43);
        assert!(!fp.contains('='));
        let ct = k.encrypt_for_test(b"nonce-bytes");
        assert_eq!(&*k.decrypt_b64(&ct).unwrap(), b"nonce-bytes");
        assert!(k.decrypt_b64("AAAA").is_err());
    }

    #[test]
    fn user_payload() {
        assert_eq!(
            parse_user_payload("123:0:abcd:corvid"),
            Some(("corvid".into(), Some("https://cdn.discordapp.com/avatars/123/abcd.webp?size=128".into())))
        );
        assert_eq!(parse_user_payload("1:1234:0:old"), Some(("old#1234".into(), None)));
        assert_eq!(parse_user_payload("1:0:a_x:name:with:colons").unwrap().0, "name:with:colons");
        assert_eq!(parse_user_payload("garbage"), None);
    }

    /// Live handshake check (network; opens ONE remote-auth session and
    /// closes it as soon as the QR fingerprint arrives). Not run by default:
    /// `cargo test -p corvid-discord live_qr_handshake -- --ignored`.
    #[test]
    #[ignore]
    fn live_qr_handshake() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::ClientConfig {
            data_dir: dir.path().to_owned(),
            proxy: String::new(),
            locale: "en-US".into(),
            status: crate::model::Status::Online,
            log_deletes: false,
            log_hooks: None,
        };
        let (tx, rx) = async_channel::unbounded();
        let task = crate::runtime().spawn(run(config, tx));
        let first = crate::util::block_on(async { rx.recv().await });
        drop(rx); // closes the session
        task.abort();
        match first {
            Ok(crate::auth::QrEvent::Code(url)) => assert!(url.starts_with("https://discord.com/ra/"), "{url}"),
            other => panic!("handshake failed: {other:?}"),
        }
    }
}
