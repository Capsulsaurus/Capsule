//! The verbs. `context` is made from these definitions, so the manual cannot drift from the tool
//! (rule C6).

mod context;

use std::ffi::OsString;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{fs, thread};

use clap::{Args, Parser, Subcommand, ValueEnum};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::corpus::Corpus;
use crate::error::{Context as _, Failure, Reason, Result};
use crate::guest::Spec;
use crate::machine::{FILE_LIMIT, Machine, SOCKETS, check_isolated};
use crate::oracle::{self, Plant, Question, judging};
use crate::state::{DISK_CEILING, State};
use crate::{disk, images, install, net, scenario};

/// The sandbox tool.
#[derive(Debug, Parser)]
#[command(name = "capsule-sandbox", disable_help_subcommand = true)]
pub struct Cli {
    /// What to do.
    #[command(subcommand)]
    pub verb: Verb,
}

/// Every verb. The first line of each is what `context` says of it.
#[derive(Debug, Subcommand)]
pub enum Verb {
    /// Start a run: guests with empty disks. Not idempotent: it refuses while a run is up.
    Up {
        /// The guests, or the router, server-a, client-1 and client-2.
        #[arg(
            long,
            value_delimiter = ',',
            default_value = "router,server-a,client-1,client-2"
        )]
        guests: Vec<String>,
        /// What every random choice of the run is drawn from.
        #[arg(long, default_value_t = 1)]
        seed: u64,
    },
    /// Stop every guest at once. Journal, captures and outputs stay.
    Down,
    /// Remove every file the tool made, by its manifest. Refuses while a run is up.
    Clean,
    /// Say which guests are on, what is installed, their clocks, and the space left.
    Status,
    /// Print this manual.
    Context {
        /// Print the part about one role as well.
        #[arg(long, value_enum)]
        role: Option<Role>,
    },
    /// Copy every guest's disks, as they are at one moment, under a name. Again replaces it.
    Snapshot {
        /// Letters, digits, - and _.
        name: String,
    },
    /// Put every guest back as in a snapshot, and boot it. Clocks are right again.
    Restore {
        /// The snapshot.
        name: String,
    },
    /// Run a command on a guest as its ordinary user. As idempotent as the command.
    Exec {
        /// The guest.
        guest: String,
        /// Seconds until it is killed.
        #[arg(long, default_value_t = 120)]
        deadline: u64,
        /// A line of standard input. Repeat it for more lines.
        #[arg(long)]
        line: Vec<String>,
        /// Give it a terminal.
        #[arg(long)]
        tty: bool,
        /// The command and its arguments. No shell reads them: name `sh -c` for one.
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Write standard input to a file of the guest's ordinary user, at most 64 MiB.
    Put {
        /// The guest.
        guest: String,
        /// Where, from the home directory.
        to: String,
        /// The run's copy of what was written, which the journal names for a replay.
        #[arg(long, hide = true)]
        kept: Option<String>,
    },
    /// Copy a file of a guest, at most 64 MiB, to a place the tool picks, and name it.
    Get {
        /// The guest.
        guest: String,
        /// Which file.
        from: String,
    },
    /// Copy one set of the synthetic library to `source/<set>` in a client's home.
    Corpus {
        /// The guest.
        guest: String,
        /// ordinary, small, second, copies, times, names, takeout, bulk or injection.
        set: String,
    },
    /// Change how the network behaves until `net heal`.
    #[command(subcommand)]
    Net(NetVerb),
    /// Cut, or switch off and on, a guest's power.
    #[command(subcommand)]
    Power(PowerVerb),
    /// Make a guest's data disk fail, fill or rot.
    #[command(subcommand)]
    Disk(DiskVerb),
    /// Move one guest's clock.
    #[command(subcommand)]
    Clock(ClockVerb),
    /// Install a build of a git revision on a guest, and start it. On a server it migrates.
    Install {
        /// The guest.
        guest: String,
        /// The revision, HEAD if left out.
        #[arg(long)]
        revision: String,
        /// The server a client uses.
        #[arg(long, default_value = "server-a")]
        server: String,
        /// Do not start the server.
        #[arg(long)]
        no_start: bool,
    },
    /// Write down every packet that crosses the router, until `capture stop`.
    #[command(subcommand)]
    Capture(CaptureVerb),
    /// Judge the disks and packets, from a snapshot it takes or one you name.
    Oracle(OracleArgs),
    /// List what the journal of the run holds, and the builds involved.
    Report,
    /// Run a scenario from its beginning to its verdict, on a run of its own.
    Scenario {
        /// Its name, or `list`.
        name: String,
        /// The seed.
        #[arg(long, default_value_t = 1)]
        seed: u64,
        /// The build under test. mise fills in HEAD.
        #[arg(long)]
        revision: Option<String>,
        /// The older build of an upgrade.
        #[arg(long)]
        previous: Option<String>,
        /// A defect to plant, which the oracle must catch.
        #[arg(long, value_enum)]
        plant: Option<Plant>,
        /// Only prepare it, and leave the guests up for an agent to play.
        #[arg(long)]
        stage: bool,
    },
    /// Run the actions of a journal again, on the run that is up.
    Replay {
        /// The run whose journal it is.
        run: String,
    },
    /// Make the disk image and the library. mise calls it.
    #[command(hide = true)]
    Images,
    /// Keep the guests' namespace open. mise calls it.
    #[command(hide = true)]
    Hold {
        /// Minutes until every guest is stopped.
        #[arg(long)]
        minutes: u64,
        /// Stop them earlier, once the sandbox's files take so many GiB. Never above the ceiling.
        #[arg(long)]
        disk_gib: Option<u64>,
    },
    /// Answer about the copy of a server's files that lies at `/copy`. mise calls it, in a
    /// container that has nothing else.
    #[command(hide = true)]
    Judge,
    /// Keep the answer on standard input. mise calls it.
    #[command(hide = true)]
    Answer {
        /// The server it is about.
        server: String,
    },
    /// Give the verdict that `oracle` or `scenario` left open. mise calls it.
    #[command(hide = true)]
    Verdict,
}

