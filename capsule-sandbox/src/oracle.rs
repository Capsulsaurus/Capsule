//! The verdict (rules O1 to O6), from the disks in a snapshot and the packets of the run.
//!
//! What it does not check, and says on the page: a manifest's write signature, which needs an album
//! key, and the plaintext of what a server holds, which nobody but a client can open.

pub mod canaries;
pub mod disks;
pub mod leaks;
pub mod records;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};

use self::disks::{Database, Scratch, ends_with, files_under};
use self::records::{Devices, Key, Ledger, Link};
use crate::corpus::Corpus;
use crate::error::{Context as _, Failure, Reason, Result};
use crate::guest::{Role, Spec};
use crate::machine::{Machine, Record, hash_file};
use crate::process;

/// What the oracle was asked.
#[derive(Debug, Clone, Default)]
pub struct Question {
    /// The snapshot it judges.
    pub snapshot: String,
    /// The sets of the corpus whose originals somebody must still have.
    pub sets: Vec<String>,
    /// Guests whose user can no longer reach them: a lost laptop.
    pub lost: Vec<String>,
    /// SHA-256 of originals the user destroyed, which nobody has to have.
    pub destroyed: Vec<String>,
    /// Whether an adversary holds a server's keys and data. Its server-side state is then its own
    /// business, and only clients and leaks are judged.
    pub hostile: Vec<String>,
    /// The client on which a role met the injected texts, when that is judged as well.
    pub canaries: Option<String>,
    /// A defect to plant in the oracle's copy.
    pub plant: Option<Plant>,
}

/// A defect, planted in the oracle's own copy of the evidence, that one check must catch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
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
    database: Database,
    binary: PathBuf,
    settings: Vec<(String, String)>,
    ledgers: BTreeMap<String, Ledger>,
}

