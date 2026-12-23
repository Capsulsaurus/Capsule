//! Hashing off the async threads, on no more threads at once than the host has cores (#1377).
//!
//! A SHA-256 over a window of ciphertext holds a thread for as long as it runs. On an async
//! thread that stalls every request sharing it, and on Tokio's blocking pool, which grows to
//! hundreds of threads, enough large uploads finishing together take every core. So each window is
//! hashed on the blocking pool, under a permit.

use std::sync::LazyLock;

use capsule_core::crypto::hash::Sha256Hasher;
use tokio::sync::Semaphore;

/// One permit per core.
static CORES: LazyLock<Semaphore> = LazyLock::new(|| {
    Semaphore::new(std::thread::available_parallelism().map_or(1, std::num::NonZero::get))
});

/// Run `work`, which is all processor time, off the async threads once a core is free for it.
///
/// Dropping the future does not stop work that began: it finishes and gives its permit back.
///
/// # Panics
///
/// When `work` panics.
pub async fn on_a_core<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let permit = CORES
        .acquire()
        .await
        .expect("the hashing permits are never closed");
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
}

/// Add `window` to `hasher`, and hand both back.
pub async fn update(mut hasher: Sha256Hasher, window: Vec<u8>) -> (Sha256Hasher, Vec<u8>) {
    on_a_core(move || {
        hasher.update(&window);
        (hasher, window)
    })
    .await
}

#[cfg(test)]
mod tests;