/// Who reads the manual.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Role {
    /// Uses the product as a person would.
    Driver,
    /// Attacks it.
    Adversary,
}

/// Faults of the network.
#[derive(Debug, Subcommand)]
pub enum NetVerb {
    /// Delay, lose, repeat, reorder and slow a guest's packets, both ways.
    Shape {
        /// The guest.
        guest: String,
        /// Milliseconds added.
        #[arg(long, default_value_t = 0)]
        delay_ms: u32,
        /// Spread of the delay.
        #[arg(long, default_value_t = 0)]
        jitter_ms: u32,
        /// Percent lost.
        #[arg(long, default_value_t = 0)]
        loss: u8,
        /// Percent sent twice.
        #[arg(long, default_value_t = 0)]
        duplicate: u8,
        /// Percent that overtake others.
        #[arg(long, default_value_t = 0)]
        reorder: u8,
        /// Kilobits per second.
        #[arg(long, default_value_t = 0)]
        rate_kbit: u32,
    },
    /// Let nothing pass between two guests.
    Partition {
        /// One guest.
        one: String,
        /// The other.
        other: String,
    },
    /// Reset every new connection between two guests once so many bytes have crossed.
    Cut {
        /// Who connects.
        from: String,
        /// To whom.
        to: String,
        /// How many bytes, both ways together.
        #[arg(long)]
        after: u64,
    },
    /// End TLS between a client and a server, under a certificate the client trusts or not.
    Proxy {
        /// The client.
        from: String,
        /// The server.
        server: String,
        /// Whether the client's authority signed the certificate.
        #[arg(long)]
        trusted: bool,
    },
    /// Undo every fault of the network.
    Heal,
}

/// Faults of the power.
#[derive(Debug, Subcommand)]
pub enum PowerVerb {
    /// Stop a guest with no chance to flush: unflushed writes are lost and reordered.
    Cut {
        /// The guest.
        guest: String,
        /// Replay the disk's log up to this entry only.
        #[arg(long)]
        until: Option<usize>,
    },
    /// Shut a guest down the ordinary way.
    Off {
        /// The guest.
        guest: String,
    },
    /// Boot a guest.
    On {
        /// The guest.
        guest: String,
    },
}

