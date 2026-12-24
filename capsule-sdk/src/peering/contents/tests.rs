use capsule_core::crypto::hash::hash_bytes;

use super::*;

/// The same bytes in memory and in a file, longer than one window.
fn both(dir: &Path) -> (Vec<u8>, [Contents; 2]) {
    let bytes: Vec<u8> = (0..WINDOW + 777).map(|n| (n % 251) as u8).collect();
    let path = dir.join("contents");
    std::fs::write(&path, &bytes).unwrap();
    let file = Contents::open(&path).unwrap();
    (bytes.clone(), [bytes.into(), file])
}

#[test]
fn a_file_reads_as_the_same_bytes_in_memory_do() {
    let dir = tempfile::tempdir().unwrap();
    let (bytes, both) = both(dir.path());
    for contents in both {
        assert_eq!(contents.len(), bytes.len() as u64);
        assert_eq!(contents.hash().unwrap(), hash_bytes(&bytes));
        assert_eq!(
            contents.read(WINDOW as u64 - 1, 3).unwrap(),
            bytes[WINDOW - 1..WINDOW + 2]
        );
        let mut copied = Vec::new();
        contents.copy_to(&mut copied).unwrap();
        assert_eq!(copied, bytes);

        let part = contents.part(10, 20).unwrap().part(5, 10).unwrap();
        assert_eq!(part.read_up_to(10).unwrap(), bytes[15..25]);
        assert!(part.read_up_to(9).is_err());
        assert!(part.read(5, 6).is_err(), "a part ends where it ends");
        assert!(part.part(1, 10).is_none());
        assert!(contents.part(u64::MAX, 2).is_none());
    }
}

#[test]
fn a_file_that_became_shorter_is_an_error_and_not_fewer_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let (_, [_, contents]) = both(dir.path());
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(dir.path().join("contents"))
        .unwrap();
    file.set_len(5).unwrap();
    assert!(contents.hash().is_err());
}
