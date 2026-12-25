//! A run: its guests, their disks and keys, and every verb that touches them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use std::{fs, thread};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{Context as _, Failure, Reason, Result};
use crate::guest::{self, Boot, DATA_DISK_GIB, Files, Role, SPECS, Spec, qmp_socket};
use crate::process::{self, Output, quoted, tool};
use crate::qmp::Qmp;
use crate::replay::{self, Replayed};
use crate::seed::Seed;
use crate::state::{RunDir, State};

/// Sockets and the namespace's process id. A small file system in the container's memory.
pub const SOCKETS: &str = "/run/sandbox";

/// The most `put` and `get` move at once (rule I2).
pub const FILE_LIMIT: usize = 64 << 20;

/// How long a guest may take to answer after it was switched on.
const BOOT_DEADLINE: Duration = Duration::from_mins(2);

/// How long the tool's own commands in a guest may take.
const CONTROL_DEADLINE: Duration = Duration::from_mins(2);

/// Everything about a run that a later verb needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    /// The run's name.
    pub id: String,
    /// What its chance is drawn from.
    pub seed: u64,
    /// How many random decisions were made, so that each draws its own.
    #[serde(default)]
    pub draws: u64,
    /// The guests of this run, and what is installed on each.
    pub guests: BTreeMap<String, GuestRecord>,
    /// The image they boot, by hash.
    pub image: String,
}

/// One guest of a run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GuestRecord {
    /// Whether it should be on.
    pub on: bool,
    /// Seconds its clock is from the host's.
    #[serde(default)]
    pub clock_offset: i64,
    /// What `install` put there.
    #[serde(default)]
    pub build: Option<Build>,
}

/// A build on a guest (rule U1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Build {
    /// The commit it was made from.
    pub revision: String,
    /// The SHA-256 of each binary.
    pub binaries: BTreeMap<String, String>,
}

/// Who a command runs as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum As {
    /// The guest's ordinary user: what `exec` gives (rule C4).
    Person,
    /// Root, for the tool's own faults and set-up. No verb hands it out.
    Root,
}

/// A run that can be acted on.
#[derive(Debug, Clone)]
pub struct Machine {
    /// The state directory.
    pub state: State,
    /// The run's files.
    pub run: RunDir,
    /// What is known of it.
    pub record: Record,
}

/// Fails unless a guest here would have a vsock of its own (rule I1). In the host's own namespace
/// a guest that dials context 2 reaches whatever the host listens with, its sshd included.
pub fn check_isolated() -> Result<()> {
    let mode = fs::read_to_string("/proc/sys/net/vsock/ns_mode").unwrap_or_default();
    if mode.trim() == "local" {
        return Ok(());
    }
    Err(Failure::new(
        Reason::HostUnfit,
        "this namespace shares its vsock with the host, so a guest could reach it; start the sandbox with `mise run sandbox -- up`",
    ))
}