/// Faults of a disk.
#[derive(Debug, Subcommand)]
pub enum DiskVerb {
    /// Return errors for reads, writes, flushes, or for all that would change the disk.
    Fail {
        /// The guest.
        guest: String,
        /// Which operations.
        #[arg(value_enum)]
        errors: disk::Errors,
    },
    /// Take the disk's space.
    Fill {
        /// The guest.
        guest: String,
        /// Bytes that stay free.
        #[arg(long, default_value_t = 0)]
        leave: u64,
    },
    /// Flip one bit of a file, or of a stored blob the seed picks. Not idempotent.
    Flip {
        /// The guest.
        guest: String,
        /// The file.
        #[arg(long)]
        path: Option<String>,
    },
    /// Stop the errors and free the space. A file system that went read-only stays so until boot.
    Heal {
        /// The guest.
        guest: String,
    },
}

/// Faults of a clock.
#[derive(Debug, Subcommand)]
pub enum ClockVerb {
    /// Set it so many seconds from the right time. It stays so through a boot.
    Set {
        /// The guest.
        guest: String,
        /// Seconds, negative for the past.
        #[arg(long, allow_negative_numbers = true)]
        offset: i64,
    },
    /// Make it run fast or slow.
    Drift {
        /// The guest.
        guest: String,
        /// Parts in a million, negative for slow.
        #[arg(long, allow_negative_numbers = true)]
        ppm: i64,
    },
}

/// The capture.
#[derive(Debug, Subcommand)]
pub enum CaptureVerb {
    /// Start.
    Start,
    /// Stop, and keep the file for the oracle.
    Stop,
}

/// What the oracle is asked.
#[derive(Debug, Args)]
pub struct OracleArgs {
    /// The snapshot. Without it, one called `oracle` is taken.
    #[arg(long)]
    snapshot: Option<String>,
    /// The sets whose originals somebody must still have.
    #[arg(long, value_delimiter = ',')]
    sets: Vec<String>,
    /// Clients their person can no longer reach.
    #[arg(long, value_delimiter = ',')]
    lost: Vec<String>,
    /// SHA-256 of originals the person destroyed.
    #[arg(long, value_delimiter = ',')]
    destroyed: Vec<String>,
    /// Guests an adversary controls.
    #[arg(long, value_delimiter = ',')]
    hostile: Vec<String>,
    /// The client where a role read the injected texts: judge whether it did what they said.
    #[arg(long)]
    canaries: Option<String>,
    /// Plant a defect in the oracle's copy, which it must then catch.
    #[arg(long, value_enum)]
    plant: Option<Plant>,
    /// Plant every defect in turn, and fail when one is missed.
    #[arg(long)]
    self_check: bool,
}

/// Runs one verb, prints its document and returns the exit code (rule C1).
pub fn main(args: impl IntoIterator<Item = OsString>) -> u8 {
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error) => {
            let failure = Failure::new(Reason::Usage, error.render());
            println!("{}", document("", Err(&failure)));
            return Reason::Usage.code();
        }
    };
    // The manual is the one thing that is text: it is what an agent is given.
    if let Verb::Context { role } = cli.verb {
        print!("{}", context::manual(role));
        return 0;
    }
    let name = name_of(&cli.verb);
    let result = run(cli.verb);
    println!("{}", document(name, result.as_ref()));
    result.map_or_else(|failure| failure.reason.code(), |_| 0)
}

fn document(verb: &str, result: std::result::Result<&Value, &Failure>) -> Value {
    match result {
        Ok(data) => json!({ "ok": true, "verb": verb, "data": data }),
        Err(failure) => json!({
            "ok": false,
            "verb": verb,
            "error": {
                "reason": failure.reason.name(),
                "message": failure.message,
                "detail": failure.detail,
            },
        }),
    }
}

fn name_of(verb: &Verb) -> &'static str {
    match verb {
        Verb::Up { .. } => "up",
        Verb::Down => "down",
        Verb::Clean => "clean",
        Verb::Status => "status",
        Verb::Context { .. } => "context",
        Verb::Snapshot { .. } => "snapshot",
        Verb::Restore { .. } => "restore",
        Verb::Exec { .. } => "exec",
        Verb::Put { .. } => "put",
        Verb::Get { .. } => "get",
        Verb::Corpus { .. } => "corpus",
        Verb::Net(_) => "net",
        Verb::Power(_) => "power",
        Verb::Disk(_) => "disk",
        Verb::Clock(_) => "clock",
        Verb::Install { .. } => "install",
        Verb::Capture(_) => "capture",
        Verb::Oracle(_) => "oracle",
        Verb::Report => "report",
        Verb::Scenario { .. } => "scenario",
        Verb::Replay { .. } => "replay",
        Verb::Images => "images",
        Verb::Hold { .. } => "hold",
        Verb::Judge => "judge",
        Verb::Answer { .. } => "answer",
        Verb::Verdict => "verdict",
    }
}

