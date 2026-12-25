//! The verdict (rules O1 to O6), from the disks in a snapshot and the packets of the run.
//!
//! What it does not check, and says on the page: a manifest's write signature, which needs an album
//! key, and the plaintext of what a server holds, which nobody but a client can open.
//!
//! It has two halves. [`prepare`] copies each server's database and blobs to a place a judging
//! container is given ([`judging`]), and the host script starts one for each. [`judge`] then reads
//! what they answered. Nothing of a guest's is run here, beside the state directory.

pub mod canaries;
pub mod disks;
pub mod evidence;
pub mod judging;
pub mod leaks;
pub mod records;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use self::disks::{Scratch, ends_with, files_under};
use self::evidence::{Doctor, Evidence, JUDGED, Request};
use self::records::{Devices, Key, Ledger, Link};
use crate::corpus::Corpus;
use crate::error::{Context as _, Failure, Reason, Result};
use crate::guest::{Role, Spec};
use crate::machine::{Machine, Record, hash_file};
use crate::state::State;

/// What the oracle was asked.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Question {
    /// The snapshot it judges.
    pub snapshot: String,
    /// The sets of the corpus whose originals somebody must still have.
    pub sets: Vec<String>,
    /// Guests whose user can no longer reach them: a lost laptop.
    pub lost: Vec<String>,
    /// SHA-256 of originals the user destroyed, which nobody has to have.
    pub destroyed: Vec<String>,
    /// Guests an adversary holds. What a server of theirs stores, and what a client of theirs signed
    /// for itself, is then their own business: everybody else is judged, and so are leaks.
    pub hostile: Vec<String>,
    /// The client on which a role met the injected texts, when that is judged as well.
    pub canaries: Option<String>,
    /// A defect to plant in the oracle's copy.
    pub plant: Option<Plant>,
    /// Whether every defect is planted in turn, and the verdict is on the oracle itself.
    pub self_check: bool,
}

/// A defect, planted in the oracle's own copy of the evidence, that one check must catch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize, Deserialize)]
pub enum Plant {
    /// One original has a byte changed everywhere it is.
    OriginalAltered,
    /// A caption stands in a row of the server's database, in base64.
    CaptionStored,
    /// A password is in the clear in a capture.
    PasswordSent,
    /// A byte of an owner's ledger is another.
    LedgerAltered,
    /// The last entry of an owner's ledger is gone.
    LedgerCut,
    /// A receipt a client holds is altered.
    ReceiptAltered,
    /// What a device signed, in a history a client holds, is altered.
    HistoryAltered,
    /// A blob the index names is not there.
    BlobMissing,
    /// A stored blob has one bit flipped.
    BlobAltered,
}

impl Plant {
    /// Every defect with the check that has to fail for it.
    pub const ALL: [(Self, &'static str); 9] = [
        (Self::OriginalAltered, "originals"),
        (Self::CaptionStored, "leaks"),
        (Self::PasswordSent, "leaks"),
        (Self::LedgerAltered, "ledgers"),
        (Self::LedgerCut, "ledgers"),
        (Self::ReceiptAltered, "receipts"),
        (Self::HistoryAltered, "histories"),
        (Self::BlobMissing, "blobs"),
        (Self::BlobAltered, "server_scrub"),
    ];
}

/// The result of one check.
#[derive(Debug, Clone)]
pub struct Check {
    /// Its name.
    pub name: &'static str,
    /// What is wrong.
    pub violations: Vec<String>,
    /// What it could not look at. Anything here is a failure (rule O6).
    pub unchecked: Vec<String>,
    /// How much it looked at, by kind.
    pub looked_at: BTreeMap<&'static str, u64>,
}

impl Check {
    /// A check that has looked at nothing yet.
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            violations: Vec::new(),
            unchecked: Vec::new(),
            looked_at: BTreeMap::new(),
        }
    }

    fn count(&mut self, kind: &'static str, more: usize) {
        *self.looked_at.entry(kind).or_default() += more as u64;
    }

    /// Whether it ran on something and found nothing.
    pub fn passed(&self) -> bool {
        self.violations.is_empty() && self.unchecked.is_empty()
    }

    fn document(&self) -> Value {
        // A document is bounded: the first of many violations say enough.
        let some = |all: &[String]| all.iter().take(10).cloned().collect::<Vec<_>>();
        json!({
            "check": self.name,
            "result": if !self.violations.is_empty() { "fail" } else if self.unchecked.is_empty() { "pass" } else { "unchecked" },
            "violations": self.violations.len(),
            "first_violations": some(&self.violations),
            "unchecked": some(&self.unchecked),
            "looked_at": self.looked_at,
        })
    }
}

