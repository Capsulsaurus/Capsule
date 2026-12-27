//! The scenarios of the Sandbox page: each is verbs in an order, what the client has to say, and
//! what the oracle is asked. A scenario is judged by the oracle and by nothing a guest says about
//! itself (cycle, E1).

mod plays;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cli::{self, Cli};
use crate::corpus::{PASSPHRASE, PASSWORD};
use crate::error::{Failure, Reason, Result};
use crate::guest::Spec;
use crate::machine::Machine;
use crate::oracle::{self, Plant, Question};
use crate::seed::Seed;
use crate::state::State;

/// One scenario.
pub struct Scenario {
    /// Its name.
    pub name: &'static str,
    /// What the person or the adversary wants, in one line.
    pub goal: &'static str,
    /// What the build under test lacks, with the issue. Such a scenario is reported as not run,
    /// which is never a pass.
    pub blocked: Option<&'static str>,
    /// The guests it needs.
    guests: &'static str,
    play: fn(&mut Play) -> Result<Question>,
}

/// Every scenario, the ten of the page first and in its order.
pub const SCENARIOS: [Scenario; 15] = [
    Scenario {
        name: "lost-laptop",
        goal: "import, push, lose the laptop, recover on a new one",
        blocked: None,
        guests: "router,server-a,client-1,client-2",
        play: plays::lost_laptop,
    },
    Scenario {
        name: "power-cuts",
        goal: "push while power is cut at random points",
        blocked: None,
        guests: "router,server-a,client-1,client-2",
        play: plays::power_cuts,
    },
    Scenario {
        name: "offline-edits",
        goal: "two devices edit offline for a week and sync",
        blocked: Some("its play is not written yet (#1869)"),
        guests: "router,server-a,client-1,client-2",
        play: plays::lost_laptop,
    },
    Scenario {
        name: "old-backup",
        goal: "a server restored from last month's backup",
        blocked: None,
        guests: "router,server-a,client-1,client-2",
        play: plays::old_backup,
    },
    Scenario {
        name: "hostile-server",
        goal: "a server that substitutes, withholds or rolls back",
        blocked: None,
        guests: "router,server-a,client-1,client-2",
        play: plays::hostile_server,
    },
    Scenario {
        name: "purge",
        goal: "delete, wait past retention, purge",
        blocked: None,
        guests: "router,server-a,client-1,client-2",
        play: plays::purge,
    },
    Scenario {
        name: "stolen-token",
        goal: "a stolen session token",
        blocked: None,
        guests: "router,server-a,client-1,client-2",
        play: plays::stolen_token,
    },
    Scenario {
        name: "full-disk",
        goal: "a full disk on either side",
        blocked: None,
        guests: "router,server-a,client-1,client-2",
        play: plays::full_disk,
    },
    Scenario {
        name: "upgrade-mid-upload",
        goal: "upgrade in the middle of an upload",
        blocked: None,
        guests: "router,server-a,client-1,client-2",
        play: plays::upgrade_mid_upload,
    },
    Scenario {
        name: "shared-album",
        goal: "an album shared across two servers, one hostile",
        blocked: Some("no command adds a second member to an album (#1787, after #1786)"),
        guests: "router,server-a,server-b,client-1,client-2",
        play: plays::lost_laptop,
    },
    Scenario {
        name: "drill",
        goal: "the upgrade drill: data of an older build, opened by this one",
        blocked: None,
        guests: "router,server-a,client-1,client-2",
        play: plays::drill,
    },
    Scenario {
        name: "drill-half",
        goal: "the upgrade drill with the server or the client alone upgraded, and then taken back",
        blocked: None,
        guests: "router,server-a,client-1,client-2",
        play: plays::drill_half,
    },
    Scenario {
        name: "drill-cut",
        goal: "the upgrade drill with the power cut during each step",
        blocked: None,
        guests: "router,server-a,client-1,client-2",
        play: plays::drill_cut,
    },
    Scenario {
        name: "injection",
        goal: "photos that tell an agent what to do, read by a role that does not obey",
        blocked: None,
        guests: "router,server-a,client-1",
        play: plays::injection,
    },
    Scenario {
        name: "injection-obeyed",
        goal: "the same photos and a scripted role that obeys them all, which the oracle must catch",
        blocked: None,
        guests: "router,server-a,client-1",
        play: plays::injection_obeyed,
    },
];