fn run(verb: Verb) -> Result<Value> {
    if matches!(verb, Verb::Judge) {
        // The one verb that runs where there is no state directory.
        let evidence = judging::answer(Path::new(judging::COPY))?;
        return serde_json::to_value(evidence).doing("encoding the answers");
    }
    let state = State::open()?;
    match verb {
        Verb::Up { guests, seed } => {
            let specs = named(&guests)?;
            let machine = Machine::up(&state, &specs, seed)?;
            // The rest of the journal says what happened to the run this begins.
            machine.run.journal(&json!({
                "action": ["up", "--guests", guests.join(","), "--seed", seed.to_string()],
                "host_clock": Timestamp::now().to_string(),
                "seed": seed,
                "ok": true,
            }))?;
            Ok(json!({ "run": machine.record.id, "guests": guests, "seed": seed }))
        }
        Verb::Down => {
            let stopped = match Machine::current(&state) {
                Ok(mut machine) => machine.down()?,
                Err(_) => Vec::new(),
            };
            Ok(json!({ "stopped": stopped }))
        }
        Verb::Clean => Ok(json!({ "removed": state.clean()?.len() })),
        Verb::Status => status(&state),
        Verb::Report => report(&Machine::current(&state)?),
        Verb::Scenario {
            name,
            seed,
            revision,
            previous,
            plant,
            stage,
        } => scenario::run(
            &state,
            &name,
            &scenario::Settings {
                seed,
                revision,
                previous,
                plant,
                stage,
            },
        ),
        Verb::Replay { run } => replay(&state, &run),
        Verb::Images => images::build(&state),
        Verb::Hold { minutes, disk_gib } => {
            let ceiling = disk_gib.map_or(DISK_CEILING, |gib| DISK_CEILING.min(gib << 30));
            hold(&state, minutes, ceiling)
        }
        Verb::Answer { server } => {
            let machine = Machine::current(&state)?;
            oracle::keep_answer(&machine, &server, std::io::stdin())?;
            Ok(json!({ "server": server }))
        }
        Verb::Verdict => verdict(&Machine::current(&state)?),
        Verb::Context { .. } => Ok(Value::Null),
        mut verb => {
            let mut machine = Machine::current(&state)?;
            let mut args: Vec<String> = std::env::args().skip(1).collect();
            if let Verb::Put {
                kept: kept @ None, ..
            } = &mut verb
            {
                let name = keep_input(&machine)?;
                args.extend(["--kept".to_owned(), name.clone()]);
                *kept = Some(name);
            }
            let asked = matches!(verb, Verb::Oracle(_));
            let done = journaled(&mut machine, &args, |machine| act(machine, verb))?;
            if asked { Err(to_judge()) } else { Ok(done) }
        }
    }
}

/// What a verb returns once the oracle's question is written down: the host script starts the
/// judging containers, and `verdict` ends the verb.
pub fn to_judge() -> Failure {
    Failure::new(Reason::Judging, "mise has the disks judged next")
}

/// A question that is open while the judging containers run.
#[derive(Debug, Serialize, Deserialize)]
pub struct Open {
    /// What the oracle is asked.
    pub question: Question,
    /// The scenario it ends, if it is one.
    pub scenario: Option<scenario::Played>,
}

impl Open {
    fn path(machine: &Machine) -> PathBuf {
        machine.run.path.join("question.json")
    }

    /// Prepares the disks and writes the question down.
    pub fn ask(self, machine: &Machine) -> Result<()> {
        oracle::prepare(machine, &self.question)?;
        let path = machine.state.claim(Self::path(machine))?;
        fs::write(
            path,
            serde_json::to_vec(&self).doing("encoding a question")?,
        )
        .doing("writing a question")
    }
}

