//! Naming places and searching open no network connection (SSoT: design/places, rule N7, and
//! design/search, rule A1).
//!
//! The real `capsule` binary runs under a kernel filter that kills the process the moment it asks
//! for an IPv4 or IPv6 socket, so nothing it links can reach a network unseen. The first case
//! proves that the filter bites, on a command that does open a connection.
//!
//! - `the_filter_kills_a_command_that_opens_a_connection`
//! - `naming_places_searching_and_showing_one_open_no_connection`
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