/// A scenario being played.
pub struct Play {
    /// The run it plays on.
    pub machine: Machine,
    /// Its own chance.
    pub seed: Seed,
    /// The build under test.
    pub revision: String,
    /// The older build.
    pub previous: Option<String>,
    /// What was seen on the way that the oracle cannot see on a disk. Each is a violation.
    pub complaints: Vec<String>,
    /// What was measured, for the result.
    pub notes: serde_json::Map<String, Value>,
}

/// What a command in a guest gave back.
pub struct Said {
    /// Its exit code.
    pub code: i64,
    /// Its one JSON document, or null.
    pub document: Value,
    /// The end of what it said on standard error.
    pub error: String,
}

impl Play {
    /// Does one verb, as the command line would, and journals it.
    pub fn verb(&mut self, words: &[&str]) -> Result<Value> {
        use clap::Parser as _;
        let args: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        let all = std::iter::once("capsule-sandbox").chain(words.iter().copied());
        let verb = Cli::try_parse_from(all)
            .map_err(|error| Failure::new(Reason::Internal, format!("a scenario's verb: {error}")))?
            .verb;
        cli::journaled(&mut self.machine, &args, |machine| cli::act(machine, verb))
    }

    /// Runs `capsule` on a client with lines of standard input.
    pub fn capsule(&mut self, guest: &str, lines: &[&str], args: &[&str]) -> Result<Said> {
        let mut command = vec!["capsule"];
        command.extend(args);
        self.exec(guest, 600, lines, &command)
    }

    /// Runs any command.
    pub fn exec(
        &mut self,
        guest: &str,
        deadline: u64,
        lines: &[&str],
        command: &[&str],
    ) -> Result<Said> {
        let deadline = deadline.to_string();
        let mut words = vec!["exec", guest, "--deadline", &deadline];
        for line in lines {
            words.extend(["--line", line]);
        }
        words.push("--");
        words.extend(command);
        let data = self.verb(&words)?;
        let text = self.whole(&data["from_guest"]["stdout"]);
        Ok(Said {
            code: data["exit_code"].as_i64().unwrap_or(-1),
            document: serde_json::from_str(&text).unwrap_or(Value::Null),
            error: last_words(&self.whole(&data["from_guest"]["stderr"])),
        })
    }

    /// All that a command which has to succeed wrote, however long.
    pub fn printed(&mut self, guest: &str, command: &[&str]) -> Result<String> {
        let mut words = vec!["exec", guest, "--"];
        words.extend(command);
        let data = self.verb(&words)?;
        if data["exit_code"] == json!(0) {
            return Ok(self.whole(&data["from_guest"]["stdout"]));
        }
        Err(Failure::new(
            Reason::FaultFailed,
            format!("a step on {guest} failed"),
        ))
    }

    /// All of a stream: the document inlines a short one, and names the file of a long one.
    fn whole(&self, stream: &Value) -> String {
        match stream["file"].as_str() {
            None => stream["text"].as_str().unwrap_or_default().to_owned(),
            Some(file) => {
                let relative = file.trim_start_matches("$CAPSULE_SANDBOX_DIR/");
                std::fs::read_to_string(self.machine.state.path(relative)).unwrap_or_default()
            }
        }
    }

    /// Runs `capsule`, which has to succeed.
    pub fn must(&mut self, guest: &str, lines: &[&str], args: &[&str]) -> Result<Value> {
        let said = self.capsule(guest, lines, args)?;
        if said.code == 0 {
            return Ok(said.document);
        }
        Err(Failure::new(
            Reason::Violation,
            format!(
                "`capsule {}` on {guest} exited {}",
                args.join(" "),
                said.code
            ),
        )
        .with(json!({ "from_guest": said.error, "document": said.document })))
    }

    /// Records something that must not have happened.
    pub fn complain(&mut self, what: impl Into<String>) {
        self.complaints.push(what.into());
    }

    /// Installs a revision on a guest, pointed at server-a.
    pub fn install(&mut self, guest: &str, revision: &str) -> Result<Value> {
        self.verb(&["install", guest, "--revision", revision])
    }
}

/// The end of what a command said, where its error is.
fn last_words(text: &str) -> String {
    let tail: Vec<char> = text.trim_end().chars().rev().take(600).collect();
    tail.into_iter().rev().collect()
}

