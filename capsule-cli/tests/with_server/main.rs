//! The `--json` contract of the commands that need a server. Here, those for recovery, devices,
//! contacts and the end of an account:
//! `auth recovery` with `--check` and `--restore`, `auth recovery-kit`, `auth rotate-keys`,
//! `auth end-account`, `device add`, `device join`, `device list`, `device remove`,
//! `contact show` and `contact verify`; and `auth escrow` and `auth two-factor` as a script runs
//! them.
//!
//! `tests/json_contract.rs` runs without a server. These commands do nothing without one, so each is
//! spawned here against `capsule-e2e`'s [`Server`], in a scratch home. A success is one JSON document
//! on stdout (one per line for the two halves of an enrollment) with exactly the fields listed. A
//! failure is a non-zero exit, an empty stdout and the reason on stderr.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};

use capsule_cli::remote::{self, RemoteConfig, Replace};
use capsule_cli::session::SessionStore;
use capsule_core::crypto::keys::AmkVersion;
use capsule_core::crypto::membership::{AlbumRoster, MemberRole, RosterMember, SignedAlbumRoster};
use capsule_core::crypto::primitives::DeviceTier;
use capsule_e2e::{Device, PASSPHRASE, PASSWORD, SHIPPED_KDF, Server};
use capsule_sdk::albums::{AlbumClient, AlbumTransport};
use serde_json::Value;
use tempfile::TempDir;

mod alerts;
mod backup;
mod drops;
mod ended_account;
mod library_sync;
mod move_release;
mod older_backup;
#[cfg(unix)]
mod stream_interrupt;

const NEW_PASSPHRASE: &str = "the new device's passphrase";

/// One machine: a scratch home, signed in or not.
#[derive(Clone)]
struct Machine {
    home: PathBuf,
    endpoint: String,
    log: &'static str,
}

impl Machine {
    fn new(scratch: &TempDir, name: &str, server: &Server) -> Self {
        Self {
            home: scratch.path().join(name),
            endpoint: server.base_url().to_owned(),
            log: "off",
        }
    }

    fn spawn(&self, args: &[&str]) -> Child {
        let mut command = Command::new(env!("CARGO_BIN_EXE_capsule"));
        for key in [
            "CAPSULE_AUTH_ENDPOINT",
            "CAPSULE_SYNC_ENDPOINT",
            "CAPSULE_UPLOAD_ENDPOINT",
            "CAPSULE_ALBUMS_ENDPOINT",
        ] {
            command.env_remove(key);
        }
        command
            .args(args)
            .env("CAPSULE_ENDPOINT", &self.endpoint)
            .env("NO_COLOR", "1")
            .env("RUST_LOG", self.log)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env("XDG_DATA_HOME", self.home.join("data"))
            .env("XDG_CACHE_HOME", self.home.join("cache"))
            .env("XDG_STATE_HOME", self.home.join("state"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("capsule spawns")
    }

    fn run(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = self.spawn(args);
        let mut pipe = child.stdin.take().expect("stdin is piped");
        // A run that refuses before it reads has closed its end.
        let _ = pipe.write_all(stdin.as_bytes());
        drop(pipe);
        child.wait_with_output().expect("the run's output")
    }

    /// The one document `args` print, which has exactly `fields`.
    fn document(&self, args: &[&str], stdin: &str, fields: &[&str]) -> Value {
        let out = self.run(args, stdin);
        assert!(
            out.status.success(),
            "capsule {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let document: Value = serde_json::from_slice(&out.stdout).expect("one document");
        assert_fields(&document, fields);
        document
    }

    /// `args` fail with `reason` in the JSON line that ends stderr, and nothing on stdout.
    fn refuses(&self, args: &[&str], stdin: &str, reason: &str) {
        let out = self.run(args, stdin);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "capsule {args:?} succeeded");
        assert_eq!(out.stdout, b"", "capsule {args:?}");
        let line = stderr.lines().last().expect("a line on stderr");
        let failure: Value = serde_json::from_str(line)
            .unwrap_or_else(|_| panic!("capsule {args:?} ends stderr with no JSON: {stderr:?}"));
        assert_eq!(failure["schema"], 1, "{failure}");
        let failure = &failure["error"];
        assert_eq!(
            failure["exit_status"].as_i64(),
            out.status.code().map(i64::from)
        );
        let message = failure["message"].as_str().expect("a message");
        assert!(message.contains(reason), "capsule {args:?}: {stderr}");
    }

    /// The tokens of the session that is kept now.
    fn tokens(&self) -> Vec<String> {
        // Only Linux takes the folders from `XDG_*`.
        if cfg!(not(target_os = "linux")) {
            return Vec::new();
        }
        let file = self.home.join("config/capsulecli/session.json");
        let session: Value =
            serde_json::from_slice(&std::fs::read(file).expect("a session")).expect("JSON");
        ["access_token", "refresh_token"]
            .map(|name| session[name].as_str().expect("a token").to_owned())
            .into()
    }

    /// Whether the log files of every run so far hold none of `secrets`.
    fn logs_none_of(&self, secrets: &[String]) {
        if cfg!(not(target_os = "linux")) {
            return;
        }
        let folder = self.home.join("state/capsule/logs/cli");
        let mut read = 0;
        let months = std::fs::read_dir(folder).expect("the logs");
        let files = months
            .flat_map(|month| std::fs::read_dir(month.expect("a month").path()).expect("its logs"));
        for entry in files {
            let path = entry.expect("a log").path();
            let logged = std::fs::read_to_string(&path).expect("UTF-8");
            read += 1;
            for (at, secret) in secrets.iter().enumerate() {
                assert!(
                    !logged.contains(secret),
                    "secret {at} is in {}",
                    path.display()
                );
            }
        }
        assert!(read > 0, "the runs logged");
    }

    async fn sign_in(&self, email: &str) {
        let (machine, email) = (self.clone(), email.to_owned());
        off_the_runtime(move || {
            let args = ["auth", "login", "--email", &email, "--password-stdin"];
            let out = machine.run(&args, &format!("{PASSWORD}\n"));
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        })
        .await;
    }
}

/// `document` has the schema number and exactly `fields`.
fn assert_fields(document: &Value, fields: &[&str]) {
    assert_eq!(document["schema"], 1, "{document}");
    assert_members(document, &[fields, &["schema"]].concat());
}

/// `object` has exactly `fields`.
fn assert_members(object: &Value, fields: &[&str]) {
    let mut fields = fields.to_vec();
    fields.sort_unstable();
    let mut found: Vec<_> = object
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    found.sort_unstable();
    assert_eq!(found, fields);
}

/// Every run blocks on a child process, and the server answers on the test's runtime.
async fn off_the_runtime<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work).await.expect("the runs")
}

