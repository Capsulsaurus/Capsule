//! The free space a blob root keeps back from uploads, so that finishing one never meets a full
//! disk (design/quota.md, E6).
//!
//! Opening a session and staging a range are refused below the reserve. Everything else still
//! writes: a commit, a ledger append and the collector's own bookkeeping are what the space is
//! kept for.

use std::path::Path;

/// The least the default reserve keeps, whatever the volume's size.
const DEFAULT_FLOOR: u64 = 4 * 1024 * 1024 * 1024;

/// The share of the volume the default reserve keeps, in percent.
const DEFAULT_PERCENT: u64 = 2;

/// How much free space uploads may not use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FreeSpaceReserve {
    /// The larger of 2% of the volume and 4 GiB.
    #[default]
    Default,
    /// Exactly this many bytes. `0` keeps nothing back.
    Bytes(u64),
}

/// What the volume under a blob root holds, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Volume {
    /// Its whole size.
    pub total: u64,
    /// What this process may still write.
    pub available: u64,
}

impl FreeSpaceReserve {
    /// The bytes kept back on a volume of `total` bytes.
    #[must_use]
    pub fn on(self, total: u64) -> u64 {
        match self {
            Self::Default => (total / 100 * DEFAULT_PERCENT).max(DEFAULT_FLOOR),
            Self::Bytes(bytes) => bytes,
        }
    }

    /// Whether `volume` can take `incoming` more bytes and still hold the reserve.
    #[must_use]
    pub fn admits(self, volume: Volume, incoming: u64) -> bool {
        volume.available >= self.on(volume.total).saturating_add(incoming)
    }
}

/// Read the volume `path` is on.
///
/// # Errors
///
/// The filesystem's own, when it will not answer.
#[cfg(unix)]
pub fn volume(path: &Path) -> std::io::Result<Volume> {
    let stat = rustix::fs::statvfs(path)?;
    Ok(Volume {
        total: stat.f_blocks.saturating_mul(stat.f_frsize),
        // Not `f_bfree`, which counts blocks only root may use.
        available: stat.f_bavail.saturating_mul(stat.f_frsize),
    })
}

/// A target that cannot be asked holds every reserve, so nothing is refused.
#[cfg(not(unix))]
pub fn volume(_path: &Path) -> std::io::Result<Volume> {
    Ok(Volume {
        total: u64::MAX,
        available: u64::MAX,
    })
}

#[cfg(test)]
mod tests;