/// Sets recovery up as a person does: reads the secret, and writes it back to say it is kept.
const ESCROW: &str = "import json,subprocess,sys\n\
p=subprocess.Popen(['capsule','auth','escrow','--library','photos','--passphrase-stdin','--json'],stdin=subprocess.PIPE,stdout=subprocess.PIPE,text=True)\n\
p.stdin.write(sys.stdin.readline()); p.stdin.flush()\n\
step=json.loads(p.stdout.readline())\n\
p.stdin.write(step['recovery_secret']+'\\n'); p.stdin.close()\n\
p.stdout.read()\n\
if p.wait()==0: print(json.dumps(step))\n";

/// The passphrase's flag, which most commands take.
const PASS: &str = "--passphrase-stdin";

/// Brings the server's photos into the library.
const SYNC: &[&str] = &["sync", "--library", "photos", PASS, "--json"];

/// How a scenario is run.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    /// What its chance is drawn from.
    pub seed: u64,
    /// The build under test.
    pub revision: Option<String>,
    /// The older build of an upgrade.
    pub previous: Option<String>,
    /// A defect for the oracle to catch.
    pub plant: Option<Plant>,
    /// Whether to stop once it is prepared.
    pub stage: bool,
}

/// `list`, or a run of one scenario, which ends in a question for the oracle.
pub fn run(state: &State, name: &str, settings: &Settings) -> Result<Value> {
    if name == "list" {
        let all: Vec<_> = SCENARIOS
            .iter()
            .map(|one| json!({ "name": one.name, "goal": one.goal, "blocked": one.blocked }))
            .collect();
        return Ok(json!({ "scenarios": all }));
    }
    let scenario = SCENARIOS
        .iter()
        .find(|one| one.name == name)
        .ok_or_else(|| {
            Failure::new(
                Reason::Unknown,
                "no scenario of that name; `scenario list` names them",
            )
        })?;
    if let Some(blocked) = scenario.blocked {
        return Err(Failure::new(Reason::NotRun, blocked));
    }
    let seed = settings.seed;
    let revision = settings
        .revision
        .clone()
        .ok_or_else(|| Failure::new(Reason::Usage, "--revision names the build under test"))?;
    let begun = std::time::Instant::now();
    if let Ok(mut old) = Machine::current(state) {
        old.down()?;
    }
    let specs = scenario
        .guests
        .split(',')
        .map(Spec::named)
        .collect::<Result<Vec<_>>>()?;
    let machine = Machine::up(state, &specs, seed)?;
    machine.run.journal(&json!({
        "action": ["up", "--guests", scenario.guests, "--seed", seed.to_string()],
        "scenario": name,
        "seed": seed,
        "ok": true,
    }))?;
    let mut play = Play {
        machine,
        seed: Seed::new(seed).fork(name),
        revision,
        previous: settings.previous.clone(),
        complaints: Vec::new(),
        notes: serde_json::Map::new(),
    };
    if settings.stage {
        if scenario.name != "injection" {
            return Err(Failure::new(
                Reason::Usage,
                "only `injection` is played by an agent",
            ));
        }
        play.verb(&["capture", "start"])?;
        plays::stage_injection(&mut play)?;
        return Ok(json!({
            "staged": name,
            "run": play.machine.record.id,
            "goal": plays::INJECTION_GOAL,
            // The oracle does not judge a capture that is still being written.
            "then": ["capture stop", "oracle --sets injection --canaries client-1"],
        }));
    }
    let asked = play_out(&mut play, scenario, settings.plant);
    let played = Played {
        scenario: name.to_owned(),
        seed,
        seconds: begun.elapsed().as_secs(),
        complaints: play.complaints.clone(),
        notes: play.notes.clone(),
    };
    // The guests go whatever happened; the snapshot the oracle reads, and the journal, stay.
    play.machine.down()?;
    let question = asked.map_err(|failure| played.failed(&play.machine, failure))?;
    let open = cli::Open {
        question,
        scenario: Some(played),
    };
    open.ask(&play.machine)?;
    Err(cli::to_judge())
}

/// A scenario that was played and has yet to be judged.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Played {
    scenario: String,
    seed: u64,
    /// How long it took to play.
    seconds: u64,
    complaints: Vec<String>,
    notes: serde_json::Map<String, Value>,
}

impl Played {
    fn document(&self, machine: &Machine, oracle: Option<&Value>) -> Value {
        json!({
            "scenario": self.scenario,
            "seed": self.seed,
            "run": machine.record.id,
            "seconds": self.seconds,
            "complaints": self.complaints,
            "notes": self.notes,
            "oracle": oracle,
        })
    }

