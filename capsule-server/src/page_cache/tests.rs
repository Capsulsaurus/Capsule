use std::io::{IoSliceMut, Write as _};

use rustix::io::{Errno, ReadWriteFlags, preadv2};

use super::evict;

/// Whether the first page of `file` is in memory, or `None` where the filesystem cannot say.
fn cached(file: &std::fs::File) -> Option<bool> {
    let mut page = [0_u8; 4096];
    let mut into = [IoSliceMut::new(&mut page)];
    match preadv2(file, &mut into, 0, ReadWriteFlags::NOWAIT) {
        Ok(_) => Some(true),
        Err(Errno::AGAIN) => Some(false),
        Err(_) => None,
    }
}

/// The next read after an eviction has to go to the device.
#[tokio::test]
async fn an_evicted_file_is_no_longer_in_memory() {
    let mut file = tempfile::NamedTempFile::new().expect("a file");
    file.write_all(&vec![7; 64 * 1024]).expect("written");
    // Only clean pages can be dropped.
    file.as_file().sync_all().expect("synced");
    let on_memory_disk = rustix::fs::fstatfs(file.as_file()).expect("statfs").f_type == 0x0102_1994;
    let Some(true) = cached(file.as_file()).filter(|_| !on_memory_disk) else {
        eprintln!("skipped: this filesystem does not say what is cached");
        return;
    };

    evict(file.path()).await.expect("evicted");
    assert_eq!(cached(file.as_file()), Some(false));
}
