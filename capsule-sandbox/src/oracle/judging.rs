//! What runs in a judging container: PostgreSQL and the server's own check, on a copy of one
//! server's files.
//!
//! A data directory is a program. Its configuration names commands to run and libraries to load,
//! and its catalogue has a superuser who can do both. Whoever had the guest may have written it. So
//! this runs where nothing is worth taking: no network, and nothing of the state directory but the copy, which it
//! can only read. It works on a second copy in memory whose size the kernel holds. The configuration and the environment are the
//! tool's, and never the guest's, so that an honest copy is judged the same way every time.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::disks::{self, Scratch};
use super::evidence::{Doctor, Evidence, Request};
use crate::error::{Context as _, Failure, Reason, Result};
use crate::process::{self, Output};

const POSTGRES: &str = "/usr/lib/postgresql/18/bin";

/// Where the host script mounts the copy.
pub const COPY: &str = "/copy";

/// Where it mounts the builds, read-only.
const BUILDS: &str = "/builds";

/// Files of a data directory that say how to run it. The tool gives PostgreSQL its own.
const SETTINGS: [&str; 7] = [
    "postgresql.conf",
    "postgresql.auto.conf",
    "pg_hba.conf",
    "pg_ident.conf",
    "standby.signal",
    "recovery.signal",
    "postmaster.pid",
];

/// All that PostgreSQL is told.
const CONFIGURATION: &str = "listen_addresses = ''\n\
    shared_buffers = 64MB\n\
    archive_mode = off\n\
    shared_preload_libraries = ''\n\
    session_preload_libraries = ''\n\
    local_preload_libraries = ''\n\
    event_triggers = off\n\
    dynamic_shared_memory_type = mmap\n\
    max_worker_processes = 0\n";

/// Answers the request that lies beside the copy in `at`.
pub fn answer(at: &Path) -> Result<Evidence> {
    let request: Request =
        serde_json::from_slice(&fs::read(at.join("request.json")).doing("reading the request")?)
            .doing("decoding the request")?;
    let request = request.checked()?;
    let work = Scratch::new("judged")?;
    let copy = work.0.join("server");
    fs::create_dir(&copy).doing("making a copy to work on")?;
    let mut room = disks::COPY_ROOM;
    for part in ["pg", "blobs"] {
        disks::copy_plain(&at.join("copy"), part, &copy.join(part), &mut room)?;
    }
    let database = Database::open(&copy.join("pg"))?;
    let blobs = copy.join("blobs");
    let binary = Path::new(BUILDS)
        .join(&request.revision)
        .join("capsule-server");
    let doctor = || doctor(&binary, environment(&request, &blobs, &database.url()));
    let mut evidence = Evidence {
        anchors: database.rows(
            "select owner_id::text as owner, ledger_seq as seq, encode(ledger_hash, 'hex') as hash from owner_ledger_heads",
        )?,
        blobs: database.rows(
            "select asset_id::text as asset, role::text as role, encode(address, 'hex') as address, size from asset_blobs order by address",
        )?,
        assets: database
            .rows("select asset_id::text as asset, state::text as state from assets")?
            .into_iter()
            .map(|Asset { asset, state }| (asset, state))
            .collect(),
        dump: database.dump()?,
        doctor: doctor()?,
        ..Evidence::default()
    };
    if let Some(caption) = &request.caption {
        // Of the corpus, in base64 with other text before it.
        let hidden = STANDARD.encode(format!("xx{caption}"));
        database.psql(&format!(
            "create table planted (said text); insert into planted values ('{hidden}')"
        ))?;
        evidence.dump_with_caption = Some(database.dump()?);
    }
    if request.alter
        && let Some(blob) = evidence.blobs.first()
    {
        super::change_byte(&super::blob_path(&copy, &blob.address)?, 0)?;
        evidence.doctor_when_altered = Some(doctor()?);
    }
    Ok(evidence)
}

#[derive(Deserialize)]
struct Asset {
    asset: String,
    state: String,
}

/// Everything `capsule-server` is told. Of the guest it has the signing key, without which its
/// receipts and ledgers verify under nothing, and no other word.
fn environment(request: &Request, blobs: &Path, database: &str) -> Vec<(&'static str, String)> {
    vec![
        ("PATH", "/usr/bin:/bin".to_owned()),
        ("BLOB_ROOT", blobs.display().to_string()),
        ("BLOB_RESERVE", "1MiB".to_owned()),
        ("DATABASE_URL", database.to_owned()),
        ("SERVER_DOMAIN", format!("{}.sandbox", request.server)),
        (
            "API_BASE_URL",
            format!("https://{}.sandbox/v1", request.server),
        ),
        ("ATTESTATION_KEY_SEED", request.seed.clone()),
        ("RUST_LOG", "warn".to_owned()),
    ]
}

