//! The library works with no network (SSoT: design/local-gallery, rules NFR2 and NFR3,
//! design/places, rule N7, and design/search, rule A1).
//!
//! The real `capsule` binary runs under a kernel filter that kills the process the moment it asks
//! for an IPv4 or IPv6 socket, so nothing it links can reach a network unseen. The first case
//! proves that the filter bites, on a command that does open a connection.
//!
//! - `the_filter_kills_a_command_that_opens_a_connection`
//! - `naming_places_searching_and_showing_one_open_no_connection`
//! - `a_library_that_never_enrolled_is_whole_in_airplane_mode`
//! - `a_signed_in_cold_start_opens_no_connection`
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::io::Write as _;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::domain::GpsDatum;
use capsule_library::lifecycle::Workspace;

const PASSPHRASE: &str = "correct horse battery staple";
const FAST_KDF: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

/// A scratch home, removed when the test ends.
struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("capsule-offline-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create scratch home");
        Self(dir)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Kill the calling process on `socket(AF_INET | AF_INET6, ..)`, from here on and across `exec`.
fn deny_internet_sockets() -> std::io::Result<()> {
    let op = |code: u32, jt: u8, jf: u8, k: u32| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let equals = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let verdict = libc::BPF_RET | libc::BPF_K;
    // `seccomp_data`: the call's number at 0, and its first argument's low word at 16.
    let mut program = [
        op(load, 0, 0, 0),
        op(equals, 0, 4, libc::SYS_socket as u32),
        op(load, 0, 0, 16),
        op(equals, 1, 0, libc::AF_INET as u32),
        op(equals, 0, 1, libc::AF_INET6 as u32),
        op(verdict, 0, 0, libc::SECCOMP_RET_KILL_PROCESS),
        op(verdict, 0, 0, libc::SECCOMP_RET_ALLOW),
    ];
    let filter = libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_mut_ptr(),
    };
    // SAFETY: both calls take plain integers and, for the filter, a pointer to a program that
    // outlives the call, which copies it.
    let installed = unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
            && libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &raw const filter,
            ) == 0
    };
    if installed {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Run `capsule` in `home` with no way to open an internet socket.
fn offline(home: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_capsule"));
    command
        .args(args)
        .env_clear()
        .env("HOME", home)
        // Refused at once if the filter were not there, so the control needs no server.
        .env("CAPSULE_ENDPOINT", "http://127.0.0.1:9")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: between fork and exec the closure only makes two async-signal-safe `prctl` calls.
    unsafe { command.pre_exec(deny_internet_sockets) };
    let mut child = command.spawn().expect("spawn capsule");
    let mut stdin = child.stdin.take().expect("a piped stdin");
    // A command that reads no passphrase may be gone already.
    let _ = writeln!(stdin, "{PASSPHRASE}");
    drop(stdin);
    child.wait_with_output().expect("capsule ends")
}

#[test]
fn the_filter_kills_a_command_that_opens_a_connection() {
    let home = Home::new();
    let out = offline(&home.0, &["server-info", "--json"]);
    assert_eq!(out.status.signal(), Some(libc::SIGSYS), "{out:?}");
}

#[test]
fn naming_places_searching_and_showing_one_open_no_connection() {
    let home = Home::new();
    let library = home.0.join("library");
    let library = library.to_str().unwrap();
    let photo = home.0.join("photo.jpg");
    std::fs::write(&photo, [0xFF, 0xD8, 0xFF, 0xD9]).unwrap();
    let init = offline(&home.0, &["library", "init", library]);
    assert!(init.status.success(), "{init:?}");
    let mut ws = Workspace::open(Path::new(library), PASSPHRASE.as_bytes(), FAST_KDF).unwrap();
    let album = ws.create_album("A").unwrap();
    let asset = ws.import_asset(album, &photo).unwrap();
    ws.set_location(&asset, 43.6426, -79.3871, GpsDatum::Wgs84)
        .unwrap();
    drop(ws);

    let on = ["--library", library, "--passphrase-stdin", "--json"];
    let names = offline(&home.0, &[&["places", "names"], &on[..]].concat());
    assert!(names.status.success(), "{names:?}");
    let id = asset.to_string();
    let show = offline(&home.0, &[&["show", id.as_str()], &on[..]].concat());
    assert!(show.status.success(), "{show:?}");
    let shown: serde_json::Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(shown["place"]["country"], "Canada");
    let search = offline(
        &home.0,
        &[&["search", "query", "near:canada"], &on[..]].concat(),
    );
    assert!(search.status.success(), "{search:?}");
    let found: serde_json::Value = serde_json::from_slice(&search.stdout).unwrap();
    assert_eq!(found["total"], 1);
}

/// `args` over `library`, offline, as the JSON document it prints.
fn document(home: &Path, library: &str, args: &[&str]) -> serde_json::Value {
    let on = ["--library", library, "--passphrase-stdin", "--json"];
    let out = offline(home, &[args, &on[..]].concat());
    assert!(out.status.success(), "{args:?}: {out:?}");
    serde_json::from_slice(&out.stdout).expect("one JSON document")
}

/// A home with an empty library in it, and a folder of `n` files to import.
fn library_and_photos(home: &Path, n: u8) -> (String, String) {
    let library = home
        .join("library")
        .to_str()
        .expect("a UTF-8 path")
        .to_owned();
    let init = offline(home, &["library", "init", &library]);
    assert!(init.status.success(), "{init:?}");
    let photos = home.join("photos");
    std::fs::create_dir(&photos).expect("make the folder");
    for i in 0..n {
        std::fs::write(photos.join(format!("{i}.jpg")), [0xFF, 0xD8, 0xFF, 0xD9, i])
            .expect("write a photo");
    }
    (library, photos.to_str().expect("a UTF-8 path").to_owned())
}

fn found(home: &Path, library: &str, query: &str) -> Vec<String> {
    let answer = document(home, library, &["search", "query", query]);
    let hits = answer["assets"].as_array().expect("a list of assets");
    hits.iter()
        .map(|hit| hit["asset_id"].as_str().expect("an id").to_owned())
        .collect()
}

/// NFR2: import, browse, search, organize and export, with no account, no server and no socket.
#[test]
fn a_library_that_never_enrolled_is_whole_in_airplane_mode() {
    let home = Home::new();
    let (library, photos) = library_and_photos(&home.0, 3);
    let imported = document(&home.0, &library, &["import", &photos]);
    assert_eq!(imported["imported"], 3, "{imported:#}");
    let info = offline(&home.0, &["library", "info", &library]);
    assert!(info.status.success(), "{info:?}");

    let all = found(&home.0, &library, "is:photo");
    assert_eq!(all.len(), 3);
    let shown = document(&home.0, &library, &["show", &all[0]]);
    assert_eq!(shown["asset_id"], all[0].as_str(), "{shown:#}");

    let label = ["label", "add", "Beach", "--asset", all[0].as_str()];
    document(&home.0, &library, &label);
    let moved = [
        "edit",
        "location",
        "--lat=43.6426",
        "--lon=-79.3871",
        "--asset",
        &all[0],
    ];
    document(&home.0, &library, &moved);
    document(&home.0, &library, &["places", "names"]);
    assert_eq!(found(&home.0, &library, "#beach near:canada"), all[..1]);

    let out = home.0.join("out");
    let run = ["export", "run", "--search", "#beach", "--out"];
    let exported = document(
        &home.0,
        &library,
        &[&run[..], &[out.to_str().unwrap()]].concat(),
    );
    assert_eq!(exported["finished"], true, "{exported:#}");
    assert_eq!(exported["files"], 1, "{exported:#}");
}

/// NFR3: with a session on disk, the commands that need no server neither ask whether one
/// answers nor wait for it. They say what they say without a session.
#[test]
fn a_signed_in_cold_start_opens_no_connection() {
    let home = Home::new();
    let (library, photos) = library_and_photos(&home.0, 2);
    document(&home.0, &library, &["import", &photos]);
    let commands: [&[&str]; 3] = [
        &["search", "suggest", "be"],
        &["search", "query", "is:photo"],
        &["places", "names"],
    ];
    let answers = || commands.map(|args| document(&home.0, &library, args));
    let signed_out = answers();

    // The session `capsule auth login` keeps, its access token long expired: a start that wanted
    // the network would have to refresh it first.
    let session = serde_json::json!({
        "access_token": "a",
        "refresh_token": "r",
        "access_expires_at_unix": 0,
    });
    let status = offline(&home.0, &["auth", "status"]);
    assert!(status.status.success(), "{status:?}");
    let kept = home.0.join(".config/capsulecli/session.json");
    std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
    std::fs::write(&kept, session.to_string()).unwrap();
    let signed_in = offline(&home.0, &["auth", "status"]);
    assert_ne!(
        signed_in.stdout, status.stdout,
        "the session is where the CLI looks for it"
    );
    assert_eq!(answers(), signed_out);
}
