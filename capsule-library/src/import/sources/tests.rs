use std::cell::Cell;
use std::fs;

use tempfile::TempDir;

use super::*;
use crate::import::steady::faults;
use crate::lifecycle::fast_workspace;

/// A run that ends once it was asked `left` times whether it is over.
struct EndsAfter {
    left: Cell<u32>,
}

impl Allowance for EndsAfter {
    fn take(&self, _: u64) -> bool {
        true
    }

    fn give_back(&self, _: u64) {}

    fn take_staging(&self, _: u64) -> bool {
        true
    }

    fn is_over(&self) -> bool {
        let left = self.left.get();
        self.left.set(left.saturating_sub(1));
        left == 0
    }
}

/// Pipeline E11: of a file read ahead, no more is read once the run is over, and its part of a copy is
/// removed.
#[test]
fn a_file_read_ahead_is_given_up_when_the_run_is_over() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("clip.mkv");
    let len = 4 << 20;
    fs::write(&src, vec![5; len]).unwrap();
    let ws = fast_workspace(&dir.path().join("library"));
    let config = ImportConfig::default();
    let rejoined = Rejoined::default();
    let reader = Reader::new(&ws, &config, None, &rejoined);
    let read = |left| {
        let run = EndsAfter {
            left: Cell::new(left),
        };
        reader.read_ahead(0, &src, Previews::Later, &run)
    };

    assert!(read(0).is_none());
    assert_eq!(faults::bytes_read(&src), 0);
    assert!(read(2).is_none());
    let begun = faults::bytes_read(&src);
    assert!(0 < begun && begun < len as u64, "{begun} bytes read");
    let staging = ws.root().join(".library/staging");
    assert_eq!(fs::read_dir(staging).unwrap().count(), 0);

    assert!(matches!(read(u32::MAX), Some(Ok(Taken::Read(..)))));
}
