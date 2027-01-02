//! How much memory the computer has to spare when a run begins.

/// What a run may use where nobody says how much there is: ten photos of 24 megapixels being decoded.
/// It is also the least, because a smaller share would leave cores idle that it kept busy so far.
const LEAST: u64 = 4 << 30;

/// The allowance of a run on a computer that has `available` bytes to spare: half of them. The other
/// half is for what the estimate of a file misses, for other programs, and for the pages of the files
/// that are written.
pub(super) fn allowance(available: Option<u64>) -> u64 {
    available.map_or(LEAST, |bytes| (bytes / 2).max(LEAST))
}

/// The bytes that programs can still take without swapping, or the limit of the group this process is
/// in, if that is less. `None` where the system does not say. What this process holds is not in it.
#[cfg(target_os = "linux")]
pub fn available() -> Option<u64> {
    use std::fs::read_to_string;
    use std::path::Path;

    let free = mem_available(&read_to_string("/proc/meminfo").ok()?)?;
    let own = read_to_string("/proc/self/cgroup").unwrap_or_default();
    // A limit of any group around it holds for this process too.
    let groups = cgroup_path(&own).map(|path| Path::new(path.trim_start_matches('/')).ancestors());
    let limits = groups.into_iter().flatten().flat_map(|group| {
        let group = Path::new("/sys/fs/cgroup").join(group);
        ["memory.max", "memory.high"].map(|name| read_to_string(group.join(name)).ok())
    });
    // One without a limit says `max`.
    let limits = limits.flatten().filter_map(|text| text.trim().parse().ok());
    Some(limits.fold(free, u64::min))
}

#[cfg(not(target_os = "linux"))]
pub const fn available() -> Option<u64> {
    None
}

/// `MemAvailable` of `/proc/meminfo`, in bytes.
#[cfg(target_os = "linux")]
pub(super) fn mem_available(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kibibytes: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    kibibytes.checked_mul(1024)
}

/// The path of the group in `/proc/self/cgroup`, of version 2.
#[cfg(target_os = "linux")]
pub(super) fn cgroup_path(own: &str) -> Option<&str> {
    own.lines().find_map(|line| line.strip_prefix("0::"))
}