fn doctor(binary: &Path, environment: Vec<(&'static str, String)>) -> Result<Doctor> {
    let mut command = Command::new(binary);
    command
        .args(["doctor", "--deep", "--json"])
        .env_clear()
        .envs(environment);
    let output = process::run(command, &[], Duration::from_mins(5))?;
    let said = String::from_utf8_lossy(&output.stderr);
    Ok(Doctor {
        code: output.code,
        report: serde_json::from_slice(&output.stdout).unwrap_or(Value::Null),
        said: said.lines().last().unwrap_or_default().to_owned(),
    })
}

/// A copy of a server's database, running.
#[derive(Debug)]
struct Database {
    server: Child,
    /// Its socket and its configuration.
    home: Scratch,
}

/// Takes the guest's configuration out of a data directory, and writes the tool's beside `home`.
fn configure(data: &Path, home: &Path) -> Result<Vec<String>> {
    for name in SETTINGS {
        match fs::remove_file(data.join(name)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error).doing("removing a guest's configuration");
            }
            _ => {}
        }
    }
    let write = |name: &str, text: &str| -> Result<PathBuf> {
        let path = home.join(name);
        fs::write(&path, text).doing("writing the configuration")?;
        Ok(path)
    };
    let main = write("postgresql.conf", CONFIGURATION)?;
    let hba = write("pg_hba.conf", "local all all trust\n")?;
    let ident = write("pg_ident.conf", "")?;
    Ok(vec![
        "-D".to_owned(),
        data.display().to_string(),
        "-c".to_owned(),
        format!("config_file={}", main.display()),
        "-c".to_owned(),
        format!("hba_file={}", hba.display()),
        "-c".to_owned(),
        format!("ident_file={}", ident.display()),
        "-c".to_owned(),
        format!("unix_socket_directories={}", home.display()),
    ])
}

impl Database {
    /// Starts PostgreSQL on a copied data directory.
    fn open(data: &Path) -> Result<Self> {
        let home = Scratch::new("postgres")?;
        let arguments = configure(data, &home.0)?;
        let server = Command::new(format!("{POSTGRES}/postgres"))
            .args(arguments)
            .env_clear()
            .env("LC_ALL", "C.UTF-8")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .doing("starting PostgreSQL on a copy")?;
        let database = Self { server, home };
        let until = Instant::now() + Duration::from_mins(1);
        while database.psql("select 1").is_err() {
            if Instant::now() > until {
                return Err(Failure::new(
                    Reason::Unchecked,
                    "the server's database does not open",
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(database)
    }

    /// The URL other programs reach it at.
    fn url(&self) -> String {
        format!(
            "postgres://capsule@localhost/capsule?host={}",
            self.home.0.display()
        )
    }

    fn client(&self, program: &str, args: &[&str]) -> Result<Output> {
        let mut command = Command::new(format!("{POSTGRES}/{program}"));
        command
            .args(["-h", &self.home.0.display().to_string(), "-U", "capsule"])
            .args(args)
            .env_clear()
            .env("LC_ALL", "C.UTF-8")
            .env("PATH", "/usr/bin:/bin");
        process::run(command, &[], Duration::from_mins(5))?.success(Reason::Unchecked, program)
    }

    fn psql(&self, sql: &str) -> Result<Output> {
        let args = ["-d", "capsule", "-X", "-q", "-A", "-t", "-c", sql];
        self.client("psql", &args)
    }

    /// The rows of a query, by the names of its columns.
    fn rows<T: DeserializeOwned>(&self, sql: &str) -> Result<Vec<T>> {
        let sql = format!("select coalesce(json_agg(t), '[]') from ({sql}) t");
        serde_json::from_slice(&self.psql(&sql)?.stdout)
            .map_err(|_| Failure::new(Reason::Unchecked, "the database gave other rows"))
    }

    /// Every row as text, in base64. On the disk a long value is compressed, and a search of its
    /// bytes alone would miss what is in it.
    fn dump(&self) -> Result<String> {
        let output = self.client("pg_dump", &["-d", "capsule", "--inserts"])?;
        if output.stdout.len() >= process::STREAM_CAP {
            return Err(Failure::new(
                Reason::Unchecked,
                "the database's dump is too long to search",
            ));
        }
        Ok(STANDARD.encode(&output.stdout))
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

#[cfg(test)]
mod tests;