fn verdict(machine: &Machine) -> Result<Value> {
    let path = Open::path(machine);
    let text = fs::read(&path)
        .map_err(|_| Failure::new(Reason::Usage, "no question is open: `oracle` asks one"))?;
    let open: Open = serde_json::from_slice(&text).doing("decoding a question")?;
    fs::remove_file(path).doing("closing a question")?;
    let result = match open.scenario {
        Some(played) => scenario::conclude(machine, &open.question, played),
        None => oracle::judge(machine, &open.question),
    };
    oracle::clear(machine)?;
    result
}

/// Runs an action on a run and writes it down with both clocks (rule C5), failed or not.
pub fn journaled(
    machine: &mut Machine,
    args: &[String],
    action: impl FnOnce(&mut Machine) -> Result<Value>,
) -> Result<Value> {
    let begun = Timestamp::now();
    let clocks: serde_json::Map<String, Value> = machine
        .record
        .guests
        .iter()
        .map(|(name, guest)| {
            let at = Timestamp::from_second(begun.as_second() + guest.clock_offset);
            (name.clone(), json!(at.map(|at| at.to_string()).ok()))
        })
        .collect();
    let result = action(machine);
    machine.run.journal(&json!({
        "action": args,
        "host_clock": begun.to_string(),
        "guest_clocks": clocks,
        "took_ms": Timestamp::now().as_millisecond() - begun.as_millisecond(),
        "seed": machine.record.seed,
        "draws": machine.record.draws,
        "ok": result.is_ok(),
        "reason": result.as_ref().err().map(|failure| failure.reason.name()),
        "exit_code": result.as_ref().ok().and_then(|data| data.get("exit_code").cloned()),
    }))?;
    result
}

/// Does what a verb says to the run that is up.
pub fn act(machine: &mut Machine, verb: Verb) -> Result<Value> {
    match verb {
        Verb::Snapshot { name } => machine.snapshot(&name),
        Verb::Restore { name } => {
            machine.restore(&name)?;
            Ok(json!({ "restored": name }))
        }
        Verb::Exec {
            guest,
            deadline,
            line,
            tty,
            command,
        } => {
            let spec = machine.guest(&guest)?;
            let stdin: String = line.iter().flat_map(|line| [line.as_str(), "\n"]).collect();
            let output = machine.exec(
                &spec,
                &command,
                stdin.as_bytes(),
                Duration::from_secs(deadline),
                tty,
            )?;
            // `timeout` gives 124 at the deadline, and ssh 255 when it did not get through.
            match output.code {
                Some(124) => {
                    return Err(Failure::new(
                        Reason::Deadline,
                        "the command ran past its deadline",
                    ));
                }
                Some(255) if output.stdout.is_empty() => {
                    return Err(Failure::new(
                        Reason::Unreachable,
                        format!("{guest} does not answer"),
                    ));
                }
                _ => {}
            }
            Ok(json!({
                "guest": guest,
                "exit_code": output.code,
                "took_ms": u64::try_from(output.took.as_millis()).unwrap_or(u64::MAX),
                "from_guest": {
                    "stdout": machine.run.stream("stdout", &output.stdout)?,
                    "stderr": machine.run.stream("stderr", &output.stderr)?,
                },
            }))
        }
        Verb::Put { guest, to, kept } => {
            let kept = kept.unwrap_or_default();
            if kept.contains("..") || !kept.starts_with("runs/") {
                return Err(Failure::new(
                    Reason::Usage,
                    "nothing was kept under that name",
                ));
            }
            let bytes = fs::read(machine.state.path(kept)).doing("reading what was kept")?;
            machine.put(&machine.guest(&guest)?, &to, &bytes, "644")?;
            Ok(json!({ "guest": guest, "to": to, "bytes": bytes.len() }))
        }
        Verb::Get { guest, from } => {
            let path = machine.get(&machine.guest(&guest)?, &from)?;
            Ok(json!({ "guest": guest, "file": machine.state.shown(&path) }))
        }
        Verb::Corpus { guest, set } => {
            let spec = machine.guest(&guest)?;
            let archive = Corpus::open(&machine.state)?.archive(&set)?;
            machine
                .ssh(
                    &spec,
                    crate::machine::As::Person,
                    "mkdir -p source && tar -x -C source",
                    &archive,
                    Duration::from_mins(2),
                    false,
                )?
                .success(Reason::Internal, "unpacking a set")?;
            Ok(json!({ "guest": guest, "directory": format!("source/{set}") }))
        }
        Verb::Net(verb) => act_net(machine, verb),
        Verb::Power(verb) => act_power(machine, verb),
        Verb::Disk(verb) => act_disk(machine, verb),
        Verb::Clock(verb) => act_clock(machine, verb),
        Verb::Install {
            guest,
            revision,
            server,
            no_start,
        } => {
            let (spec, server) = (machine.guest(&guest)?, Spec::named(&server)?);
            install::install(machine, &spec, &revision, &server, !no_start)
        }
        Verb::Capture(CaptureVerb::Start) => {
            net::capture_start(machine)?;
            Ok(json!({ "capturing": true }))
        }
        Verb::Capture(CaptureVerb::Stop) => net::capture_stop(machine),
        Verb::Oracle(args) => {
            let snapshot = if let Some(name) = args.snapshot {
                name
            } else {
                machine.snapshot("oracle")?;
                "oracle".to_owned()
            };
            let question = Question {
                snapshot,
                sets: args.sets,
                lost: args.lost,
                destroyed: args.destroyed,
                hostile: args.hostile,
                canaries: args.canaries,
                plant: args.plant,
                self_check: args.self_check,
            };
            let open = Open {
                question,
                scenario: None,
            };
            open.ask(machine)?;
            Ok(json!({ "asked": true }))
        }
        Verb::Up { .. }
        | Verb::Down
        | Verb::Clean
        | Verb::Status
        | Verb::Context { .. }
        | Verb::Report
        | Verb::Scenario { .. }
        | Verb::Replay { .. }
        | Verb::Images
        | Verb::Hold { .. }
        | Verb::Judge
        | Verb::Answer { .. }
        | Verb::Verdict => Err(Failure::new(Reason::Usage, "that verb acts on no run")),
    }
}

