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

/// Each group of `sets` with the files that may be copies of any in it.
fn whole_sets<'p>(sets: &[MaybeCopies<'p>]) -> Vec<Vec<&'p Path>> {
    let mut whole = Vec::new();
    for set in sets {
        if set.groups.is_empty() {
            whole.push(set.unread.clone());
        }
        for group in &set.groups {
            whole.push([group.as_slice(), &set.unread].concat());
        }
    }
    whole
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
        let sets = whole_sets(&maybe_copies(&planned, 0, &cancel)?);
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

/// The order as it was once found, by going through the whole set of a file for each file of it.
fn order_by_each_file<'p>(
    candidates: &[Vec<&'p Path>],
    sets: &[MaybeCopies<'p>],
) -> (Vec<&'p Path>, Vec<usize>, HashSet<&'p Path>) {
    let siblings = whole_sets(sets);
    let mut listed = HashSet::new();
    let (mut jobs, mut ends) = (Vec::new(), Vec::new());
    for members in candidates {
        let mut wanted = members.clone();
        for path in members {
            let with = siblings.iter().filter(|paths| paths.contains(path));
            wanted.extend(with.flatten());
        }
        jobs.extend(wanted.into_iter().filter(|path| listed.insert(*path)));
        ends.push(jobs.len());
    }
    (jobs, ends, siblings.into_iter().flatten().collect())
}

/// Each set of files that may be copies is gone through once, and the order is what it is when that is
/// done for each of the files: with candidates of several files, sets that share candidates, and files
/// whose start does not read.
#[test]
fn the_order_is_that_of_a_look_at_each_file() {
    let mut state = 1_u64;
    let mut below = |n: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(state >> 33).unwrap() % n
    };
    for case in 0..500 {
        let paths: Vec<PathBuf> = (0..=below(40)).map(|n| format!("{n}").into()).collect();
        let mut sets = vec![MaybeCopies::default(); 1 + below(4)];
        for set in &mut sets {
            set.groups = vec![Vec::new(); below(5)];
        }
        let mut candidates: Vec<Vec<&Path>> = Vec::new();
        for path in &paths {
            if candidates.is_empty() || below(3) > 0 {
                candidates.push(Vec::new());
            }
            let last = candidates.len() - 1;
            candidates[last].push(path);
            let set = below(sets.len() + 1);
            let Some(set) = sets.get_mut(set) else {
                continue;
            };
            let group = below(set.groups.len() + 1);
            set.groups
                .get_mut(group)
                .unwrap_or(&mut set.unread)
                .push(path);
        }
        for n in (1..candidates.len()).rev() {
            candidates.swap(n, below(n + 1));
        }
        let expected = order_by_each_file(&candidates, &sets);
        let members = candidates.iter().map(|paths| paths.iter().copied());
        let (order, looked_at) = Order::with(members, sets);
        assert_eq!(
            (order.jobs, order.ends, order.alike),
            expected,
            "case {case}"
        );
        assert!(looked_at <= 2 * paths.len(), "case {case}: {looked_at}");
    }
}

/// Files of one size are looked at twice each at the most, however many there are: as uncompressed RAW
/// files, which all have one, and where many of them do not read.
#[test]
fn files_of_one_size_are_not_compared_with_each_other() {
    let paths: Vec<PathBuf> = (0..20_000).map(|n| format!("{n}").into()).collect();
    let all: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let (unread, read) = all.split_at(5_000);
    let one_group = MaybeCopies {
        groups: vec![all.clone()],
        unread: Vec::new(),
    };
    let damaged = MaybeCopies {
        groups: read.iter().map(|path| vec![*path]).collect(),
        unread: unread.to_vec(),
    };
    for set in [one_group, damaged] {
        let candidates = all.iter().map(|path| std::iter::once(*path));
        let (order, looked_at) = Order::with(candidates, vec![set]);
        assert_eq!((order.jobs.len(), looked_at), (all.len(), 2 * all.len()));
    }
}
