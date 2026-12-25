//! Faults of a guest's data disk (rule F3).
//!
//! Errors are made by QEMU, which puts a layer that fails between the guest and its disk while the
//! guest runs. Nothing in the guest knows of it.

use serde_json::{Value, json};

use crate::error::{Failure, Reason, Result};
use crate::guest::Spec;
use crate::machine::Machine;
use crate::process::quoted;
use crate::seed::Seed;

/// Which operations of the disk fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Errors {
    /// Every read that reaches the disk.
    Read,
    /// Every write.
    Write,
    /// Every flush, while writes go on succeeding.
    Flush,
    /// Writes and flushes: a device that turned read-only.
    ReadOnly,
}

const ERRNO_IO: u32 = 5;
const NODE: &str = "failing";

/// The rules of the failing layer.
pub fn rules(errors: Errors) -> Value {
    let kinds: &[&str] = match errors {
        Errors::Read => &["read"],
        Errors::Write => &["write", "write-zeroes"],
        Errors::Flush => &["flush"],
        Errors::ReadOnly => &["write", "write-zeroes", "flush", "discard"],
    };
    kinds
        .iter()
        .map(|kind| json!({ "event": "none", "iotype": kind, "errno": ERRNO_IO, "immediately": false }))
        .collect()
}

/// Makes the disk fail until [`heal`].
pub fn fail(machine: &Machine, guest: &Spec, errors: Errors) -> Result<()> {
    let mut qmp = machine.qmp(guest)?;
    if errors == Errors::Read {
        // What the guest has in memory would hide the fault.
        machine.root(guest, "sync; echo 3 >/proc/sys/vm/drop_caches")?;
    }
    qmp.run(
        "blockdev-add",
        json!({ "driver": "blkdebug", "node-name": NODE, "image": "data", "inject-error": rules(errors) }),
    )?;
    swap(&mut qmp, NODE)
}

fn swap(qmp: &mut crate::qmp::Qmp, node: &str) -> Result<()> {
    qmp.run(
        "qom-set",
        json!({ "path": "/machine/peripheral/data-disk", "property": "drive", "value": node }),
    )?;
    Ok(())
}

fn has_failing_layer(nodes: &Value) -> bool {
    nodes
        .as_array()
        .is_some_and(|nodes| nodes.iter().any(|node| node["node-name"] == NODE))
}

/// Takes the failing layer out. A file system that went read-only stays so until the guest boots
/// again, as it would on a real machine.
pub fn heal(machine: &Machine, guest: &Spec) -> Result<()> {
    let mut qmp = machine.qmp(guest)?;
    // A disk that was only filled has no failing layer, and QEMU aborts when a disk that is
    // attached is attached again.
    let nodes = qmp.run("query-named-block-nodes", json!({ "flat": true }))?;
    if has_failing_layer(&nodes) {
        swap(&mut qmp, "data")?;
        qmp.run("blockdev-del", json!({ "node-name": NODE }))?;
    }
    machine.root(guest, "find /data -maxdepth 1 -name sandbox-filler -delete")?;
    Ok(())
}

/// Takes all but `leave` bytes of the file system.
pub fn fill(machine: &Machine, guest: &Spec, leave: u64) -> Result<u64> {
    let script = format!(
        "set -e; find /data -maxdepth 1 -name sandbox-filler -delete; sync\n\
         free=$(($(stat -f -c '%a * %S' /data)))\n\
         size=$((free - {leave})); [ \"$size\" -gt 0 ] || {{ echo \"$free\"; exit 0; }}\n\
         fallocate -l \"$size\" /data/sandbox-filler\n\
         echo $(($(stat -f -c '%a * %S' /data)))"
    );
    machine
        .root(guest, &script)?
        .text()
        .parse()
        .map_err(|_| Failure::new(Reason::FaultFailed, "the free space is no number"))
}

/// Flips the bit that the second argument draws in the file that the first one names.
const FLIP: &str = r#"import os, sys
path, draw = sys.argv[1], int(sys.argv[2])
stat = os.stat(path)
bit = draw % (stat.st_size * 8)
with open(path, "r+b") as file:
    file.seek(bit // 8)
    byte = file.read(1)[0]
    file.seek(bit // 8)
    file.write(bytes([byte ^ (1 << (bit % 8))]))
os.utime(path, ns=(stat.st_atime_ns, stat.st_mtime_ns))
print(bit)
"#;

/// Flips one bit of a file, chosen by the seed. With no path, of a blob the seed chooses.
pub fn flip(machine: &Machine, guest: &Spec, path: Option<&str>, seed: &mut Seed) -> Result<Value> {
    let path = if let Some(path) = path {
        path.to_owned()
    } else {
        let list = machine
            .root(
                guest,
                "find /data/server/blobs/blobs -type f -size +0 | sort",
            )?
            .text();
        let blobs: Vec<&str> = list.lines().collect();
        if blobs.is_empty() {
            return Err(Failure::new(Reason::Unknown, "that server holds no blob"));
        }
        blobs[seed.below(blobs.len() as u64) as usize].to_owned()
    };
    // The size and time stay, as rot leaves them. The page cache is dropped so that the next
    // reader meets the disk.
    let script = format!(
        "set -e; python3 - {} {} <<'PY'\n{FLIP}PY\nsync; echo 1 >/proc/sys/vm/drop_caches",
        quoted(&path),
        seed.next()
    );
    let bit: u64 = machine.root(guest, &script)?.text().parse().map_err(|_| {
        Failure::new(
            Reason::FaultFailed,
            "the guest did not say which bit flipped",
        )
    })?;
    Ok(json!({ "path": path, "bit": bit }))
}

#[cfg(test)]
mod tests;