/// The SHA-256 of a file, in hex.
pub fn hash_file(path: &Path) -> Result<String> {
    use std::io::Read as _;

    use sha2::{Digest as _, Sha256};
    let mut file = fs::File::open(path).doing(format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut part = vec![0; 1 << 20];
    loop {
        let read = file
            .read(&mut part)
            .doing(format!("reading {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&part[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Copies a disk without reading it where the file system can share blocks.
pub fn copy_disk(from: &Path, to: &Path) -> Result<()> {
    tool(
        "cp",
        &[
            "--reflink=auto",
            "--sparse=always",
            "--",
            &from.display().to_string(),
            &to.display().to_string(),
        ],
    )?;
    Ok(())
}

impl Machine {
    /// The run in progress.
    pub fn current(state: &State) -> Result<Self> {
        let path = state.current_run()?;
        let record = fs::read(path.join("run.json")).doing("reading the run")?;
        Ok(Self {
            state: state.clone(),
            run: RunDir::new(state, path),
            record: serde_json::from_slice(&record).doing("decoding the run")?,
        })
    }

    /// Writes the record back.
    pub fn save(&self) -> Result<()> {
        let path = self.state.claim(self.run.path.join("run.json"))?;
        let text = serde_json::to_vec_pretty(&self.record).doing("encoding the run")?;
        // Whole or not at all: `hold` reads it while verbs write it.
        let new = self.state.claim(self.run.path.join("run.json.new"))?;
        fs::write(&new, text).doing("writing the run")?;
        fs::rename(new, path).doing("writing the run")
    }

    /// Starts a new run of the machines in `specs`, on empty data disks.
    pub fn up(state: &State, specs: &[Spec], seed: u64) -> Result<Self> {
        check_isolated()?;
        guest::check_ceiling(specs)?;
        state.check_space()?;
        let image = fs::read_to_string(state.path("images/base.sha256"))
            .map_err(|_| Failure::new(Reason::NotUp, "no image yet: run `images` first"))?;
        let id = format!("{}-{seed}", Timestamp::now().strftime("%Y%m%dT%H%M%S"));
        let mut machine = Self {
            state: state.clone(),
            run: RunDir::new(state, state.path("runs").join(&id)),
            record: Record {
                id: id.clone(),
                seed,
                draws: 0,
                guests: specs
                    .iter()
                    .map(|spec| (spec.name.to_owned(), GuestRecord::default()))
                    .collect(),
                image: image.trim().to_owned(),
            },
        };
        if let Ok(last) = Self::current(state) {
            if last.any_on() {
                return Err(Failure::new(Reason::StillUp, "a run is up: `down` ends it"));
            }
            last.drop_disks()?;
        }
        machine.save()?;
        let new = state.claim(state.path("runs/current.new"))?;
        fs::write(&new, &id).doing("naming the run")?;
        fs::rename(new, state.claim(state.current())?).doing("naming the run")?;
        machine.make_keys()?;
        for spec in specs {
            machine.make_disks(spec)?;
        }
        machine.switch_on(specs)?;
        Ok(machine)
    }

    /// Whether a guest of this run is on.
    pub fn any_on(&self) -> bool {
        self.record.guests.keys().any(|name| {
            Spec::named(name).is_ok_and(|spec| Qmp::connect(&self.qmp_path(&spec)).is_ok())
        })
    }

    /// Removes the disks of a run that is over. Its journal and outputs stay.
    fn drop_disks(&self) -> Result<()> {
        for name in self.record.guests.keys() {
            let files = self.files(name);
            for disk in [files.root(), files.data(), files.base(), files.log()] {
                if disk.exists() {
                    fs::remove_file(&disk).doing(format!("removing {}", disk.display()))?;
                }
            }
        }
        Ok(())
    }

    fn make_keys(&self) -> Result<()> {
        let dir = self.run.path.join("keys");
        let claim = |name: &str| self.state.claim(dir.join(name));
        let key = claim("control")?;
        claim("control.pub")?;
        tool(
            "ssh-keygen",
            &[
                "-q",
                "-t",
                "ed25519",
                "-N",
                "",
                "-C",
                "sandbox",
                "-f",
                &key.display().to_string(),
            ],
        )?;
        // One authority that clients are told to trust, and one that nobody is (rule F5). They are
        // valid through every date a clock fault can set.
        for authority in ["trusted", "stranger"] {
            let (key, cert) = (
                claim(&format!("{authority}.key"))?,
                claim(&format!("{authority}.crt"))?,
            );
            tool(
                "openssl",
                &[
                    "req",
                    "-x509",
                    "-newkey",
                    "ec",
                    "-pkeyopt",
                    "ec_paramgen_curve:prime256v1",
                    "-nodes",
                    "-subj",
                    &format!("/CN=sandbox {authority}"),
                    "-not_before",
                    "20000101000000Z",
                    "-not_after",
                    "21000101000000Z",
                    "-addext",
                    "keyUsage=critical,keyCertSign",
                    "-keyout",
                    &key.display().to_string(),
                    "-out",
                    &cert.display().to_string(),
                ],
            )?;
            for server in SPECS.iter().filter(|spec| spec.role == Role::Server) {
                let (leaf, sign) = (
                    claim(&format!("{authority}-{}.key", server.name))?,
                    claim(&format!("{authority}-{}.crt", server.name))?,
                );
                tool(
                    "openssl",
                    &[
                        "req",
                        "-x509",
                        "-newkey",
                        "ec",
                        "-pkeyopt",
                        "ec_paramgen_curve:prime256v1",
                        "-nodes",
                        "-subj",
                        &format!("/CN={}", server.domain()),
                        "-not_before",
                        "20000101000000Z",
                        "-not_after",
                        "21000101000000Z",
                        "-addext",
                        &format!("subjectAltName=DNS:{}", server.domain()),
                        "-addext",
                        "basicConstraints=critical,CA:FALSE",
                        "-addext",
                        "extendedKeyUsage=serverAuth",
                        "-CA",
                        &cert.display().to_string(),
                        "-CAkey",
                        &key.display().to_string(),
                        "-keyout",
                        &leaf.display().to_string(),
                        "-out",
                        &sign.display().to_string(),
                    ],
                )?;
            }
        }
        Ok(())
    }

    /// The files of `name` in this run.
    pub fn files(&self, name: &str) -> Files {
        Files {
            dir: self.run.path.join("guests").join(name),
        }
    }

    fn make_disks(&self, spec: &Spec) -> Result<()> {
        let files = self.files(spec.name);
        for path in [files.console(), files.pid(), files.base(), files.log()] {
            self.state.claim(path)?;
        }
        let root = self.state.claim(files.root())?;
        tool(
            "qemu-img",
            &[
                "create",
                "-q",
                "-f",
                "qcow2",
                "-F",
                "raw",
                "-b",
                &self.state.path("images/base.raw").display().to_string(),
                &root.display().to_string(),
            ],
        )?;
        let data = self.state.claim(files.data())?;
        fs::File::create(&data)
            .and_then(|file| file.set_len(DATA_DISK_GIB << 30))
            .doing("making a data disk")?;
        tool(
            "mke2fs",
            &[
                "-q",
                "-F",
                "-t",
                "ext4",
                "-L",
                "data",
                &data.display().to_string(),
            ],
        )?;
        Ok(())
    }

    fn qmp_path(&self, spec: &Spec) -> PathBuf {
        qmp_socket(Path::new(SOCKETS), spec)
    }

    /// Opens the control socket of a guest that is on.
    pub fn qmp(&self, spec: &Spec) -> Result<Qmp> {
        Qmp::connect(&self.qmp_path(spec))
    }

    /// The guest called `name`, which this run has.
    pub fn guest(&self, name: &str) -> Result<Spec> {
        let spec = Spec::named(name)?;
        if self.record.guests.contains_key(name) {
            Ok(spec)
        } else {
            Err(Failure::new(
                Reason::NotUp,
                format!("this run has no {name}; name it in `up --guests`"),
            ))
        }
    }

    /// Every guest of the run, the router first.
    pub fn guests(&self) -> Vec<Spec> {
        SPECS
            .into_iter()
            .filter(|spec| self.record.guests.contains_key(spec.name))
            .collect()
    }

    /// Switches guests on and waits for each to answer.
    pub fn switch_on(&mut self, specs: &[Spec]) -> Result<()> {
        check_isolated()?;
        for spec in specs {
            if self.qmp(spec).is_ok() {
                return Err(Failure::new(
                    Reason::StillUp,
                    format!("{} is on", spec.name),
                ));
            }
            let files = self.files(spec.name);
            // The log begins here, so this is the disk a replay starts from.
            copy_disk(&files.data(), &files.base())?;
            fs::write(files.log(), []).doing("emptying the write log")?;
            let offset = self.record.guests[spec.name].clock_offset;
            let clock = (offset != 0).then(|| {
                let at = Timestamp::now().as_second() + offset;
                Timestamp::from_second(at).map_or_else(
                    |_| "utc".to_owned(),
                    |at| at.strftime("%Y-%m-%dT%H:%M:%S").to_string(),
                )
            });
            let key = self.run.path.join("keys/control.pub");
            let boot = Boot {
                files: &files,
                images: &self.state.path("images"),
                sockets: Path::new(SOCKETS),
                key: &key,
                clock: clock.as_deref(),
            };
            let mut command = Command::new("qemu-system-x86_64");
            command.args(guest::arguments(spec, &boot));
            process::run(command, &[], Duration::from_secs(30))?
                .success(Reason::Internal, &format!("switching {} on", spec.name))?;
            self.record
                .guests
                .entry(spec.name.to_owned())
                .or_default()
                .on = true;
        }
        self.save()?;
        for spec in specs {
            self.wait_for(spec)?;
        }
        Ok(())
    }

    fn wait_for(&self, spec: &Spec) -> Result<()> {
        let until = Instant::now() + BOOT_DEADLINE;
        loop {
            // `is-system-running` waits for the services, and says "degraded" when one failed,
            // which is the guest's state and not a reason to give up on it.
            let answer = self.ssh(
                spec,
                As::Root,
                "systemctl is-system-running --wait >/dev/null; test -d /data/home",
                &[],
                Duration::from_mins(1),
                false,
            );
            if answer.is_ok_and(|output| output.code == Some(0)) {
                return Ok(());
            }
            if Instant::now() > until {
                return Err(Failure::new(
                    Reason::Unreachable,
                    format!(
                        "{} did not answer; see {}",
                        spec.name,
                        self.state.shown(&self.files(spec.name).console())
                    ),
                ));
            }
            thread::sleep(Duration::from_millis(200));
        }
    }

    fn ssh_command(&self, spec: &Spec, who: As, script: &str, terminal: bool) -> Command {
        let user = match who {
            As::Person => "person",
            As::Root => "root",
        };
        let mut command = Command::new("ssh");
        command.args([
            "-i",
            &self.run.path.join("keys/control").display().to_string(),
            "-F",
            "none",
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=no",
            "-o",
            "UserKnownHostsFile=/dev/null",
            "-o",
            "LogLevel=ERROR",
            "-o",
            "ConnectTimeout=5",
            "-o",
            "ServerAliveInterval=5",
            "-o",
            &format!("ProxyCommand=socat -d0 - VSOCK-CONNECT:{}:22", spec.cid()),
        ]);
        if terminal {
            command.arg("-tt");
        }
        command.arg(format!("{user}@{}", spec.name)).arg(script);
        command
    }

    /// Runs `script` in a guest, over vsock.
    pub fn ssh(
        &self,
        spec: &Spec,
        who: As,
        script: &str,
        stdin: &[u8],
        deadline: Duration,
        terminal: bool,
    ) -> Result<Output> {
        process::run(
            self.ssh_command(spec, who, script, terminal),
            stdin,
            deadline,
        )
    }

    /// Copies a file only root can read to the host's side, of any size.
    pub fn fetch(&self, spec: &Spec, from: &str, to: &Path) -> Result<()> {
        let file = fs::File::create(to).doing(format!("making {}", to.display()))?;
        let status = self
            .ssh_command(spec, As::Root, &format!("cat -- {}", quoted(from)), false)
            .stdin(std::process::Stdio::null())
            .stdout(file)
            .status()
            .doing("reading a file of a guest")?;
        if status.success() {
            return Ok(());
        }
        Err(Failure::new(
            Reason::FaultFailed,
            format!("{from} could not be read"),
        ))
    }

    /// Runs one of the tool's own scripts as root, which has to succeed.
    pub fn root(&self, spec: &Spec, script: &str) -> Result<Output> {
        self.root_with(spec, script, &[])
    }

    /// [`Machine::root`] with something on standard input.
    pub fn root_with(&self, spec: &Spec, script: &str, stdin: &[u8]) -> Result<Output> {
        self.ssh(spec, As::Root, script, stdin, CONTROL_DEADLINE, false)?
            .success(Reason::FaultFailed, &format!("a step on {}", spec.name))
    }

    /// Runs a person's command (rule C4).
    pub fn exec(
        &self,
        spec: &Spec,
        argv: &[String],
        stdin: &[u8],
        deadline: Duration,
        terminal: bool,
    ) -> Result<Output> {
        let words: Vec<String> = argv.iter().map(|word| quoted(word)).collect();
        // The guest kills it at the deadline too, so nothing is left running behind a closed
        // connection. A little earlier, so that its streams still come back.
        let script = format!(
            "cd && exec timeout --kill-after=2 {} {}",
            deadline.as_secs().max(1),
            words.join(" ")
        );
        self.ssh(
            spec,
            As::Person,
            &script,
            stdin,
            deadline + Duration::from_secs(10),
            terminal,
        )
    }

    /// Writes a file of the ordinary user's (rule I2).
    pub fn put(&self, spec: &Spec, to: &str, bytes: &[u8], mode: &str) -> Result<()> {
        if bytes.len() > FILE_LIMIT {
            return Err(Failure::new(
                Reason::TooLarge,
                format!("over the limit of {} MiB", FILE_LIMIT >> 20),
            ));
        }
        let script = format!(
            "cd && mkdir -p -- \"$(dirname -- {to})\" && cat >{to}.part && chmod {mode} {to}.part && mv -- {to}.part {to}",
            to = quoted(to)
        );
        self.ssh(spec, As::Person, &script, bytes, CONTROL_DEADLINE, false)?
            .success(Reason::Unknown, "writing the file")?;
        Ok(())
    }

    /// Reads a file of a guest into the run's output directory, under a name the tool picks.
    pub fn get(&self, spec: &Spec, from: &str) -> Result<PathBuf> {
        let script = format!("cd && head -c {} -- {}", FILE_LIMIT + 1, quoted(from));
        let output = self
            .ssh(spec, As::Person, &script, &[], CONTROL_DEADLINE, false)?
            .success(Reason::Unknown, "reading the file")?;
        if output.stdout.len() > FILE_LIMIT {
            return Err(Failure::new(
                Reason::TooLarge,
                format!("over the limit of {} MiB", FILE_LIMIT >> 20),
            ));
        }
        let out = self.run.path.join("out");
        fs::create_dir_all(&out).doing("making the output directory")?;
        let next = fs::read_dir(&out).doing("listing the outputs")?.count() + 1;
        let path = self
            .state
            .claim(out.join(format!("{next:04}-{}.bin", spec.name)))?;
        fs::write(&path, &output.stdout).doing("writing the file")?;
        Ok(path)
    }

    /// Ends every guest at once.
    pub fn down(&mut self) -> Result<Vec<String>> {
        let mut stopped = Vec::new();
        for spec in self.guests() {
            if self.kill(&spec)? {
                stopped.push(spec.name.to_owned());
            }
        }
        self.save()?;
        Ok(stopped)
    }

    /// Kills a guest's QEMU. What its disk completed is in the files; nothing else is.
    fn kill(&mut self, spec: &Spec) -> Result<bool> {
        self.record
            .guests
            .entry(spec.name.to_owned())
            .or_default()
            .on = false;
        if self.qmp(spec).is_err() {
            return Ok(false);
        }
        let pid = fs::read_to_string(self.files(spec.name).pid()).doing("reading QEMU's id")?;
        let pid = pid
            .trim()
            .parse()
            .ok()
            .and_then(rustix::process::Pid::from_raw);
        let pid = pid.ok_or_else(|| Failure::new(Reason::Internal, "QEMU's id is no number"))?;
        rustix::process::kill_process(pid, rustix::process::Signal::KILL).doing("killing QEMU")?;
        let until = Instant::now() + Duration::from_secs(10);
        while rustix::process::test_kill_process(pid).is_ok() {
            // A dead child of the container's init is reaped, and one it does not reap is a zombie
            // whose files are closed all the same.
            let stat = fs::read_to_string(format!("/proc/{}/stat", pid.as_raw_nonzero()));
            if stat.is_ok_and(|stat| stat.contains(") Z ")) || Instant::now() > until {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = fs::remove_file(self.qmp_path(spec));
        Ok(true)
    }

    /// The seed of the next random decision of this run.
    pub fn draw(&mut self, purpose: &str) -> Result<Seed> {
        self.record.draws += 1;
        self.save()?;
        Ok(Seed::new(self.record.seed).fork(&format!("{purpose}/{}", self.record.draws)))
    }

    /// Cuts a guest's power (rule F2): the disk is left as its log says it could be.
    pub fn power_cut(&mut self, spec: &Spec, until: Option<usize>) -> Result<Replayed> {
        if !self.kill(spec)? {
            return Err(Failure::new(Reason::NotUp, format!("{} is off", spec.name)));
        }
        self.save()?;
        let files = self.files(spec.name);
        let mut seed = self.draw("power-cut")?;
        copy_disk(&files.base(), &files.data())?;
        replay::replay(&files.log(), &files.data(), until, &mut seed)
    }

    /// Shuts a guest down the ordinary way.
    pub fn power_off(&mut self, spec: &Spec) -> Result<()> {
        let mut qmp = self.qmp(spec)?;
        // The connection ends with the guest, so its failure says nothing.
        let _ = self.ssh(
            spec,
            As::Root,
            "systemctl poweroff",
            &[],
            Duration::from_secs(20),
            false,
        );
        drop(qmp.run("query-status", json!({})));
        drop(qmp);
        let until = Instant::now() + Duration::from_mins(1);
        while self.qmp(spec).is_ok() {
            if Instant::now() > until {
                return Err(Failure::new(
                    Reason::Deadline,
                    "the guest did not shut down",
                ));
            }
            thread::sleep(Duration::from_millis(100));
        }
        self.record
            .guests
            .entry(spec.name.to_owned())
            .or_default()
            .on = false;
        self.save()
    }

    /// Copies every guest's disks, as they are at one moment, under `name`.
    pub fn snapshot(&mut self, name: &str) -> Result<Value> {
        self.state.check_space()?;
        let dir = self.snapshot_dir(name)?;
        let guests = self.guests();
        let on: Vec<Spec> = guests
            .iter()
            .copied()
            .filter(|spec| self.qmp(spec).is_ok())
            .collect();
        // Freezing puts all a guest has written on its disk; stopping them all makes the copies
        // of one moment.
        while_held(
            &on,
            |spec| {
                self.root(spec, "sync && fsfreeze --freeze /data")
                    .map(|_| ())
            },
            || self.copy_all(&dir, &guests, &on),
            |spec| {
                // Both are harmless for a guest that is not stopped or not frozen.
                let runs = self
                    .qmp(spec)
                    .and_then(|mut qmp| qmp.run("cont", json!({})));
                let thawed = self.root(
                    spec,
                    "fsfreeze --unfreeze /data 2>/dev/null || sync -f /data",
                );
                runs.and(thawed.map(|_| ()))
            },
        )?;
        let record = self.state.claim(dir.join("run.json"))?;
        fs::write(
            record,
            serde_json::to_vec_pretty(&self.record).doing("encoding the run")?,
        )
        .doing("writing the snapshot")?;
        Ok(json!({ "snapshot": name, "guests": guests.iter().map(|s| s.name).collect::<Vec<_>>() }))
    }

    fn copy_all(&self, dir: &Path, guests: &[Spec], on: &[Spec]) -> Result<()> {
        for spec in on {
            self.qmp(spec)?.run("stop", json!({}))?;
        }
        for spec in guests {
            let files = self.files(spec.name);
            let to = |end: &str| self.state.claim(dir.join(format!("{}.{end}", spec.name)));
            copy_disk(&files.data(), &to("data.raw")?)?;
            copy_disk(&files.root(), &to("root.qcow2")?)?;
        }
        Ok(())
    }

    /// `snapshots/<name>`, for a name that is one plain word.
    pub fn snapshot_dir(&self, name: &str) -> Result<PathBuf> {
        let plain = !name.is_empty()
            && name.len() <= 64
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !plain {
            return Err(Failure::new(
                Reason::Usage,
                "a snapshot's name is letters, digits, - and _",
            ));
        }
        Ok(self.state.path("snapshots").join(name))
    }

    /// Puts every guest back as it was in the snapshot, and switches them on. The guests' clocks
    /// are the host's again.
    pub fn restore(&mut self, name: &str) -> Result<()> {
        let dir = self.snapshot_dir(name)?;
        let record = fs::read(dir.join("run.json"))
            .map_err(|_| Failure::new(Reason::Unknown, "no snapshot of that name"))?;
        let then: Record = serde_json::from_slice(&record).doing("decoding the snapshot")?;
        if then.image != self.record.image {
            return Err(Failure::new(
                Reason::Unknown,
                "that snapshot was made on another image and cannot boot on this one",
            ));
        }
        self.down()?;
        let guests: Vec<Spec> = then
            .guests
            .keys()
            .map(|name| Spec::named(name))
            .collect::<Result<_>>()?;
        guest::check_ceiling(&guests)?;
        for spec in &guests {
            let files = self.files(spec.name);
            for path in [files.console(), files.pid(), files.base(), files.log()] {
                self.state.claim(path)?;
            }
            for (from, to) in [("data.raw", files.data()), ("root.qcow2", files.root())] {
                copy_disk(
                    &dir.join(format!("{}.{from}", spec.name)),
                    &self.state.claim(to)?,
                )?;
            }
        }
        self.record.guests = then.guests;
        for guest in self.record.guests.values_mut() {
            guest.on = false;
            guest.clock_offset = 0;
        }
        let mut ordered = self.guests();
        ordered.sort_by_key(|spec| spec.number);
        self.switch_on(&ordered)
    }

    /// Sets a guest's clock `seconds` from the host's (rule F4).
    pub fn clock_offset(&mut self, spec: &Spec, seconds: i64) -> Result<i64> {
        let at = Timestamp::now().as_second() + seconds;
        self.root(spec, &format!("date --set=@{at} >/dev/null"))?;
        self.record
            .guests
            .entry(spec.name.to_owned())
            .or_default()
            .clock_offset = seconds;
        self.save()?;
        self.clock_read(spec)
    }

    /// Makes a guest's clock run `ppm` parts in a million fast, or slow when negative.
    pub fn clock_drift(&self, spec: &Spec, ppm: i64) -> Result<()> {
        // One tick is 10 000 microseconds, and the kernel takes 9 000 to 11 000.
        if !(-100_000..=100_000).contains(&ppm) {
            return Err(Failure::new(Reason::Usage, "a drift is within 100000 ppm"));
        }
        self.root(spec, &format!("adjtimex --tick {}", 10_000 + ppm / 100))?;
        Ok(())
    }

    /// A guest's clock, in seconds since 1970.
    pub fn clock_read(&self, spec: &Spec) -> Result<i64> {
        let text = self.root(spec, "date +%s")?.text();
        text.parse().doing("reading a guest's clock")
    }
}

/// Holds every guest, does `body`, and lets every one of them go again, whichever step failed: a
/// guest that stays frozen fails whatever is asked of it next. The first failure is the one that is
/// returned.
fn while_held<G>(
    guests: &[G],
    hold: impl Fn(&G) -> Result<()>,
    body: impl FnOnce() -> Result<()>,
    release: impl Fn(&G) -> Result<()>,
) -> Result<()> {
    let done = guests.iter().try_for_each(&hold).and_then(|()| body());
    // Not `try_for_each`: one that cannot be let go must not keep the others.
    let released: Vec<Result<()>> = guests.iter().map(release).collect();
    done.and(released.into_iter().collect())
}

#[cfg(test)]
mod tests;