/// One line of an enrollment's events.
fn event(stdout: &mut BufReader<ChildStdout>, kind: &str, fields: &[&str]) -> Value {
    let mut line = String::new();
    stdout.read_line(&mut line).expect("a line");
    let event: Value = serde_json::from_str(&line).unwrap_or_else(|_| panic!("{kind}: {line:?}"));
    assert_eq!(event["event"], kind, "{event}");
    assert_fields(&event, fields);
    event
}

fn pipes(child: &mut Child) -> (ChildStdin, BufReader<ChildStdout>) {
    let stdin = child.stdin.take().expect("stdin is piped");
    let stdout = child.stdout.take().expect("stdout is piped");
    (stdin, BufReader::new(stdout))
}

/// Everything `child` writes on stderr, read as it comes: a full pipe would stop the run.
fn logs(child: &mut Child) -> std::thread::JoinHandle<String> {
    let mut stderr = child.stderr.take().expect("stderr is piped");
    std::thread::spawn(move || {
        let mut text = String::new();
        stderr.read_to_string(&mut text).expect("UTF-8");
        text
    })
}

fn text(path: &Path) -> &str {
    path.to_str().expect("a UTF-8 path")
}

const PASS: &str = "library passphrase\n";

#[test]
fn the_passphrase_typed_is_the_fixtures() {
    assert_eq!(PASS.trim_end().as_bytes(), PASSPHRASE);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_kit_and_new_keys_print_one_document_or_a_reason() {
    let server = Box::pin(Server::boot()).await;
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let mut owner = Box::pin(Device::register_at(
        server.base_url(),
        "json-recovery",
        SHIPPED_KDF,
    ))
    .await;
    let machine = Machine::new(&scratch, "home", &server);
    let stranger = Machine::new(&scratch, "signed-out", &server);
    machine.sign_in(&owner.email).await;

    // `auth escrow` asks for the secret on a terminal, so recovery is set up here instead.
    let remote = RemoteConfig {
        auth_endpoint: server.auth_base(),
        sync_endpoint: server.base_url().to_owned(),
        upload_endpoint: server.upload_base(),
        albums_endpoint: server.albums_base(),
    };
    let store = SessionStore::new(scratch.path().join("setup.json"));
    let session = owner.session.export().await.expect("a live session");
    store.save(&session).expect("the session persists");
    let mut secret = String::new();
    Box::pin(remote::auth_escrow(
        &remote,
        &store,
        &mut owner.workspace,
        Replace::No,
        DeviceTier::LowRam,
        |minted| {
            secret = minted.to_hex();
            true
        },
    ))
    .await
    .expect("recovery is set up");
    let Device {
        workspace, root, ..
    } = owner;
    drop(workspace);

    let kit = scratch.path().join("kit");
    off_the_runtime(move || {
        let library = text(root.path());
        let with = |command: &[&'static str], rest: &[&'static str]| -> Vec<String> {
            command
                .iter()
                .chain(rest)
                .map(|&word| word.to_owned())
                .chain(["--library", library, "--passphrase-stdin", "--json"].map(str::to_owned))
                .collect()
        };
        let run = |machine: &Machine, owned: Vec<String>, stdin: &str, fields: &[&str]| {
            let words: Vec<_> = owned.iter().map(String::as_str).collect();
            machine.document(&words, stdin, fields)
        };
        let refuse = |machine: &Machine, owned: Vec<String>, stdin: &str, reason: &str| {
            let words: Vec<_> = owned.iter().map(String::as_str).collect();
            machine.refuses(&words, stdin, reason);
        };
        let kit = text(&kit).to_owned();
        let to_kit = || {
            let mut words = with(&["auth", "recovery-kit"], &[]);
            words.extend(["--out".to_owned(), kit.clone()]);
            words
        };
        let signed_out = "Not authenticated";

        let report = [
            "backup",
            "change",
            "change_effective_in",
            "keys_unfinished",
            "checks",
        ];
        let shown = run(&machine, with(&["auth", "recovery"], &[]), PASS, &report);
        assert_eq!(shown["backup"]["generation"], 1, "{shown}");
        refuse(
            &stranger,
            with(&["auth", "recovery"], &[]),
            PASS,
            signed_out,
        );

        let fields = ["generation", "albums", "up_to_date", "printed"];
        let written = run(&machine, to_kit(), PASS, &fields);
        assert_eq!(written["up_to_date"], true, "{written}");
        refuse(&machine, to_kit(), PASS, "No recovery kit was written");

        let typed = format!("{PASS}{secret}\n");
        let wrong = format!("{PASS}{}\n", "0".repeat(64));
        let check = || {
            with(
                &["auth", "recovery"],
                &["--check", "--recovery-secret-stdin"],
            )
        };
        let checked = run(&machine, check(), &typed, &["secret", "next_due", "kit"]);
        assert_eq!(checked["kit"], "current", "{checked}");
        refuse(&machine, check(), &wrong, "does not open your backup");

        let restore = || with(&["auth", "recovery"], &["--restore"]);
        let fields = ["backup", "backup_effective_in", "albums"];
        let restored = run(&machine, restore(), PASS, &fields);
        assert_eq!(restored["backup"], false, "nothing was lost");
        assert_eq!(restored["backup_effective_in"], Value::Null, "{restored}");
        refuse(&stranger, restore(), PASS, "The backup was not stored");

        let rotate = || {
            with(
                &["auth", "rotate-keys"],
                &["--recovery-secret-stdin", "--yes"],
            )
        };
        refuse(&machine, rotate(), &wrong, "recovery secret");
        let fields = ["resumed", "devices_removed", "albums_resealed"];
        let rotated = run(&machine, rotate(), &typed, &fields);
        assert_eq!(rotated["resumed"], false, "{rotated}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn devices_print_documents_or_a_reason() {
    let server = Box::pin(Server::boot()).await;
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let owner = Box::pin(Device::register_at(
        server.base_url(),
        "json-devices",
        SHIPPED_KDF,
    ))
    .await;
    let old = Machine::new(&scratch, "old", &server);
    let new = Machine::new(&scratch, "new", &server);
    let stranger = Machine::new(&scratch, "signed-out", &server);
    old.sign_in(&owner.email).await;
    new.sign_in(&owner.email).await;
    let Device {
        workspace, root, ..
    } = owner;
    drop(workspace);

    let joined_root = scratch.path().join("joined");
    off_the_runtime(move || {
        let common = [
            "--library",
            text(root.path()),
            "--passphrase-stdin",
            "--json",
        ];
        let add = [&["device", "add"][..], &common].concat();
        let join = |code: &str| -> Vec<String> {
            ["device", "join", code, "--library", text(&joined_root)]
                .into_iter()
                .chain(["--passphrase-stdin", "--json"])
                .map(str::to_owned)
                .collect()
        };
        let signed_out = "Not authenticated";
        stranger.refuses(&add, PASS, signed_out);
        let nowhere = join("no code");
        let nowhere: Vec<_> = nowhere.iter().map(String::as_str).collect();
        new.refuses(
            &nowhere,
            &format!("{NEW_PASSPHRASE}\n"),
            "This device did not join",
        );

        // Both halves at once, each given the code the other one shows.
        let mut adds = old.spawn(&add);
        let (mut add_in, mut add_out) = pipes(&mut adds);
        add_in.write_all(PASS.as_bytes()).expect("the passphrase");
        let issued = event(&mut add_out, "code", &["event", "code", "digits"]);
        let args = join(issued["code"].as_str().expect("a code"));
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let mut joins = new.spawn(&args);
        let (mut join_in, mut join_out) = pipes(&mut joins);
        writeln!(join_in, "{NEW_PASSPHRASE}").expect("the passphrase");
        let compare = ["event", "safety_code", "other_device"];
        let shown = event(&mut add_out, "compare", &compare);
        let also = event(&mut join_out, "compare", &compare);
        assert_eq!(shown["safety_code"], also["safety_code"]);
        for (pipe, other) in [(&mut add_in, &also), (&mut join_in, &shown)] {
            let code = other["safety_code"].as_str().expect("a code");
            writeln!(pipe, "{code}").expect("the comparison");
        }
        let joined = event(&mut join_out, "joined", &["event", "device_id"]);
        let added = event(&mut add_out, "added", &["event", "device_id", "joined"]);
        assert_eq!(joined["device_id"], added["device_id"]);
        for (child, out) in [(&mut adds, &mut add_out), (&mut joins, &mut join_out)] {
            assert!(child.wait().expect("the run ends").success());
            let mut rest = String::new();
            out.read_to_string(&mut rest).expect("the rest");
            assert_eq!(rest, "", "nothing follows the last event");
        }

        let id = joined["device_id"].as_str().expect("an id").to_owned();
        let list = [&["device", "list"][..], &common].concat();
        let fields = ["device_id", "this_device", "added_at", "removed_at"];
        let listed = old.document(&list, PASS, &["devices"]);
        let listed = listed["devices"].as_array().expect("a list");
        for device in listed {
            assert_members(device, &fields);
        }
        assert!(listed.iter().any(|device| device["device_id"] == *id));
        stranger.refuses(&list, PASS, signed_out);

        let remove = |id: &'_ str| -> Vec<String> {
            ["device", "remove", id, "--yes"]
                .into_iter()
                .chain(common)
                .map(str::to_owned)
                .collect()
        };
        let nobody = remove("019b0000-0000-7000-8000-000000000000");
        let nobody: Vec<_> = nobody.iter().map(String::as_str).collect();
        old.refuses(&nobody, PASS, "The device was not removed");
        let gone = remove(&id);
        let gone: Vec<_> = gone.iter().map(String::as_str).collect();
        let fields = ["device_id", "removed", "new_album_keys"];
        let removed = old.document(&gone, PASS, &fields);
        assert_eq!(removed["removed"], true, "{removed}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn contacts_and_the_end_of_an_account_print_one_document_or_a_reason() {
    let server = Box::pin(Server::boot()).await;
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let register = |name| Device::register_at(server.base_url(), name, SHIPPED_KDF);
    let alice = Box::pin(register("json-alice")).await;
    let bob = Box::pin(register("json-bob")).await;
    let machine = Machine::new(&scratch, "alice", &server);
    let stranger = Machine::new(&scratch, "signed-out", &server);
    machine.sign_in(&alice.email).await;
    let bob_id = bob.user_id.to_string();
    let args = |command: &[&str], rest: &[&str]| -> Vec<String> {
        let library = text(alice.root.path());
        command
            .iter()
            .chain(rest)
            .copied()
            .chain(["--library", library, "--passphrase-stdin", "--json"])
            .map(str::to_owned)
            .collect()
    };
    let show = args(&["contact", "show"], &[&bob_id]);
    let number = alice
        .workspace
        .safety_number(bob.user_id, &bob.workspace.user_ik_public());
    let verify = args(&["contact", "verify"], &[&bob_id, &number]);
    let wrong = args(&["contact", "verify"], &[&bob_id, "12345 12345"]);
    let end = args(&["auth", "end-account"], &["--yes"]);

    let Device {
        workspace,
        root: _root,
        session,
        proposer,
        proposer_id,
        user_id,
        ..
    } = alice;
    let album_id = workspace.default_album_id();
    // The runs below open the library, which one process holds at a time.
    drop(workspace);
    let refused = (machine.clone(), show.clone());
    off_the_runtime(move || {
        let (machine, show) = refused;
        let show: Vec<_> = show.iter().map(String::as_str).collect();
        machine.refuses(&show, PASS, "no device directory published for this user");
    })
    .await;
    let roster = AlbumRoster {
        album_id,
        roster_version: 1,
        amk_epoch: AmkVersion(1),
        attested_by_user: user_id,
        attested_by_device: proposer_id,
        attested_at: jiff::Timestamp::now().to_string(),
        members: vec![RosterMember {
            user_id: bob.user_id,
            role: MemberRole::Reader,
            unknown: std::collections::BTreeMap::default(),
        }],
        unknown: std::collections::BTreeMap::default(),
    };
    let signed = SignedAlbumRoster::sign(roster, &proposer).expect("the roster signs");
    AlbumClient::new(AlbumTransport::with_session(session, server.albums_base()))
        .publish_roster(&signed)
        .await
        .expect("the roster is accepted");

    off_the_runtime(move || {
        let fields = ["user_id", "safety_number", "standing"];
        let look = |owned: &[String]| {
            let owned: Vec<_> = owned.iter().map(String::as_str).collect();
            machine.document(&owned, PASS, &fields)
        };
        let seen = look(&show);
        assert_eq!(seen["safety_number"], *number, "{seen}");
        assert_eq!(seen["standing"], "unknown", "{seen}");
        let wrong: Vec<_> = wrong.iter().map(String::as_str).collect();
        machine.refuses(
            &wrong,
            PASS,
            "The numbers differ, so nothing was confirmed.",
        );
        assert_eq!(look(&verify)["standing"], "verified");

        let end: Vec<_> = end.iter().map(String::as_str).collect();
        stranger.refuses(&end, PASS, "The account was not ended");
        let ended = machine.document(&end, PASS, &["user_id", "ended"]);
        assert_eq!(ended["ended"], true, "{ended}");
    })
    .await;
}

/// The code an authenticator app shows `later` steps from now, for the address it was given.
fn app_code(provisioning_uri: &str, later: u64) -> String {
    let base32 = provisioning_uri
        .split(['?', '&'])
        .find_map(|part| part.strip_prefix("secret="))
        .expect("the address holds the secret");
    let secret = totp_rs::Secret::try_from_base32(base32).expect("a secret");
    let now = u64::try_from(jiff::Timestamp::now().as_second()).expect("after 1970");
    totp_rs::Builder::new()
        .with_secret(secret)
        .build()
        .expect("an authenticator")
        .generate(now + 30 * later)
        .to_string()
}

/// Recovery set up, a second factor enrolled and a sign-in answered, all without a terminal. The
/// secrets are in the lines printed and in nothing logged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn escrow_and_two_factor_run_without_a_terminal() {
    let server = Box::pin(Server::boot()).await;
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let owner = Box::pin(Device::register_at(
        server.base_url(),
        "json-unattended",
        SHIPPED_KDF,
    ))
    .await;
    let mut machine = Machine::new(&scratch, "home", &server);
    machine.log = "trace";
    machine.sign_in(&owner.email).await;
    let Device {
        workspace,
        root,
        email,
        ..
    } = owner;
    drop(workspace);

    off_the_runtime(move || {
        let escrow = [
            "auth",
            "escrow",
            "--library",
            text(root.path()),
            "--passphrase-stdin",
            "--json",
        ];
        let mut secrets = vec![PASSWORD.to_owned(), PASS.trim_end().to_owned()];
        // A wrong answer stores nothing, so the next run finds no backup in its way.
        for wrong in [true, false] {
            let mut child = machine.spawn(&escrow);
            let (mut stdin, mut stdout) = pipes(&mut child);
            let logged = logs(&mut child);
            stdin.write_all(PASS.as_bytes()).expect("the passphrase");
            let shown = event(&mut stdout, "secret", &["event", "recovery_secret"]);
            let secret = shown["recovery_secret"].as_str().expect("a secret");
            let answer = if wrong { "not it" } else { secret };
            writeln!(stdin, "{answer}").expect("the answer");
            if !wrong {
                let fields = ["event", "user_id", "replaced", "effective_in_seconds"];
                let stored = event(&mut stdout, "stored", &fields);
                assert_eq!(stored["replaced"], false, "{stored}");
            }
            assert_eq!(child.wait().expect("the run ends").success(), !wrong);
            let logged = logged.join().expect("the log");
            assert!(!logged.contains(secret), "the secret was logged");
            secrets.push(secret.to_owned());
        }

        let mut child = machine.spawn(&["auth", "two-factor", "enable", "--json"]);
        let (mut stdin, mut stdout) = pipes(&mut child);
        let logged = logs(&mut child);
        let begun = event(&mut stdout, "enrollment", &["event", "provisioning_uri"]);
        let uri = begun["provisioning_uri"].as_str().expect("an address");
        writeln!(stdin, "{}", app_code(uri, 0)).expect("the code");
        event(&mut stdout, "enabled", &["event"]);
        assert!(child.wait().expect("the run ends").success());
        assert!(!logged.join().expect("the log").contains(uri));
        secrets.push(uri.to_owned());
        secrets.extend(machine.tokens());

        // A code opens one session, so the sign-in takes the next one.
        let login = [
            "auth",
            "login",
            "--email",
            &email,
            "--password-stdin",
            "--json",
        ];
        machine.refuses(&login, &format!("{PASSWORD}\n"), "--code-stdin");
        let with_code = [&login[..], &["--code-stdin"]].concat();
        let typed = format!("{PASSWORD}\n{}\n", app_code(uri, 1));
        let fields = ["signed_in", "email", "second_factor", "password_disabled"];
        let signed_in = machine.document(&with_code, &typed, &fields);
        assert_eq!(signed_in["second_factor"], true, "{signed_in}");
        let disable = ["auth", "two-factor", "disable", "--code-stdin", "--json"];
        machine.refuses(&disable, "000000\n", "not turned off");
        secrets.extend(machine.tokens());
        machine.logs_none_of(&secrets);
    })
    .await;
}

/// The library's own flags after `command`.
fn with_library<'a>(command: &[&'a str], root: &'a Path) -> Vec<&'a str> {
    let mut args = command.to_vec();
    args.extend(["--library", text(root), "--passphrase-stdin", "--json"]);
    args
}

/// Set recovery up for the account of the library at `root`, and give its secret.
fn set_up_recovery(machine: &Machine, root: &Path) -> String {
    new_secret(machine, root, &["auth", "escrow"], PASS)
}

/// Run `command`, a form of `auth escrow`, with `stdin_first` before the secret is typed back, and give
/// that secret.
fn new_secret(machine: &Machine, root: &Path, command: &[&str], stdin_first: &str) -> String {
    let mut child = machine.spawn(&with_library(command, root));
    let (mut stdin, mut stdout) = pipes(&mut child);
    let logged = logs(&mut child);
    stdin
        .write_all(stdin_first.as_bytes())
        .expect("the answers before the secret");
    let shown = event(&mut stdout, "secret", &["event", "recovery_secret"]);
    let secret = shown["recovery_secret"].as_str().expect("a secret");
    writeln!(stdin, "{secret}").expect("the answer");
    let ended = child.wait().expect("the run ends");
    assert!(ended.success(), "{}", logged.join().expect("the log"));
    secret.to_owned()
}

/// The window a real server advertises is on the developer page once the server was asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diagnostics_show_the_window_of_a_server_that_was_asked() {
    let server = Box::pin(Server::boot()).await;
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let machine = Machine::new(&scratch, "home", &server);
    let origin = server.base_url().to_owned();
    off_the_runtime(move || {
        let fields = [
            "client_build",
            "protocol_version",
            "path",
            "admission",
            "servers",
            "transfers",
        ];
        let args = ["diagnostics", "--ask-server", "--json"];
        let shown = machine.document(&args, "", &fields);
        let answered = &shown["servers"][0];
        assert_eq!(answered["origin"], origin.trim_end_matches('/'), "{shown}");
        assert!(answered["protocol_min"].is_string(), "{shown}");
        assert_eq!(answered["outside"], Value::Null, "{shown}");
    })
    .await;
}
