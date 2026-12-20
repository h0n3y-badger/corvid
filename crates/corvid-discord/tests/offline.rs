//! The offline lock (corvid-native's debug sandbox): once entered, no
//! client connects, no login runs and the token store is never touched.
//! Its own test binary, since the lock is process-wide and sticky.
// SPDX-License-Identifier: MIT

use corvid_discord::auth::{self, LoginResult, QrEvent, StoredToken, TokenStorage};
use corvid_discord::{offline, Client, ClientConfig, ConnectionState, Event, Token};

fn config(dir: &std::path::Path) -> ClientConfig {
    ClientConfig {
        data_dir: dir.to_owned(),
        proxy: String::new(),
        locale: "en-US".into(),
        status: corvid_discord::model::Status::Online,
        log_deletes: false,
        log_hooks: None,
    }
}

fn block<F: std::future::Future>(f: F) -> F::Output {
    corvid_discord::runtime().block_on(f)
}

#[test]
fn offline_lock_refuses_network_and_token_store() {
    let dir = std::env::temp_dir().join(format!("corvid-offline-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // A token file that must stay unread.
    let native = dir.join("native");
    std::fs::create_dir_all(&native).unwrap();

    offline::enter();
    assert!(offline::active());
    let before = offline::violations();

    // Client::start: no HTTP route, no gateway; reports LoggedOut.
    let (client, rx) = Client::start(Token::new("not-a-token".into()), config(&dir));
    let mut evs = vec![];
    while let Ok(e) = rx.try_recv() {
        evs.push(e);
    }
    assert!(evs.iter().any(|e| matches!(e, Event::Connection(ConnectionState::LoggedOut(_)))), "{evs:?}");
    // Its REST calls fail without a route.
    assert!(block(client.open_dm(corvid_discord::Id(5))).is_err());
    client.shutdown();

    // Token store: nothing is read, probed, written or deleted.
    assert!(matches!(block(auth::load_token(&dir)), StoredToken::None));
    assert!(block(auth::unlock_token(&dir, "passphrase")).is_err());
    assert!(block(auth::save_token(&dir, &Token::new("t".into()), TokenStorage::SessionOnly)).is_err());
    assert!(block(auth::delete_token(&dir)).is_err());
    assert!(!block(auth::keyring_available()));
    assert!(auth::load_token_file(&dir, "passphrase").is_err());

    // Logins refuse before any connection.
    let cfg = config(&dir);
    assert!(matches!(block(auth::password_login(&cfg, "a@b.c", "pw")), LoginResult::Failed(_)));
    assert!(matches!(block(auth::mfa_code(&cfg, "ticket", "123456", false)), LoginResult::Failed(_)));
    let qr = auth::qr_login(&cfg);
    assert!(matches!(qr.try_recv(), Ok(QrEvent::Failed(_))));

    assert!(offline::violations() > before, "refusals are counted");
    // Nothing was created in the data dir (no build-number cache, no token file).
    let made: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(made, vec![std::ffi::OsString::from("native")]);
    assert_eq!(std::fs::read_dir(&native).unwrap().count(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}
