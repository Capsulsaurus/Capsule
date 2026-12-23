//! Hashing off the async threads, on no more threads at once than the host has cores (#1377).
//!
//! A SHA-256 over a window of ciphertext holds a thread for as long as it runs. On an async
//! thread that stalls every request sharing it, and on Tokio's blocking pool, which grows to
//! hundreds of threads, enough large uploads finishing together take every core. So each window is
//! hashed on the blocking pool, under a permit, unless it is too short to be worth handing over.

use std::sync::LazyLock;

use capsule_core::crypto::hash::{Hash32, Sha256Hasher, hash_bytes};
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

/// The most bytes hashed where they are. At a few hundred megabytes a second they take tens of
/// microseconds, which is what handing them to another thread and back costs.
pub const INLINE_BYTES: usize = 16 * 1024;

/// Add `window` to `hasher`, and hand both back.
pub async fn update(hasher: Sha256Hasher, window: Vec<u8>) -> (Sha256Hasher, Vec<u8>) {
    over(window, move |bytes| {
        let mut hasher = hasher;
        hasher.update(bytes);
        hasher
    })
    .await
}

/// The digest of `bytes`, which are handed back with it.
pub async fn digest<B: AsRef<[u8]> + Send + 'static>(bytes: B) -> (Hash32, B) {
    over(bytes, hash_bytes).await
}

/// Run `hash` over `bytes`: in place when they are few, and [`on_a_core`] otherwise.
async fn over<B, T>(bytes: B, hash: impl FnOnce(&[u8]) -> T + Send + 'static) -> (T, B)
where
    B: AsRef<[u8]> + Send + 'static,
    T: Send + 'static,
{
    if bytes.as_ref().len() <= INLINE_BYTES {
        return (hash(bytes.as_ref()), bytes);
    }
    on_a_core(move || (hash(bytes.as_ref()), bytes)).await
}

#[cfg(test)]
mod tests;
