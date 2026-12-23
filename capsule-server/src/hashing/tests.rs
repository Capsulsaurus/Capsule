use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use capsule_core::crypto::hash::{Sha256Hasher, hash_bytes};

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
