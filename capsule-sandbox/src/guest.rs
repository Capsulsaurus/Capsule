//! The machines: who they are, what they get, and the QEMU command that is one of them.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Failure, Reason, Result};

/// What all guests together may have (rule B1).
pub const MEMORY_CEILING_MIB: u64 = 16 * 1024;
/// See [`MEMORY_CEILING_MIB`].
pub const CORE_CEILING: u64 = 8;

/// A guest's data disk, before anything is written to it.
pub const DATA_DISK_GIB: u64 = 8;

/// What a guest is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Every packet between two guests crosses it.
    Router,
    /// A Capsule server with its own PostgreSQL.
    Server,
    /// One device of one person.
    Client,
}

/// One of the machines that can exist. The set is closed: a name is an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spec {
    /// What verbs call it.
    pub name: &'static str,
    /// What it is for.
    pub role: Role,
    /// Its last address byte, which is its vsock number as well.
    pub number: u32,
    /// Memory.
    pub memory_mib: u64,
    /// Virtual processors.
    pub cores: u64,
}

/// Every machine, the router first: the others plug into it.
pub const SPECS: [Spec; 6] = [
    spec("router", Role::Router, 1, 512, 1),
    spec("server-a", Role::Server, 11, 1536, 2),
    spec("server-b", Role::Server, 12, 1536, 2),
    spec("client-1", Role::Client, 21, 1536, 1),
    spec("client-2", Role::Client, 22, 1536, 1),
    spec("client-3", Role::Client, 23, 1536, 1),
];

const fn spec(name: &'static str, role: Role, number: u32, memory_mib: u64, cores: u64) -> Spec {
    Spec {
        name,
        role,
        number,
        memory_mib,
        cores,
    }
}

impl Spec {
    /// The machine called `name`.
    pub fn named(name: &str) -> Result<Self> {
        SPECS
            .into_iter()
            .find(|spec| spec.name == name)
            .ok_or_else(|| {
                let names: Vec<_> = SPECS.iter().map(|spec| spec.name).collect();
                Failure::new(
                    Reason::Unknown,
                    format!("no guest has that name; there are {}", names.join(", ")),
                )
            })
    }

    /// Its address on the segment.
    pub fn address(&self) -> String {
        format!("10.77.0.{}", self.number)
    }

    /// Its vsock context id. 0 to 2 are reserved.
    pub fn cid(&self) -> u32 {
        self.number + 100
    }

    /// Its hardware address.
    pub fn mac(&self) -> String {
        format!("52:54:00:77:00:{:02x}", self.number)
    }

    /// Which of the router's ports it is plugged into: `eth<port>` there. The port does not depend
    /// on who else is up.
    pub fn port(&self) -> usize {
        SPECS
            .iter()
            .position(|spec| spec.name == self.name)
            .map_or(0, |at| at.saturating_sub(1))
    }

    /// The host name other guests know a server by, which its certificate names.
    pub fn domain(&self) -> String {
        format!("{}.sandbox", self.name)
    }
}

/// Refuses a set of machines over the ceilings (rule B1).
pub fn check_ceiling(specs: &[Spec]) -> Result<()> {
    let memory: u64 = specs.iter().map(|spec| spec.memory_mib).sum();
    let cores: u64 = specs.iter().map(|spec| spec.cores).sum();
    if memory > MEMORY_CEILING_MIB || cores > CORE_CEILING {
        return Err(Failure::new(
            Reason::OverCeiling,
            format!(
                "these guests need {memory} MiB and {cores} cores; the ceiling is {MEMORY_CEILING_MIB} MiB and {CORE_CEILING} cores"
            ),
        ));
    }
    Ok(())
}

/// The files of one guest of one run.
#[derive(Debug, Clone)]
pub struct Files {
    /// `runs/<id>/guests/<name>`.
    pub dir: PathBuf,
}

impl Files {
    /// The writable layer over the base image.
    pub fn root(&self) -> PathBuf {
        self.dir.join("root.qcow2")
    }
    /// Home directories, databases and blobs.
    pub fn data(&self) -> PathBuf {
        self.dir.join("data.raw")
    }
    /// The data disk as it was when the guest booted, where a replay starts.
    pub fn base(&self) -> PathBuf {
        self.dir.join("data.base")
    }
    /// Every write to the data disk since then.
    pub fn log(&self) -> PathBuf {
        self.dir.join("data.log")
    }
    /// What the guest's kernel and services print.
    pub fn console(&self) -> PathBuf {
        self.dir.join("console.log")
    }
    /// QEMU's process id.
    pub fn pid(&self) -> PathBuf {
        self.dir.join("qemu.pid")
    }
}

