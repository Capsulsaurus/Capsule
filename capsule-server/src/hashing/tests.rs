use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use capsule_core::crypto::hash::{Hash32, Sha256Hasher, hash_bytes};

use super::{INLINE_BYTES, digest, on_a_core, update};

#[tokio::test]
async fn windows_hash_to_the_digest_of_the_whole() {
    let mut hasher = Sha256Hasher::new();
    for window in [vec![1; INLINE_BYTES], vec![2; INLINE_BYTES + 1]] {
        let (next, back) = update(hasher, window.clone()).await;
        assert_eq!(back, window);
        hasher = next;
    }
    let whole = [vec![1; INLINE_BYTES], vec![2; INLINE_BYTES + 1]].concat();
    assert_eq!(hasher.finalize(), hash_bytes(&whole));
    assert_eq!(digest(whole.clone()).await, (hash_bytes(&whole), whole));
}

/// However many are asked for together, no more run than there are cores, and none of them runs
/// on the async thread: this runtime has one, and it stays free to count.
#[tokio::test(flavor = "current_thread")]
async fn no_more_run_at_once_than_there_are_cores() {
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let (running, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let work: Vec<_> = (0..cores * 4)
        .map(|_| {
            let (running, most) = (running.clone(), most.clone());
            tokio::spawn(on_a_core(move || {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(5));
                running.fetch_sub(1, Ordering::SeqCst);
            }))
        })
        .collect();
    for done in work {
        done.await.expect("the work finished");
    }
    assert!(most.load(Ordering::SeqCst) <= cores);
}

/// What the server recomputes at finalization agrees with `ring`, whose SHA-256 is not the one the
/// client and the server share, on both sides of the size that moves to another thread.
#[tokio::test]
async fn the_recomputed_address_agrees_with_another_implementation() {
    for length in [0, 1, INLINE_BYTES, INLINE_BYTES + 1, 3 * INLINE_BYTES + 17] {
        let bytes: Vec<u8> = (0..length).map(|i| (i % 251) as u8).collect();
        let independent = ring::digest::digest(&ring::digest::SHA256, &bytes);
        let expected = Hash32::from_bytes(independent.as_ref().try_into().unwrap());
        assert_eq!(digest(bytes.clone()).await.0, expected);
        for window in [4093, INLINE_BYTES + 1] {
            let mut hasher = Sha256Hasher::new();
            for part in bytes.chunks(window) {
                (hasher, _) = update(hasher, part.to_vec()).await;
            }
            assert_eq!(hasher.finalize(), expected);
        }
    }
}
