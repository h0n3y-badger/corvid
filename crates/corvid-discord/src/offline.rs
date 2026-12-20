//! Process-wide offline lock for corvid-native's debug sandbox
//! (`corvid-native --debug` / `--demo`).
//!
//! Once [`enter`] has been called, nothing in this crate talks to Discord or
//! touches the stored login: `Client::start` hands back a client with no
//! HTTP route that never opens the gateway, the HTTP and WebSocket
//! constructors refuse, and the token store (Secret Service keyring and the
//! encrypted token file) is neither read, written nor probed. The lock is
//! sticky for the life of the process.
//!
//! Every refused attempt is counted ([`violations`]) and logged, so tests
//! can prove the sandbox never even tried.
// SPDX-License-Identifier: MIT

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

static OFFLINE: AtomicBool = AtomicBool::new(false);
static VIOLATIONS: AtomicUsize = AtomicUsize::new(0);

/// Switch the whole process to offline mode (irreversible).
pub fn enter() {
    if !OFFLINE.swap(true, Ordering::SeqCst) {
        log::info!("corvid-discord: offline sandbox mode, Discord and the token store are locked out");
    }
}

/// Offline mode is on.
pub fn active() -> bool {
    OFFLINE.load(Ordering::SeqCst)
}

/// How many network / token-store accesses were refused so far.
pub fn violations() -> usize {
    VIOLATIONS.load(Ordering::SeqCst)
}

/// True (and counted + logged) if `what` must not run because offline mode
/// is on.
pub(crate) fn refuse(what: &str) -> bool {
    if !active() {
        return false;
    }
    VIOLATIONS.fetch_add(1, Ordering::SeqCst);
    log::error!("corvid-discord: refused {what} in offline sandbox mode");
    true
}

/// The error message refused calls report.
pub(crate) const REFUSED: &str = "offline sandbox mode: Discord and the token store are disabled";