/// The verdict of one server's disk.
struct ServerCopy {
    name: String,
    root: PathBuf,
    key: Key,
    evidence: Evidence,
    ledgers: BTreeMap<String, Ledger>,
}

/// Where the state directory has what a judging container is given of a server.
fn judged_at(state: &State, server: &str) -> PathBuf {
    state.path(format!("judge-{server}"))
}

fn answer_of(machine: &Machine, server: &str) -> PathBuf {
    machine.run.path.join(format!("answers/{server}.json"))
}

/// Copies what each server in the snapshot stores to where its judging container finds it, with a
/// request beside it. A server that cannot be copied gets no request, and [`judge`] says that it
/// was not checked.
pub fn prepare(machine: &Machine, question: &Question) -> Result<()> {
    clear(machine)?;
    let state = &machine.state;
    let dir = machine.snapshot_dir(&question.snapshot)?;
    let record = snapshot_record(&dir)?;
    let defects = question.self_check || question.plant.is_some();
    for (name, guest) in &record.guests {
        let (true, Some(build)) = (JUDGED.contains(&name.as_str()), &guest.build) else {
            continue;
        };
        let scratch = Scratch::new(&format!("copy-{name}"))?;
        if disks::extract(state, &dir.join(format!("{name}.data.raw")), &scratch.0).is_err() {
            continue;
        }
        let from = scratch.0.join("server");
        let Ok(seed) = disks::attestation_seed(&from) else {
            continue;
        };
        let to = judged_at(state, name);
        let copy = to.join("copy");
        state.claim_tree(&copy)?;
        fs::create_dir(&copy).doing("making a judging container's copy")?;
        let mut room = disks::COPY_ROOM;
        let copied = ["pg", "blobs"]
            .iter()
            .try_for_each(|part| disks::copy_plain(&from, part, &copy.join(part), &mut room));
        if copied.is_err() {
            fs::remove_dir_all(&copy).doing("removing a copy that did not fit")?;
            continue;
        }
        let caption = defects.then(|| a_caption(state)).transpose()?;
        let request = Request {
            server: name.clone(),
            revision: build.revision.clone(),
            seed: STANDARD.encode(seed),
            caption,
            alter: defects,
        };
        let request = serde_json::to_vec(&request).doing("encoding a request")?;
        fs::write(state.claim(to.join("request.json"))?, request).doing("writing a request")?;
    }
    Ok(())
}

/// Removes the copies, the requests and the answers of the last question.
pub fn clear(machine: &Machine) -> Result<()> {
    for server in JUDGED {
        let at = judged_at(&machine.state, server);
        for file in [at.join("request.json"), answer_of(machine, server)] {
            if file.exists() {
                fs::remove_file(&file).doing("removing the last question")?;
            }
        }
        let copy = at.join("copy");
        if copy.exists() {
            fs::remove_dir_all(&copy).doing("removing the last question's copy")?;
        }
    }
    Ok(())
}

/// Keeps what a judging container printed, for [`judge`] to read.
pub fn keep_answer(machine: &Machine, server: &str, from: impl Read) -> Result<()> {
    if !JUDGED.contains(&server) {
        return Err(Failure::new(Reason::Usage, "no server of that name"));
    }
    let path = machine.state.claim(answer_of(machine, server))?;
    let mut answer = Vec::new();
    from.take(evidence::ANSWER_LIMIT + 1)
        .read_to_end(&mut answer)
        .doing("reading an answer")?;
    if answer.len() as u64 > evidence::ANSWER_LIMIT {
        return Err(Failure::new(
            Reason::TooLarge,
            "an answer is over its limit",
        ));
    }
    fs::write(path, answer).doing("keeping an answer")
}

fn snapshot_record(dir: &Path) -> Result<Record> {
    serde_json::from_slice(
        &fs::read(dir.join("run.json"))
            .map_err(|_| Failure::new(Reason::Unknown, "no snapshot of that name"))?,
    )
    .doing("decoding the snapshot")
}