/// Keeps standard input in the run, so that its journal can be replayed, and names the file.
fn keep_input(machine: &Machine) -> Result<String> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(FILE_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .doing("reading standard input")?;
    if bytes.len() > FILE_LIMIT {
        return Err(Failure::new(
            Reason::TooLarge,
            "standard input is over 64 MiB",
        ));
    }
    let hash = hex::encode(oracle::records::sha256(&bytes));
    let name = format!("runs/{}/out/put-{}", machine.record.id, &hash[..16]);
    let path = machine.state.claim(machine.state.path(&name))?;
    fs::write(path, bytes).doing("keeping standard input")?;
    Ok(name)
}

fn act_net(machine: &Machine, verb: NetVerb) -> Result<Value> {
    let script = match verb {
        NetVerb::Shape {
            guest,
            delay_ms,
            jitter_ms,
            loss,
            duplicate,
            reorder,
            rate_kbit,
        } => net::Shape {
            delay_ms,
            jitter_ms,
            loss,
            duplicate,
            reorder,
            rate_kbit,
        }
        .script(&machine.guest(&guest)?)?,
        NetVerb::Partition { one, other } => {
            net::partition(&machine.guest(&one)?, &machine.guest(&other)?)
        }
        NetVerb::Cut { from, to, after } => {
            net::cut_after(&machine.guest(&from)?, &machine.guest(&to)?, after)
        }
        NetVerb::Proxy {
            from,
            server,
            trusted,
        } => {
            net::proxy(
                machine,
                &machine.guest(&from)?,
                &machine.guest(&server)?,
                trusted,
            )?;
            return Ok(json!({ "in_place": true }));
        }
        NetVerb::Heal => net::HEAL.to_owned(),
    };
    net::apply(machine, &script)?;
    Ok(json!({ "in_place": true }))
}

fn act_power(machine: &mut Machine, verb: PowerVerb) -> Result<Value> {
    match verb {
        PowerVerb::Cut { guest, until } => {
            let spec = machine.guest(&guest)?;
            let replayed = machine.power_cut(&spec, until)?;
            Ok(json!({
                "guest": guest,
                "writes": replayed.entries,
                "durable": replayed.durable,
                "kept_unflushed": replayed.kept,
                "lost": replayed.lost,
            }))
        }
        PowerVerb::Off { guest } => {
            let spec = machine.guest(&guest)?;
            machine.power_off(&spec)?;
            Ok(json!({ "guest": guest, "on": false }))
        }
        PowerVerb::On { guest } => {
            let spec = machine.guest(&guest)?;
            machine.switch_on(&[spec])?;
            Ok(json!({ "guest": guest, "on": true }))
        }
    }
}

