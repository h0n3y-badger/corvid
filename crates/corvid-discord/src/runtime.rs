//! The crate's shared tokio runtime and the spawn-and-await helper that
//! makes `Client` methods executor-agnostic (GPUI awaits them on its own
//! executor; the work runs here).
// SPDX-License-Identifier: MIT

use std::future::Future;
use std::sync::OnceLock;

/// Lazily created multi-thread runtime (2 workers) shared by the gateway,
/// REST and login.
pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        install_crypto_provider();
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("corvid-discord")
            .enable_all()
            .build()
            .expect("corvid-discord: tokio runtime")
    })
}

/// rustls needs a process-wide provider; ring is already in the tree.
pub(crate) fn install_crypto_provider() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Run `fut` on the runtime and await its result from any executor.
/// `None` if the task panicked or the runtime is shutting down.
pub(crate) fn run<T, F>(fut: F) -> impl Future<Output = Option<T>> + Send + 'static
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    runtime().spawn(async move {
        let _ = tx.send(fut.await);
    });
    async move { rx.await.ok() }
}
