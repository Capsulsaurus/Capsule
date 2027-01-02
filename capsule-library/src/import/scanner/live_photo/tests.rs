use std::fs::File;

use tempfile::TempDir;

use super::*;
use crate::lifecycle::ahead::tests::{Asked, Recorded};

/// The memory for a file is taken before its identifier is read, up to the size of the largest clip that
/// is looked at, and all of it is given back. Where there is none the file is not read.
#[test]
fn an_identifier_takes_memory_for_what_is_read_and_gives_it_back() {
    let dir = TempDir::new().unwrap();
    for (size, needed) in [(5_000, 5_000), (CLIP_SIZE_LIMIT + 5_000, CLIP_SIZE_LIMIT)] {
        let path = dir.path().join(format!("{size}.mov"));
        File::create(&path).unwrap().set_len(size).unwrap();

        let plenty = Recorded::default();
        let read = read_one(&path, |_| Ok(Some("id".to_owned())), &plenty);
        let identifier = read.expect("it is read").unwrap().unwrap();
        assert_eq!(identifier.as_deref(), Some("id"));
        let asked = [Asked::Take(needed), Asked::GiveBack(needed)];
        assert_eq!(plenty.asked(), asked);

        let none = Recorded::granting(0);
        let read = read_one(&path, |_| panic!("it was read without memory"), &none);
        assert!(read.is_none(), "the run is over");
        assert_eq!(none.asked(), [Asked::Take(needed)]);
    }
}