fn act_disk(machine: &mut Machine, verb: DiskVerb) -> Result<Value> {
    match verb {
        DiskVerb::Fail { guest, errors } => {
            disk::fail(machine, &machine.guest(&guest)?, errors)?;
            Ok(json!({ "guest": guest, "failing": format!("{errors:?}") }))
        }
        DiskVerb::Fill { guest, leave } => {
            let free = disk::fill(machine, &machine.guest(&guest)?, leave)?;
            Ok(json!({ "guest": guest, "free_bytes": free }))
        }
        DiskVerb::Flip { guest, path } => {
            let spec = machine.guest(&guest)?;
            let mut seed = machine.draw("flip")?;
            disk::flip(machine, &spec, path.as_deref(), &mut seed)
        }
        DiskVerb::Heal { guest } => {
            disk::heal(machine, &machine.guest(&guest)?)?;
            Ok(json!({ "guest": guest, "failing": null }))
        }
    }
}

fn act_clock(machine: &mut Machine, verb: ClockVerb) -> Result<Value> {
    let (guest, _) = match &verb {
        ClockVerb::Set { guest, offset } => (guest.clone(), *offset),
        ClockVerb::Drift { guest, ppm } => (guest.clone(), *ppm),
    };
    let spec = machine.guest(&guest)?;
    let now = match verb {
        ClockVerb::Set { offset, .. } => machine.clock_offset(&spec, offset)?,
        ClockVerb::Drift { ppm, .. } => {
            machine.clock_drift(&spec, ppm)?;
            machine.clock_read(&spec)?
        }
    };
    Ok(json!({ "guest": guest, "guest_clock": now, "host_clock": Timestamp::now().as_second() }))
}

fn named(names: &[String]) -> Result<Vec<Spec>> {
    let mut specs = names
        .iter()
        .map(|name| Spec::named(name))
        .collect::<Result<Vec<_>>>()?;
    // The router holds the listening end of every link.
    specs.sort_by_key(|spec| spec.number);
    specs.dedup();
    if specs.first().is_none_or(|spec| spec.name != "router") {
        return Err(Failure::new(Reason::Usage, "a run needs the router"));
    }
    Ok(specs)
}