/// What a boot of one guest is given besides its [`Spec`].
#[derive(Debug, Clone)]
pub struct Boot<'a> {
    /// Its files.
    pub files: &'a Files,
    /// `images/`.
    pub images: &'a Path,
    /// Where sockets live: a short path, since a socket's name may have 107 bytes.
    pub sockets: &'a Path,
    /// The run's public login key.
    pub key: &'a Path,
    /// What its hardware clock reads at power-on, or the host's time.
    pub clock: Option<&'a str>,
}

/// The arguments of `qemu-system-x86_64` for one guest.
pub fn arguments(spec: &Spec, boot: &Boot<'_>) -> Vec<String> {
    let path = |path: &Path| path.display().to_string();
    let ports = SPECS.len() - 1;
    let mut args: Vec<String> = [
        "-enable-kvm",
        "-cpu",
        "host",
        "-nodefaults",
        "-display",
        "none",
        "-no-reboot",
        "-daemonize",
        "-overcommit",
        "mem-lock=off",
    ]
    .map(String::from)
    .to_vec();
    let mut give = |flag: &str, value: String| args.extend([flag.to_owned(), value]);
    give("-name", spec.name.to_owned());
    give("-m", spec.memory_mib.to_string());
    give("-smp", spec.cores.to_string());
    give("-pidfile", path(&boot.files.pid()));
    give("-kernel", path(&boot.images.join("vmlinuz")));
    give("-initrd", path(&boot.images.join("initrd")));
    let router_ports = if spec.role == Role::Router { ports } else { 0 };
    give(
        "-append",
        format!(
            "root=/dev/vda rw console=ttyS0 net.ifnames=0 quiet panic=-1 sandbox.name={} sandbox.addr={} sandbox.ports={router_ports}",
            spec.name,
            spec.address(),
        ),
    );
    give(
        "-rtc",
        format!("base={},clock=host", boot.clock.unwrap_or("utc")),
    );
    give("-serial", format!("file:{}", path(&boot.files.console())));
    give(
        "-fw_cfg",
        format!("name=opt/sandbox/key,file={}", path(boot.key)),
    );
    give(
        "-qmp",
        format!(
            "unix:{},server=on,wait=off",
            path(&qmp_socket(boot.sockets, spec))
        ),
    );
    give(
        "-blockdev",
        format!(
            "driver=qcow2,node-name=root,file.driver=file,file.filename={}",
            path(&boot.files.root())
        ),
    );
    give("-device", "virtio-blk-pci,drive=root".to_owned());
    // Every write to the data disk goes to the log as well, from outside the guest.
    give(
        "-blockdev",
        format!(
            "driver=blklogwrites,node-name=data,file.driver=file,file.filename={},log.driver=file,log.filename={}",
            path(&boot.files.data()),
            path(&boot.files.log())
        ),
    );
    // Merged requests may have as many pieces as one system call takes. The log adds one of its own,
    // and the write then failed with an error that no fault had asked for.
    give(
        "-device",
        "virtio-blk-pci,id=data-disk,drive=data,request-merging=off".to_owned(),
    );
    give(
        "-device",
        format!("vhost-vsock-pci,guest-cid={}", spec.cid()),
    );
    // The segment is one socket per guest, and the router holds the listening end of each. No
    // guest has another interface, so there is no way out of the segment (rule I1).
    let link = |name: &str| path(&boot.sockets.join(format!("{name}.link")));
    if spec.role == Role::Router {
        for other in &SPECS[1..] {
            let id = format!("port{}", other.port());
            give(
                "-netdev",
                format!(
                    "stream,id={id},server=on,addr.type=unix,addr.path={}",
                    link(other.name)
                ),
            );
            give(
                "-device",
                format!(
                    "virtio-net-pci,netdev={id},mac=52:54:00:77:01:{:02x}",
                    other.port()
                ),
            );
        }
    } else {
        give(
            "-netdev",
            format!(
                "stream,id=segment,server=off,addr.type=unix,addr.path={},reconnect-ms=200",
                link(spec.name)
            ),
        );
        give(
            "-device",
            format!("virtio-net-pci,netdev=segment,mac={}", spec.mac()),
        );
    }
    args
}

/// Where a guest's QEMU listens for the tool.
pub fn qmp_socket(sockets: &Path, spec: &Spec) -> PathBuf {
    sockets.join(format!("{}.qmp", spec.name))
}

#[cfg(test)]
mod tests;
