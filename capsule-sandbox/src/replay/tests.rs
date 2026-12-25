use std::collections::BTreeSet;

use super::*;

/// One operation of a log made for a test.
struct Op {
    at: u64,
    data: Vec<u8>,
    flags: u64,
}

fn write(at: u64, byte: u8) -> Op {
    Op {
        at,
        data: vec![byte; 4096],
        flags: 0,
    }
}

fn flush() -> Op {
    Op {
        at: 0,
        data: Vec::new(),
        flags: FLUSH,
    }
}

fn log_of(ops: &[Op], counted: u64) -> Vec<u8> {
    let mut log = vec![0; 512];
    log[0..8].copy_from_slice(&MAGIC.to_le_bytes());
    log[8..16].copy_from_slice(&1u64.to_le_bytes());
    log[16..24].copy_from_slice(&counted.to_le_bytes());
    log[24..28].copy_from_slice(&512u32.to_le_bytes());
    for op in ops {
        let mut head = vec![0; 512];
        head[0..8].copy_from_slice(&(op.at / 512).to_le_bytes());
        head[8..16].copy_from_slice(&(op.data.len() as u64 / 512).to_le_bytes());
        head[16..24].copy_from_slice(&op.flags.to_le_bytes());
        log.extend(head);
        log.extend(&op.data);
    }
    log.extend([0; 4096]);
    log
}

struct Bench {
    _dir: tempfile::TempDir,
    log: std::path::PathBuf,
    disk: std::path::PathBuf,
}

fn bench(ops: &[Op]) -> Bench {
    let dir = tempfile::tempdir().unwrap();
    let (log, disk) = (dir.path().join("log"), dir.path().join("disk"));
    std::fs::write(&log, log_of(ops, 0)).unwrap();
    std::fs::write(&disk, vec![0; 64 * 4096]).unwrap();
    Bench {
        _dir: dir,
        log,
        disk,
    }
}

fn blocks(disk: &Path) -> Vec<u8> {
    let bytes = std::fs::read(disk).unwrap();
    bytes.chunks(4096).map(|block| block[0]).collect()
}

#[test]
fn what_a_flush_covered_is_there_for_every_seed_and_the_rest_varies() {
    let ops: Vec<Op> = (0..8u8)
        .map(|n| write(u64::from(n) * 4096, n + 1))
        .chain([flush()])
        .chain((8..16u8).map(|n| write(u64::from(n) * 4096, n + 1)))
        .collect();
    let mut outcomes = BTreeSet::new();
    for seed in 0..32 {
        let bench = bench(&ops);
        let report = replay(&bench.log, &bench.disk, None, &mut Seed::new(seed)).unwrap();
        let found = blocks(&bench.disk);
        assert_eq!(found[..8], [1, 2, 3, 4, 5, 6, 7, 8], "seed {seed}");
        assert_eq!(report.durable, 9);
        assert_eq!(report.kept + report.lost, 8);
        outcomes.insert(found);
    }
    assert!(
        outcomes.len() > 20,
        "the seeds make {} states",
        outcomes.len()
    );
}

#[test]
fn two_unflushed_writes_of_one_block_can_land_in_either_order() {
    let ops = [write(0, 1), flush(), write(0, 2), write(0, 3)];
    let ends: BTreeSet<u8> = (0..64)
        .map(|seed| {
            let bench = bench(&ops);
            replay(&bench.log, &bench.disk, None, &mut Seed::new(seed)).unwrap();
            blocks(&bench.disk)[0]
        })
        .collect();
    assert_eq!(ends, BTreeSet::from([1, 2, 3]));
}

#[test]
fn a_forced_write_survives_with_no_flush_after_it() {
    let mut forced = write(4096, 7);
    forced.flags = FUA;
    let ops = [write(0, 1), forced];
    for seed in 0..32 {
        let bench = bench(&ops);
        replay(&bench.log, &bench.disk, None, &mut Seed::new(seed)).unwrap();
        assert_eq!(blocks(&bench.disk)[1], 7);
    }
}

#[test]
fn a_write_that_came_with_a_flush_is_not_covered_by_it() {
    let mut both = write(4096, 7);
    both.flags = FLUSH;
    let ops = [write(0, 1), both];
    let ends: BTreeSet<Vec<u8>> = (0..64)
        .map(|seed| {
            let bench = bench(&ops);
            replay(&bench.log, &bench.disk, None, &mut Seed::new(seed)).unwrap();
            blocks(&bench.disk)[..2].to_vec()
        })
        .collect();
    assert_eq!(ends, BTreeSet::from([vec![1, 0], vec![1, 7]]));
}

#[test]
fn a_cut_at_an_earlier_point_has_nothing_from_after_it() {
    let ops = [
        write(0, 1),
        flush(),
        write(4096, 2),
        flush(),
        write(8192, 3),
    ];
    let bench = bench(&ops);
    let report = replay(&bench.log, &bench.disk, Some(2), &mut Seed::new(1)).unwrap();
    assert_eq!(blocks(&bench.disk)[..3], [1, 0, 0]);
    assert_eq!((report.entries, report.durable), (2, 2));
}

#[test]
fn a_log_is_read_past_its_own_count_and_never_short_of_it() {
    let ops = [write(0, 1), flush(), write(4096, 2)];
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    std::fs::write(&path, log_of(&ops, 1)).unwrap();
    assert_eq!(read_log(&path).unwrap().len(), 3);
    std::fs::write(&path, log_of(&ops, 9)).unwrap();
    assert!(read_log(&path).is_err());
}

#[test]
fn a_seed_replays_the_same_disk() {
    let ops: Vec<Op> = (0..40u8)
        .map(|n| write(u64::from(n) * 4096, n + 1))
        .collect();
    let states: BTreeSet<Vec<u8>> = (0..2)
        .map(|_| {
            let bench = bench(&ops);
            replay(&bench.log, &bench.disk, None, &mut Seed::new(42)).unwrap();
            blocks(&bench.disk)
        })
        .collect();
    assert_eq!(states.len(), 1);
}