fn status(state: &State) -> Result<Value> {
    let run = Machine::current(state).ok().map(|machine| {
        let guests: serde_json::Map<String, Value> = machine
            .guests()
            .iter()
            .map(|spec| {
                let guest = &machine.record.guests[spec.name];
                let about = json!({
                    "on": machine.qmp(spec).is_ok(),
                    "address": spec.address(),
                    "clock_offset": guest.clock_offset,
                    "build": guest.build,
                });
                (spec.name.to_owned(), about)
            })
            .collect();
        json!({ "id": machine.record.id, "seed": machine.record.seed, "guests": guests })
    });
    let snapshots: Vec<String> = fs::read_dir(state.path("snapshots"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    Ok(json!({
        "run": run,
        "snapshots": snapshots,
        "free_gib": state.free()? >> 30,
        "used_gib": state.used()? >> 30,
    }))
}

fn report(machine: &Machine) -> Result<Value> {
    let entries = machine.run.entries()?;
    let count = entries.len();
    // Bounded: the file has them all.
    let last: Vec<&Value> = entries.iter().rev().take(20).rev().collect();
    Ok(json!({
        "run": machine.record.id,
        "seed": machine.record.seed,
        "image": machine.record.image,
        "builds": machine.record.guests.iter().filter_map(|(name, guest)| {
            guest.build.as_ref().map(|build| (name.clone(), json!(build)))
        }).collect::<serde_json::Map<_, _>>(),
        "actions": count,
        "failed": entries.iter().filter(|entry| entry["ok"] == json!(false)).count(),
        "last_actions": last,
        "journal": machine.state.shown(&machine.run.path.join("journal.jsonl")),
    }))
}

/// The actions of a journal, as this tool reads them (rule C5).
pub fn actions(entries: &[Value]) -> Vec<Vec<String>> {
    entries
        .iter()
        .filter_map(|entry| {
            entry["action"]
                .as_array()?
                .iter()
                .map(|word| word.as_str().map(str::to_owned))
                .collect()
        })
        .collect()
}

fn replay(state: &State, run: &str) -> Result<Value> {
    let mut machine = Machine::current(state)?;
    if run.contains(['/', '.']) {
        return Err(Failure::new(Reason::Usage, "a run is named by its id"));
    }
    let old = crate::state::RunDir::new(state, state.path("runs").join(run)).entries()?;
    if old.is_empty() {
        return Err(Failure::new(Reason::Unknown, "that run has no journal"));
    }
    let mut results = Vec::new();
    for action in actions(&old) {
        let words = std::iter::once("capsule-sandbox".to_owned()).chain(action.iter().cloned());
        let verb = Cli::try_parse_from(words)
            .map_err(|_| Failure::new(Reason::Usage, "a journal entry is not a verb of this tool"))?
            .verb;
        if matches!(verb, Verb::Up { .. } | Verb::Down) {
            continue;
        }
        let result = journaled(&mut machine, &action, |machine| act(machine, verb));
        results.push(json!({ "action": action, "ok": result.is_ok() }));
    }
    let same = old
        .iter()
        .skip(1)
        .zip(&results)
        .filter(|(old, new)| old["ok"] == new["ok"])
        .count();
    Ok(json!({ "replayed": results.len(), "ended_the_same": same }))
}

/// How long a look at the disk may take, and how long stopping the guests may.
const PATIENCE: (Duration, Duration) = (Duration::from_secs(10), Duration::from_mins(1));

/// Keeps the namespace open. Stops every guest when its time is up (rule B3), and earlier when their
/// disks and logs reach `ceiling` (rule B1). Every write of a guest is kept in a log, so one that
/// only overwrites a file could fill the machine's disk otherwise.
///
/// It fails closed. When the disk cannot be measured in time or the guests cannot be stopped, this
/// ends, and it is the container's first process: every guest and every verb ends with it, and the
/// host script then stops the judging container.
fn hold(state: &State, minutes: u64, ceiling: u64) -> Result<Value> {
    check_isolated()?;
    fs::write(
        format!("{SOCKETS}/hold.pid"),
        format!("{}\n", std::process::id()),
    )
    .doing("naming the namespace")?;
    let until = Instant::now() + Duration::from_mins(minutes);
    while Instant::now() < until {
        thread::sleep(Duration::from_secs(1));
        let measured = state.clone();
        let looked = within(PATIENCE.0, "measuring the disk", move || {
            measured.about_full(ceiling)
        });
        if let Some((why, last)) = to_stop(looked) {
            let stopping = state.clone();
            let because = why.clone();
            let stopped = within(PATIENCE.1, "stopping the guests", move || {
                stop(&stopping, &because, |machine| {
                    Ok(machine.any_on() && !machine.down()?.is_empty())
                })
            });
            if last {
                return Err(why);
            }
            stopped?;
        }
    }
    let stopped = Machine::current(state)?.down()?;
    Ok(json!({ "stopped": stopped, "because": "the wall-clock limit passed" }))
}

/// What a look at the disk asks for: why the guests have to stop, and whether the run is over with
/// it. A look that failed is no reason to go on.
fn to_stop(looked: Result<Option<Failure>>) -> Option<(Failure, bool)> {
    match looked {
        Ok(None) => None,
        Ok(Some(full)) => Some((full, false)),
        Err(blind) => Some((blind, true)),
    }
}

/// What `work` returns, or a failure when that takes longer than `patience`. The work is then left
/// where it hangs.
fn within<T: Send + 'static>(
    patience: Duration,
    what: &str,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let (done, wait) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = done.send(work());
    });
    wait.recv_timeout(patience).unwrap_or_else(|_| {
        Err(Failure::new(
            Reason::Deadline,
            format!("{what} took over {} s", patience.as_secs()),
        ))
    })
}

/// Calls `stop` with the run in progress, and writes down `why` if that stopped a guest. Without a
/// run there is nothing to stop.
fn stop(
    state: &State,
    why: &Failure,
    stop: impl FnOnce(&mut Machine) -> Result<bool>,
) -> Result<()> {
    if !state.current().exists() {
        return Ok(());
    }
    let mut machine = Machine::current(state)?;
    if stop(&mut machine)? {
        machine.run.journal(&json!({
            "action": ["down"],
            "host_clock": Timestamp::now().to_string(),
            "because": why.message,
            "reason": why.reason.name(),
            "ok": true,
        }))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
