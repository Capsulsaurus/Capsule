//! What a disk holds after the power went: the write log replayed, with the writes that no flush
//! covered lost or reordered by a seed (rule F2).
//!
//! QEMU writes the log (`blklogwrites`), in the format of the kernel's dm-log-writes. The kernel's
//! own target cannot serve here. It runs inside the guest that is being killed, and it keeps
//! unflushed writes in memory until the next flush, so the writes this module is about are the
//! ones it would not have.
//!
//! ```text
//! sector 0   magic u64, version u64, entries u64, sector size u32   (little endian)
//! then per entry, one sector:   sector u64, sectors u64, flags u64, data length u64
//! followed by its data, unless it is a discard
//! ```

use std::fs::{File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::Path;

use crate::error::{Context as _, Failure, Reason, Result};
use crate::seed::Seed;

const MAGIC: u64 = 0x006a_7366_7773_6872;
const FLUSH: u64 = 1;
const FUA: u64 = 2;
const DISCARD: u64 = 4;
/// The log counts in 512-byte sectors whatever its own sector size is.
const SECTOR: u64 = 512;

/// One operation the guest's disk completed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Where on the disk, in bytes.
    pub at: u64,
    /// How many bytes.
    pub len: u64,
    /// Where in the log its data is, or `None` when it has none.
    pub data: Option<u64>,
    /// Everything before it is on the medium.
    pub flush: bool,
    /// It is on the medium itself, whatever follows.
    pub fua: bool,
    /// It threw the range away.
    pub discard: bool,
}

/// What a replay did, for the journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Replayed {
    /// How many operations the log holds.
    pub entries: usize,
    /// How many of them a flush or a forced write made durable.
    pub durable: usize,
    /// How many of the rest were kept.
    pub kept: usize,
    /// How many of the rest were lost.
    pub lost: usize,
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
}

/// Reads every whole entry of the log at `path`.
///
/// The count in the first sector is written now and then, so the log is read past it, up to the
/// first sector that is not an entry. The log file is new at each boot, and what was never written
/// reads as zeroes.
pub fn read_log(path: &Path) -> Result<Vec<Entry>> {
    let mut log = File::open(path).doing("opening the write log")?;
    let size = log.metadata().doing("reading the write log")?.len();
    let mut head = [0; 512];
    log.read_exact(&mut head)
        .doing("reading the write log's first sector")?;
    if u64_at(&head, 0) != MAGIC {
        return Err(Failure::new(Reason::Internal, "that is not a write log"));
    }
    let sector = u64::from(u32::from_le_bytes(head[24..28].try_into().expect("four")));
    if !sector.is_power_of_two() || sector < SECTOR {
        return Err(Failure::new(
            Reason::Internal,
            "the write log's sectors have no size",
        ));
    }
    let counted = u64_at(&head, 16) as usize;
    let mut entries = Vec::new();
    let mut at = sector;
    while at + sector <= size {
        log.seek(SeekFrom::Start(at))
            .doing("seeking in the write log")?;
        let mut raw = [0; 32];
        log.read_exact(&mut raw).doing("reading the write log")?;
        let (start, sectors, flags) = (u64_at(&raw, 0), u64_at(&raw, 8), u64_at(&raw, 16));
        let blank = start == 0 && sectors == 0 && flags == 0;
        if blank || flags > 31 {
            break;
        }
        let len = sectors * SECTOR;
        let discard = flags & DISCARD != 0;
        let has_data = !discard && len > 0;
        if has_data && at + sector + len > size {
            break; // the last write of a killed QEMU, never answered
        }
        entries.push(Entry {
            at: start * SECTOR,
            len,
            data: has_data.then_some(at + sector),
            flush: flags & FLUSH != 0,
            fua: flags & FUA != 0,
            discard,
        });
        at += sector
            + if has_data {
                len.next_multiple_of(sector)
            } else {
                0
            };
    }
    if entries.len() < counted {
        return Err(Failure::new(
            Reason::Internal,
            format!(
                "the write log counts {counted} entries and {} can be read",
                entries.len()
            ),
        ));
    }
    Ok(entries)
}

/// Which entries a cut right after the first `until` leaves, in the order they reach the medium.
///
/// Everything before the last flush is there. Of what follows it, a forced write is there, and
/// each other write is kept or lost by the seed and lands in an order of the seed's.
pub fn survivors(entries: &[Entry], until: usize, seed: &mut Seed) -> (Vec<usize>, Replayed) {
    let until = until.min(entries.len());
    // A flush carries data of its own when it came with a write, and that data is not covered by it.
    let last_flush = entries[..until].iter().rposition(|entry| entry.flush);
    let covered = last_flush.unwrap_or(0);
    let mut order: Vec<usize> = (0..covered).collect();
    let mut kept = Vec::new();
    let (mut durable, mut lost) = (covered, 0);
    for (index, entry) in entries.iter().enumerate().take(until).skip(covered) {
        if entry.fua || (entry.flush && entry.data.is_none()) {
            durable += 1;
            order.push(index);
        } else if seed.chance(50) {
            kept.push(index);
        } else {
            lost += 1;
        }
    }
    seed.shuffle(&mut kept);
    let count = kept.len();
    order.append(&mut kept);
    let report = Replayed {
        entries: until,
        durable,
        kept: count,
        lost,
    };
    (order, report)
}

/// Writes onto `disk`, which holds what the medium held when the log began, what a power cut after
/// `until` entries leaves. `None` is the moment the log ends.
pub fn replay(log: &Path, disk: &Path, until: Option<usize>, seed: &mut Seed) -> Result<Replayed> {
    let entries = read_log(log)?;
    let (order, report) = survivors(&entries, until.unwrap_or(entries.len()), seed);
    let mut from = File::open(log).doing("opening the write log")?;
    let mut to = OpenOptions::new()
        .write(true)
        .open(disk)
        .doing("opening the disk")?;
    let mut buffer = vec![0; 1 << 20];
    for index in order {
        let entry = &entries[index];
        // A discarded range may read as anything. Leaving the old bytes is the harsher choice.
        let Some(data) = entry.data else { continue };
        from.seek(SeekFrom::Start(data))
            .doing("seeking in the write log")?;
        to.seek(SeekFrom::Start(entry.at))
            .doing("seeking on the disk")?;
        let mut left = entry.len;
        while left > 0 {
            let part = &mut buffer[..left.min(1 << 20) as usize];
            from.read_exact(part).doing("reading the write log")?;
            to.write_all(part).doing("writing the disk")?;
            left -= part.len() as u64;
        }
    }
    to.sync_all().doing("flushing the disk")?;
    Ok(report)
}

#[cfg(test)]
mod tests;