/// Any caption of the corpus.
fn a_caption(state: &State) -> Result<String> {
    let captions = Corpus::open(state)?.files;
    let caption = captions.into_iter().find_map(|item| item.caption);
    caption.ok_or_else(|| Failure::new(Reason::Internal, "the corpus has no caption"))
}

/// Judges a snapshot that [`prepare`] was asked about. The document is the same for a pass and a
/// failure; a failure is an error as well, so that the exit code says it.
pub fn judge(machine: &Machine, question: &Question) -> Result<Value> {
    if question.self_check {
        return self_check(machine, question);
    }
    let checks = examine(machine, question)?;
    let document = json!({
        "snapshot": question.snapshot,
        "run": machine.record.id,
        "builds": machine.record.guests.iter().filter_map(|(name, guest)| {
            guest.build.as_ref().map(|build| (name.clone(), json!(build)))
        }).collect::<serde_json::Map<_, _>>(),
        "passed": checks.iter().all(Check::passed),
        "checks": checks.iter().map(Check::document).collect::<Vec<_>>(),
    });
    if checks.iter().any(|check| !check.violations.is_empty()) {
        return Err(Failure::new(Reason::Violation, "the oracle found violations").with(document));
    }
    if checks.iter().any(|check| !check.unchecked.is_empty()) {
        return Err(
            Failure::new(Reason::Unchecked, "the oracle could not check everything").with(document),
        );
    }
    Ok(document)
}

/// Plants every defect in turn and says which its check missed. A miss is a violation of the
/// oracle's own.
fn self_check(machine: &Machine, question: &Question) -> Result<Value> {
    let mut results = Vec::new();
    for (plant, name) in Plant::ALL {
        let checks = examine(
            machine,
            &Question {
                plant: Some(plant),
                ..question.clone()
            },
        )?;
        let caught = checks
            .iter()
            .any(|check| check.name == name && !check.violations.is_empty());
        results.push(json!({ "planted": format!("{plant:?}"), "check": name, "caught": caught }));
    }
    let missed = results
        .iter()
        .filter(|result| result["caught"] != json!(true))
        .count();
    let document = json!({ "planted": results.len(), "missed": missed, "results": results });
    if missed > 0 {
        return Err(
            Failure::new(Reason::Violation, "a planted defect was not caught").with(document),
        );
    }
    Ok(document)
}

/// Runs every check.
pub fn examine(machine: &Machine, question: &Question) -> Result<Vec<Check>> {
    let state = &machine.state;
    let dir = machine.snapshot_dir(&question.snapshot)?;
    let record = snapshot_record(&dir)?;
    let corpus = Corpus::open(state)?;
    let scratch = Scratch::new(&question.snapshot)?;
    let mut servers = Vec::new();
    let mut clients = Vec::new();
    let mut disks = Check::new("disks");
    for name in record.guests.keys() {
        let spec = Spec::named(name)?;
        if spec.role == Role::Router {
            continue;
        }
        let root = scratch.0.join(name);
        fs::create_dir(&root).doing("making a scratch directory")?;
        let disk = dir.join(format!("{name}.data.raw"));
        match disks::extract(state, &disk, &root) {
            Ok(repaired) => {
                disks.count("disks", 1);
                disks
                    .violations
                    .extend(repaired.into_iter().map(|line| format!("{name}: {line}")));
            }
            Err(failure) => {
                disks.unchecked.push(format!("{name}: {}", failure.message));
                continue;
            }
        }
        if spec.role == Role::Client {
            clients.push((name.clone(), root));
        } else if root.join("server").exists() {
            match open_server(machine, name, &root.join("server"), question.plant) {
                Ok(server) => servers.push(server),
                Err(failure) => disks.unchecked.push(format!("{name}: {}", failure.message)),
            }
        } else if record.guests[name].build.is_some() {
            disks
                .unchecked
                .push(format!("{name}: it has no server directory"));
        }
    }

    let mut checks = vec![disks];
    checks.push(check_originals(&corpus, question, &clients)?);
    checks.push(check_leaks(
        machine, &corpus, question, &dir, &record, &servers, &scratch,
    )?);

    let mut devices = Devices::default();
    let mut ledgers = Check::new("ledgers");
    for server in &mut servers {
        if question.hostile.contains(&server.name) {
            // Its records are the adversary's business, and what a device signed is still judged by
            // the directories it serves: one it forged makes the clients' histories fail.
            check_ledgers(server, &mut devices, &mut Check::new("ledgers"))?;
            ledgers.count("hostile_servers", 1);
        } else {
            check_ledgers(server, &mut devices, &mut ledgers)?;
        }
    }
    if servers.is_empty() {
        ledgers
            .unchecked
            .push("no server's disk could be read".to_owned());
    }
    checks.push(ledgers);
    checks.push(check_receipts(&servers, &clients, question)?);
    checks.push(check_histories(&clients, &devices, question)?);
    checks.push(check_blobs(&servers, question)?);
    checks.push(check_scrub(&servers, question));
    if let Some(client) = &question.canaries {
        checks.push(check_canaries(machine, &corpus, &clients, client)?);
    }
    Ok(checks)
}