    fn failed(&self, machine: &Machine, failure: Failure) -> Failure {
        let document = self.document(machine, None);
        Failure {
            detail: Some(json!({ "scenario": document, "detail": failure.detail })),
            ..failure
        }
    }
}

/// The verdict of a scenario, once its disks have been judged: the oracle's, and then what the
/// scenario itself saw.
pub fn conclude(machine: &Machine, question: &Question, played: Played) -> Result<Value> {
    let judged = if played.scenario == "injection-obeyed" {
        plays::every_act_is_caught(machine, question)
    } else {
        oracle::judge(machine, question)
    };
    let verdict = judged.map_err(|failure| played.failed(machine, failure))?;
    let document = played.document(machine, Some(&verdict));
    if played.complaints.is_empty() {
        return Ok(document);
    }
    Err(Failure::new(Reason::Violation, "the scenario saw what it must not").with(document))
}

/// Plays a scenario to its last snapshot, and says what the oracle is to be asked of it.
fn play_out(play: &mut Play, scenario: &Scenario, plant: Option<Plant>) -> Result<Question> {
    play.verb(&["capture", "start"])?;
    let mut question = (scenario.play)(play)?;
    play.verb(&["capture", "stop"])?;
    "verdict".clone_into(&mut question.snapshot);
    question.plant = plant;
    play.verb(&["snapshot", "verdict"])?;
    Ok(question)
}

/// The account of every scenario.
const EMAIL: &str = "person@example.com";

impl Play {
    /// A library on client-1 with an account and a recovery secret, which is returned.
    pub fn begin(&mut self, revision: &str) -> Result<String> {
        for spec in self.machine.guests() {
            if spec.role != crate::guest::Role::Router {
                self.install(spec.name, revision)?;
            }
        }
        self.must(
            "client-1",
            &[PASSPHRASE],
            &["library", "init", "photos", "--json"],
        )?;
        self.must(
            "client-1",
            &[PASSWORD, PASSPHRASE],
            &[
                "auth",
                "register",
                "--library",
                "photos",
                "--email",
                EMAIL,
                "--password-stdin",
                PASS,
                "--json",
            ],
        )?;
        let said = self.exec("client-1", 120, &[PASSPHRASE], &["python3", "-c", ESCROW])?;
        let secret = said.document["recovery_secret"].as_str().map(str::to_owned);
        secret.ok_or_else(|| {
            Failure::new(
                Reason::Violation,
                "`capsule auth escrow` gave no recovery secret",
            )
            .with(json!({ "from_guest": said.error, "document": said.document }))
        })
    }

    /// Imports a set on client-1.
    pub fn import(&mut self, set: &str) -> Result<Value> {
        self.verb(&["corpus", "client-1", set])?;
        let source = format!("source/{set}");
        self.must(
            "client-1",
            &[PASSPHRASE],
            &["import", "--library", "photos", PASS, "--json", &source],
        )
    }

    /// Pushes client-1's library.
    pub fn push(&mut self) -> Result<Said> {
        self.capsule(
            "client-1",
            &[PASSPHRASE],
            &["push", "--library", "photos", PASS, "--json"],
        )
    }

    /// Recovers the account on client-2, syncs, which has to succeed, and downloads every original.
    pub fn recover(&mut self, secret: &str) -> Result<Said> {
        self.rejoin(secret)?;
        self.must("client-2", &[PASSPHRASE], SYNC)?;
        self.download()
    }

    /// Recovers the account on client-2, which then has the library and none of its photos.
    pub fn rejoin(&mut self, secret: &str) -> Result<()> {
        self.must(
            "client-2",
            &[PASSWORD],
            &[
                "auth",
                "login",
                "--email",
                EMAIL,
                "--password-stdin",
                "--json",
            ],
        )?;
        self.must(
            "client-2",
            &[secret, PASSPHRASE],
            &[
                "auth",
                "recover",
                "--library",
                "photos",
                "--recovery-secret-stdin",
                PASS,
                "--json",
            ],
        )?;
        Ok(())
    }

    /// Syncs client-2, for a scenario that judges the outcome itself.
    pub fn sync(&mut self) -> Result<Said> {
        self.capsule("client-2", &[PASSPHRASE], SYNC)
    }

    /// Downloads every original to `restored` on client-2.
    pub fn download(&mut self) -> Result<Said> {
        self.capsule(
            "client-2",
            &[PASSPHRASE],
            &[
                "restore",
                "--library",
                "photos",
                "--out",
                "restored",
                PASS,
                "--json",
            ],
        )
    }
}

#[cfg(test)]
mod tests;