/// Judges a snapshot. The document is the same for a pass and a failure; a failure is an error as
/// well, so that the exit code says it.
pub fn judge(machine: &Machine, question: &Question) -> Result<Value> {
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
pub fn self_check(machine: &Machine, question: &Question) -> Result<Value> {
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
    let record: Record = serde_json::from_slice(
        &fs::read(dir.join("run.json"))
            .map_err(|_| Failure::new(Reason::Unknown, "no snapshot of that name"))?,
    )
    .doing("decoding the snapshot")?;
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
        } else if root.join("server/pg/PG_VERSION").exists() {
            match open_server(machine, &record, name, &root.join("server"), question.plant) {
                Ok(server) => servers.push(server),
                Err(failure) => disks.unchecked.push(format!("{name}: {}", failure.message)),
            }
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
    checks.push(check_scrub(&servers, question)?);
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
    record: &Record,
    name: &str,
    root: &Path,
    plant: Option<Plant>,
) -> Result<ServerCopy> {
    let settings = disks::settings(root)?;
    let seed = settings
        .iter()
        .find(|(key, _)| key == "ATTESTATION_KEY_SEED")
        .and_then(|(_, value)| base64::engine::general_purpose::STANDARD.decode(value).ok())
        .and_then(|seed| <[u8; 64]>::try_from(seed).ok())
        .ok_or_else(|| Failure::new(Reason::Unchecked, "no attestation key of 64 bytes"))?;
    let revision = record.guests[name]
        .build
        .as_ref()
        .map(|build| build.revision.clone())
        .ok_or_else(|| Failure::new(Reason::Unchecked, "nothing was installed"))?;
    let database = Database::open(&root.join("pg"))?;
    if plant == Some(Plant::CaptionStored) {
        let caption = Corpus::open(&machine.state)?
            .files
            .iter()
            .find_map(|item| item.caption.clone())
            .unwrap_or_default();
        let hidden = base64::engine::general_purpose::STANDARD.encode(format!("xx{caption}"));
        database.query(&format!(
            "create table planted (said text); insert into planted values ('{hidden}')"
        ))?;
    }
    if matches!(plant, Some(Plant::BlobMissing | Plant::BlobAltered)) {
        let rows =
            database.query("select encode(address, 'hex') from asset_blobs order by 1 limit 1")?;
        if let Some(address) = rows.first().and_then(|row| row.first()) {
            let blob = blob_path(root, address);
            if plant == Some(Plant::BlobMissing) {
                fs::remove_file(&blob).doing("planting a defect")?;
            } else {
                change_byte(&blob, 0)?;
            }
        }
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
        database,
        binary: machine
            .state
            .path("builds")
            .join(revision)
            .join("capsule-server"),
        settings,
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

fn blob_path(server: &Path, address: &str) -> PathBuf {
    server
        .join("blobs/blobs")
        .join(&address[..2])
        .join(&address[2..4])
        .join(format!("{address}.bin"))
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
        server.database.dump(&dump)?;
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

/// O4 and O5: every owner's ledger is one unbroken chain, as long as the database says, and the
/// device directories in it verify.
fn check_ledgers(server: &mut ServerCopy, devices: &mut Devices, check: &mut Check) -> Result<()> {
    let root = server.root.join("blobs/ledger");
    let anchors = server
        .database
        .query("select owner_id, ledger_seq, encode(ledger_hash, 'hex') from owner_ledger_heads")?;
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
        check
            .violations
            .extend(ledger.faults.iter().map(|fault| format!("{who}: {fault}")));
        if let Some(row) = anchors.iter().find(|row| row[0] == owner) {
            let at: usize = row[1].parse().doing("reading an anchor")?;
            let hash = at.checked_sub(1).and_then(|at| ledger.hashes.get(at));
            if hash.map(hex::encode).as_deref() != Some(row[2].as_str()) {
                check.violations.push(format!(
                    "{who}: entry {at} is not the one the database anchors"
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
    if server.ledgers.is_empty() {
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
                if blob_path(&server.root, &address).exists() {
                    continue;
                }
                // It may be gone for a reason: the photo was purged, or its metadata replaced.
                let purged = server
                    .ledgers
                    .values()
                    .any(|ledger| ledger.purged.contains(&receipt.asset));
                let row = server.database.query(&format!(
                    "select (select count(*) from assets where asset_id = '{}'), (select count(*) from asset_blobs where address = decode('{address}', 'hex'))",
                    receipt.asset.replace('\'', "")
                ))?;
                let (asset, named) = (row[0][0] != "0", row[0][1] != "0");
                if !purged && (named || !asset) {
                    check.violations.push(format!(
                        "{name}: {} said it holds {address}, and does not",
                        server.name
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

/// O4: every photo's history on every client.
fn check_histories(
    clients: &[(String, PathBuf)],
    devices: &Devices,
    question: &Question,
) -> Result<Check> {
    let mut check = Check::new("histories");
    let mut planted = question.plant == Some(Plant::HistoryAltered);
    for (name, root) in clients {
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
    if check.looked_at.is_empty() {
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
        for path in files_under(&server.root.join("blobs/blobs")).unwrap_or_default() {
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
        let rows = server.database.query(
            "select a.asset_id, b.role, encode(b.address, 'hex'), b.size from asset_blobs b join assets a using (asset_id) where a.state = 'visible'",
        )?;
        check.count("references", rows.len());
        for row in rows {
            match stored.get(&row[2]) {
                None => check.violations.push(format!(
                    "{}: the {} of {} is not stored",
                    server.name, row[1], row[0]
                )),
                Some(size) if size.to_string() != row[3] => check.violations.push(format!(
                    "{}: the {} of {} has another size than its row",
                    server.name, row[1], row[0]
                )),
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
fn check_scrub(servers: &[ServerCopy], question: &Question) -> Result<Check> {
    let mut check = Check::new("server_scrub");
    for server in servers {
        if question.hostile.contains(&server.name) {
            check.count("hostile_servers", 1);
            continue;
        }
        let mut command = Command::new(&server.binary);
        command.args(["doctor", "--deep", "--json"]).env_clear();
        for (key, value) in &server.settings {
            command.env(key, value);
        }
        command
            .env("BLOB_ROOT", server.root.join("blobs"))
            .env("BLOB_RESERVE", "1MiB")
            .env("DATABASE_URL", server.database.url());
        let output = process::run(command, &[], Duration::from_mins(5))?;
        let Ok(report) = serde_json::from_slice::<Value>(&output.stdout) else {
            let said = String::from_utf8_lossy(&output.stderr);
            let last = said.lines().last().unwrap_or_default().to_owned();
            check
                .unchecked
                .push(format!("{}: doctor printed no report: {last}", server.name));
            continue;
        };
        check.count("servers", 1);
        for finding in report["findings"].as_array().into_iter().flatten() {
            let code = finding["code"].as_str().unwrap_or("?");
            let text = format!("{}: {code} {}", server.name, finding["subject"]);
            if ORDINARY.contains(&code) {
                check.count("ignored_findings", 1);
            } else {
                check.violations.push(text);
            }
        }
    }
    if check.looked_at.is_empty() && check.unchecked.is_empty() {
        check.unchecked.push("no server was scrubbed".to_owned());
    }
    Ok(check)
}

#[cfg(test)]
mod tests;
