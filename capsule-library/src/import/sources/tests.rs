use std::cell::Cell;
use std::fs;

use tempfile::TempDir;

use super::*;
use crate::import::roots::SourceGone;
use crate::import::steady::faults;
use crate::import::{SourceMetadataIndex, plan, scan_paths};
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
    let planned = plan(&scan_paths(&[]).unwrap(), ws.db(), &config).unwrap();
    let reader = Reader::new(&ws, &config, None, &planned, &rejoined);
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

/// Large files of one size are told apart by their starts before the first is imported. A
/// cancellation and a lost source end that, and one whose start does not read stays among the files
/// it may be a copy of.
#[test]
fn comparing_the_starts_of_files_can_end_and_leaves_none_out() {
    use crate::import::planner::plan;
    use crate::import::roots::SourceGone;
    use crate::import::scanner::scan;

    let dir = TempDir::new().unwrap();
    let share = dir.path().join("share");
    fs::create_dir(&share).unwrap();
    let len = usize::try_from(HEAD).unwrap() + 1;
    for (name, byte) in [("a.bin", 1), ("b.bin", 2), ("c.bin", 1), ("d.bin", 3)] {
        fs::write(share.join(name), vec![byte; len]).unwrap();
    }
    let ws = fast_workspace(&dir.path().join("library"));
    let config = ImportConfig::default();
    let planned = plan(
        &scan(std::slice::from_ref(&share)).unwrap(),
        ws.db(),
        &config,
    )
    .unwrap();
    let cancel = CancellationToken::new();
    let sets = || {
        let sets = maybe_copies(&planned, 0, &cancel)?;
        let name = |path: &&Path| path.file_stem().unwrap().to_str().unwrap().to_owned();
        let mut sets: Vec<Vec<String>> = sets
            .iter()
            .map(|set| {
                let mut names: Vec<String> = set.iter().map(name).collect();
                names.sort();
                names
            })
            .collect();
        sets.sort();
        Ok::<_, ImportStop>(sets)
    };
    assert_eq!(sets().unwrap(), [["a", "c"]]);

    faults::fail(&share.join("d.bin"), faults::Op::Open, 100);
    assert_eq!(sets().unwrap(), [&["a", "c", "d"][..], &["b", "d"]]);

    faults::fail(&share, faults::Op::Stat, 100);
    let ImportStop::SourceGone(SourceGone(source, Some(_))) = sets().unwrap_err() else {
        panic!("the source is gone");
    };
    assert_eq!(source, share);

    cancel.cancel();
    assert_eq!(sets().unwrap_err(), ImportStop::Cancelled);
    let mut ws = ws;
    let summary = crate::import::execute(&planned, &mut ws, &config, |_| {}, &cancel).unwrap();
    assert_eq!(
        (summary.stopped, summary.not_reached),
        (Some(ImportStop::Cancelled), 4)
    );
}

/// A file whose start does not read may be a copy of any file of its size. When it comes first in the
/// plan, all of them are read before it is imported, whichever of them it turns out to be a copy of.
#[test]
fn a_first_file_whose_start_does_not_read_is_read_with_all_it_may_be_a_copy_of() {
    use std::time::{Duration, SystemTime};

    use crate::import::planner::plan;
    use crate::import::scanner::scan;

    let dir = TempDir::new().unwrap();
    let share = dir.path().join("share");
    fs::create_dir(&share).unwrap();
    let len = usize::try_from(HEAD).unwrap() + 1;
    let files = [("a", 1), ("b", 1), ("c", 1), ("d", 2), ("e", 2), ("f", 3)];
    for (age, (name, byte)) in (1..).zip(files) {
        let path = share.join(name).with_extension("bin");
        fs::write(&path, vec![byte; len]).unwrap();
        // The newest comes first in the plan.
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000 - age))
            .unwrap();
    }
    let ws = fast_workspace(&dir.path().join("library"));
    let scanned = scan(std::slice::from_ref(&share)).unwrap();
    let planned = plan(&scanned, ws.db(), &ImportConfig::default()).unwrap();
    let first = share.join("a.bin");
    assert_eq!(planned.actions[0].0.primary_path(), &first);

    faults::fail(&first, faults::Op::Open, 100);
    let order = Order::of(&planned, true, 0, &CancellationToken::new()).unwrap();
    assert_eq!(order.jobs[0], first);
    assert_eq!(order.jobs.len(), files.len());
    assert_eq!(order.ends, [files.len(); 6]);
}

/// Files that may be copies of one are read together. A source that is gone is noticed at the first
/// of them that does not read, and no other is tried.
#[test]
fn a_source_that_is_gone_is_noticed_at_the_first_of_a_set() {
    use std::io::Read as _;

    use crate::import::planner::plan;
    use crate::import::scanner::scan;

    let dir = TempDir::new().unwrap();
    let share = dir.path().join("share");
    fs::create_dir(&share).unwrap();
    for n in 0..40_u8 {
        fs::write(share.join(format!("{n}.bin")), [n; 100]).unwrap();
    }
    let ws = fast_workspace(&dir.path().join("library"));
    let config = ImportConfig::default();
    let scanned = scan(std::slice::from_ref(&share)).unwrap();
    let planned = plan(&scanned, ws.db(), &config).unwrap();
    let order = Order::of(&planned, true, 1 << 20, &CancellationToken::new()).unwrap();
    assert_eq!(order.ends[0], 40, "all may be copies of the first");
    for path in &order.jobs[38..] {
        let mut file = SourceFile::open(path).unwrap();
        assert!(file.read(&mut [0; 16]).unwrap() > 0);
    }

    faults::break_disk(&share);
    let rejoined = Rejoined::default();
    let reader = Reader::new(&ws, &config, None, &planned, &rejoined);
    let mut sources = Sources::new(&reader, &order, &planned.roots, None, 1 << 20);
    let index = SourceMetadataIndex::empty();
    let mut copies = RunCopies::new(&planned, &index, true);
    let (members, lost) = sources.take(0, &planned.actions[0].0, &mut copies);
    let gone = ImportStop::SourceGone(SourceGone(share, Some(order.jobs[0].to_path_buf())));
    assert_eq!((members.len(), lost), (1, Some(gone)));
    assert!(sources.nothing_read());
    assert!(faults::paused(order.jobs[0]) > std::time::Duration::ZERO);
    for path in &order.jobs[1..] {
        assert_eq!(faults::paused(path), std::time::Duration::ZERO);
    }
}