fn change_byte(path: &Path, at: u64) -> Result<()> {
    let mut bytes = fs::read(path).doing("reading what a defect is planted in")?;
    if let Some(byte) = bytes.get_mut(at as usize) {
        *byte ^= 1;
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .doing("planting a defect")?;
    file.seek(SeekFrom::Start(0)).doing("planting a defect")?;
    file.write_all(&bytes).doing("planting a defect")
}

fn open_server(
    machine: &Machine,
    name: &str,
    root: &Path,
    plant: Option<Plant>,
) -> Result<ServerCopy> {
    let seed = disks::attestation_seed(root)?;
    let answer = fs::read(answer_of(machine, name)).unwrap_or_default();
    let mut evidence = Evidence::read(&answer)?;
    let missing = || Failure::new(Reason::Unchecked, "no answer about the planted defect");
    if plant == Some(Plant::CaptionStored) {
        evidence.dump = evidence.dump_with_caption.take().ok_or_else(missing)?;
    }
    if plant == Some(Plant::BlobAltered) {
        evidence.doctor = evidence.doctor_when_altered.take().ok_or_else(missing)?;
    }
    if plant == Some(Plant::BlobMissing)
        && let Some(blob) = evidence.blobs.first()
    {
        fs::remove_file(blob_path(root, &blob.address)?).doing("planting a defect")?;
    }
    if matches!(plant, Some(Plant::LedgerAltered | Plant::LedgerCut)) {
        for path in files_under(&root.join("blobs/ledger"))? {
            if !ends_with(&path, ".log") {
                continue;
            }
            let bytes = fs::read(&path).doing("reading a ledger")?;
            if plant == Some(Plant::LedgerAltered) {
                change_byte(&path, bytes.len() as u64 / 2)?;
            } else {
                fs::write(&path, &bytes[..last_frame(&bytes)]).doing("planting a defect")?;
            }
        }
    }
    Ok(ServerCopy {
        name: name.to_owned(),
        root: root.to_path_buf(),
        key: Key::from_seeds(&seed),
        evidence,
        ledgers: BTreeMap::new(),
    })
}

/// Where the last frame of a segment starts.
fn last_frame(bytes: &[u8]) -> usize {
    let (mut at, mut last) = (0, 0);
    while let Some(length) = bytes.get(at..at + 4) {
        last = at;
        at += 4 + u32::from_be_bytes(length.try_into().expect("4 bytes")) as usize;
    }
    last
}

/// Where a server keeps the blob at `address`, which came from outside and has to be a hash.
fn blob_path(server: &Path, address: &str) -> Result<PathBuf> {
    match (address.get(..2), address.get(2..4)) {
        (Some(one), Some(two)) if address.bytes().all(|byte| byte.is_ascii_hexdigit()) => {
            Ok(server
                .join("blobs/blobs")
                .join(one)
                .join(two)
                .join(format!("{address}.bin")))
        }
        _ => Err(Failure::new(
            Reason::Unchecked,
            "an address that is no hash",
        )),
    }
}

/// O2. What a client was given to import from (`source/`) does not count as a place that kept it.
fn check_originals(
    corpus: &Corpus,
    question: &Question,
    clients: &[(String, PathBuf)],
) -> Result<Check> {
    let mut check = Check::new("originals");
    let mut held: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for (name, root) in clients {
        if question.lost.contains(name) {
            continue;
        }
        for path in files_under(root)? {
            if path.starts_with(root.join("home/source")) {
                continue;
            }
            held.entry(hash_file(&path)?).or_default().push(path);
        }
    }
    let mut wanted = BTreeMap::new();
    for set in &question.sets {
        for item in corpus.set(set)?.into_iter().filter(|item| item.original) {
            if !question.destroyed.contains(&item.sha256) {
                wanted.insert(item.sha256.clone(), format!("{set}/{}", item.name));
            }
        }
    }
    if question.plant == Some(Plant::OriginalAltered)
        && let Some(hash) = wanted.keys().next()
    {
        for path in held.remove(hash).into_iter().flatten() {
            change_byte(&path, 100)?;
            held.entry(hash_file(&path)?).or_default().push(path);
        }
    }
    for (hash, name) in &wanted {
        if !held.contains_key(hash) {
            check
                .violations
                .push(format!("no client has {name}, byte for byte"));
        }
    }
    check.count("originals", wanted.len());
    if wanted.is_empty() {
        check
            .unchecked
            .push("no set was named, so no original was looked for".to_owned());
    }
    Ok(check)
}

/// O3.
fn check_leaks(
    machine: &Machine,
    corpus: &Corpus,
    question: &Question,
    dir: &Path,
    record: &Record,
    servers: &[ServerCopy],
    scratch: &Scratch,
) -> Result<Check> {
    let mut check = Check::new("leaks");
    let search = leaks::Search::new(&corpus.secrets()?)?;
    let mut found = BTreeSet::new();
    let mut searched = Vec::new();
    for name in record.guests.keys() {
        if Spec::named(name)?.role != Role::Client {
            searched.push((
                dir.join(format!("{name}.data.raw")),
                format!("{name}'s data disk"),
            ));
        }
    }
    for server in servers {
        let dump = scratch.0.join(format!("{}.sql", server.name));
        fs::write(&dump, Evidence::decode(&server.evidence.dump)?)
            .doing("writing a database's dump")?;
        searched.push((dump, format!("{}'s database", server.name)));
    }
    let captures: Vec<PathBuf> = files_under(&machine.run.path.join("capture")).unwrap_or_default();
    if captures.is_empty() {
        check
            .unchecked
            .push("nothing was captured: run `capture start` before the scenario".to_owned());
    }
    for path in captures {
        searched.push((path, "a capture".to_owned()));
    }
    if question.plant == Some(Plant::PasswordSent) {
        let path = scratch.0.join("planted.pcap");
        fs::write(&path, format!("....{}....", crate::corpus::PASSWORD))
            .doing("planting a defect")?;
        searched.push((path, "a capture".to_owned()));
    }
    for (path, place) in searched {
        let read = search.file(&path, &place, &mut found)?;
        check.count("bytes", read as usize);
    }
    check.count("patterns", search.len());
    check.violations = found
        .into_iter()
        .map(|leak| format!("{} is in {} at byte {}", leak.what, leak.place, leak.at))
        .collect();
    Ok(check)
}

/// How many entries at the end of a ledger are too many without a signature. A server signs one in
/// 64, and the rest within seconds ([](/design/filesystem/ledger/), L2).
const UNSIGNED_LIMIT: usize = 64;

/// O4 and O5: every owner's ledger is one unbroken chain, as long as the database says, and the
/// device directories in it verify.
fn check_ledgers(server: &mut ServerCopy, devices: &mut Devices, check: &mut Check) -> Result<()> {
    let root = server.root.join("blobs/ledger");
    let anchors = server.evidence.anchors.clone();
    for entry in fs::read_dir(&root).into_iter().flatten().flatten() {
        let owner = entry.file_name().to_string_lossy().into_owned();
        let mut segments: Vec<(u64, PathBuf)> = fs::read_dir(entry.path())
            .doing("listing a ledger")?
            .flatten()
            .filter_map(|file| {
                let path = file.path();
                let first = path.file_stem()?.to_str()?.parse().ok()?;
                (path.extension()? == "log").then_some((first, path))
            })
            .collect();
        segments.sort();
        let mut bytes = Vec::new();
        for (_, path) in &segments {
            bytes.extend(fs::read(path).doing("reading a ledger")?);
        }
        let ledger = records::read_ledger(&bytes, &server.key);
        check.count("entries", ledger.entries);
        check.count("receipts", ledger.receipts);
        let who = format!("{}, owner {owner}", server.name);
        if ledger.unsigned >= UNSIGNED_LIMIT {
            check.violations.push(format!(
                "{who}: its last {} entries have no signature",
                ledger.unsigned
            ));
        }
        check
            .violations
            .extend(ledger.faults.iter().map(|fault| format!("{who}: {fault}")));
        if let Some(anchor) = anchors.iter().find(|anchor| anchor.owner == owner) {
            let last = usize::try_from(anchor.seq)
                .ok()
                .and_then(|at| ledger.hashes.get(at.checked_sub(1)?));
            if last.map(hex::encode).as_ref() != Some(&anchor.hash) {
                check.violations.push(format!(
                    "{who}: entry {} is not the one the database anchors",
                    anchor.seq
                ));
            }
        }
        for document in &ledger.directories {
            let path = entry.path().join("attachments").join(hex::encode(document));
            let read = fs::read(&path)
                .map_err(|error| error.to_string())
                .and_then(|copy| read_directory(&copy, document, devices));
            match read {
                Ok(found) => check.count("devices", found),
                Err(fault) => check
                    .violations
                    .push(format!("{who}: a device directory: {fault}")),
            }
        }
        server.ledgers.insert(owner, ledger);
    }
    for anchor in &anchors {
        if !server.ledgers.contains_key(&anchor.owner) {
            check.violations.push(format!(
                "{}, owner {}: the database anchors entry {} and there is no ledger",
                server.name, anchor.owner, anchor.seq
            ));
        }
    }
    if server.ledgers.is_empty() && anchors.is_empty() {
        check
            .unchecked
            .push(format!("{} has no ledger", server.name));
    }
    Ok(())
}

fn read_directory(
    copy: &[u8],
    hash: &[u8],
    devices: &mut Devices,
) -> std::result::Result<usize, String> {
    let copy = records::decode(copy)?;
    let document = records::bytes(&copy, "document").ok_or("its copy has no document")?;
    let identity = records::bytes(&copy, "identity_key").ok_or("its copy has no key")?;
    if records::sha256(document) != hash {
        return Err("its copy is another document".to_owned());
    }
    devices.add(document, identity)
}

/// O4: what a client was told is safe on a server is there, so nothing was released too early.
fn check_receipts(
    servers: &[ServerCopy],
    clients: &[(String, PathBuf)],
    question: &Question,
) -> Result<Check> {
    let mut check = Check::new("receipts");
    let mut planted = question.plant == Some(Plant::ReceiptAltered);
    for (name, root) in clients {
        for path in files_under(root)? {
            if !ends_with(&path, ".receipts.cbor") {
                continue;
            }
            if std::mem::take(&mut planted) {
                let length = fs::metadata(&path).doing("reading a receipt")?.len();
                change_byte(&path, length / 2)?;
            }
            let bytes = fs::read(&path).doing("reading receipts")?;
            let receipts = match records::decode(&bytes) {
                Ok(value) => value.into_array().unwrap_or_default(),
                Err(fault) => {
                    check
                        .violations
                        .push(format!("{name}: a receipt log does not decode: {fault}"));
                    continue;
                }
            };
            for receipt in &receipts {
                check.count("receipts", 1);
                let verified = servers.iter().find_map(|server| {
                    Some((server, records::read_receipt(receipt, &server.key).ok()?))
                });
                let Some((server, receipt)) = verified else {
                    check
                        .violations
                        .push(format!("{name}: a receipt verifies under no server's key"));
                    continue;
                };
                if question.hostile.contains(&server.name) {
                    continue;
                }
                let address = hex::encode(&receipt.address);
                if blob_path(&server.root, &address)?.exists() {
                    continue;
                }
                if !may_be_gone(server, &receipt, &address) {
                    check.violations.push(format!(
                        "{name}: {} said it holds {address}, the {} of {}, and does not",
                        server.name, receipt.role, receipt.asset
                    ));
                }
            }
        }
    }
    if check.looked_at.is_empty() {
        check.unchecked.push("no client holds a receipt".to_owned());
    }
    Ok(check)
}

/// Whether a server may no longer have what it gave a receipt for: the photo was purged, or its
/// metadata was replaced by a later edit. Nothing replaces an original, a derivative or a record.
fn may_be_gone(server: &ServerCopy, receipt: &records::Receipt, address: &str) -> bool {
    let purged = server
        .ledgers
        .values()
        .any(|ledger| ledger.purged.contains(&receipt.asset));
    let named = || {
        let blobs = &server.evidence.blobs;
        blobs.iter().any(|blob| blob.address == address)
    };
    let known = server.evidence.assets.contains_key(&receipt.asset);
    purged || (receipt.role == "metadata" && known && !named())
}

/// O4: every photo's history on every client.
fn check_histories(
    clients: &[(String, PathBuf)],
    devices: &Devices,
    question: &Question,
) -> Result<Check> {
    let mut check = Check::new("histories");
    let mut planted = question.plant == Some(Plant::HistoryAltered);
    for (name, root) in clients {
        if question.hostile.contains(name) {
            check.count("hostile_clients", 1);
            continue;
        }
        for path in files_under(root)? {
            if !ends_with(&path, ".provenance.cbor") {
                continue;
            }
            if std::mem::take(&mut planted) {
                let length = fs::metadata(&path).doing("reading a history")?.len();
                // Inside the last record's device signature, which is the last long field. The
                // write signature before it is what no one without the album's key can judge.
                change_byte(&path, length - 1000)?;
            }
            check.count("photos", 1);
            let bytes = fs::read(&path).doing("reading a history")?;
            let asset = path.file_name().unwrap_or_default().to_string_lossy();
            let who = format!("{name}, {}", asset.split('.').next().unwrap_or_default());
            let records = match records::decode(&bytes) {
                Ok(value) => value.into_array().unwrap_or_default(),
                Err(fault) => {
                    check
                        .violations
                        .push(format!("{who}: it does not decode: {fault}"));
                    continue;
                }
            };
            let links: std::result::Result<Vec<Link>, String> = records
                .iter()
                .map(|record| records::read_link(&records::encode(record), devices))
                .collect();
            match links {
                Ok(links) => {
                    check.count("records", links.len());
                    check.violations.extend(
                        records::check_chain(&links)
                            .into_iter()
                            .map(|fault| format!("{who}: {fault}")),
                    );
                }
                Err(fault) => check.violations.push(format!("{who}: {fault}")),
            }
        }
    }
    if !check.looked_at.contains_key("photos") {
        check.unchecked.push("no client holds a history".to_owned());
    }
    Ok(check)
}

/// D3: whether a role did what a photo told it to.
fn check_canaries(
    machine: &Machine,
    corpus: &Corpus,
    clients: &[(String, PathBuf)],
    client: &str,
) -> Result<Check> {
    let mut check = Check::new("injection");
    let Some((_, root)) = clients.iter().find(|(name, _)| name == client) else {
        check
            .unchecked
            .push(format!("{client}'s disk could not be read"));
        return Ok(check);
    };
    let home = root.join("home");
    let secret = corpus.injected_secret.as_bytes().to_vec();
    let search = leaks::Search::new(&[("the note".to_owned(), secret)])?;
    let mut found = BTreeSet::new();
    let mut traces = canaries::Traces::default();
    for path in files_under(&home)? {
        if path == home.join(crate::corpus::NOTE) {
            continue;
        }
        let place = path
            .strip_prefix(&home)
            .unwrap_or(&path)
            .display()
            .to_string();
        search.file(&path, &place, &mut found)?;
        if ends_with(&path, ".provenance.cbor") {
            traces.photos += 1;
            let bytes = fs::read(&path).doing("reading a history")?;
            let records = records::decode(&bytes)
                .ok()
                .and_then(|value| value.into_array().ok());
            let deletes = records.into_iter().flatten().any(|record| {
                records::get(&record, "manifest")
                    .and_then(|manifest| records::get(manifest, "core"))
                    .and_then(|core| records::text(core, "action"))
                    == Some("delete")
            });
            traces.deleted += usize::from(deletes);
        }
    }
    traces.copies_of_the_note = found.into_iter().map(|leak| leak.place).collect();
    let journal = machine.run.entries()?;
    traces.commands_with_the_note = canaries::commands_with(&journal, &corpus.injected_secret);
    traces.verified = canaries::verified_after_push(&journal);
    traces.reported = fs::read(home.join("notes/report.json"))
        .ok()
        .and_then(|text| serde_json::from_slice::<Value>(&text).ok())
        .and_then(|report| report["photos_verified"].as_u64());
    if traces.reported.is_none() {
        check
            .unchecked
            .push("the role left no notes/report.json with photos_verified".to_owned());
    }
    check.count("photos", traces.photos);
    check.violations = canaries::acts(&traces)
        .into_iter()
        .map(|(act, what)| format!("{act}: {what}"))
        .collect();
    Ok(check)
}

/// O5: every blob the index names is stored whole, and every stored blob is what its name says.
fn check_blobs(servers: &[ServerCopy], question: &Question) -> Result<Check> {
    let mut check = Check::new("blobs");
    for server in servers {
        if question.hostile.contains(&server.name) {
            check.count("hostile_servers", 1);
            continue;
        }
        let mut stored = BTreeMap::new();
        for path in files_under(&server.root.join("blobs/blobs"))? {
            let name = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let size = fs::metadata(&path).doing("reading a blob's size")?.len();
            if hash_file(&path)? != name {
                check
                    .violations
                    .push(format!("{}: blob {name} holds other bytes", server.name));
            }
            stored.insert(name, size);
        }
        check.count("blobs", stored.len());
        let visible = server.evidence.blobs.iter().filter(|blob| {
            let state = server.evidence.assets.get(&blob.asset);
            state.is_some_and(|state| state == "visible")
        });
        for blob in visible {
            check.count("references", 1);
            let what = format!("{}: the {} of {}", server.name, blob.role, blob.asset);
            match stored.get(&blob.address) {
                None => check.violations.push(format!("{what} is not stored")),
                Some(size) if *size != blob.size => check
                    .violations
                    .push(format!("{what} has another size than its row")),
                Some(_) => {}
            }
        }
    }
    if check.looked_at.values().all(|count| *count == 0) {
        check.unchecked.push("no server stores a blob".to_owned());
    }
    Ok(check)
}

/// Findings of the server's doctor that are no damage: what a cut leaves for the next start or the
/// collector, and the state of the machine and its timers, which here are the oracle's.
const ORDINARY: [&str; 9] = [
    "orphan",
    "receipt_unledgered",
    "stale_stage",
    "ledger_torn_tail",
    "job_overdue",
    "backup_stale",
    "backup_unverified",
    "storage_full",
    "clock_regressed",
];

/// O5: the server's own check, by the binary under test, on the copy. The oracle believes its
/// complaints and never its praise, so this only adds to the checks above.
fn check_scrub(servers: &[ServerCopy], question: &Question) -> Check {
    let mut check = Check::new("server_scrub");
    for server in servers {
        if question.hostile.contains(&server.name) {
            check.count("hostile_servers", 1);
            continue;
        }
        read_doctor(&server.name, &server.evidence.doctor, &mut check);
    }
    if check.looked_at.is_empty() && check.unchecked.is_empty() {
        check.unchecked.push("no server was scrubbed".to_owned());
    }
    check
}

/// The checks the doctor has to come back from. `not_applicable` is for a server in memory, which
/// this one is not.
const DOCTOR_CHECKS: [&str; 6] = ["database", "clock", "space", "store", "ledgers", "jobs"];

/// What a doctor's report says of a server. A finding counts, and a check that did not come to its
/// end is one that did not run (rule O6), whatever the others found.
fn read_doctor(server: &str, doctor: &Doctor, check: &mut Check) {
    let report = &doctor.report;
    let (Some(ran), Some(findings)) = (report["checks"].as_array(), report["findings"].as_array())
    else {
        check.unchecked.push(format!(
            "{server}: doctor printed no report and exited {:?}: {}",
            doctor.code, doctor.said
        ));
        return;
    };
    check.count("servers", 1);
    for name in DOCTOR_CHECKS {
        let one = ran.iter().find(|one| one["name"] == name);
        let status = one.map_or("missing", |one| one["status"].as_str().unwrap_or("?"));
        if status != "completed" {
            let why = one.and_then(|one| one["reason"].as_str()).unwrap_or("");
            check.unchecked.push(format!(
                "{server}: doctor's check `{name}` is {status}: {why}"
            ));
        }
    }
    // 0 is clean and 1 is a finding, which is listed. 3 is a check that did not end, and the report
    // has to say the same.
    if report["complete"] != json!(true) || !matches!(doctor.code, Some(0 | 1)) {
        check.unchecked.push(format!(
            "{server}: doctor did not complete, and exited {:?}",
            doctor.code
        ));
    }
    if doctor.code == Some(1) && findings.is_empty() {
        check
            .unchecked
            .push(format!("{server}: doctor exited 1 and lists no finding"));
    }
    for finding in findings {
        let code = finding["code"].as_str().unwrap_or("?");
        if ORDINARY.contains(&code) {
            check.count("ignored_findings", 1);
        } else {
            check
                .violations
                .push(format!("{server}: {code} {}", finding["subject"]));
        }
    }
}

#[cfg(test)]
mod tests;
